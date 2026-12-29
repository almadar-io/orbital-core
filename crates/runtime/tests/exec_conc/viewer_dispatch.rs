//! P-058 P5-3, a viewer's dispatch as a message (owner 2026-11-30 night, R1): a dispatch a host begins for a viewer off
//! the scheduler threads is sent to its session kernel's mailbox and run there by a scheduler thread, the caller waiting
//! for its result; one begun on a scheduler thread, or on a kernel with no owners served, runs in place. Order is decided
//! by a controlled schedule; a bounded wait only says that something which must end did end.

use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::owners::UNITS_PER_TURN;
use orbital_core_runtime::kernel::schedule::{DispatchTarget, RecordedEntry, RecordedMessage, RecordedWhat, Schedule};
use orbital_core_runtime::kernel::viewer_dispatch::{each_event_start, DispatchName, DispatchStart, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest, Progress};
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

/// One instance per viewer's session. `Probe`'s `PROBE` asks `os/getenv PROBE`. `Chain`'s `GO` starts a chain of `n + 1`
/// `STEP`s, each its own unit; `SECOND` after the chain ends in `second`, before it ever started in `early`.
fn viewer_program() -> OrbitalSchema {
    viewer_program_with(json!([]))
}

fn viewer_program_with(pages: serde_json::Value) -> OrbitalSchema {
    from_json_value(&viewer_program_json(pages)).unwrap()
}

fn viewer_program_json(pages: serde_json::Value) -> serde_json::Value {
    let event = |name: &str| json!({ "key": name, "name": name });
    json!({ "name": "viewer-dispatch", "typeContractVersion": 1, "orbitals": [{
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
        "pages": pages }] })
}

/// `Desk` (one per session) fetches the store-bound `Ticket` t1 and reports `LOOKED`; `Outer` does nothing on `TOUCH`.
/// The `Rows` driver answers `ROW_READ` only once its keyed `os/wait` completes.
fn store_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "viewer-store", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "LOOKED", "scope": "external", "payloadSchema": [{ "name": "outcome", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "LOOKED", { "outcome": "seen" }]] },
                  { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "LOOKED", { "outcome": ["str/concat", "unseen: ", "@payload.error"] }]] }] } },
            { "name": "Outer", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "TOUCH" }] } }],
          "pages": [] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

/// A program on a kernel whose host runs its owners. `PROBE` is answered with a failure and recorded with the name of
/// the thread it was asked on, after that thread tried to send a viewer's dispatch of its own (recorded: whether it ran,
/// was refused or was answered back to run in place); every keyed, routed `os/*` ask defers and is recorded with its call site.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    probed: Arc<Mutex<Vec<String>>>,
    nested: Arc<Mutex<Vec<&'static str>>>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served(program: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(program).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let (probed, nested, asked): (Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<&'static str>>>, Arc<Mutex<Vec<(String, CallSite)>>>) = Default::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let (probed, nested, asked, program) = (Arc::clone(&probed), Arc::clone(&nested), Arc::clone(&asked), Arc::downgrade(&kernel));
        crate::support::answers(move |ask: &_, request: &IoRequest| {
            if format!("{request:?}").contains("PROBE") {
                if let Some(program) = program.upgrade() {
                    let start = DispatchStart::new(DispatchName::Event { trait_name: "Chain".into(), event: "SECOND".into() }, |_: &orbital_core_runtime::kernel::Turn<'_>| Ok(Progress::Done(Default::default())));
                    let dispatch = ViewerDispatch::new(None, None, start);
                    let ended = match program.host_turn(Some("tab-a")).answering(ask).send_viewer_dispatch(dispatch) {
                        Ok(reply) => if reply.wait().is_ok() { "ran" } else { "refused" },
                        Err(_) => "in place",
                    };
                    nested.lock().unwrap().push(ended);
                }
                probed.lock().unwrap().push(std::thread::current().name().unwrap_or("unnamed").to_string());
                return IoAnswer::Os(Err(OsError::new(OsErrorKind::Io, "probed")));
            }
            match request {
                IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                    asked.lock().unwrap().push((key.clone(), site.clone()));
                    IoAnswer::ServiceDeferred
                }
                other => native.answer(ask, other),
            }
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, probed, nested, asked, _handles: handles }
}

