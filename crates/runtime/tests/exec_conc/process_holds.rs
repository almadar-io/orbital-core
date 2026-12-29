//! EXEC-CONC-0/1, S9 (owner 2026-12-02): a kernel is no unit of exclusion. A process's own messages wait in its mailbox
//! while one of them runs, yields or is parked on a host ask; the other processes placed on the same kernel run meanwhile,
//! at the same time. Order is decided by a controlled schedule; a bounded wait only says that something which must end
//! did end.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::owners::UNITS_PER_TURN;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);
const LONG: usize = 3 * UNITS_PER_TURN;

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

fn viewer_tables_are_empty(kernel: &RuntimeKernel) -> bool {
    ["viewerDispatchesOpen", "viewerDispatchesQueued", "sessionsWaitingOnCalls", "yieldedTurns"].iter().all(|name| table(kernel, name) == 0)
}

/// One instance per viewer's session. `Probe`'s `PROBE` asks `os/getenv PROBE`, unkeyed: a dispatch a host drives holds
/// its own process until the host answers. `Chain`'s `GO` starts a chain of `n + 1` `STEP`s, each its own unit;
/// `SECOND` after the chain ends in `second`, before it ever started in `early`.
fn program() -> OrbitalSchema {
    let event = |name: &str| json!({ "key": name, "name": name });
    from_json_value(&json!({ "name": "process-holds", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Probe", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "events": [event("PROBE"), event("ENV_OK"), event("ENV_BAD")],
                  "transitions": [
                      { "from": "idle", "to": "idle", "event": "PROBE", "effects": [["os/getenv", "PROBE", { "emit": { "success": "ENV_OK", "failure": "ENV_BAD" } }]] },
                      { "from": "idle", "to": "idle", "event": "ENV_OK" },
                      { "from": "idle", "to": "idle", "event": "ENV_BAD" }] } },
            { "name": "Chain", "linkedEntity": "Job",
              "emits": [{ "event": "STEP", "payloadSchema": [{ "name": "n", "type": "number" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }, { "name": "finished" }, { "name": "second" }, { "name": "early" }],
                  "transitions": [
                      { "from": "idle", "to": "running", "event": "GO", "effects": [["emit", "STEP", { "n": "@payload.n" }]] },
                      { "from": "running", "to": "running", "event": "STEP", "guard": [">", "@payload.n", 0], "effects": [["emit", "STEP", { "n": ["-", "@payload.n", 1] }]] },
                      { "from": "running", "to": "finished", "event": "STEP", "guard": ["=", "@payload.n", 0] },
                      { "from": "finished", "to": "second", "event": "SECOND" },
                      { "from": "idle", "to": "early", "event": "SECOND" }] } }],
        "pages": [] }] }))
    .unwrap()
}

/// The program on a kernel whose host runs its owners; every ask the scheduler threads make is answered by the host.
struct Served {
    kernel: Arc<RuntimeKernel>,
    gate: Arc<Gate>,
    _sink: Arc<KernelCompletionSink>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    served_on(program())
}

fn served_on(schema: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let gate = Arc::new(Gate::default());
    let probe = Arc::clone(&gate);
    let answer: Arc<dyn CompletionAnswerer> = crate::support::answers(move |ask: &_, request: &IoRequest| {
        if format!("{request:?}").contains("PROBE") {
            probe.hold();
            return IoAnswer::Os(Err(OsError::new(OsErrorKind::Io, "held")));
        }
        native.answer(ask, request)
    });
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, gate, _sink: sink, _handles: handles }
}

/// The host's answer to `PROBE`'s ask, held until [`Gate::open`]: the ask is in flight and its session's turn parked on it.
#[derive(Default)]
struct Gate {
    state: Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
}

impl Gate {
    fn hold(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.changed.notify_all();
        while !state.1 {
            state = self.changed.wait(state).unwrap();
        }
    }

    fn await_asked(&self) {
        let state = self.state.lock().unwrap();
        let (_state, waited) = self.changed.wait_timeout_while(state, BOUND, |state| !state.0).unwrap();
        assert!(!waited.timed_out(), "PROBE never asked its host");
    }

    fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

/// `viewer`'s `PROBE` as its session's message: it parks at its unkeyed ask, which the host holds until [`release`].
fn hold(served: &Served, viewer: &str) -> Receiver<Begun> {
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let held = begin_on(&served.kernel, viewer, "Probe", "PROBE", serde_json::Value::Null, &started);
    served.gate.await_asked();
    held
}

/// The host answers the held dispatch's ask and it runs to its end.
fn release(served: &Served, held: Receiver<Begun>) -> DispatchOutcomes {
    served.gate.open();
    ended(&held, "the held dispatch")
}

/// What a begun dispatch came to: whether it was sent to its owner, and its outcomes or failure.
type Begun = (bool, Result<DispatchOutcomes, String>);

/// `event` to `Chain` for `viewer`, begun as a host's request thread begins it, on a thread of its own; its start is
/// logged in `started` as it begins on its owner.
fn begin(kernel: &Arc<RuntimeKernel>, viewer: &str, event: &'static str, body: serde_json::Value, started: &Arc<Mutex<Vec<String>>>) -> Receiver<Begun> {
    begin_on(kernel, viewer, "Chain", event, body, started)
}

/// [`begin`] for `trait_name`.
fn begin_on(kernel: &Arc<RuntimeKernel>, viewer: &str, trait_name: &'static str, event: &'static str, body: serde_json::Value, started: &Arc<Mutex<Vec<String>>>) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer, started) = (Arc::clone(kernel), viewer.to_string(), Arc::clone(started));
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(&viewer));
        let who = viewer.clone();
        let event_of = orbital_core_runtime::kernel::viewer_dispatch::event_start(trait_name.into(), None, event.into(), payload(body), None, None, None);
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = event_of.around(move |turn, run| {
            started.lock().unwrap().push(who);
            run(turn)
        });
        let begun = match turn.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

fn ended(begun: &Receiver<Begun>, what: &str) -> DispatchOutcomes {
    let (sent, result) = begun.recv_timeout(BOUND).unwrap_or_else(|_| panic!("{what} did not end within {BOUND:?}"));
    assert!(sent, "{what} was not sent to its owner");
    result.unwrap_or_else(|error| panic!("{what} failed: {error}"))
}

fn new_state(outcomes: &DispatchOutcomes, trait_name: &str) -> String {
    outcomes.iter().filter(|(name, _)| name == trait_name).last().map(|(_, step)| step.new_state.clone()).unwrap_or_default()
}

/// One stepped trait as the dispatch reported it: name, from, to, executed and the payload it was delivered.
type Step = (String, String, String, bool, String);

fn steps_of(outcomes: &DispatchOutcomes) -> Vec<Step> {
    outcomes
        .iter()
        .map(|(name, step)| (name.clone(), step.previous_state.clone(), step.new_state.clone(), step.executed, value_to_json(&step.payload).to_string()))
        .collect()
}

/// The same dispatch in `viewer`'s session on a kernel with no owners, run by the calling thread: the twin.
fn twin(viewer: &str, event: &str, body: serde_json::Value) -> Vec<Step> {
    let twin = crate::support::TestKernel::server().register(program());
    let turn = twin.host_turn(Some(viewer));
    steps_of(&crate::support::door::run(&turn, "Chain", None, event, payload(body)).unwrap())
}

/// Viewers whose dispatches run on the same session kernel as `first`, `first` included.
fn viewers_with(kernel: &RuntimeKernel, first: &str, count: usize) -> Vec<String> {
    let place = kernel.place_of_viewer(first).expect("a served program has session places");
    std::iter::once(first.to_string())
        .chain((0..100_000).map(|i| format!("{first}-{i}")))
        .filter(|viewer| kernel.place_of_viewer(viewer) == Some(place))
        .take(count)
        .collect()
}

/// Every owner's mailbox message under `schedule`, in the order they started, as `(owner, kind…)`.
fn messages(schedule: &Schedule) -> Vec<(String, String)> {
    schedule
        .passed()
        .iter()
        .filter_map(|point| point.split_once(":message:").map(|(owner, what)| (owner.to_string(), what.to_string())))
        .collect()
}

