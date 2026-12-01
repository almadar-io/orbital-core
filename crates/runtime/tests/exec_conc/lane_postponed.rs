//! EXEC-CONC-9b, P-058 slice 1: a message for a session kernel whose lane another dispatch holds is not taken from the mailbox; it
//! waits there, holding no thread, until the lane's release wakes the mailbox, and the first runnable message in arrival
//! order runs first. Order is decided by a controlled schedule; a bounded wait only says that something which must end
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
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest, Progress};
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
    ["viewerDispatchesOpen", "viewerDispatchesQueued", "viewerSessionsDispatching", "sessionsWaitingOnCalls", "yieldedTurns"].iter().all(|name| table(kernel, name) == 0)
}

/// One instance per viewer's session. `Probe`'s `PROBE` asks `os/getenv PROBE`, unkeyed: a dispatch a host drives keeps
/// its kernel's lane until the host answers. `Chain`'s `GO` starts a chain of `n + 1` `STEP`s, each its own unit;
/// `SECOND` after the chain ends in `second`, before it ever started in `early`.
fn program() -> OrbitalSchema {
    let event = |name: &str| json!({ "key": name, "name": name });
    from_json_value(&json!({ "name": "lane-postponed", "typeContractVersion": 1, "orbitals": [{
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
    _sink: Arc<KernelCompletionSink>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let answer: Arc<CompletionAnswerer> = Arc::new(move |request: &IoRequest| native.answer(request));
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, _sink: sink, _handles: handles }
}

/// `viewer`'s `PROBE` started on this thread as a host's thread starts a dispatch in place: it stops at its unkeyed ask,
/// its session kernel's lane kept for it until [`release`].
fn hold(kernel: &Arc<RuntimeKernel>, viewer: &str) -> Progress<DispatchOutcomes> {
    let _viewer = kernel.enter_session(viewer);
    let held = kernel.start_dispatch("Probe", None, "PROBE", Value::Null, None, None).expect("PROBE started");
    assert!(matches!(&held, Progress::Await { requests, .. } if !requests.is_empty()), "PROBE did not stop at its ask");
    held
}

/// The host answers the held dispatch's ask and drives it to its end on this thread.
fn release(kernel: &RuntimeKernel, held: Progress<DispatchOutcomes>) -> DispatchOutcomes {
    let store = Arc::clone(kernel.entity_source());
    let answer = |request: &IoRequest| {
        if format!("{request:?}").contains("PROBE") {
            return IoAnswer::Os(Err(OsError::new(OsErrorKind::Io, "held")));
        }
        orbital_core_runtime::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(request)
    };
    drive_blocking(kernel, held, &answer).expect("the held dispatch ended")
}

/// What a begun dispatch came to: whether it was sent to its owner, and its outcomes or failure.
type Begun = (bool, Result<DispatchOutcomes, String>);

/// `event` to `Chain` for `viewer`, begun as a host's request thread begins it, on a thread of its own; its start is
/// logged in `started` as it begins on its owner.
fn begin(kernel: &Arc<RuntimeKernel>, viewer: &str, event: &'static str, body: serde_json::Value, started: &Arc<Mutex<Vec<String>>>) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer, started) = (Arc::clone(kernel), viewer.to_string(), Arc::clone(started));
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&viewer);
        let program = Arc::clone(&kernel);
        let who = viewer.clone();
        let start = Box::new(move || {
            started.lock().unwrap().push(who);
            program.start_dispatch("Chain", None, event, payload(body), None, None)
        });
        let begun = match kernel.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, None, start)) {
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

/// The same dispatch in `viewer`'s session on a kernel with no owners, its lane taken by the calling thread: the twin.
fn twin(viewer: &str, event: &str, body: serde_json::Value) -> Vec<Step> {
    let twin = crate::support::TestKernel::server().register(program());
    let _viewer = twin.enter_session(viewer);
    steps_of(&twin.dispatch("Chain", None, event, payload(body)).unwrap())
}

/// Viewers whose dispatches run on the same session kernel as `first`, `first` included.
fn viewers_with(kernel: &RuntimeKernel, first: &str, count: usize) -> Vec<String> {
    let owner = kernel.viewer_owner(first).expect("a served program has session kernels");
    std::iter::once(first.to_string())
        .chain((0..100_000).map(|i| format!("{first}-{i}")))
        .filter(|viewer| kernel.viewer_owner(viewer).is_some_and(|other| Arc::ptr_eq(&other, &owner)))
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

fn label(pick: &str) -> String {
    pick.strip_prefix("pick:").expect("a pick point").to_string()
}

// P-058 slice 1: a host's thread keeps a session kernel's lane for a dispatch stopped at its unkeyed ask; ten other
// sessions' dispatches for that kernel arrive. The turn the controlled schedule picks for the kernel's mailbox takes none
// of them: none starts, none waits on the lane, and the mailbox goes idle holding all ten. The lane's release, after
// that check, wakes the idle mailbox (no wake is lost), and all ten then answer in the order they arrived, each with the
// outcomes of the same dispatch on a kernel with no owners.
#[test]
fn dispatches_for_a_session_kernel_whose_lane_another_dispatch_keeps_wait_in_its_mailbox_not_on_the_lane() {
    let served = served();
    let viewers = viewers_with(&served.kernel, "held", 11);
    assert_eq!(viewers.len(), 11);
    let owner = served.kernel.viewer_owner(&viewers[0]).unwrap();
    let held = hold(&served.kernel, &viewers[0]);
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let begun: Vec<Receiver<Begun>> = viewers[1..]
        .iter()
        .enumerate()
        .map(|(at, viewer)| {
            let begun = begin(&served.kernel, viewer, "SECOND", serde_json::Value::Null, &started);
            until("the dispatch is queued", || table(&served.kernel, "viewerDispatchesQueued") == (at + 1) as u64);
            begun
        })
        .collect();
    let pick = offered(&schedule, "the held kernel's mailbox", |_| true);
    let held_label = label(&pick);
    schedule.let_pass(&held_label);
    schedule.allow(&pick);
    let postponed = format!("{held_label}:mailbox-postponed");
    until("the picked turn left all ten in the mailbox", || schedule.passed().contains(&postponed));
    assert_eq!(owner.dispatches_waiting(), 0, "a dispatch waits on the held lane instead of in its mailbox");
    assert_eq!(table(&served.kernel, "viewerDispatchesQueued"), 10, "a dispatch left the mailbox while the lane was held");
    assert_eq!(table(&served.kernel, "viewerSessionsDispatching"), 0, "a dispatch started while the lane was held");
    assert!(started.lock().unwrap().is_empty(), "a dispatch started while the lane was held");
    assert!(!messages(&schedule).iter().any(|(on, what)| *on == held_label && what == "dispatch"), "a dispatch started on the held kernel: {:?}", messages(&schedule));
    assert!(!schedule.await_parked(0).contains(&pick), "the idle mailbox was offered again while the lane was held");
    assert_eq!(new_state(&release(&served.kernel, held), "Probe"), "idle");
    offered(&schedule, "the held kernel's mailbox again, woken by the lane's release", |point| point == pick);
    schedule.run_free();
    for (viewer, begun) in viewers[1..].iter().zip(&begun) {
        let outcomes = ended(begun, viewer);
        assert_eq!(new_state(&outcomes, "Chain"), "early", "{viewer}");
        assert_eq!(steps_of(&outcomes), twin(viewer, "SECOND", serde_json::Value::Null), "{viewer}'s outcomes differ from the twin's");
    }
    let order = started.lock().unwrap().clone();
    assert_eq!(order[..], viewers[1..], "the postponed dispatches did not start in arrival order");
    assert_eq!(owner.dispatches_waiting(), 0);
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// Slice 1, the other order: the lane is freed while the kernel's mailbox is already offered (between its offer and the
// turn's check). The release adds no second offer, and the one picked turn finds the lane free and runs the dispatch.
#[test]
fn a_lane_freed_between_the_mailbox_offer_and_its_turn_runs_the_dispatch_in_that_turn() {
    let served = served();
    let viewers = viewers_with(&served.kernel, "race", 2);
    let held = hold(&served.kernel, &viewers[0]);
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let one = begin(&served.kernel, &viewers[1], "SECOND", serde_json::Value::Null, &started);
    until("the dispatch is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    let pick = offered(&schedule, "the kernel's mailbox", |_| true);
    schedule.let_pass(&label(&pick));
    release(&served.kernel, held);
    schedule.allow(&pick);
    assert_eq!(new_state(&ended(&one, "the dispatch"), "Chain"), "early");
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
    assert_eq!(schedule.passed().iter().filter(|point| **point == pick).count(), 1, "the kernel's mailbox was offered twice: {:?}", schedule.passed());
}

// Slice 1 with P5-1b: a viewer's chain longer than a turn yields between turns and keeps its kernel's lane; ten other
// sessions' dispatches for that kernel, arriving behind it, start only after the whole chain, in arrival order, and
// none started inside it. Every outcome equals the same dispatch's on a kernel with no owners.
#[test]
fn a_long_chain_keeps_its_session_kernel_and_ten_other_sessions_answer_after_it_in_arrival_order() {
    let served = served();
    let viewers = viewers_with(&served.kernel, "chain", 11);
    let owner = served.kernel.viewer_owner(&viewers[0]).unwrap();
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let started: Arc<Mutex<Vec<String>>> = Arc::default();
    let chain = begin(&served.kernel, &viewers[0], "GO", json!({ "n": LONG }), &started);
    until("the chain is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    let begun: Vec<Receiver<Begun>> = viewers[1..]
        .iter()
        .enumerate()
        .map(|(at, viewer)| {
            let begun = begin(&served.kernel, viewer, "SECOND", serde_json::Value::Null, &started);
            until("the dispatch is queued", || table(&served.kernel, "viewerDispatchesQueued") == (at + 2) as u64);
            begun
        })
        .collect();
    let pick = offered(&schedule, "the chain's kernel's mailbox", |_| true);
    let chain_label = label(&pick);
    schedule.run_free();
    let chained = ended(&chain, "the chain");
    assert_eq!(new_state(&chained, "Chain"), "finished");
    assert_eq!(steps_of(&chained), twin(&viewers[0], "GO", json!({ "n": LONG })), "the chain's outcomes differ from the twin's");
    for (viewer, begun) in viewers[1..].iter().zip(&begun) {
        let outcomes = ended(begun, viewer);
        assert_eq!(steps_of(&outcomes), twin(viewer, "SECOND", serde_json::Value::Null), "{viewer}'s outcomes differ from the twin's");
    }
    assert_eq!(*started.lock().unwrap(), viewers, "the dispatches did not start in arrival order");
    let own: Vec<String> = messages(&schedule).into_iter().filter(|(on, _)| *on == chain_label).map(|(_, what)| what).collect();
    let continues = own.iter().filter(|what| what.starts_with("continue:")).count();
    assert!(continues >= 2, "a chain of {LONG} units yielded {continues} times: {own:?}");
    let last_continue = own.iter().rposition(|what| what.starts_with("continue:")).unwrap();
    assert_eq!(own[0], "dispatch", "{own:?}");
    assert!(own[1..=last_continue].iter().all(|what| what.starts_with("continue:")), "another dispatch started inside the chain: {own:?}");
    assert_eq!(own[last_continue + 1..].iter().filter(|what| *what == "dispatch").count(), 10, "{own:?}");
    assert_eq!(owner.dispatches_waiting(), 0);
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// Control: on a kernel with no owners nothing is a message: a second dispatch begun on another thread while a dispatch
// keeps the lane waits its turn on the lane, as host threads still do on a served kernel, and runs once it is free.
#[test]
fn control_an_unserved_kernels_second_dispatch_waits_on_the_lane_and_runs_once_it_is_free() {
    let kernel = Arc::new(crate::support::TestKernel::server().register(program()));
    let held = hold(&kernel, "held");
    let second = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let _viewer = kernel.enter_session("other");
            kernel.dispatch("Chain", None, "SECOND", Value::Null).map(|outcomes| new_state(&outcomes, "Chain")).map_err(|e| e.to_string())
        })
    };
    until("the second dispatch waits on the lane", || kernel.dispatches_waiting() == 1);
    assert!(!second.is_finished(), "the second dispatch ran while the lane was kept");
    release(&kernel, held);
    assert_eq!(second.join().unwrap(), Ok("early".to_string()));
    assert_eq!(kernel.dispatches_waiting(), 0);
}