/// What a begun dispatch came to: whether it was sent to its owner, and its outcomes or failure.
type Begun = (bool, Result<DispatchOutcomes, String>);

/// `event` to `trait_name` for `viewer`, begun as a host's request thread begins it, on a thread of its own.
fn begin(kernel: &Arc<RuntimeKernel>, viewer: &str, trait_name: &'static str, event: &'static str, body: serde_json::Value) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(kernel), viewer.to_string());
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(viewer.as_str()));
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = orbital_core_runtime::kernel::viewer_dispatch::event_start(trait_name.to_string(), None, event.to_string(), payload(body), None, None, None);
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

/// Viewers whose dispatches run on the same session kernel as `first`, `first` included.
fn viewers_with(kernel: &RuntimeKernel, first: &str, count: usize) -> Vec<String> {
    let place = kernel.place_of_viewer(first).expect("a served program has session places");
    std::iter::once(first.to_string())
        .chain((0..100_000).map(|i| format!("{first}-{i}")))
        .filter(|viewer| kernel.place_of_viewer(viewer) == Some(place))
        .take(count)
        .collect()
}

/// A viewer whose dispatches run on another session kernel than `first`'s: `None` with one session kernel.
fn viewer_apart(kernel: &RuntimeKernel, first: &str) -> Option<String> {
    let place = kernel.place_of_viewer(first)?;
    (0..512).map(|i| format!("apart-{i}")).find(|viewer| kernel.place_of_viewer(viewer).is_some_and(|other| other != place))
}

/// Every owner's mailbox message under `schedule`, in the order they started, as `(owner, kind…)`.
fn messages(schedule: &Schedule) -> Vec<(String, String)> {
    schedule
        .passed()
        .iter()
        .filter_map(|point| point.split_once(":message:").map(|(owner, what)| (owner.to_string(), what.to_string())))
        .collect()
}