/// The next mailbox offered to the picking thread that `accept` takes.
fn offered(schedule: &Schedule, what: &str, accept: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + BOUND;
    loop {
        if let Some(point) = schedule.await_parked(1).into_iter().find(|point| point.starts_with("pick:") && accept(point)) {
            return point;
        }
        assert!(Instant::now() < deadline, "never offered: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The points of two kernels stopped inside units at once, every other stop (a lazy load) let pass on the way.
fn two_inside_units(schedule: &Schedule) -> Vec<String> {
    let deadline = Instant::now() + BOUND;
    loop {
        let parked = schedule.await_parked(2);
        let inside: Vec<String> = parked.iter().filter(|point| point.ends_with(":unit-begin")).cloned().collect();
        if inside.len() >= 2 {
            return inside;
        }
        for point in parked.iter().filter(|point| !point.ends_with(":unit-begin")) {
            schedule.allow(point);
        }
        assert!(Instant::now() < deadline, "never two units at once: {parked:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn label(pick: &str) -> String {
    pick.strip_prefix("pick:").expect("a pick point").to_string()
}

// S9f (owner 2026-12-02): a session's message stops at its unkeyed ask and parks on it. It holds only its own
// process: ten other sessions' dispatches for the same session kernel run to their ends meanwhile, each with the outcomes
// of the same dispatch on a kernel with no owners, and the parked one then goes on.
#[test]
fn a_session_parked_on_an_unkeyed_ask_holds_only_itself_so_ten_others_on_its_kernel_run_meanwhile() {
    let served = served();
    let viewers = viewers_with(&served.kernel, "held", 11);
    assert_eq!(viewers.len(), 11);
    let parks = table(&served.kernel, "parksOnHostAsks");
    let held = hold(&served, &viewers[0]);
    assert!(table(&served.kernel, "parksOnHostAsks") > parks, "the held session's turn did not park on its ask");
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    for viewer in &viewers[1..] {
        let begun = begin(&served.kernel, viewer, "SECOND", serde_json::Value::Null, &started);
        let outcomes = ended(&begun, viewer);
        assert_eq!(new_state(&outcomes, "Chain"), "early", "{viewer}");
        assert_eq!(steps_of(&outcomes), twin(viewer, "SECOND", serde_json::Value::Null), "{viewer}'s outcomes differ from the twin's");
    }
    assert_eq!(new_state(&release(&served, held), "Probe"), "idle");
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// Control: the parked trait's own next message waits in its mailbox (selective receive) until the dispatch goes on, then
// runs.
#[test]
fn control_the_parked_sessions_own_next_message_waits_for_it() {
    let served = served();
    let viewers = viewers_with(&served.kernel, "own", 1);
    let held = hold(&served, &viewers[0]);
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let next = begin_on(&served.kernel, &viewers[0], "Probe", "ENV_OK", serde_json::Value::Null, &started);
    until("the message is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    assert!(next.recv_timeout(Duration::from_millis(300)).is_err(), "the parked session's own message ran while it was parked");
    assert!(started.lock().unwrap().is_empty());
    release(&served, held);
    assert_eq!(new_state(&ended(&next, "the trait's own next message"), "Probe"), "idle");
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

/// The session kernel `viewer`'s `Chain` runs its units on, read off a schedule running free: each trait of a session is a
/// process placed on its own, so the session's place does not say it.
fn chain_place(viewer: &str) -> String {
    let served = served();
    let schedule = Schedule::new();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    ended(&begin(&served.kernel, viewer, "SECOND", serde_json::Value::Null, &Arc::default()), viewer);
    let passed = schedule.passed();
    passed.iter().find(|point| point.starts_with("scheduler-") && point.ends_with(":unit-begin")).unwrap_or_else(|| panic!("{viewer}'s chain ran no unit: {passed:?}")).clone()
}

/// Two viewers whose `Chain` processes are placed on one session kernel.
fn two_viewers_on_one_chain_kernel() -> Vec<String> {
    let mut placed = std::collections::HashMap::new();
    for viewer in (0..512).map(|i| format!("pair-{i}")) {
        if let Some(first) = placed.insert(chain_place(&viewer), viewer.clone()) {
            return vec![first, viewer];
        }
    }
    panic!("no two chains share a session kernel");
}

// S9 red test (owner 2026-12-02): two sessions' processes placed on one session kernel step at the same time. Both stop
// inside their first unit under a controlled schedule, the same kernel's two stops at once; they ran one after the other
// while the kernel took one dispatch at a time.
#[test]
fn two_sessions_on_one_kernel_step_at_the_same_time() {
    let viewers = two_viewers_on_one_chain_kernel();
    let served = served();
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let first = begin(&served.kernel, &viewers[0], "SECOND", serde_json::Value::Null, &started);
    let second = begin(&served.kernel, &viewers[1], "SECOND", serde_json::Value::Null, &started);
    let parked = two_inside_units(&schedule);
    assert_eq!(parked[0], parked[1], "the two sessions did not stop inside units of one kernel: {parked:?}");
    schedule.run_free();
    for (viewer, begun) in viewers.iter().zip([&first, &second]) {
        let outcomes = ended(begun, viewer);
        assert_eq!(steps_of(&outcomes), twin(viewer, "SECOND", serde_json::Value::Null), "{viewer}'s outcomes differ from the twin's");
    }
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// Control: one session's second message waits for its first. The first stops inside its unit; the second sits in the
// session's mailbox, nothing else of the session stops, and once the schedule runs free both end in arrival order.
#[test]
fn control_a_sessions_second_message_waits_for_its_first() {
    let served = served();
    let viewers = viewers_with(&served.kernel, "serial", 1);
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let first = begin(&served.kernel, &viewers[0], "SECOND", serde_json::Value::Null, &started);
    schedule.await_parked(1);
    let second = begin(&served.kernel, &viewers[0], "SECOND", serde_json::Value::Null, &started);
    until("the second message is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(schedule.await_parked(1).len(), 1, "the second message stopped inside a unit beside the first");
    assert_eq!(started.lock().unwrap().len(), 1, "the second message started while the first stood inside its unit");
    schedule.run_free();
    assert_eq!(new_state(&ended(&first, "the first message"), "Chain"), "early");
    assert_eq!(new_state(&ended(&second, "the second message"), "Chain"), "early");
    assert_eq!(*started.lock().unwrap(), vec![viewers[0].clone(), viewers[0].clone()]);
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// P5-1b with S9: a viewer's chain longer than a turn yields between turns. The session's own next message waits for the
// whole chain, while another session's dispatch for the same kernel starts between the chain's turns. Every outcome equals
// the same dispatch's on a kernel with no owners.
#[test]
fn a_long_chain_yields_to_another_session_on_its_kernel_and_holds_back_only_its_own_next_message() {
    let served = served();
    let viewers = viewers_with(&served.kernel, "chain", 2);
    assert_eq!(viewers.len(), 2);
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let chain = begin(&served.kernel, &viewers[0], "GO", json!({ "n": LONG }), &started);
    until("the chain is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    let pick = offered(&schedule, "the chain's kernel's mailbox", |_| true);
    let chain_label = label(&pick);
    schedule.allow(&pick);
    until("the chain began", || started.lock().unwrap().len() == 1);
    let other = begin(&served.kernel, &viewers[1], "SECOND", serde_json::Value::Null, &started);
    until("the other session's dispatch is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    let own_next = begin(&served.kernel, &viewers[0], "SECOND", serde_json::Value::Null, &started);
    until("the chain's own next message is queued", || table(&served.kernel, "viewerDispatchesQueued") == 2);
    schedule.run_free();
    let chained = ended(&chain, "the chain");
    assert_eq!(new_state(&chained, "Chain"), "finished");
    assert_eq!(steps_of(&chained), twin(&viewers[0], "GO", json!({ "n": LONG })), "the chain's outcomes differ from the twin's");
    let others = ended(&other, "the other session's dispatch");
    assert_eq!(steps_of(&others), twin(&viewers[1], "SECOND", serde_json::Value::Null), "the other session's outcomes differ from the twin's");
    ended(&own_next, "the chain's own next message");
    assert_eq!(*started.lock().unwrap(), vec![viewers[0].clone(), viewers[1].clone(), viewers[0].clone()], "the session's own next message did not wait for its chain, or the other session waited for it");
    let own: Vec<String> = messages(&schedule).into_iter().filter(|(on, _)| *on == chain_label).map(|(_, what)| what).collect();
    let continues = own.iter().filter(|what| what.starts_with("continue:")).count();
    assert!(continues >= 2, "a chain of {LONG} units yielded {continues} times: {own:?}");
    let last_continue = own.iter().rposition(|what| what.starts_with("continue:")).unwrap();
    assert_eq!(own[0], "dispatch", "{own:?}");
    assert!(own[1..=last_continue].iter().any(|what| what == "dispatch"), "the other session's dispatch did not start between the chain's turns: {own:?}");
    assert_eq!(own[last_continue + 1..].iter().filter(|what| *what == "dispatch").count(), 1, "the chain's own next message started before its chain ended: {own:?}");
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

/// Two traits of one page, each asking its host and telling the other in one step.
fn siblings() -> OrbitalSchema {
    let side = |me: &str, other: &str| json!({ "name": me, "linkedEntity": "Job", "emits": [{ "event": format!("PING_{me}") }],
        "listens": [{ "event": format!("PING_{other}"), "triggers": "HEARD", "source": { "kind": "trait", "trait": other } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["os/getenv", format!("PROBE_{me}"), { "emit": { "success": "OK", "failure": "BAD" } }], ["emit", format!("PING_{me}"), {}]] },
            { "from": "idle", "to": "idle", "event": "OK" }, { "from": "idle", "to": "idle", "event": "BAD" },
            { "from": "idle", "to": "idle", "event": "HEARD" }] } });
    from_json_value(&json!({ "name": "siblings", "typeContractVersion": 1, "orbitals": [{ "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [side("A", "B"), side("B", "A")], "pages": [] }] })).unwrap()
}

fn asked(names: &[&'static str]) {
    let served = served_on(siblings());
    let before = table(&served.kernel, "parksOnHostAsks");
    let begun: Vec<_> = names.iter().map(|n| begin_on(&served.kernel, "v", n, "ASK", serde_json::Value::Null, &Arc::default())).collect();
    until("every trait parked", || table(&served.kernel, "parksOnHostAsks") >= before + names.len() as u64);
    served.gate.open();
    for (name, begun) in names.iter().zip(&begun) {
        ended(begun, name);
    }
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// EXEC-CONC-14: a call reaches a sibling that is itself parked, so neither waits for the other for ever.
#[test]
fn two_parked_siblings_that_emit_to_each_other_both_end() { asked(&["A", "B"]); }

#[test]
fn control_one_parked_sibling_emitting_to_an_idle_one_ends() { asked(&["A"]); }

/// `Slow` asks its host before it saves the row `Fast` saves too; `View` shows that row.
fn savers() -> OrbitalSchema {
    from_json_value(&savers_json()).unwrap()
}

fn savers_json() -> serde_json::Value {
    let event = |name: &str| json!({ "key": name, "name": name });
    let step = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let machine = |events: serde_json::Value, transitions: serde_json::Value| json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions });
    let save = |title: &str| json!(["persist", "update", "Note", { "id": "n1", "title": title }]);
    json!({ "name": "savers", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
            "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
        "traits": [
            { "name": "Slow", "linkedEntity": "Note", "stateMachine": machine(json!([event("SLOW"), event("ENV_OK"), event("ENV_BAD")]), json!([
                step("SLOW", json!([["os/getenv", "PROBE", { "emit": { "success": "ENV_OK", "failure": "ENV_BAD" } }], save("slow")])), step("ENV_OK", json!([])), step("ENV_BAD", json!([]))])) },
            { "name": "Fast", "linkedEntity": "Note", "stateMachine": machine(json!([event("FAST")]), json!([step("FAST", json!([save("fast")]))])) },
            { "name": "View", "linkedEntity": "Note", "emits": [{ "event": "SAW" }], "stateMachine": machine(json!([event("SEED"), event("SHOW")]), json!([
                step("SEED", json!([["persist", "create", "Note", { "id": "n1", "title": "new" }]])), step("SHOW", json!([["emit", "SAW", { "title": "@entity.title" }]]))])) }],
        "pages": [] }] })
}

fn titles_seen(outcomes: &DispatchOutcomes) -> String {
    let titles = outcomes.iter().flat_map(|(_, result)| result.effect_results.iter()).filter_map(|result| match &result.effect {
        orbital_core_base::effect_types::Effect::Emit { event, payload } if event == "SAW" => value_to_json(payload)["title"].as_str().map(str::to_string),
        _ => None,
    });
    titles.collect::<Vec<_>>().join(",")
}

/// What `View` shows once `Fast` and then, with `slow`, `Slow` saved its row; `late`: the page is answered in the other order.
fn shown_after(slow: bool, late: bool) -> String {
    let served = served_on(savers());
    served.gate.open();
    let started = Arc::new(Mutex::new(Vec::new()));
    let run = |trait_name: &'static str, event: &'static str| ended(&begin_on(&served.kernel, "ana", trait_name, event, json!({}), &started), event);
    // The answer to the page: where a row a trait saved reaches its siblings.
    let answer = |(outcomes, of, event): &(DispatchOutcomes, &str, &str)| {
        let _ = served.kernel.host_turn(Some("ana")).response_for(outcomes, of, event);
    };
    run("View", "SEED");
    let mut saves = vec![(run("Fast", "FAST"), "Fast", "FAST")];
    if slow {
        saves.push((run("Slow", "SLOW"), "Slow", "SLOW"));
    }
    if late {
        saves.reverse();
    }
    saves.iter().for_each(answer);
    titles_seen(&run("View", "SHOW"))
}

// EXEC-CONC-10: of two traits of one session that save one row, the row stays as the store answered last.
#[test]
fn a_sibling_shows_the_save_the_store_answered_last() {
    assert_eq!(shown_after(true, false), "slow");
}

#[test]
fn an_earlier_save_answered_to_the_page_last_does_not_replace_the_later_one() {
    assert_eq!(shown_after(true, true), "slow");
}

#[test]
fn control_a_sibling_shows_the_only_save() {
    assert_eq!(shown_after(false, false), "fast");
}

/// `Slow` asks its host and then, with `saves`, saves the row; `View` reads it at READ.
fn save_then_read(saves: bool) -> OrbitalSchema {
    let mut program = savers_json();
    if !saves {
        program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"].as_array_mut().unwrap().pop();
    }
    let view = program["orbitals"][0]["traits"][2]["stateMachine"]["transitions"].as_array_mut().unwrap();
    view.push(json!({ "from": "idle", "to": "idle", "event": "READ", "effects": [["fetch", "Note", { "id": "n1", "emit": { "success": "GOT" } }]] }));
    view.push(json!({ "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "SAW", { "title": "@payload.data.title" }]] }));
    from_json_value(&program).unwrap()
}

fn read_after_a_save(saves: bool) -> (bool, String) {
    let served = served_on(save_then_read(saves));
    let started = Arc::new(Mutex::new(Vec::new()));
    ended(&begin_on(&served.kernel, "ana", "View", "SEED", json!({}), &started), "the row's seed");
    let save = begin_on(&served.kernel, "ana", "Slow", "SLOW", json!({}), &started);
    served.gate.await_asked();
    let read = begin_on(&served.kernel, "ana", "View", "READ", json!({}), &started);
    let early = read.recv_timeout(Duration::from_millis(300)).ok();
    let beside = early.is_some();
    served.gate.open();
    ended(&save, "the save");
    let outcomes = match early {
        Some(begun) => begun.1.expect("the read ran"),
        None => ended(&read, "the read"),
    };
    (beside, titles_seen(&outcomes))
}

// EXEC-CONC-8: what a viewer sends after an event that saves rows is handled after it, whichever trait it goes to.
#[test]
fn a_read_sent_after_a_save_sees_what_was_saved() {
    assert_eq!(read_after_a_save(true), (false, "slow".to_string()));
}

// Control, and the point of a queue per trait: an event that saves nothing holds back no other trait.
#[test]
fn control_a_read_sent_after_an_event_that_saves_nothing_runs_beside_it() {
    assert_eq!(read_after_a_save(false), (true, "new".to_string()));
}

/// [`EmbeddedServer`] over a host that keeps one table and leaves the PROBE ask of `Slow` unanswered until told.
struct Numbered {
    server: orbital_core_runtime::embed::server::EmbeddedServer,
    row: serde_json::Value,
    held: Option<(u64, orbital_core_runtime::resumable::RequestId)>,
    seen: Vec<String>,
}

impl Numbered {
    fn send(&mut self, trait_name: &str, event: &str, number: u64) {
        use orbital_core_runtime::effects::response::{EventRequest, RequestPlace};
        let request = EventRequest {
            event: event.to_string(),
            target_trait: Some(trait_name.to_string()),
            client_id: Some("ana".to_string()),
            order: Some(RequestPlace { by: "k".to_string(), number, floor: 1 }),
            ..Default::default()
        };
        let first = self.server.start("Work", request).unwrap();
        self.settle(first);
    }

    fn settle(&mut self, first: orbital_core_runtime::embed::server::ServerProgress) {
        use orbital_core_runtime::embed::server::ServerProgress;
        let mut at = Some(first);
        while let Some(progress) = at.take().or_else(|| self.server.next().map(|(_, progress)| progress.expect("nothing is refused"))) {
            match progress {
                ServerProgress::Await { flight, requests } if matches!(requests[0].request, IoRequest::Os { .. }) => self.held = Some((flight, requests[0].id)),
                ServerProgress::Await { flight, requests } => {
                    let replies = requests.iter().map(|p| orbital_core_runtime::resumable::IoReply { id: p.id, answer: self.host(&p.request) }).collect();
                    at = Some(self.server.resume(flight, replies).unwrap());
                }
                ServerProgress::Done(response) => {
                    let saw = response.emitted_events.iter().filter(|e| e.event == "SAW");
                    self.seen.extend(saw.map(|e| value_to_json(e.payload.as_ref().unwrap())["title"].as_str().unwrap().to_string()));
                }
                ServerProgress::Queued { .. } => {}
            }
        }
    }

    fn host(&mut self, request: &IoRequest) -> IoAnswer {
        let kept = |row: &serde_json::Value| from_json_value::<Value>(row).unwrap();
        match request {
            IoRequest::ReadRow { id, .. } if self.row["id"] == **id => IoAnswer::Row(Ok(kept(&self.row))),
            IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
            IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(vec![Arc::new(kept(&self.row))])),
            IoRequest::WriteRows { .. } => IoAnswer::WriteUnsupported("one row at a time".to_string()),
            IoRequest::CreateRow { data, .. } | IoRequest::WriteRow { data, .. } => {
                for (field, value) in value_to_json(data).as_object().unwrap() {
                    self.row[field.as_str()] = value.clone();
                }
                IoAnswer::Row(Ok(kept(&self.row)))
            }
            other => panic!("the test's host answers no {other:?}"),
        }
    }
}

/// [`read_after_a_save`] as a browser sends it: requests numbered by its client kernel, through the server's own door.
/// Whether the read was answered while the save still waited on its host, and the titles it showed.
fn numbered_read_after_a_save(saves: bool) -> (bool, Vec<String>) {
    let server = orbital_core_runtime::embed::server::EmbeddedServer::new(save_then_read(saves), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Work", "ana");
    let mut host = Numbered { server, row: json!({ "id": "n1", "title": "new" }), held: None, seen: Vec::new() };
    host.send("Slow", "SLOW", 1);
    let (flight, id) = host.held.take().expect("the save waits on its host");
    host.send("View", "READ", 2);
    let early = !host.seen.is_empty();
    let reply = orbital_core_runtime::resumable::IoReply { id, answer: IoAnswer::Os(Err(OsError::new(OsErrorKind::Io, "held"))) };
    let first = host.server.resume(flight, vec![reply]).unwrap();
    host.settle(first);
    (early, host.seen)
}

#[test]
fn a_numbered_read_sent_after_a_save_sees_what_was_saved() {
    assert_eq!(numbered_read_after_a_save(true), (false, vec!["slow".to_string()]));
}

#[test]
fn control_a_numbered_read_sent_after_an_event_that_saves_nothing_is_answered_beside_it() {
    assert_eq!(numbered_read_after_a_save(false), (true, vec!["new".to_string()]));
}