// P5-3, S9: a viewer's dispatch begun off the scheduler threads on a served kernel runs on a scheduler thread, which
// parks it on its probe ask; the I/O pool answers the ask. Control: a dispatch begun by the thread answering its own
// process's ask (the probe's ask, answered inside the first) is admitted beside the parked turn and ends, never queued
// behind the dispatch it would wait for nor run in place (P-058 W19b).
#[test]
fn a_viewers_dispatch_on_a_served_kernel_runs_on_a_scheduler_thread_and_its_ask_on_the_io_pool() {
    let served = served(viewer_program());
    let parked = table(&served.kernel, "parksOnHostAsks");
    let begun = begin(&served.kernel, "tab-a", "Probe", "PROBE", serde_json::Value::Null);
    let outcomes = ended(&begun, "the probe");
    assert!(!outcomes.is_empty(), "the probe stepped nothing");
    let probed = served.probed.lock().unwrap().clone();
    assert_eq!(probed.len(), 1, "{probed:?}");
    assert_eq!(probed[0], "dispatch-worker", "the viewer's probe ask was answered on `{}`", probed[0]);
    assert!(table(&served.kernel, "parksOnHostAsks") > parked, "no scheduler thread parked the dispatch on its ask");
    assert_eq!(*served.nested.lock().unwrap(), ["ran"], "a dispatch begun while its thread answered its own process's ask did not run as a message");
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// P5-3: fifty viewers' dispatches queued for one session kernel wait in its mailbox: none holds a thread waiting, and none has
// started. Run free, each answers its caller and the tables return to zero.
#[test]
fn fifty_dispatches_queued_for_one_session_kernel_hold_no_thread_while_queued() {
    let served = served(viewer_program());
    let viewers = viewers_with(&served.kernel, "q", 50);
    assert_eq!(viewers.len(), 50);
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let begun: Vec<Receiver<Begun>> = viewers.iter().map(|viewer| begin(&served.kernel, viewer, "Chain", "SECOND", serde_json::Value::Null)).collect();
    until("fifty dispatches are queued", || table(&served.kernel, "viewerDispatchesQueued") == 50);
    assert_eq!(table(&served.kernel, "viewerDispatchesOpen"), 50);
    schedule.run_free();
    for (viewer, begun) in viewers.iter().zip(&begun) {
        assert_eq!(new_state(&ended(begun, viewer), "Chain"), "early", "{viewer}");
    }
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

// P5-3 with P5-1b: a viewer's chain longer than a turn yields; another session kernel's dispatch runs between its turns;
// the same viewer's second dispatch, queued behind it, runs only after the whole chain; and the chain answers exactly the
// outcomes the same chain answers on a kernel with no owners.
#[test]
fn a_viewers_two_dispatches_run_in_order_and_the_first_yields_to_another_owner() {
    let served = served(viewer_program());
    let Some(stranger) = viewer_apart(&served.kernel, "tab-a") else {
        eprintln!("skipped: one session kernel cannot hold two viewers apart");
        return;
    };
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let chain = begin(&served.kernel, "tab-a", "Chain", "GO", json!({ "n": LONG }));
    until("the chain is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    let second = begin(&served.kernel, "tab-a", "Chain", "SECOND", serde_json::Value::Null);
    until("the second is queued", || table(&served.kernel, "viewerDispatchesQueued") == 2);
    let other = begin(&served.kernel, &stranger, "Chain", "SECOND", serde_json::Value::Null);
    until("all three are queued", || table(&served.kernel, "viewerDispatchesQueued") == 3);
    let offered = schedule.await_parked(2);
    assert!(offered.iter().all(|point| point.starts_with("pick:")), "{offered:?}");
    schedule.run_free();
    let chained = ended(&chain, "the chain");
    assert_eq!(new_state(&ended(&second, "the second"), "Chain"), "second", "the second dispatch ran inside the chain");
    assert_eq!(new_state(&ended(&other, "the stranger's"), "Chain"), "early");
    let twin = crate::support::TestKernel::server().register(viewer_program());
    let twin_outcomes = {
        let turn = twin.host_turn(Some("tab-a"));
        crate::support::door::run(&turn, "Chain", None, "GO", payload(json!({ "n": LONG }))).unwrap()
    };
    assert_eq!(steps_of(&chained), steps_of(&twin_outcomes), "the sent chain's outcomes differ from the in-place twin's");
    let ran = messages(&schedule);
    // Which of two processes' first messages a picker takes first is not ordered; the chain's owner is the one its rest ran on.
    let chain_owner = ran.iter().find(|(_, what)| what.starts_with("continue:viewer:tab-a")).map(|(owner, _)| owner.clone()).expect("the chain yielded");
    let own: Vec<&str> = ran.iter().filter(|(owner, _)| *owner == chain_owner).map(|(_, what)| what.as_str()).collect();
    assert_eq!(own.first().copied(), Some("dispatch"), "{ran:?}");
    assert_eq!(own.last().copied(), Some("dispatch"), "{ran:?}");
    let continued = &own[1..own.len() - 1];
    assert!(continued.len() >= 2, "a chain of {LONG} units yielded {} times: {ran:?}", continued.len());
    assert!(continued.iter().all(|what| what.starts_with("continue:viewer:tab-a")), "another message of the chain's owner ran inside the chain: {ran:?}");
    let first_continue = ran.iter().position(|(owner, what)| *owner == chain_owner && what.starts_with("continue:")).expect("a continue ran");
    let strangers = ran.iter().position(|(owner, what)| *owner != chain_owner && what == "dispatch").expect("the stranger's dispatch ran");
    assert!(strangers < first_continue, "the other owner's dispatch waited for the whole chain: {ran:?}");
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

/// The dispatches `viewers` began, each ended before the next began, under a one-slot picking schedule that runs free
/// throughout: what the schedule recorded.
fn recorded_dispatches(viewers: &[&str]) -> Vec<RecordedEntry> {
    let served = served(viewer_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    for viewer in viewers {
        ended(&begin(&served.kernel, viewer, "Chain", "SECOND", serde_json::Value::Null), viewer);
    }
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
    schedule.recorded()
}

fn dispatch_of(process: &str) -> RecordedEntry {
    RecordedEntry {
        process: process.to_string(),
        what: RecordedWhat::Dispatch(DispatchTarget::Event { trait_name: "Chain".to_string(), event: "SECOND".to_string() }),
        units: Some(4),
        parked: Some(false),
    }
}

// G-CROSS-993: two sessions' dispatches under a one-slot picker that runs free are recorded as their processes' messages,
// in the order they ran, each with its trait and event, the units it ran and that it did not park: the entries the .lolo
// kernel replays.
#[test]
fn two_sessions_dispatches_under_a_free_picker_record_their_processes_in_run_order() {
    assert_eq!(recorded_dispatches(&["a", "b"]), [dispatch_of("session-trait:Chain@a"), dispatch_of("session-trait:Chain@b")]);
}

// Control: one session's one dispatch records one entry.
#[test]
fn control_one_sessions_one_dispatch_records_one_entry() {
    assert_eq!(recorded_dispatches(&["a"]), [dispatch_of("session-trait:Chain@a")]);
}

fn looked(outcomes: &DispatchOutcomes) -> Option<String> {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
        Effect::Emit { event, payload } if event == "LOOKED" => {
            let value = serde_json::to_value(payload).ok()?;
            value.get("outcome")?.as_str().map(str::to_string)
        }
        _ => None,
    })
}

// P5-3 with Q1: a viewer's dispatch waiting on its store driver's reply gives its session kernel up: another viewer's
// dispatch on the same kernel answers meanwhile, while the waiting trait's own second dispatch stays queued until the
// first has ended (both to `Desk`: one trait, one process). When the driver's ask completes, both end and the tables return to zero.
#[test]
fn a_dispatch_waiting_on_its_store_lets_another_session_on_its_kernel_run_and_keeps_its_own_queued() {
    let served = served(store_program());
    let viewers = viewers_with(&served.kernel, "tab-a", 2);
    let (waiter, other_viewer) = (&viewers[0], &viewers[1]);
    let look = begin(&served.kernel, waiter, "Desk", "LOOK", serde_json::Value::Null);
    until("the store driver deferred its keyed ask", || !served.asked.lock().unwrap().is_empty());
    until("the look waits on its store call", || table(&served.kernel, "sessionsWaitingOnCalls") == 1);
    let again = begin(&served.kernel, waiter, "Desk", "SEEN", serde_json::Value::Null);
    until("the waiting viewer's second dispatch is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    let other = begin(&served.kernel, other_viewer, "Outer", "TOUCH", serde_json::Value::Null);
    ended(&other, "the other viewer's touch");
    assert_eq!(table(&served.kernel, "viewerDispatchesQueued"), 1, "the waiting viewer's second dispatch is not queued behind its first");
    assert!(look.try_recv().is_err(), "the look ended before its store answered");
    let (key, site) = served.asked.lock().unwrap()[0].clone();
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
    assert_eq!(looked(&ended(&look, "the look")), Some("seen".to_string()));
    ended(&again, "the waiting viewer's second dispatch");
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
}

/// `Desk`'s look, waiting on its store driver's reply, and the viewer that asked it.
fn a_look_waiting_on_its_store() -> (Served, String, Receiver<Begun>) {
    let served = served(store_program());
    let viewer = viewers_with(&served.kernel, "tab-a", 1).remove(0);
    let look = begin(&served.kernel, &viewer, "Desk", "LOOK", serde_json::Value::Null);
    until("the store driver deferred its keyed ask", || !served.asked.lock().unwrap().is_empty());
    until("the look waits on its store call", || table(&served.kernel, "sessionsWaitingOnCalls") == 1);
    (served, viewer, look)
}

fn answer_the_store(served: &Served) {
    let (key, site) = served.asked.lock().unwrap()[0].clone();
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
}

// Owner 2026-12-28 (pillar 1): a trait instance is a process with its own queue, so a trait that waits on its store holds
// back only its own next message, never another trait of the same viewer's page.
#[test]
fn a_trait_waiting_on_its_store_lets_the_same_viewers_other_trait_run() {
    let (served, viewer, look) = a_look_waiting_on_its_store();
    let touch = begin(&served.kernel, &viewer, "Outer", "TOUCH", serde_json::Value::Null);
    let ran_meanwhile = touch.recv_timeout(Duration::from_secs(5)).is_ok();
    assert!(look.try_recv().is_err(), "the look ended before its store answered");
    answer_the_store(&served);
    ended(&look, "the look");
    assert!(ran_meanwhile, "the other trait waited behind the look's table read");
}

// Control: the waiting trait's own next message keeps its place behind it.
#[test]
fn control_a_trait_waiting_on_its_store_keeps_its_own_next_message_queued() {
    let (served, viewer, look) = a_look_waiting_on_its_store();
    let again = begin(&served.kernel, &viewer, "Desk", "LOOK", serde_json::Value::Null);
    until("the trait's second message is queued", || table(&served.kernel, "viewerDispatchesQueued") == 1);
    assert!(again.recv_timeout(Duration::from_millis(300)).is_err(), "the trait's second message ran inside its first");
    answer_the_store(&served);
    ended(&look, "the look");
}

/// What `Reader` saw of one row before and after `Writer`, its sibling on the page, heard it in the same dispatch.
fn two_writers(writes: bool) -> Vec<String> {
    let row = |title: &str| json!({ "id": "t1", "title": title });
    let t = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let fetch = |then: &str| json!(["fetch", "Ticket", { "id": "t1", "emit": { "success": then } }]);
    let saw = json!([["emit", "SAW", { "title": "@payload.data.title" }]]);
    let write = if writes { json!(["persist", "update", "Ticket", row("b")]) } else { json!(["emit", "NOOP", {}]) };
    let from = |e: &str, to: &str, who: &str| json!([{ "event": e, "triggers": to, "source": { "kind": "trait", "trait": who } }]);
    let program = from_json_value(&json!({ "name": "two-writers", "typeContractVersion": 1, "orbitals": [{ "name": "Work",
        "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
            "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
        "traits": [
            { "name": "Reader", "linkedEntity": "Ticket", "emits": [{ "event": "PING" }, { "event": "SAW" }], "listens": from("DONE", "DONE", "Writer"),
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  t("SEED", json!([["persist", "create", "Ticket", row("a")]])),
                  t("LOOK", json!([fetch("FIRST"), ["emit", "PING", {}]])),
                  t("FIRST", saw.clone()), t("DONE", json!([fetch("AGAIN")])), t("AGAIN", saw) ] } },
            { "name": "Writer", "linkedEntity": "Ticket", "emits": [{ "event": "DONE" }, { "event": "NOOP" }], "listens": from("PING", "PING", "Reader"),
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [ t("PING", json!([write, ["emit", "DONE", {}]])) ] } }],
        "pages": [] }] })).unwrap();
    let served = served(program);
    ended(&begin(&served.kernel, "v", "Reader", "SEED", serde_json::Value::Null), "seed");
    ended(&begin(&served.kernel, "v", "Reader", "LOOK", serde_json::Value::Null), "look").iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| match &er.effect {
            Effect::Emit { event, payload } if event == "SAW" => serde_json::to_value(payload).ok()?["title"].as_str().map(str::to_string),
            _ => None,
        }).collect()
}

// A row a sibling wrote is read anew by the trait whose dispatch called it.
#[test]
fn a_trait_reads_what_its_sibling_wrote_in_the_same_dispatch() { assert_eq!(two_writers(true), ["a", "b"]); }

#[test]
fn control_a_sibling_that_writes_nothing_leaves_the_read_as_it_was() { assert_eq!(two_writers(false), ["a", "a"]); }

type Recorded = Vec<(String, RecordedMessage, Option<String>, Option<String>)>;

fn recorded_mount(route: Option<&str>, listening: bool) -> Recorded {
    mount_entries(route, listening)
        .into_iter()
        .map(|entry| {
            let (message, event, route) = (entry.message(), entry.event().map(str::to_string), entry.route().map(str::to_string));
            (entry.process, message, event, route)
        })
        .collect()
}

fn mount_entries(route: Option<&str>, listening: bool) -> Vec<RecordedEntry> {
    let mut program = viewer_program_json(json!([{ "name": "Home", "path": "/home", "traits": [{ "ref": "Chain" }] }]));
    if listening {
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!({ "name": "Arrive", "linkedEntity": "Job",
            "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SEEN" }] } }));
        program["orbitals"][0]["pages"][0]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Arrive" }));
    }
    let served = served(from_json_value(&program).unwrap());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let mount = orbital_core_runtime::kernel::viewer_dispatch::RouteMount {
        owed: Default::default(), route: route.map(str::to_string),
        crumb: None,
        seeds: Vec::new(),
        entity_id: None,
        payload: orbital_core_base::value::Value::Null,
        locale: None,
        viewer: None,
    };
    {
        let _viewer = served.kernel.host_turn(Some("a"));
        served
            .kernel
            .post_route_mount(&_viewer, mount, Some("a".to_string()), None, orbital_core_runtime::kernel::viewer_dispatch::PostTo::Viewer)
            .wait()
            .expect("the mount runs");
    }
    until("the viewer tables are empty", || viewer_tables_are_empty(&served.kernel));
    schedule.recorded()
}

// G-CROSS-993 (Track D's ask): a mount's dispatch records the route it opens, so the .lolo kernel replays it as a mount.
#[test]
fn a_route_mounts_dispatch_records_its_route() {
    assert_eq!(recorded_mount(Some("/home"), false), [("session:a".to_string(), RecordedMessage::Dispatch, None, Some("/home".to_string()))]);
}

// Control: a mount that names no route records none.
#[test]
fn control_a_mount_with_no_route_records_none() {
    assert_eq!(recorded_mount(None, false), [("session:a".to_string(), RecordedMessage::Dispatch, None, None)]);
    let keys: Vec<Option<String>> = mount_entries(None, false).into_iter().map(|entry| entry.key().map(str::to_string)).collect();
    assert_eq!(keys, [Some("seeds".to_string())]);
}

// A dispatch delivered to each of several traits names no one of them: the session takes it, records its event and calls
// each trait's process.
#[test]
fn a_dispatch_to_each_of_several_traits_records_its_event() {
    let (served, schedule) = free_followed();
    let (told, heard) = std::sync::mpsc::channel();
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || {
        let start = each_event_start(vec!["Chain".to_string()], None, "SECOND".to_string(), Value::Null);
        let reply = kernel.host_turn(Some("a")).send_viewer_dispatch(ViewerDispatch::new(Some("a".to_string()), None, start)).ok().expect("sent to a's owner");
        let _ = told.send(reply.wait().map(|_| ()).map_err(|error| error.to_string()));
    });
    assert_eq!(heard.recv_timeout(BOUND), Ok(Ok(())));
    until("the dispatch is recorded", || !schedule.recorded().is_empty());
    let events: Vec<(String, RecordedMessage, Option<String>)> = schedule.recorded().into_iter().map(|entry| { let (message, event) = (entry.message(), entry.event().map(str::to_string)); (entry.process, message, event) }).collect();
    let second = Some("SECOND".to_string());
    assert_eq!(
        events,
        [
            ("session:a".to_string(), RecordedMessage::Dispatch, second.clone()),
            ("session-trait:Chain@a".to_string(), RecordedMessage::Call, second),
            ("session:a".to_string(), RecordedMessage::Continue, None),
        ]
    );
}

// G-CROSS-993 (Track D's ask): a route a trait listens on records its announce as `$MOUNT`, then its seeds.
#[test]
fn a_route_with_a_mount_listener_records_its_announce_then_its_seeds() {
    let home = Some("/home".to_string());
    assert_eq!(
        recorded_mount(Some("/home"), true),
        [
            ("session:a".to_string(), RecordedMessage::Dispatch, Some("$MOUNT".to_string()), home.clone()),
            ("session-trait:Arrive@a".to_string(), RecordedMessage::Call, Some("SEEN".to_string()), None),
            ("session:a".to_string(), RecordedMessage::Continue, None, None),
            ("session:a".to_string(), RecordedMessage::Dispatch, None, home),
        ]
    );
}

fn recorded_of(schedule: &Schedule) -> Vec<(String, RecordedMessage)> {
    schedule
        .recorded()
        .into_iter()
        .map(|entry| {
            let message = entry.message();
            (entry.process, message)
        })
        .collect()
}

fn free_followed() -> (Served, Arc<Schedule>) {
    let served = served(viewer_program_with(json!([{ "name": "Home", "path": "/home", "traits": [{ "ref": "Chain" }] }])));
    let schedule = Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    (served, schedule)
}

#[test]
fn an_answered_dispatch_records_only_its_input() {
    let (served, schedule) = free_followed();
    let send = || {
        let start = orbital_core_runtime::kernel::viewer_dispatch::event_start("Chain".to_string(), None, "SECOND".to_string(), Value::Null, None, None, None);
        served.kernel.host_turn(Some("a")).send_viewer_dispatch(ViewerDispatch::new(Some("a".to_string()), None, start)).ok().expect("sent to a's owner")
    };
    let (told, heard) = std::sync::mpsc::channel();
    send().then_posted(Arc::clone(&served.kernel), Some("a".to_string()), Box::new(move |landed| told.send(landed.is_ok()).expect("the test listens")));
    assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(30)), Ok(true));
    send().wait().expect("the second dispatch runs");
    let dispatch = ("session-trait:Chain@a".to_string(), RecordedMessage::Dispatch);
    until("both dispatches are recorded", || recorded_of(&schedule).iter().filter(|entry| **entry == dispatch).count() == 2);
    assert_eq!(recorded_of(&schedule), [dispatch.clone(), dispatch]);
}

#[test]
fn control_a_host_run_still_records_host_run() {
    let (served, schedule) = free_followed();
    served.kernel.post_host_run(Some("a"), false, Box::new(|_| {}));
    until("the host run is recorded", || !recorded_of(&schedule).is_empty());
    assert_eq!(recorded_of(&schedule), [("session:a".to_string(), RecordedMessage::HostRun)]);
}

/// `a` mounts `/home` and opens its live stream; with `end`, the stream drops and its session ends. Then `a`'s dispatch is
/// sent as a host sends it: the `(code, status)` it is refused with, or none when it ran.
fn refusal_after_the_session(end: bool) -> Option<(&'static str, u16)> {
    let served = served(viewer_program_with(json!([{ "name": "Home", "path": "/home", "traits": [{ "ref": "Chain" }] }])));
    let mount = orbital_core_runtime::kernel::viewer_dispatch::RouteMount { owed: Default::default(), route: Some("/home".to_string()), crumb: None, seeds: Vec::new(), entity_id: None, payload: Value::Null, locale: None, viewer: None };
    {
        let viewer = served.kernel.host_turn(Some("a"));
        served.kernel.post_route_mount(&viewer, mount, Some("a".to_string()), None, orbital_core_runtime::kernel::viewer_dispatch::PostTo::Viewer).wait().expect("the mount runs");
    }
    let stream = served.kernel.open_live_stream("a", None).expect("a opens its live stream");
    if end {
        drop(stream);
        served.kernel.settle_host_work();
        until("a's session ended", || served.kernel.session_ended("a"));
    }
    let kernel = Arc::clone(&served.kernel);
    let answer = std::thread::spawn(move || {
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = orbital_core_runtime::kernel::viewer_dispatch::event_start("Chain".to_string(), None, "SECOND".to_string(), Value::Null, None, None, None);
        let reply = kernel.host_turn(Some("a")).send_viewer_dispatch(ViewerDispatch::new(Some("a".to_string()), None, start)).ok().expect("sent to a's owner");
        reply.wait().err().map(|error| {
            let refusal = error.refusal();
            (refusal.code, refusal.status)
        })
    });
    answer.join().unwrap()
}

// EXEC-DIST-19, EXEC-CALL-1: a host's dispatch for a session that ended is refused SESSION_ENDED 409 on the threaded
// host as on the embedded one, not dropped as a dispatch that ended (found by the W19 host twin).
#[test]
fn a_dispatch_sent_for_an_ended_session_is_refused_session_ended() {
    assert_eq!(refusal_after_the_session(true), Some(("SESSION_ENDED", 409)));
}

// Control: the same dispatch while the session lives runs.
#[test]
fn control_a_dispatch_sent_for_a_live_session_runs() {
    assert_eq!(refusal_after_the_session(false), None);
}

/// What `@locale` read in the `$MOUNT` listener's step of a route mount that carried `locale`.
fn locale_read_by_a_mount(locale: Option<&str>) -> Option<Value> {
    let mut program = viewer_program_json(json!([{ "name": "Home", "path": "/home", "traits": [{ "ref": "Arrive" }] }]));
    program["locales"] = json!(["en", "ar"]);
    program["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!({ "name": "Arrive", "linkedEntity": "Job",
        "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
        "emits": [{ "event": "SPOKE" }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "SPOKE", { "lang": "@locale" }]] }] } }));
    let served = served(from_json_value(&program).unwrap());
    let mount = orbital_core_runtime::kernel::viewer_dispatch::RouteMount {
        owed: Default::default(), route: Some("/home".to_string()),
        crumb: None,
        seeds: Vec::new(),
        entity_id: None,
        payload: Value::Null,
        locale: locale.map(str::to_string),
        viewer: None,
    };
    let viewer = served.kernel.host_turn(Some("a"));
    let outcomes = served
        .kernel
        .post_route_mount(&viewer, mount, Some("a".to_string()), None, orbital_core_runtime::kernel::viewer_dispatch::PostTo::Viewer)
        .wait()
        .expect("the mount runs");
    outcomes.iter().flat_map(|(_, result)| result.effect_results.iter()).find_map(|er| match &er.effect {
        Effect::Emit { event, payload } if event == "SPOKE" => payload.get("lang").cloned(),
        _ => None,
    })
}

// G-CROSS-992: a route mount's announce and seeds read the locale the viewer's request carried.
#[test]
fn a_route_mount_reads_the_locale_its_request_carried() {
    assert_eq!(locale_read_by_a_mount(Some("ar")), Some(Value::string("ar".to_string())));
}

// Control: with no request locale the mount reads the program's default.
#[test]
fn control_a_route_mount_with_no_request_locale_reads_the_default() {
    assert_ne!(locale_read_by_a_mount(None), Some(Value::string("ar".to_string())));
}
