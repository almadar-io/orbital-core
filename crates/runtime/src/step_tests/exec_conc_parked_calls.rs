//! EXEC-CONC-9a, P-058 P5-4: a viewer's dispatch run as its session's message that must wait on a store call's reply parks: its turn
//! ends, its scheduler thread goes back to the pool, its session keeps its turn, and whatever lands the reply puts the
//! rest of the dispatch at the front of its owner's mailbox. A dispatch that is not such a message waits in place as
//! before. Order is decided by the host's answers and a controlled schedule; a bounded wait only says that something
//! which must end did end.
use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_str, from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::{RecordedEntry, RecordedMessage, Schedule};
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use crate::support::identity;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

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

pub(crate) fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// Every table a parked dispatch, its session's turn, its store call or its driver's frame holds.
const PARK_TABLES: [&str; 10] = [
    "parkedCalls",
    "sessionsWaitingOnCalls",
    "dispatchesWaitingOnSessions",
    "viewerDispatchesOpen",
    "viewerDispatchesQueued",
    "yieldedTurns",
    "sharedReads",
    "storeCallBookings",
    "storeFrameMailboxes",
    "storeAskFrames",
];

fn left_over(kernel: &RuntimeKernel) -> Vec<(&'static str, u64)> {
    PARK_TABLES.iter().map(|name| (*name, table(kernel, name))).filter(|(_, entries)| *entries > 0).collect()
}

fn nothing_left(kernel: &RuntimeKernel, after: &str) {
    let deadline = Instant::now() + BOUND;
    while !left_over(kernel).is_empty() {
        assert!(Instant::now() < deadline, "after {after} the tables still hold {:?}", left_over(kernel));
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// `Desk` (one per session) fetches the store-bound `Ticket` t1 and reports `LOOKED`. `Outer` does nothing on `TOUCH`,
/// and on `ASK` asks an unkeyed `call-service` the host answers in place. The `Rows` driver answers `ROW_READ` only once
/// its keyed `os/wait` completes.
fn store_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "parked-calls", "typeContractVersion": 1, "orbitals": [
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
                  { "from": "idle", "to": "idle", "event": "ASK", "effects": [["call-service", "gate", "wait", {}]] },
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

/// What `Desk` reported of its `LOOK`: `seen`, or `unseen: <error>`; `Err` when the dispatch itself failed.
type Looked = Result<Option<String>, String>;

fn looked(outcomes: &DispatchOutcomes) -> Option<String> {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
        Effect::Emit { event, payload } if event == "LOOKED" => {
            let value = serde_json::to_value(payload).ok()?;
            value.get("outcome")?.as_str().map(str::to_string)
        }
        _ => None,
    })
}

/// Opened once by the test; whoever waits on it until then holds its thread.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Condvar,
}

impl Gate {
    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.opened.wait(open).unwrap();
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

/// The program on a kernel whose host runs its owners. Every keyed, routed `os/*` ask (the driver's `os/wait`) is
/// recorded and deferred, or, once `crash` is armed, waits for the crash gate and panics. `Outer`'s unkeyed
/// `call-service` is answered in place by driving `Desk`'s `LOOK` to its end on the asking thread (a dispatch nested in
/// place), whose report is recorded in `nested`.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    crash: Arc<AtomicBool>,
    crash_gate: Arc<Gate>,
    nested: Arc<Mutex<Vec<Looked>>>,
    /// Each owner message's cascade as its runner reported it: its first event and its outcomes or failure.
    reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>>,
    /// Each completion's route payload, by its event.
    payloads: Arc<Mutex<Vec<(String, Value)>>>,
    store: Arc<dyn EntitySource>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    served_for(store_program())
}

fn served_for(program: OrbitalSchema) -> Served {
    served_with(program, |_| {})
}

/// [`served_for`] with `also` run on the kernel once `program` is registered, before its host serves owners.
fn served_with(program: OrbitalSchema, also: impl FnOnce(&RuntimeKernel)) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(program).unwrap();
    also(&kernel);
    let rows = Arc::clone(&store);
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let (asked, nested): (Arc<Mutex<Vec<(String, CallSite)>>>, Arc<Mutex<Vec<Looked>>>) = Default::default();
    let (crash, crash_gate) = (Arc::new(AtomicBool::new(false)), Arc::new(Gate::default()));
    let answer: Arc<dyn CompletionAnswerer> = {
        let (asked, nested, crash, crash_gate, program) = (Arc::clone(&asked), Arc::clone(&nested), Arc::clone(&crash), Arc::clone(&crash_gate), Arc::downgrade(&kernel));
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::CallService { key: None, .. } => {
                if let Some(kernel) = program.upgrade() {
                    let inner = |inner: &IoRequest| native.answer(ask, inner);
                    let result = kernel
                        .program_turn().answering(ask).start_dispatch("Desk", None, "LOOK", Value::Null, None, None)
                        .and_then(|progress| drive_blocking(&kernel, progress, &inner));
                    nested.lock().unwrap().push(result.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
                }
                IoAnswer::Service(Ok(Value::Null))
            }
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                if crash.load(Ordering::SeqCst) {
                    crash_gate.wait();
                    panic!("an injected store driver crash");
                }
                IoAnswer::ServiceDeferred
            }
            other => native.answer(ask, other),
        })
    };
    let reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>> = Arc::default();
    let payloads: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let (reports, payloads) = (Arc::clone(&reports), Arc::clone(&payloads));
        Arc::new(move |_: &CallSite, event: &str, payload: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            payloads.lock().unwrap().push((event.to_string(), payload.clone()));
            reports.lock().unwrap().push((event.to_string(), result.map_err(|e| e.to_string())));
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, crash, crash_gate, nested, reports, payloads, store: rows, _handles: handles }
}

/// What a begun dispatch came to: whether it was sent to its owner, and its outcomes or failure.
pub(crate) type Begun = (bool, Result<DispatchOutcomes, String>);

/// `event` to `trait_name` for `viewer`, begun as a host's request thread begins it (a message to the viewer's session
/// kernel), on a thread of its own.
fn begin(kernel: &Arc<RuntimeKernel>, viewer: &str, trait_name: &'static str, event: &'static str) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(kernel), viewer.to_string());
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(&viewer));
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = orbital_core_runtime::kernel::viewer_dispatch::event_start(trait_name.to_string(), None, event.to_string(), Value::Null, None, None, None);
        let begun = match turn.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

pub(crate) fn ended(begun: &Receiver<Begun>, what: &str) -> DispatchOutcomes {
    let (sent, result) = begun.recv_timeout(BOUND).unwrap_or_else(|_| panic!("{what} did not end within {BOUND:?}"));
    assert!(sent, "{what} was not sent to its owner");
    result.unwrap_or_else(|error| panic!("{what} failed: {error}"))
}

/// `Desk`'s `LOOK` in `session` driven to its end on a thread of its own as a host's thread drives a request in place,
/// never as a message: the dispatch the parked ones are compared with.
fn look_in_place(served: &Served, session: Option<&str>) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer, session) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), session.map(str::to_string));
    std::thread::spawn(move || {
        let turn = kernel.host_turn(session.as_deref());
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
        let result = turn
            .start_dispatch("Desk", None, "LOOK", Value::Null, None, None)
            .and_then(|progress| drive_blocking(&kernel, progress, &ask));
        drop(scope);
        let _ = tx.send(result.map_err(|e| e.to_string()));
    });
    rx
}

/// Complete every driver ask the host was given, as it is given, until `done`: identical reads may follow one driver's
/// call, so how many asks there are is not known up front.
fn complete_asks_until(served: &Served, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    let mut completed = 0;
    loop {
        let fresh: Vec<(String, CallSite)> = served.asked.lock().unwrap()[completed..].to_vec();
        for (key, site) in fresh {
            let sink = Arc::clone(&served.sink);
            std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
            completed += 1;
        }
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Each step a dispatch reported: trait, from, to and whether it fired.
fn steps_of(outcomes: &DispatchOutcomes) -> Vec<(String, String, String, bool)> {
    outcomes.iter().map(|(name, step)| (name.clone(), step.previous_state.clone(), step.new_state.clone(), step.executed)).collect()
}

// P5-4: more viewers than the process has scheduler threads each wait on a store driver that has not answered. Each
// dispatch parks and gives its thread back (none is blocked on a store call), each session keeps its turn, and another
// session's light request still answers. When the driver answers, every dispatch ends with the steps of the same
// dispatch waited out in place, and nothing is left in the tables.
#[test]
fn more_viewers_waiting_on_store_calls_than_scheduler_threads_park_and_a_light_request_still_answers() {
    let served = served();
    ended(&begin(&served.kernel, "warm", "Outer", "TOUCH"), "the warm-up touch");
    let slots = usize::try_from(table(&served.kernel, "schedulerSlots")).unwrap();
    assert!(slots >= 2, "the scheduler reports {slots} slots");
    let count = slots + 1;
    let looks: Vec<Receiver<Begun>> = (0..count).map(|i| begin(&served.kernel, &format!("parked-{i}"), "Desk", "LOOK")).collect();
    until("every look is parked on its store call", || table(&served.kernel, "parkedCalls") == count as u64);
    assert_eq!(table(&served.kernel, "sessionsWaitingOnCalls"), count as u64, "a parked dispatch's session does not keep its turn");
    let threads = table(&served.kernel, "schedulerThreads");
    assert_eq!(threads, table(&served.kernel, "schedulerSlots"), "{threads} scheduler threads while {count} dispatches wait on store calls: a waiting dispatch held its thread and another was started");
    ended(&begin(&served.kernel, "light", "Outer", "TOUCH"), "another session's light request");
    assert!(looks.iter().all(|look| look.try_recv().is_err()), "a look ended before its driver answered");
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new((0..count).map(|_| None).collect());
    complete_asks_until(&served, "every parked look ended", || {
        let mut results = results.lock().unwrap();
        for (look, result) in looks.iter().zip(results.iter_mut()) {
            if result.is_none() {
                *result = look.try_recv().ok();
            }
        }
        results.iter().all(Option::is_some)
    });
    nothing_left(&served.kernel, "every parked look ended");
    let in_place = look_in_place(&served, None);
    let waited: Mutex<Option<Result<DispatchOutcomes, String>>> = Mutex::new(None);
    complete_asks_until(&served, "the look waited out in place ended", || {
        let mut waited = waited.lock().unwrap();
        if waited.is_none() {
            *waited = in_place.try_recv().ok();
        }
        waited.is_some()
    });
    let twin = waited.into_inner().unwrap().expect("the look waited out in place ended").expect("the look waited out in place succeeded");
    assert_eq!(looked(&twin), Some("seen".to_string()));
    for (index, result) in results.into_inner().unwrap().into_iter().enumerate() {
        let (sent, outcomes) = result.expect("every look ended");
        assert!(sent, "look {index} was not sent to its owner");
        let outcomes = outcomes.unwrap_or_else(|error| panic!("look {index} failed: {error}"));
        assert_eq!(looked(&outcomes), Some("seen".to_string()), "look {index}");
        assert_eq!(steps_of(&outcomes), steps_of(&twin), "look {index} differs from the same look waited out in place");
    }
    nothing_left(&served.kernel, "the look waited out in place");
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked dispatch was resumed before its reply landed");
}

// P5-4, decided by the schedule: every mailbox of the program runs on one picking thread. Two viewers' looks waiting
// on their store calls and a third viewer's light request all run on that thread: a look that held it while it waited
// would leave its own driver's pass, a message on the same thread, never run.
#[test]
fn on_one_picking_thread_two_looks_waiting_on_store_calls_and_a_light_request_all_run() {
    let served = served();
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let looks = [begin(&served.kernel, "pick-a", "Desk", "LOOK"), begin(&served.kernel, "pick-b", "Desk", "LOOK")];
    until("both looks are parked on their store calls", || table(&served.kernel, "parkedCalls") == 2);
    ended(&begin(&served.kernel, "pick-light", "Outer", "TOUCH"), "the light request");
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None, None]);
    complete_asks_until(&served, "both looks ended", || {
        let mut results = results.lock().unwrap();
        for (look, result) in looks.iter().zip(results.iter_mut()) {
            if result.is_none() {
                *result = look.try_recv().ok();
            }
        }
        results.iter().all(Option::is_some)
    });
    for result in results.into_inner().unwrap() {
        let (sent, outcomes) = result.expect("the look ended");
        assert!(sent);
        assert_eq!(outcomes.map(|outcomes| looked(&outcomes)), Ok(Some("seen".to_string())));
    }
    nothing_left(&served.kernel, "both looks ended");
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked dispatch was resumed before its reply landed");
}

// P5-4: a parked dispatch whose store driver crashes resumes with the failure, as a dispatch waiting in place fails with
// it, and nothing is left.
#[test]
fn a_parked_dispatch_whose_store_driver_crashes_resumes_with_the_failure() {
    let served = served();
    served.crash.store(true, Ordering::SeqCst);
    let look = begin(&served.kernel, "crash-a", "Desk", "LOOK");
    until("the look is parked and its driver is inside its ask", || table(&served.kernel, "parkedCalls") == 1 && served.asked.lock().unwrap().len() == 1);
    served.crash_gate.open();
    let (sent, result) = look.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the parked look did not end within {BOUND:?} after its driver crashed"));
    assert!(sent);
    let error = result.expect_err("the look ended with its driver's crash");
    assert!(error.contains("crashed"), "{error}");
    nothing_left(&served.kernel, "the driver crashed");
}

// P5-4: a session ended while its dispatch is parked drops the dispatch at once (as a message to an ended owner is
// dropped): its waiter hears the error, the session's turn is given back and its end runs; once the driver answers,
// the call and its frame end and nothing is left.
#[test]
fn a_session_ended_while_its_dispatch_is_parked_drops_it_and_its_waiter_hears_the_error() {
    let served = served();
    let look = begin(&served.kernel, "ending", "Desk", "LOOK");
    until("the look is parked", || table(&served.kernel, "parkedCalls") == 1);
    served.kernel.free_session("ending");
    let (sent, result) = look.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the parked look's waiter heard nothing within {BOUND:?} of its session's end"));
    assert!(sent);
    assert!(result.is_err(), "a dispatch whose session ended while it was parked answered {result:?}");
    until("the session's turn and the viewer's dispatch are given back", || {
        ["sessionsWaitingOnCalls", "viewerDispatchesOpen"].iter().all(|name| table(&served.kernel, name) == 0)
    });
    assert!(served.kernel.session_ended("ending"));
    complete_asks_until(&served, "the driver answered and the call's frame ended", || left_over(&served.kernel).is_empty());
    until("the session's end ran", || !served.kernel.owner_work_in_flight());
    assert!(table(&served.kernel, "endedSessions") >= 1);
}

// A raw start a host's answer makes inside a viewer's dispatch that parks (its host ask answered on the scheduler thread by
// a second dispatch of the same session) is a synchronous frame that cannot park: it is refused, never waited out on the
// scheduler thread (owner 2026-12-02), and the outer dispatch ends. The posted form of the same dispatch is a message
// to its process (EXEC-CONC-14). The control that follows is the same look driven by a host's thread.
#[test]
fn a_dispatch_nested_in_place_inside_a_viewers_message_is_refused_and_the_outer_one_ends() {
    let served = served();
    let ask = begin(&served.kernel, "nest", "Outer", "ASK");
    ended(&ask, "the outer ask");
    let nested = served.nested.lock().unwrap().clone();
    assert_eq!(nested.len(), 1, "{nested:?}");
    assert!(nested[0].is_err(), "the nested look waited out on a scheduler thread: {nested:?}");
    // Its driver's call may still be mail: nothing is left once no process has any.
    complete_asks_until(&served, "the refused look's driver settled", || !served.kernel.owner_work_in_flight() && left_over(&served.kernel).is_empty());
    nothing_left(&served.kernel, "the refused nested look");
}

// P5-4, owner calls: a viewer's dispatch run as its session's message whose unit must step another owner's state sends
// the unit to that owner and parks until the reply, which its next unit applies where it popped the delivery.

/// Every table a dispatch parked on a call to another owner, its session's turn or the call holds.
const CALL_TABLES: [&str; 8] = [
    "parkedCalls",
    "parkedOwnerCalls",
    "ownerCallsOpen",
    "ownerCallersWaiting",
    "sessionsWaitingOnCalls",
    "dispatchesWaitingOnSessions",
    "viewerDispatchesOpen",
    "yieldedTurns",
];

fn calls_left(kernel: &RuntimeKernel) -> Vec<(&'static str, u64)> {
    CALL_TABLES.iter().map(|name| (*name, table(kernel, name))).filter(|(_, entries)| *entries > 0).collect()
}

fn no_call_left(kernel: &RuntimeKernel, after: &str) {
    let deadline = Instant::now() + BOUND;
    while !calls_left(kernel).is_empty() {
        assert!(Instant::now() < deadline, "after {after} the tables still hold {:?}", calls_left(kernel));
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A viewer's `View` sends `WORK`, `HOLDW` and `BOOM` to the keyed row `Line` on `@payload.key`. `WORK` writes the row
/// and has the row emit `FINISH` to itself, whose step reports `DONE` back to `View` (the row reaching back to its
/// caller). `HOLDW` asks an unkeyed `call-service` `gate/wait` and leaves the row `held`; `BOOM` asks `gate/boom`.
fn call_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "parked-owner-calls", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number", "default": 0 }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [
                { "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }] },
                { "event": "HOLDW", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] },
                { "event": "BOOM", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
            "listens": [{ "event": "DONE", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Line" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "READ" },
                { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "WORK", { "key": "@payload.key", "n": "@payload.n" }]] },
                { "from": "idle", "to": "idle", "event": "GATE", "effects": [["emit", "HOLDW", { "key": "@payload.key" }]] },
                { "from": "idle", "to": "idle", "event": "CRASH", "effects": [["emit", "BOOM", { "key": "@payload.key" }]] },
                { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.sum"]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
        "traits": [{ "name": "Line", "linkedEntity": "Job",
            "emits": [{ "event": "FINISH" }, { "event": "DONE", "scope": "external", "payloadSchema": [{ "name": "sum", "type": "number" }] }],
            "listens": [
                { "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } },
                { "event": "HOLDW", "triggers": "HOLDW", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } },
                { "event": "BOOM", "triggers": "BOOM", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "working" }, { "name": "held" }], "transitions": [
                { "from": "idle", "to": "working", "event": "WORK", "effects": [
                    ["set", "@entity.sum", ["*", "@payload.n", 2]],
                    ["render-ui", "main", { "type": "stack", "children": [] }],
                    ["emit", "FINISH", {}]] },
                { "from": "working", "to": "idle", "event": "FINISH", "effects": [["emit", "DONE", { "sum": "@entity.sum" }]] },
                { "from": "idle", "to": "held", "event": "HOLDW", "effects": [["call-service", "gate", "wait", {}]] },
                { "from": "held", "to": "held", "event": "HOLDW", "effects": [["call-service", "gate", "wait", {}]] },
                { "from": "idle", "to": "idle", "event": "BOOM", "effects": [["call-service", "gate", "boom", {}]] }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }]
    }] }))
    .unwrap()
}

/// [`call_program`] on a kernel whose host runs its owners. `gate/wait` waits for `hold` to open (counted in `held`);
/// `gate/boom` panics.
pub(crate) struct CallServed {
    pub(crate) kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    hold: Arc<Gate>,
    held: Arc<std::sync::atomic::AtomicUsize>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

/// The tests that hold a callee inside a host answer hold a scheduler thread the scheduler cannot replace: one at a
/// time, so they never take the threads other tests' owners need.
fn held_one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static HELD: Mutex<()> = Mutex::new(());
    HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn call_served() -> CallServed {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(call_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let (hold, held) = (Arc::new(Gate::default()), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let answer: Arc<dyn CompletionAnswerer> = {
        let (hold, held) = (Arc::clone(&hold), Arc::clone(&held));
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::CallService { key: None, method, .. } if method == "boom" => panic!("an injected callee crash"),
            IoRequest::CallService { key: None, .. } => {
                held.fetch_add(1, Ordering::SeqCst);
                hold.wait();
                IoAnswer::Service(Ok(Value::Null))
            }
            other => native.answer(ask, other),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    CallServed { kernel, sink, answer, hold, held, _handles: handles }
}

/// `event` with `body` to `View` for `viewer`, begun as a host's request thread begins it, on a thread of its own.
pub(crate) fn begin_call(kernel: &Arc<RuntimeKernel>, viewer: &str, event: &'static str, body: serde_json::Value) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(kernel), viewer.to_string());
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(&viewer));
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = orbital_core_runtime::kernel::viewer_dispatch::event_start("View".to_string(), None, event.to_string(), payload(body), None, None, None);
        let begun = match turn.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

/// The same dispatch driven to its end by a host's thread in place, never as a message: its call waits in place.
fn call_in_place(served: &CallServed, event: &'static str, body: serde_json::Value) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
    std::thread::spawn(move || {
        let turn = kernel.program_turn();
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
        let result = turn.start_dispatch("View", None, event, payload(body), None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
        drop(scope);
        let _ = tx.send(result.map_err(|e| e.to_string()));
    });
    rx
}

/// Each step a dispatch reported, without the rows' `INIT`, which reports no event (whether a row existed yet, and the
/// state its `INIT` met, depend on which caller's call the row's owner took first):
/// trait, event, the state it left the trait in, whether it fired, and its renders and emits.
fn call_steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String, bool, Vec<String>)> {
    outcomes
        .iter()
        .filter(|(_, r)| r.event.as_deref().is_some_and(|event| event != "INIT"))
        .map(|(t, r)| {
            let effects = r.effect_results.iter().filter_map(|e| match &e.effect {
                Effect::RenderUi { slot, .. } => Some(format!("render:{slot}")),
                Effect::Emit { event, .. } => Some(format!("emit:{event}")),
                _ => None,
            });
            (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone(), r.executed, effects.collect())
        })
        .collect()
}

fn collect(begun: &[Receiver<Begun>], results: &Mutex<Vec<Option<Begun>>>) -> bool {
    let mut results = results.lock().unwrap();
    for (look, result) in begun.iter().zip(results.iter_mut()) {
        if result.is_none() {
            *result = look.try_recv().ok();
        }
    }
    results.iter().all(Option::is_some)
}

// More viewers than the process has scheduler threads each call one keyed row whose owner is held inside a step. Each
// dispatch parks and gives its thread back (none is blocked on its call), each session keeps its turn, and another
// session's light request still answers. Once the row's owner goes on, every dispatch ends with the steps of the same
// dispatch whose call waits in place, and nothing is left in the tables.
#[test]
fn more_viewers_calling_a_held_row_than_scheduler_threads_park_and_a_light_request_still_answers() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    ended(&begin_call(&served.kernel, "call-warm", "READ", json!({})), "the warm-up read");
    let slots = usize::try_from(table(&served.kernel, "schedulerSlots")).unwrap();
    assert!(slots >= 2, "the scheduler reports {slots} slots");
    let count = slots + 1;
    let calls: Vec<Receiver<Begun>> = (0..count).map(|i| begin_call(&served.kernel, &format!("calling-{i}"), "GATE", json!({ "key": "k1" }))).collect();
    until("every caller is parked on its call and the row's owner is held", || {
        table(&served.kernel, "parkedOwnerCalls") == count as u64 && served.held.load(Ordering::SeqCst) == 1
    });
    assert_eq!(table(&served.kernel, "sessionsWaitingOnCalls"), count as u64, "a parked caller's session does not keep its turn");
    let threads = table(&served.kernel, "schedulerThreads");
    assert_eq!(threads, table(&served.kernel, "schedulerSlots"), "{threads} scheduler threads while {count} dispatches wait on owner calls: a waiting dispatch held its thread and another was started");
    ended(&begin_call(&served.kernel, "call-light", "READ", json!({})), "another session's light request");
    assert!(calls.iter().all(|call| call.try_recv().is_err()), "a caller ended before the row's owner went on");
    served.hold.open();
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new((0..count).map(|_| None).collect());
    until("every parked caller ended", || collect(&calls, &results));
    no_call_left(&served.kernel, "every parked caller ended");
    let twin = call_in_place(&served, "GATE", json!({ "key": "k1" })).recv_timeout(BOUND).expect("the call waited out in place ended").expect("the call waited out in place succeeded");
    assert!(call_steps(&twin).iter().any(|(t, event, state, ..)| t == "Line" && event == "HOLDW" && state == "held"), "{:?}", call_steps(&twin));
    for (index, result) in results.into_inner().unwrap().into_iter().enumerate() {
        let (sent, outcomes) = result.expect("every caller ended");
        assert!(sent, "caller {index} was not sent to its owner");
        let outcomes = outcomes.unwrap_or_else(|error| panic!("caller {index} failed: {error}"));
        assert_eq!(call_steps(&outcomes), call_steps(&twin), "caller {index} differs from the same call waited out in place");
    }
    no_call_left(&served.kernel, "the call waited out in place");
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked dispatch was resumed before its reply landed");
}

// Decided by the schedule: every mailbox of the program runs on one picking thread. Two viewers each call a keyed row
// whose step emits back to the caller, and a third viewer's light request, all run on that thread: a caller that held
// it while it waited for its reply would leave the callee's step, a message on the same thread, never run (a deadlock
// before the park). Each caller's outcomes equal the same dispatch on one kernel with no owners.
#[test]
fn on_one_picking_thread_two_viewers_calling_rows_and_a_light_request_all_run() {
    let served = call_served();
    served.hold.open();
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let calls = [
        begin_call(&served.kernel, "pick-call-a", "HIT", json!({ "key": "pa", "n": 2 })),
        begin_call(&served.kernel, "pick-call-b", "HIT", json!({ "key": "pb", "n": 3 })),
    ];
    ended(&begin_call(&served.kernel, "pick-call-light", "READ", json!({})), "the light request");
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None, None]);
    until("both callers ended", || collect(&calls, &results));
    for ((key, n), result) in [("pa", 2), ("pb", 3)].into_iter().zip(results.into_inner().unwrap()) {
        let (sent, outcomes) = result.expect("the caller ended");
        assert!(sent);
        let outcomes = outcomes.unwrap_or_else(|error| panic!("the call to {key} failed: {error}"));
        let unserved = crate::support::TestKernel::server().register(call_program());
        let in_place = {
            let turn = unserved.host_turn(Some("twin"));
            crate::support::door::run(&turn, "View", None, "HIT", payload(json!({ "key": key, "n": n }))).expect("the twin ran")
        };
        assert_eq!(call_steps(&outcomes), call_steps(&in_place), "the parked call to {key} differs from one kernel stepping the row in place");
        assert!(call_steps(&outcomes).iter().any(|(t, event, ..)| t == "View" && event == "SAW"), "the row's report back to its caller is missing: {:?}", call_steps(&outcomes));
    }
    no_call_left(&served.kernel, "both callers ended");
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked dispatch was resumed before its reply landed");
}

// A parked caller whose callee panics inside the called step resumes with the crash, as a caller waiting in place ends
// with it, and nothing is left.
#[test]
fn a_parked_caller_whose_callee_panics_ends_with_the_crash_as_in_place() {
    let served = call_served();
    served.hold.open();
    let (sent, parked) = begin_call(&served.kernel, "crash-call", "CRASH", json!({ "key": "kb" })).recv_timeout(BOUND).expect("the parked caller ended");
    assert!(sent);
    let parked = parked.expect_err("the parked caller ended with its callee's crash");
    assert!(parked.contains("crashed"), "{parked}");
    no_call_left(&served.kernel, "the parked caller's callee crashed");
    let in_place = call_in_place(&served, "CRASH", json!({ "key": "kb" })).recv_timeout(BOUND).expect("the caller in place ended");
    let in_place = in_place.expect_err("the caller in place ended with its callee's crash");
    assert!(in_place.contains("crashed"), "{in_place}");
    no_call_left(&served.kernel, "the caller in place's callee crashed");
}

// A session ended while its dispatch is parked on a call drops the dispatch at once: its waiter hears the error and
// the session's turn is given back; once the callee replies the call closes and nothing is left.
#[test]
fn a_session_ended_while_its_dispatch_is_parked_on_a_call_drops_it() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    let call = begin_call(&served.kernel, "ending-call", "GATE", json!({ "key": "ke" }));
    until("the caller is parked and its callee is held", || table(&served.kernel, "parkedOwnerCalls") == 1 && served.held.load(Ordering::SeqCst) == 1);
    served.kernel.free_session("ending-call");
    let (sent, result) = call.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the parked caller's waiter heard nothing within {BOUND:?} of its session's end"));
    assert!(sent);
    assert!(result.is_err(), "a dispatch whose session ended while it was parked answered {result:?}");
    until("the session's turn and the viewer's dispatch are given back", || {
        ["sessionsWaitingOnCalls", "viewerDispatchesOpen"].iter().all(|name| table(&served.kernel, name) == 0)
    });
    served.hold.open();
    no_call_left(&served.kernel, "the callee replied to a dropped caller");
    until("the session's end ran", || !served.kernel.owner_work_in_flight());
    assert!(served.kernel.session_ended("ending-call"));
    assert!(!served.kernel.frame_sessions().contains(&"ending-call".to_string()), "the callee stepped for the ended session and left its frame");
}

/// A `GATE` of `holder` holds the process of row `kh` inside its host answer; `queued`'s `HIT` of the same row waits in
/// that process's mailbox (a process runs one message at a time; another row on the same kernel is another process and
/// would run meanwhile). Answers the row's key.
fn call_queued_behind_a_held_owner(served: &CallServed, queued: &str) -> (String, Receiver<Begun>) {
    let _ = begin_call(&served.kernel, "holder", "GATE", json!({ "key": "kh" }));
    until("the holder's callee is held", || served.held.load(Ordering::SeqCst) == 1);
    let row = "kh".to_string();
    let call = begin_call(&served.kernel, queued, "HIT", json!({ "key": row, "n": 1 }));
    until("the queued caller is parked", || table(&served.kernel, "parkedOwnerCalls") == 2);
    (row, call)
}

// EXEC-DIST-9, EXEC-CALL-1 (a message to a process that ended is dropped, its sender hears DOWN): a call queued behind a
// busy owner when its caller's session is freed steps nothing and leaves no state of that session.
#[test]
fn a_call_queued_when_its_session_is_freed_steps_nothing_and_leaves_no_state() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    let (row, call) = call_queued_behind_a_held_owner(&served, "queued-dead");
    served.kernel.free_session("queued-dead");
    let (sent, result) = call.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the parked caller's waiter heard nothing within {BOUND:?} of its session's end"));
    assert!(sent);
    assert!(result.is_err(), "a dispatch whose session ended while its call was queued answered {result:?}");
    served.hold.open();
    until("the owner drained its mailbox", || !served.kernel.owner_work_in_flight());
    assert!(!session_holds_state(&served.kernel, "queued-dead"), "the queued call to row {row} left state of the ended session");
    no_call_left(&served.kernel, "the queued call was dropped");
}

/// Whether `session` still holds its `View` state on the kernel.
fn session_holds_state(kernel: &RuntimeKernel, session: &str) -> bool {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("View", None).is_some()
}

// Control: the same queued call of a live session steps once its owner is free.
#[test]
fn control_a_call_queued_behind_a_held_owner_steps_for_a_live_session() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    let (_, call) = call_queued_behind_a_held_owner(&served, "queued-live");
    served.hold.open();
    let (sent, result) = call.recv_timeout(BOUND).expect("the queued call's caller ended");
    assert!(sent);
    result.expect("the queued call of a live session stepped");
    assert!(session_holds_state(&served.kernel, "queued-live"), "the live session lost its state");
    no_call_left(&served.kernel, "the queued call ran");
}

// Control: a dispatch a host's thread drives, never a message, waits on its call in place: nothing parks, its caller is
// counted as waiting until the callee replies.
#[test]
fn control_a_dispatch_a_hosts_thread_drives_waits_on_its_owner_call_in_place() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    let call = call_in_place(&served, "GATE", json!({ "key": "kh" }));
    until("the caller waits on its call and its callee is held", || table(&served.kernel, "ownerCallersWaiting") == 1 && served.held.load(Ordering::SeqCst) == 1);
    assert_eq!(table(&served.kernel, "parkedOwnerCalls"), 0, "a dispatch a host's thread drives parked");
    served.hold.open();
    let outcomes = call.recv_timeout(BOUND).expect("the call ended").expect("the call succeeded");
    assert!(call_steps(&outcomes).iter().any(|(t, event, ..)| t == "Line" && event == "HOLDW"), "{:?}", call_steps(&outcomes));
    no_call_left(&served.kernel, "the call waited out in place");
}

// EXEC-CONC-9a: the caller of a held row ends its turn: the callee's `call` runs, another viewer's dispatch runs, and
// only then the caller's `continue` on its own process.
#[test]
fn a_unit_calling_another_unit_parks_and_resumes_through_its_mailbox() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    ended(&begin_call(&served.kernel, "unit-warm", "READ", json!({})), "the warm-up read");
    let schedule = Schedule::new();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let call = begin_call(&served.kernel, "caller", "GATE", json!({ "key": "kp" }));
    until("the caller is parked and its callee is held", || table(&served.kernel, "parkedOwnerCalls") == 1 && served.held.load(Ordering::SeqCst) == 1);
    // A turn is recorded after it ran, maybe after its answer (the warm-up's too): each is named by its process and
    // awaited before what must follow it starts.
    let position = |ran: &[RecordedEntry], message: RecordedMessage, process: &str| ran.iter().position(|e| e.message() == message && e.process == process);
    let called_at = |ran: &[RecordedEntry]| ran.iter().position(|e| e.message() == RecordedMessage::Call);
    until("the asking turn and the callee's turn are recorded", || {
        let ran = schedule.recorded();
        position(&ran, RecordedMessage::Dispatch, "session-trait:View@caller").is_some() && called_at(&ran).is_some()
    });
    let (sent, other) = begin_call(&served.kernel, "other", "READ", json!({})).recv_timeout(BOUND).expect("another viewer was not answered while the caller was parked");
    assert!(sent);
    other.expect("the other viewer's dispatch succeeded");
    until("the other turn is recorded", || position(&schedule.recorded(), RecordedMessage::Dispatch, "session-trait:View@other").is_some());
    served.hold.open();
    let (sent, result) = call.recv_timeout(BOUND).expect("the caller resumed");
    assert!(sent);
    let outcomes = result.expect("the call succeeded");
    assert!(call_steps(&outcomes).iter().any(|(t, event, ..)| t == "Line" && event == "HOLDW"), "{:?}", call_steps(&outcomes));
    until("the caller's resume is recorded", || position(&schedule.recorded(), RecordedMessage::Continue, "session-trait:View@caller").is_some());
    let ran = schedule.recorded();
    let asked = position(&ran, RecordedMessage::Dispatch, "session-trait:View@caller").unwrap_or_else(|| panic!("the asking turn: {ran:?}"));
    let called = called_at(&ran).unwrap_or_else(|| panic!("the callee's turn: {ran:?}"));
    let between = position(&ran, RecordedMessage::Dispatch, "session-trait:View@other").unwrap_or_else(|| panic!("the other turn: {ran:?}"));
    let resumed = position(&ran, RecordedMessage::Continue, "session-trait:View@caller").unwrap_or_else(|| panic!("the resume: {ran:?}"));
    // The callee may end before the asking turn is recorded: only the resume has a fixed place.
    assert!(asked < resumed && called < resumed && between < resumed, "{ran:?}");
    no_call_left(&served.kernel, "the parked caller resumed");
}

// Control: a unit that calls nobody never parks and leaves no resume.
#[test]
fn control_a_unit_with_no_call_never_parks() {
    let served = call_served();
    ended(&begin_call(&served.kernel, "unit-warm", "READ", json!({})), "the warm-up read");
    let schedule = Schedule::new();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let parks = table(&served.kernel, "parksOnOwnerCalls");
    let (sent, result) = begin_call(&served.kernel, "alone", "READ", json!({})).recv_timeout(BOUND).expect("the dispatch ended");
    assert!(sent);
    result.expect("the dispatch succeeded");
    assert_eq!(table(&served.kernel, "parksOnOwnerCalls"), parks);
    assert!(!schedule.recorded().iter().any(|e| e.message() == RecordedMessage::Continue), "{:?}", schedule.recorded());
    no_call_left(&served.kernel, "a dispatch with no call");
}

// P-058 L1: any mailbox turn parks. A delivery, a tick or the rest of one, on a session, row or program kernel, that must
// wait on a store call parks as a viewer's dispatch does: its thread goes back and it holds its owner, whose other
// messages but calls wait until its rest runs.

/// The program's `Sender` pokes the keyed row `Line`: `POKE_BACK` has the row emit `BACK` to the program's singleton
/// `Reader`, which reads the store-bound `Ticket` t1; `POKE_READ` has the row read t1 itself; `TOUCH` only marks the row.
/// A viewer's `View` bumps the program's `Counter` (`HIT`), sends `WORK` to a row (`POKE_ROW`), or reads the store-bound
/// `Fast` f1, whose `Quick` driver answers at once, and then bumps `Counter` (`READ_BUMP`). The `Rows` driver answers
/// only once its keyed `os/wait` completes.
fn owner_store_program() -> OrbitalSchema {
    let key = json!([{ "name": "key", "type": "string" }]);
    let fetch = |entity: &str, id: &str, success: &str| json!(["fetch", entity, { "id": id, "emit": { "success": success, "failure": "UNSEEN" } }]);
    from_json_value(&json!({ "name": "parked-owner-turns", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Fasts",
          "entity": { "name": "Fast", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Quick",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number", "default": 0 }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "BUMP", "scope": "external" }, { "event": "WORK", "scope": "external", "payloadSchema": key }],
              "listens": [{ "event": "BUMPED", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Counter" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "BUMP", {}]] },
                  { "from": "idle", "to": "idle", "event": "POKE_ROW", "effects": [["emit", "WORK", { "key": "@payload.key" }]] },
                  { "from": "idle", "to": "idle", "event": "READ_BUMP", "effects": [fetch("Fast", "f1", "GOT")] },
                  { "from": "idle", "to": "idle", "event": "GOT", "effects": [["emit", "BUMP", {}]] },
                  { "from": "idle", "to": "idle", "event": "UNSEEN" },
                  { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.count"]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
          "traits": [
              { "name": "Sender", "linkedEntity": "Job",
                "emits": [{ "event": "POKE_BACK", "scope": "external", "payloadSchema": key },
                          { "event": "POKE_READ", "scope": "external", "payloadSchema": key },
                          { "event": "TOUCH", "scope": "external", "payloadSchema": key }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SEND_BACK", "effects": [["emit", "POKE_BACK", { "key": "@payload.key" }]] },
                    { "from": "idle", "to": "idle", "event": "SEND_READ", "effects": [["emit", "POKE_READ", { "key": "@payload.key" }]] },
                    { "from": "idle", "to": "idle", "event": "SEND_TOUCH", "effects": [["emit", "TOUCH", { "key": "@payload.key" }]] }] } },
              { "name": "Line", "linkedEntity": "Job",
                "emits": [{ "event": "BACK", "scope": "external" }],
                "listens": [
                    { "event": "POKE_BACK", "triggers": "POKE_BACK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Sender" } },
                    { "event": "POKE_READ", "triggers": "POKE_READ", "key": "@payload.key", "source": { "kind": "trait", "trait": "Sender" } },
                    { "event": "TOUCH", "triggers": "TOUCH", "key": "@payload.key", "source": { "kind": "trait", "trait": "Sender" } },
                    { "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "read" }, { "name": "touched" }, { "name": "worked" }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "POKE_BACK", "effects": [["emit", "BACK", {}]] },
                    { "from": "idle", "to": "read", "event": "POKE_READ", "effects": [fetch("Ticket", "t1", "SEEN")] },
                    { "from": "read", "to": "read", "event": "SEEN" },
                    { "from": "read", "to": "read", "event": "UNSEEN" },
                    { "from": "idle", "to": "touched", "event": "TOUCH" },
                    { "from": "idle", "to": "worked", "event": "WORK" }] } },
              { "name": "Reader", "linkedEntity": "Job",
                "emits": [{ "event": "LOOKED", "scope": "external", "payloadSchema": [{ "name": "outcome", "type": "string" }] }],
                "listens": [{ "event": "BACK", "triggers": "BACK", "source": { "kind": "trait", "trait": "Line" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "BACK", "effects": [fetch("Ticket", "t1", "SEEN")] },
                    { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "LOOKED", { "outcome": "seen" }]] },
                    { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "LOOKED", { "outcome": ["str/concat", "unseen: ", "@payload.error"] }]] }] } },
              { "name": "Counter", "linkedEntity": "Job",
                "emits": [{ "event": "BUMPED", "scope": "external", "payloadSchema": [{ "name": "count", "type": "number" }] }],
                "listens": [{ "event": "BUMP", "triggers": "BUMP", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "BUMP", "effects": [
                        ["set", "@entity.count", ["+", "@entity.count", 1]],
                        ["emit", "BUMPED", { "count": "@entity.count" }]] }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Sender" }, { "ref": "Line" }, { "ref": "Reader" }, { "ref": "Counter" }] }] },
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
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] },
        { "name": "Quick",
          "entity": { "name": "Echo", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "QuickDriver", "linkedEntity": "Echo",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "f1", "title": "at once" } }]] }] } }],
          "pages": [{ "name": "Quick", "path": "", "protocol": "boot", "traits": [{ "ref": "QuickDriver" }] }] }
    ] }))
    .unwrap()
}

fn detached(kernel: &RuntimeKernel, trait_name: &str, event: &str, body: serde_json::Value) {
    crate::support::door::run(&kernel.detached_turn(), trait_name, None, event, payload(body)).unwrap();
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.program_turn().get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

fn counter(kernel: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Counter", None).entity).unwrap()["count"].clone()
}

/// The report of the owner message whose cascade began with `event`, once there is one.
fn report_of(served: &Served, event: &str) -> Option<Result<DispatchOutcomes, String>> {
    served.reports.lock().unwrap().iter().find(|(first, _)| first == event).map(|(_, result)| result.clone())
}

// P-058 L1, decided by the schedule (every mailbox on one picking thread): the program's singleton `Reader` gets a
// delivery from a row and reads the store; the program's mailbox message parks instead of holding the only thread, so
// its driver's pass runs. While it is parked a viewer's unit on the program's `Counter` is a call to the program's
// mailbox and is answered; the program's own other messages stay behind the parked one. The delivery's cascade ends as
// the same step waited out in place on a host's thread.
#[test]
fn a_program_mailbox_delivery_that_reads_a_store_parks_and_a_viewers_call_to_the_program_is_answered_meanwhile() {
    let served = served_for(owner_store_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    ended(&begin_call(&served.kernel, "warm-p", "POKE_ROW", json!({ "key": "warm" })), "the warm-up");
    let parks = table(&served.kernel, "parksOnStoreCalls");
    detached(&served.kernel, "Sender", "SEND_BACK", json!({ "key": "y" }));
    until("the program's delivery is parked on its store call and holds the program", || {
        table(&served.kernel, "parkedCalls") == 1 && table(&served.kernel, "ownersHeldByParks") == 1 && served.asked.lock().unwrap().len() == 1
    });
    assert_eq!(table(&served.kernel, "parksOnStoreCalls"), parks + 1);
    assert!(report_of(&served, "BACK").is_none(), "the delivery ended before its driver answered");
    ended(&begin_call(&served.kernel, "pv", "HIT", json!({})), "the viewer's call to the program while it is held");
    assert_eq!(counter(&served.kernel), json!(1), "the viewer's call did not reach the program's singleton");
    assert_eq!(table(&served.kernel, "parkedCalls"), 1, "the parked delivery ran before its reply landed");
    complete_asks_until(&served, "the parked delivery ended", || report_of(&served, "BACK").is_some());
    let parked = report_of(&served, "BACK").unwrap().expect("the parked delivery succeeded");
    assert_eq!(looked(&parked), Some("seen".to_string()));
    let in_place = {
        let (tx, rx) = std::sync::mpsc::channel();
        let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
        std::thread::spawn(move || {
            let scope = sink.begin_dispatch();
            let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
            let result = kernel.program_turn().start_dispatch("Reader", None, "BACK", Value::Null, None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
            drop(scope);
            let _ = tx.send(result.map_err(|e| e.to_string()));
        });
        let waited: Mutex<Option<Result<DispatchOutcomes, String>>> = Mutex::new(None);
        complete_asks_until(&served, "the step waited out in place ended", || {
            let mut waited = waited.lock().unwrap();
            if waited.is_none() {
                *waited = rx.try_recv().ok();
            }
            waited.is_some()
        });
        waited.into_inner().unwrap().unwrap().expect("the step waited out in place succeeded")
    };
    assert_eq!(steps_of(&parked), steps_of(&in_place), "the parked delivery differs from the same step waited out in place");
    nothing_left(&served.kernel, "the parked delivery ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked delivery was resumed before its reply landed");
}

/// A row `<prefix><n>` of `Line` owned by `owner`, none of `apart_from`.
fn row_on(kernel: &Arc<RuntimeKernel>, place: Option<usize>, prefix: &str, apart_from: &[&str]) -> String {
    (0..4096).map(|i| format!("{prefix}{i}")).find(|row| !apart_from.contains(&row.as_str()) && kernel.place_of_site("Line", row) == place).expect("another row on the same row kernel")
}

/// The first events of the owner messages whose cascades ended, among `events`, in the order they ended.
fn ended_in_order(served: &Served, events: &[&str]) -> Vec<String> {
    served.reports.lock().unwrap().iter().map(|(first, _)| first.clone()).filter(|first| events.contains(&first.as_str())).collect()
}

// Control, P-058 L1, narrowed by L6: a row kernel's delivery that reads a store parks and holds its own row only, never
// its kernel. A viewer's call to another row on that kernel is answered meanwhile, and a delivery to a third row on it
// runs meanwhile too; a delivery to the parked row itself, sent before both, waits behind the parked one and runs once
// that one's rest has run.
#[test]
fn a_row_kernel_delivery_that_reads_a_store_parks_and_another_rows_call_on_that_kernel_is_answered() {
    let served = served_for(owner_store_program());
    // One picking thread runs every mailbox, so the order of the turns below no longer depends on the load of the machine.
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    ended(&begin_call(&served.kernel, "warm-r", "HIT", json!({})), "the warm-up");
    let row_place = served.kernel.place_of_site("Line", "y");
    let (z, touched) = (row_on(&served.kernel, row_place, "z", &["y"]), row_on(&served.kernel, row_place, "t", &["y"]));
    detached(&served.kernel, "Sender", "SEND_READ", json!({ "key": "y" }));
    until("the row's delivery is parked on its store call and holds its row", || {
        table(&served.kernel, "parkedCalls") == 1 && table(&served.kernel, "rowInstancesHeldByParks") == 1 && served.asked.lock().unwrap().len() == 1
    });
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0, "the parked row turn holds its whole kernel");
    detached(&served.kernel, "Sender", "SEND_TOUCH", json!({ "key": "y" }));
    detached(&served.kernel, "Sender", "SEND_TOUCH", json!({ "key": touched }));
    ended(&begin_call(&served.kernel, "pr", "POKE_ROW", json!({ "key": z })), "the viewer's call to another row on the held kernel");
    assert_eq!(line_state(&served.kernel, &z), "worked");
    until("the delivery to another row on the held kernel ran and ended", || line_state(&served.kernel, &touched) == "touched" && !ended_in_order(&served, &["TOUCH", "POKE_READ"]).is_empty());
    assert_eq!(ended_in_order(&served, &["TOUCH", "POKE_READ"]), ["TOUCH"], "the delivery to the parked row ran ahead of the parked one's rest");
    complete_asks_until(&served, "the parked delivery and the one behind it ended", || ended_in_order(&served, &["TOUCH", "POKE_READ"]).len() == 3);
    assert_eq!(ended_in_order(&served, &["TOUCH", "POKE_READ"]), ["TOUCH", "POKE_READ", "TOUCH"], "the parked row's own delivery did not wait for its rest");
    assert!(report_of(&served, "POKE_READ").unwrap().is_ok());
    assert_eq!(line_state(&served.kernel, "y"), "read");
    nothing_left(&served.kernel, "the parked row delivery ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
    assert_eq!(table(&served.kernel, "rowInstancesHeldByParks"), 0);
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0);
}

// P-058 L1, failure twin: a program's delivery parked on a store call whose driver crashes resumes with the failure, as
// a step waiting in place fails with it, gives the program's turn back, and leaves nothing.
#[test]
fn a_parked_program_delivery_whose_store_driver_crashes_resumes_with_the_failure() {
    let served = served_for(owner_store_program());
    ended(&begin_call(&served.kernel, "warm-c", "HIT", json!({})), "the warm-up");
    served.crash.store(true, Ordering::SeqCst);
    detached(&served.kernel, "Sender", "SEND_BACK", json!({ "key": "yc" }));
    until("the delivery is parked and its driver is inside its ask", || table(&served.kernel, "parkedCalls") == 1 && served.asked.lock().unwrap().len() == 1);
    served.crash_gate.open();
    until("the parked delivery ended", || report_of(&served, "BACK").is_some());
    let reported = report_of(&served, "BACK").unwrap();
    assert!(reported.as_ref().is_err_and(|error| error.contains("crashed")) || reported.as_ref().is_ok_and(|outcomes| looked(outcomes).is_some_and(|outcome| outcome.contains("crashed"))), "{reported:?}");
    nothing_left(&served.kernel, "the driver crashed");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L1, the lend fix: a viewer's dispatch whose store call has its reply by the time its drive looks at it takes the
// reply where it stands, never giving its mailbox up, so the call to the program that follows parks. Every one of these
// dispatches parks on its owner call.
#[test]
fn a_viewers_store_read_answered_at_once_and_then_an_owner_call_parks_on_the_call() {
    let served = served_for(owner_store_program());
    // One picking thread runs every mailbox, so the owner call cannot be answered before its caller parks on it: whether
    // the reply is there when the drive looks no longer depends on the load of the machine.
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    ended(&begin_call(&served.kernel, "warm-q", "HIT", json!({})), "the warm-up");
    let calls = table(&served.kernel, "parksOnOwnerCalls");
    let rounds: u32 = 40;
    for round in 0..rounds {
        ended(&begin_call(&served.kernel, &format!("quick-{round}"), "READ_BUMP", json!({})), "a quick read and its call");
    }
    assert_eq!(counter(&served.kernel), json!(rounds + 1));
    assert_eq!(table(&served.kernel, "parksOnOwnerCalls"), calls + u64::from(rounds), "a call that followed a store read waited in place");
    nothing_left(&served.kernel, "the quick reads ended");
}

// P-058 L2: a called unit parks. A unit another owner called this kernel for that must wait on a store call parks as a
// mailbox turn does: its thread goes back, it holds its owner and its own instance, and its caller is answered once its
// rest has run.

/// A viewer's `View` sends `PEEK` to the program's singleton `Peeker`, which reads the store-bound `Ticket` t1 and reports
/// `PEEKED` back, and `BUMP` to the program's `Counter` (`HIT`). The `Rows` driver answers only once its keyed `os/wait`
/// completes.
fn called_store_program() -> OrbitalSchema {
    let outcome = json!([{ "name": "outcome", "type": "string" }]);
    from_json_value(&json!({ "name": "parked-called-units", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string", "default": "" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "PEEK", "scope": "external" }, { "event": "BUMP", "scope": "external" }],
              "listens": [{ "event": "PEEKED", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Peeker" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ASKPEEK", "effects": [["emit", "PEEK", {}]] },
                  { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "BUMP", {}]] },
                  { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.outcome"]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
          "traits": [
              { "name": "Peeker", "linkedEntity": "Job",
                "emits": [{ "event": "PEEKED", "scope": "external", "payloadSchema": outcome }],
                "listens": [{ "event": "PEEK", "triggers": "PEEK", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "PEEK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                    { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "PEEKED", { "outcome": "seen" }]] },
                    { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "PEEKED", { "outcome": ["str/concat", "unseen: ", "@payload.error"] }]] }] } },
              { "name": "Counter", "linkedEntity": "Job",
                "listens": [{ "event": "BUMP", "triggers": "BUMP", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "BUMP", "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]] }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Peeker" }, { "ref": "Counter" }] }] },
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

/// What `Peeker` reported of a `PEEK` in a dispatch's outcomes.
fn peeked(outcomes: &DispatchOutcomes) -> Option<String> {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
        Effect::Emit { event, payload } if event == "PEEKED" => {
            let value = serde_json::to_value(payload).ok()?;
            value.get("outcome")?.as_str().map(str::to_string)
        }
        _ => None,
    })
}

fn calls_to(schedule: &Schedule, point: &str) -> usize {
    schedule.passed().iter().filter(|passed| passed.as_str() == point).count()
}

// P-058 L2, decided by the schedule (every mailbox on one picking thread): a viewer's call to the program's singleton
// `Peeker`, whose unit reads the store, parks instead of holding the only thread, so its driver's pass runs. While it is
// parked another viewer's call to the program's `Counter` runs; the peek's reply is the same dispatch's waited out in
// place on a host's thread.
#[test]
fn on_one_picking_thread_a_called_unit_that_reads_a_store_parks_and_the_programs_next_call_runs_meanwhile() {
    let served = served_for(called_store_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    ended(&begin_call(&served.kernel, "warm-l2", "HIT", json!({})), "the warm-up");
    let parks = table(&served.kernel, "parksOnStoreCalls");
    let peek = begin_call(&served.kernel, "peek-a", "ASKPEEK", json!({}));
    until("the called unit is parked on its store call, holding the program, and its caller on the call", || {
        table(&served.kernel, "parkedCalls") == 2 && table(&served.kernel, "parksOnStoreCalls") == parks + 1 && table(&served.kernel, "ownersHeldByParks") == 1 && served.asked.lock().unwrap().len() == 1
    });
    ended(&begin_call(&served.kernel, "bump-b", "HIT", json!({})), "another viewer's call to another program singleton");
    assert_eq!(counter(&served.kernel), json!(2), "the call to the program's other singleton did not run while the peek was parked");
    assert!(peek.try_recv().is_err(), "the peek ended before its driver answered");
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None]);
    complete_asks_until(&served, "the peek ended", || collect(std::slice::from_ref(&peek), &results));
    let (sent, outcomes) = results.into_inner().unwrap().remove(0).expect("the peek ended");
    assert!(sent);
    let parked = outcomes.unwrap_or_else(|error| panic!("the parked peek failed: {error}"));
    assert_eq!(peeked(&parked), Some("seen".to_string()));
    let twin = call_in_place_on(&served, "ASKPEEK");
    let named = |outcomes: &DispatchOutcomes| -> Vec<(String, String, String, String)> {
        outcomes.iter().map(|(name, step)| (name.clone(), step.event.clone().unwrap_or_default(), step.previous_state.clone(), step.new_state.clone())).collect()
    };
    assert_eq!(named(&parked), named(&twin), "the parked call differs from the same call waited out in place");
    nothing_left(&served.kernel, "the parked peek ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked unit was resumed before its reply landed");
}

/// `event` to `View` driven to its end by a host's thread, its store asks completed as they come.
fn call_in_place_on(served: &Served, event: &'static str) -> DispatchOutcomes {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
    std::thread::spawn(move || {
        let turn = kernel.program_turn();
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
        let result = turn.start_dispatch("View", None, event, Value::Null, None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
        drop(scope);
        let _ = tx.send(result.map_err(|e| e.to_string()));
    });
    let waited: Mutex<Option<Result<DispatchOutcomes, String>>> = Mutex::new(None);
    complete_asks_until(served, "the call waited out in place ended", || {
        let mut waited = waited.lock().unwrap();
        if waited.is_none() {
            *waited = rx.try_recv().ok();
        }
        waited.is_some()
    });
    waited.into_inner().unwrap().unwrap().expect("the call waited out in place succeeded")
}

/// [`called_store_program`] whose program-session steps create a `Claim` as `@user`: `Peeker` after its store read,
/// `Counter` with no read. A `Claim` is created only by the viewer it names (`@create owner = @user.id`).
fn claims_program() -> OrbitalSchema {
    let claim = json!(["persist", "create", "Claim", { "id": "@payload.claim", "owner": "@payload.owner", "by": "@user.id" }]);
    let asked = json!({ "claim": "@payload.claim", "owner": "@payload.owner" });
    from_json_value(&json!({ "name": "parked-claims", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string", "default": "" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "PEEK", "scope": "external" }, { "event": "BUMP", "scope": "external" }],
              "listens": [{ "event": "PEEKED", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Peeker" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ASKPEEK", "effects": [["emit", "PEEK", asked.clone()]] },
                  { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "BUMP", asked]] },
                  { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.outcome"]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "auxiliaryEntities": [{ "name": "Claim", "persistence": "persistent", "read_policy": true, "update_policy": true, "delete_policy": true, "collection": "claims",
              "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }, { "name": "by", "type": "string" }],
              "create_policy": ["=", "@entity.owner", "@user.id"] }],
          "traits": [
              { "name": "Peeker", "linkedEntity": "Job",
                "emits": [{ "event": "PEEKED", "scope": "external", "payloadSchema": [{ "name": "outcome", "type": "string" }] }],
                "listens": [{ "event": "PEEK", "triggers": "PEEK", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "PEEK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }], claim.clone()] },
                    { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "PEEKED", { "outcome": "seen" }]] },
                    { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "PEEKED", { "outcome": ["str/concat", "unseen: ", "@payload.error"] }]] }] } },
              { "name": "Counter", "linkedEntity": "Job",
                "listens": [{ "event": "BUMP", "triggers": "BUMP", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "BUMP", "effects": [claim] }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Peeker" }, { "ref": "Counter" }] }] },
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

/// [`claims_program`] served, with `claim-a` signed in as `u1` and `claim-b` as `u2`.
fn claims_served() -> Served {
    served_with(claims_program(), |kernel| {
        identity::enable(kernel, &[]);
        identity::sign_in_as(kernel, "claim-a", "u1", json!({}));
        identity::sign_in_as(kernel, "claim-b", "u2", json!({}));
    })
}

/// Who created the `Claim` `id`, when one was created.
fn claimed_by(served: &Served, id: &str) -> Option<Value> {
    served.store.find("Claim", id).expect("the store answers").and_then(|row| row.get_path("by").map(std::borrow::Cow::into_owned))
}

/// Every failed effect's error in `outcomes`.
fn refusals(outcomes: &DispatchOutcomes) -> Vec<String> {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).filter_map(|er| er.error.clone()).collect()
}

// G-CROSS-675, EXEC-FIELD-3, decided by the schedule (every mailbox on one picking thread): `claim-a`'s delivery to the
// program's `Peeker` is a program-session step for that viewer; it parks on its store read, and while it is parked
// `claim-b`'s program-session step for `u2` runs on the same thread. The driver's reply lands from another thread and
// the resumed step creates its `Claim` as `u1`, the viewer that asked: `@user` is `u1` and the `@create` predicate is
// evaluated as `u1`.
#[test]
fn a_program_session_step_for_a_viewer_resumed_after_its_store_read_creates_as_that_viewer() {
    let served = claims_served();
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    ended(&begin_call(&served.kernel, "claim-b", "HIT", json!({ "claim": "warm", "owner": "u2" })), "the warm-up");
    let parks = table(&served.kernel, "parksOnStoreCalls");
    let peek = begin_call(&served.kernel, "claim-a", "ASKPEEK", json!({ "claim": "c-a", "owner": "u1" }));
    until("claim-a's called unit is parked on its store read", || {
        table(&served.kernel, "parkedCalls") == 2 && table(&served.kernel, "parksOnStoreCalls") == parks + 1 && served.asked.lock().unwrap().len() == 1
    });
    let other = ended(&begin_call(&served.kernel, "claim-b", "HIT", json!({ "claim": "c-b", "owner": "u2" })), "claim-b's step while claim-a's is parked");
    assert_eq!(claimed_by(&served, "c-b"), Some(Value::string("u2")), "claim-b's step did not create as u2: {:?}", refusals(&other));
    assert!(peek.try_recv().is_err(), "claim-a's step ended before its driver answered");
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None]);
    complete_asks_until(&served, "claim-a's step ended", || collect(std::slice::from_ref(&peek), &results));
    let (sent, outcomes) = results.into_inner().unwrap().remove(0).expect("claim-a's step ended");
    assert!(sent);
    let outcomes = outcomes.unwrap_or_else(|error| panic!("claim-a's parked step failed: {error}"));
    assert_eq!(peeked(&outcomes), Some("seen".to_string()));
    assert!(
        outcomes.iter().any(|(name, step)| name == "View" && step.event.as_deref() == Some("SAW") && step.executed),
        "the reply to claim-a's session trait did not step in claim-a's dispatch: {:?}",
        steps_of(&outcomes)
    );
    assert_eq!(claimed_by(&served, "c-a"), Some(Value::string("u1")), "the resumed step did not create as the viewer that asked: {:?}", refusals(&outcomes));
    nothing_left(&served.kernel, "claim-a's step ended");
}

/// [`claims_program`] where `Peeker` creates a claim at each hop of one chain: on the call into the program (`c-call`),
/// on the completion of its store read (`c-done`), and `Counter`, which hears the emit `Peeker` sends on, creates `c-sent`.
/// A claim is created only when `@user` is its owner `u1`.
fn hops_program() -> OrbitalSchema {
    let claim = |id: &str| json!(["persist", "create", "Claim", { "id": id, "owner": "u1", "by": "@user.id" }]);
    from_json_value(&json!({ "name": "parked-hops", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string", "default": "" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "PEEK", "scope": "external" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ASKPEEK", "effects": [["emit", "PEEK", {}]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "auxiliaryEntities": [{ "name": "Claim", "persistence": "persistent", "read_policy": true, "update_policy": true, "delete_policy": true, "collection": "claims",
              "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }, { "name": "by", "type": "string" }],
              "create_policy": ["=", "@entity.owner", "@user.id"] }],
          "traits": [
              { "name": "Peeker", "linkedEntity": "Job",
                "emits": [{ "event": "PEEKED", "scope": "external" }],
                "listens": [{ "event": "PEEK", "triggers": "PEEK", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "PEEK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }], claim("c-call")] },
                    { "from": "idle", "to": "idle", "event": "SEEN", "effects": [claim("c-done"), ["emit", "PEEKED", {}]] },
                    { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [] }] } },
              { "name": "Counter", "linkedEntity": "Job",
                "listens": [{ "event": "PEEKED", "triggers": "SENT", "source": { "kind": "orbital", "orbital": "Back", "trait": "Peeker" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SENT", "effects": [claim("c-sent")] }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Peeker" }, { "ref": "Counter" }] }] },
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

// C3 (one carrier): a chain that crosses a call (the viewer's emit to the program-wide `Peeker`), a completion (its store
// read) and a send (its emit to `Counter`) steps as the same viewer at every hop: `@user` is `u1` in each, so each
// claim is created, none as the anonymous viewer (seam) and none as the program (`program_step`).
#[test]
fn a_called_unit_and_a_completion_and_a_sent_unit_step_with_one_identical_context() {
    let served = served_with(hops_program(), |kernel| {
        identity::enable(kernel, &[]);
        identity::sign_in_as(kernel, "claim-a", "u1", json!({}));
    });
    let begun = begin_call(&served.kernel, "claim-a", "ASKPEEK", json!({}));
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None]);
    complete_asks_until(&served, "the chain ended", || collect(std::slice::from_ref(&begun), &results));
    let (sent, outcomes) = results.into_inner().unwrap().remove(0).expect("the chain ended");
    assert!(sent);
    let outcomes = outcomes.unwrap_or_else(|error| panic!("the chain failed: {error}"));
    for hop in ["c-call", "c-done", "c-sent"] {
        let by = served.store.find("Claim", hop).expect("the store answers").and_then(|row| row.get_path("by").map(std::borrow::Cow::into_owned));
        assert_eq!(by, Some(Value::string("u1")), "the {hop} hop did not step as u1: {:?}", refusals(&outcomes));
    }
}

// Control: the same program-session step with no store read to park on creates as the viewer that asked, and the
// predicate still refuses a claim the viewer does not own.
#[test]
fn control_a_program_session_step_for_a_viewer_that_does_not_park_creates_as_that_viewer() {
    let served = claims_served();
    let own = ended(&begin_call(&served.kernel, "claim-a", "HIT", json!({ "claim": "c-a", "owner": "u1" })), "claim-a's own claim");
    assert_eq!(claimed_by(&served, "c-a"), Some(Value::string("u1")), "{:?}", refusals(&own));
    let foreign = ended(&begin_call(&served.kernel, "claim-a", "HIT", json!({ "claim": "c-x", "owner": "u2" })), "claim-a's claim for u2");
    assert_eq!(claimed_by(&served, "c-x"), None, "a claim for another viewer was created: {:?}", refusals(&foreign));
}

// P-058 L2: a parked called unit holds its own instance strictly. A second viewer's call to the same singleton waits
// until the first unit's rest has run (else that unit's replay would step state another call moved), and then runs;
// both callers hear the reply the in-place step gives.
#[test]
fn a_call_to_the_instance_a_parked_called_unit_holds_waits_for_its_rest() {
    let served = served_for(called_store_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    ended(&begin_call(&served.kernel, "warm-h", "HIT", json!({})), "the warm-up");
    let first = begin_call(&served.kernel, "hold-a", "ASKPEEK", json!({}));
    until("the first peek's unit is parked on its store call", || table(&served.kernel, "parkedCalls") == 2 && served.asked.lock().unwrap().len() == 1);
    let second = begin_call(&served.kernel, "hold-b", "ASKPEEK", json!({}));
    until("the second peek is parked on its call", || table(&served.kernel, "parkedOwnerCalls") == 2);
    assert_eq!(calls_to(&schedule, "program:message:call:Peeker:PEEK"), 1, "a call to the held instance ran while its unit was parked: {:?}", schedule.passed());
    let begun = [first, second];
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None, None]);
    complete_asks_until(&served, "both peeks ended", || collect(&begun, &results));
    for result in results.into_inner().unwrap() {
        let (sent, outcomes) = result.expect("the peek ended");
        assert!(sent);
        assert_eq!(outcomes.map(|outcomes| peeked(&outcomes)), Ok(Some("seen".to_string())));
    }
    assert_eq!(calls_to(&schedule, "program:message:call:Peeker:PEEK"), 2);
    nothing_left(&served.kernel, "both peeks ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L2, failure twin: a called unit parked on a store call whose driver crashes resumes with the failure, and its
// caller hears it as it would waiting in place; nothing is left.
#[test]
fn a_parked_called_unit_whose_store_driver_crashes_answers_its_caller_with_the_failure() {
    let served = served_for(called_store_program());
    ended(&begin_call(&served.kernel, "warm-cc", "HIT", json!({})), "the warm-up");
    served.crash.store(true, Ordering::SeqCst);
    let peek = begin_call(&served.kernel, "crash-peek", "ASKPEEK", json!({}));
    until("the called unit is parked and its driver is inside its ask", || table(&served.kernel, "parkedCalls") == 2 && served.asked.lock().unwrap().len() == 1);
    served.crash_gate.open();
    let (sent, result) = peek.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the caller heard nothing within {BOUND:?} of its callee's driver crashing"));
    assert!(sent);
    assert!(
        result.as_ref().is_err_and(|error| error.contains("crashed")) || result.as_ref().is_ok_and(|outcomes| peeked(outcomes).is_some_and(|outcome| outcome.contains("crashed"))),
        "{result:?}"
    );
    nothing_left(&served.kernel, "the driver crashed");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L2, failure twin: the caller's session ends while its callee is parked. The caller's waiter hears the error at
// once. The callee steps the program's state for that viewer, not the session's, so it finishes its store read: once
// the driver answers it gives its owner and instance back and nothing is left; the next call to the same instance runs.
#[test]
fn a_callers_session_ended_while_its_callee_is_parked_drops_both_and_frees_the_instance() {
    let served = served_for(called_store_program());
    ended(&begin_call(&served.kernel, "warm-e", "HIT", json!({})), "the warm-up");
    let peek = begin_call(&served.kernel, "ending-peek", "ASKPEEK", json!({}));
    until("the called unit is parked", || table(&served.kernel, "parkedCalls") == 2 && served.asked.lock().unwrap().len() == 1);
    served.kernel.free_session("ending-peek");
    let (sent, result) = peek.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the caller's waiter heard nothing within {BOUND:?} of its session's end"));
    assert!(sent);
    assert!(result.is_err(), "a dispatch whose session ended while its callee was parked answered {result:?}");
    until("the caller's session turn was given back", || table(&served.kernel, "sessionsWaitingOnCalls") == 0);
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 1, "the callee let go of the program before its store read was answered");
    complete_asks_until(&served, "the driver answered, the callee gave its owner back and the call's frame ended", || {
        left_over(&served.kernel).is_empty() && table(&served.kernel, "ownersHeldByParks") == 0
    });
    let next = begin_call(&served.kernel, "after-peek", "ASKPEEK", json!({}));
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None]);
    complete_asks_until(&served, "the next peek ended", || collect(std::slice::from_ref(&next), &results));
    let (_, outcomes) = results.into_inner().unwrap().remove(0).expect("the next peek ended");
    assert_eq!(outcomes.map(|outcomes| peeked(&outcomes)), Ok(Some("seen".to_string())), "the instance the dropped callee held was not given back");
    nothing_left(&served.kernel, "the next peek ended");
}

/// A viewer's `View` sends `WORK` to the keyed row `Line` on `@payload.key`; the row reads the store-bound `Ticket` t1,
/// whose `Nudger` driver, asked for it, sends `NUDGE` back to that same row before it replies.
fn nudge_program() -> OrbitalSchema {
    let key = json!([{ "name": "key", "type": "string" }]);
    from_json_value(&json!({ "name": "parked-called-cycle", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Nudger",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": key }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "POKE_ROW", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Line", "linkedEntity": "Job",
              "listens": [
                  { "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } },
                  { "event": "NUDGE", "triggers": "NUDGE", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Nudger", "trait": "NudgeDriver" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "reading" }], "transitions": [
                  { "from": "idle", "to": "reading", "event": "WORK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "reading", "to": "reading", "event": "SEEN" },
                  { "from": "reading", "to": "reading", "event": "UNSEEN" },
                  { "from": "idle", "to": "idle", "event": "NUDGE" },
                  { "from": "reading", "to": "reading", "event": "NUDGE" }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }] },
        { "name": "Nudger",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "NudgeDriver", "linkedEntity": "Mirror",
              "emits": [{ "event": "NUDGE", "scope": "external", "payloadSchema": key }],
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [["emit", "NUDGE", { "key": "k1" }]] }] } }],
          "pages": [{ "name": "Nudger", "path": "", "protocol": "boot", "traits": [{ "ref": "NudgeDriver" }] }] }
    ] }))
    .unwrap()
}

// P-058 L2, cycle 4: a called unit parked on its store read holds its row, and the store call it waits on reaches that
// very row. No park breaks the wait, so it is refused loudly, naming the store edge, and the caller hears the refusal
// instead of the row's state being stepped under its suspended unit.
#[test]
fn a_store_call_that_reaches_the_row_its_parked_caller_holds_is_refused_naming_the_store_edge() {
    let served = served_for(nudge_program());
    // One picking thread: the frame's pass runs only once the called unit's turn has ended, parked.
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let (sent, result) = begin_call(&served.kernel, "nudged", "POKE_ROW", json!({ "key": "k1" })).recv_timeout(BOUND).unwrap_or_else(|_| panic!("the caller heard nothing within {BOUND:?}"));
    assert!(sent);
    let error = result.expect_err("the store call reaching its waiter's row was not refused");
    assert!(error.contains("store ask") && error.contains("Line"), "the refusal does not name the store edge: {error}");
    nothing_left(&served.kernel, "the refused frame");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L3: a host's answer's route parks, and the undo of a failed success step does not span the park blindly.

/// The program's singleton `Keeper` asks a keyed `os/wait` on `KICK`. Its answer's success route `KW` writes `n` and reads
/// the store-bound `Ticket` t1; the read's success step `KREAD` throws, so the route goes on to its failure route `KF`. A
/// viewer's `POKE_KEEPER` has `Keeper` count a poke, from whatever state it waits in.
fn route_program() -> OrbitalSchema {
    routes(false)
}

/// [`route_program`]; `hopping`: the driver's read first sends `HOP` to the keyed `Hop` row of its own frame, which tells
/// `Keeper` (`HOPPED`), so the frame's work reaches the instance whose route waits on it.
fn routes(hopping: bool) -> OrbitalSchema {
    let poked = |state: &str| json!({ "from": state, "to": state, "event": "POKED", "effects": [["set", "@entity.pokes", ["+", "@entity.pokes", 1]]] });
    let hopped = |state: &str| json!({ "from": state, "to": state, "event": "HOPPED" });
    let failed = |state: &str| json!({ "from": state, "to": "failed", "event": "KF" });
    let key = json!([{ "name": "key", "type": "string" }]);
    let read: serde_json::Value = if hopping {
        json!([["emit", "HOP", { "key": "@payload.key" }], ["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]])
    } else {
        json!([["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]])
    };
    from_json_value(&json!({ "name": "parked-routes", "typeContractVersion": 1, "orbitals": [
        { "name": "Side",
          "entity": { "name": "Hopper", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Hop", "linkedEntity": "Hopper",
              "emits": [{ "event": "HOPPED", "scope": "external" }],
              "listens": [{ "event": "HOP", "triggers": "HOP", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Rows", "trait": "RowsDriver" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "HOP", "effects": [["emit", "HOPPED", {}]] }] } }],
          "pages": [{ "name": "Side", "path": "", "protocol": "boot", "traits": [{ "ref": "Hop" }] }] },
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "POKE", "scope": "external" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "POKE_KEEPER", "effects": [["emit", "POKE", {}]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }, { "name": "pokes", "type": "number", "default": 0 }] },
          "traits": [{ "name": "Keeper", "linkedEntity": "Job",
              "listens": [
                  { "event": "POKE", "triggers": "POKED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } },
                  { "event": "HOPPED", "triggers": "HOPPED", "source": { "kind": "orbital", "orbital": "Side", "trait": "Hop" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "reading" }, { "name": "done" }, { "name": "failed" }], "transitions": [
                  { "from": "idle", "to": "waiting", "event": "KICK", "effects": [["os/wait", 7, { "key": "kw", "emit": { "success": "KW", "failure": "KF" } }]] },
                  { "from": "waiting", "to": "reading", "event": "KW", "effects": [["set", "@entity.n", 5], ["fetch", "Ticket", { "id": "t1", "emit": { "success": "KREAD", "failure": "KUNREAD" } }]] },
                  { "from": "reading", "to": "done", "event": "KREAD", "effects": [["set", "@entity.n", ["+", 1, "x"]]] },
                  { "from": "reading", "to": "done", "event": "KUNREAD" },
                  failed("waiting"), failed("reading"), failed("done"),
                  poked("waiting"), poked("reading"), poked("done"), poked("failed"),
                  hopped("waiting"), hopped("reading")] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Keeper" }] }] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "emits": [{ "event": "HOP", "scope": "external", "payloadSchema": key }],
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": read },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

/// `Keeper`'s `KICK` driven by a host's thread as the program's own work, then its keyed ask answered: its answer runs as
/// the program's mailbox message, whose route parks on its store read.
fn kick_and_answer(served: &Served) {
    {
        let scope = served.sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&|r| served.answer.answer(&orbital_core_runtime::kernel::Answering::outside(), r), request);
        let started = served.kernel.program_turn().start_dispatch("Keeper", None, "KICK", Value::Null, None, None).expect("KICK started");
        drive_blocking(&served.kernel, started, &ask).expect("KICK ran to its end");
    }
    let (key, site) = served.asked.lock().unwrap().first().cloned().expect("KICK deferred its ask");
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
    until("the answer's route is parked on its store read, holding the program", || {
        table(&served.kernel, "parkedCalls") == 1 && table(&served.kernel, "ownersHeldByParks") == 1 && served.asked.lock().unwrap().len() == 2
    });
}

/// Complete the driver's asks, each once, from the second the host was given, until `done`.
fn complete_driver_asks(served: &Served, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    let mut completed = 1;
    while !done() {
        let fresh: Vec<(String, CallSite)> = served.asked.lock().unwrap()[completed..].to_vec();
        for (key, site) in fresh {
            let sink = Arc::clone(&served.sink);
            std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
            completed += 1;
        }
        assert!(Instant::now() < deadline, "never reached: {what}; tables still hold {:?}, reports {:?}", left_over(&served.kernel), served.reports.lock().unwrap().iter().map(|(event, result)| (event.clone(), result.as_ref().err().cloned())).collect::<Vec<_>>());
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn keeper(served: &Served) -> (String, serde_json::Value, serde_json::Value) {
    let snapshot = served.kernel.program_turn().snapshot_trait("Keeper", None);
    let entity = serde_json::to_value(&snapshot.entity).unwrap();
    (snapshot.state, entity["n"].clone(), entity["pokes"].clone())
}

// P-058 L3, control: an answer's route that parks on its store read and whose success step throws is undone and routed
// to its failure route, as the route driven whole is (G-STD-360): `n`, written by the step, is back to what it was.
#[test]
fn a_parked_answers_route_whose_success_step_throws_is_undone_and_takes_its_failure_route() {
    let served = served_for(route_program());
    // `KICK` writes no field: the instance's frame before the route is its frame now (its fields read their defaults).
    let (_, n, pokes) = keeper(&served);
    kick_and_answer(&served);
    assert_eq!(table(&served.kernel, "parksOnStoreCalls"), 1, "the answer's route did not park on its store read");
    complete_driver_asks(&served, "the route ended", || report_of(&served, "KF").is_some());
    assert!(report_of(&served, "KF").unwrap().is_ok(), "the failure route failed: {:?}", report_of(&served, "KF"));
    assert_eq!(keeper(&served), ("failed".to_string(), n, pokes), "the failed success step was not undone");
    nothing_left(&served.kernel, "the route ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L3 (coordinator ruling 2026-12-01, replacing the version-check test that let a call step the parked instance):
// a route parked on its store read holds its site instance, as a parked called unit holds its own. A viewer's call to
// that instance waits for the route's rest; the route's failed success step is undone and its failure route runs as
// unparked, nothing superseded; then the call runs.
#[test]
fn a_call_to_the_instance_a_parked_answers_route_holds_waits_for_the_routes_rest() {
    let served = served_for(route_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let (_, n, _) = keeper(&served);
    kick_and_answer(&served);
    poke_waits_for_the_route(&served, &schedule);
    assert!(report_of(&served, "KF").unwrap().is_ok(), "the failure route failed: {:?}", report_of(&served, "KF"));
    let (state, after, pokes) = keeper(&served);
    assert_eq!((state.as_str(), after), ("failed", n), "the route did not end as unparked: undone, then its failure route");
    assert_eq!(pokes, json!(1), "the waiting call did not run after the route");
    nothing_left(&served.kernel, "the route and the call ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

/// A viewer's poke of `Keeper`, sent while its answer's route is parked: it waits for the route's rest and runs after
/// the route has ended, which the driver's answers let it do.
fn poke_waits_for_the_route(served: &Served, schedule: &Schedule) {
    let poke = begin_call(&served.kernel, "poker", "POKE_KEEPER", json!({}));
    until("the viewer's dispatch is parked on its call to the route's instance", || table(&served.kernel, "parkedOwnerCalls") == 1);
    assert_eq!(calls_to(schedule, "program:message:call:Keeper:POKED"), 0, "a call to the instance the parked route holds ran: {:?}", schedule.passed());
    assert_eq!(keeper(served).2, serde_json::Value::Null, "the parked route's instance was stepped by the call");
    complete_driver_asks(served, "the route ended", || report_of(served, "KF").is_some() || report_of(served, "KW").is_some());
    ended(&poke, "the viewer's call to the route's instance");
    let passed = schedule.passed();
    let called = passed.iter().position(|p| p == "program:message:call:Keeper:POKED").expect("the call ran");
    let resumed = passed.iter().rposition(|p| p.starts_with("program:message:continue:completion:Keeper:")).expect("the route resumed as the program's message");
    assert!(resumed < called, "the call ran before the route's rest: {passed:?}");
}

/// [`route_program`] with `KW`'s store read keyed by the instance's `tag` (`t1`), which a poke moves to `t2`.
fn drifting_route_program() -> OrbitalSchema {
    let poked = |state: &str| json!({ "from": state, "to": state, "event": "POKED", "effects": [["set", "@entity.pokes", ["+", "@entity.pokes", 1]], ["set", "@entity.tag", "t2"]] });
    let failed = |state: &str| json!({ "from": state, "to": "failed", "event": "KF" });
    from_json_value(&json!({ "name": "parked-routes-drifting", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "POKE", "scope": "external" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "POKE_KEEPER", "effects": [["emit", "POKE", {}]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }, { "name": "pokes", "type": "number", "default": 0 }, { "name": "tag", "type": "string", "default": "t1" }] },
          "traits": [{ "name": "Keeper", "linkedEntity": "Job",
              "listens": [{ "event": "POKE", "triggers": "POKED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "reading" }, { "name": "done" }, { "name": "failed" }], "transitions": [
                  { "from": "idle", "to": "waiting", "event": "KICK", "effects": [["os/wait", 7, { "key": "kw", "emit": { "success": "KW", "failure": "KF" } }]] },
                  { "from": "waiting", "to": "reading", "event": "KW", "effects": [["set", "@entity.n", 5], ["fetch", "Ticket", { "id": "@entity.tag", "emit": { "success": "KREAD", "failure": "KUNREAD" } }]] },
                  { "from": "reading", "to": "done", "event": "KREAD", "effects": [["set", "@entity.n", ["+", 1, "x"]]] },
                  { "from": "reading", "to": "done", "event": "KUNREAD" },
                  failed("waiting"), failed("reading"), failed("done"),
                  poked("waiting"), poked("reading"), poked("done"), poked("failed")] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Keeper" }] }] },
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

// P-058 L3 (coordinator ruling 2026-12-01): the replay of a parked route's step reads its instance as it is at the
// resume, so a call that moved the field the step's store read is keyed by would make the replay ask for another row
// than the one answered (a resume error, neither route). The route's park holds its instance: the call waits, the route
// ends on the route it takes unparked (its success step throws: its failure route), and then the call runs.
#[test]
fn a_parked_answers_route_whose_instance_a_call_would_move_ends_on_its_route_and_then_the_call_runs() {
    let served = served_for(drifting_route_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    kick_and_answer(&served);
    poke_waits_for_the_route(&served, &schedule);
    assert!(report_of(&served, "KW").is_none(), "the parked route's replay diverged: {:?}", report_of(&served, "KW"));
    assert!(report_of(&served, "KF").is_some_and(|result| result.is_ok()), "the route did not end on its failure route: {:?}", report_of(&served, "KF"));
    let snapshot = served.kernel.program_turn().snapshot_trait("Keeper", None);
    let entity = serde_json::to_value(&snapshot.entity).unwrap();
    assert_eq!((snapshot.state.as_str(), entity["pokes"].clone(), entity["tag"].clone()), ("failed", json!(1), json!("t2")), "the call did not run after the route");
    nothing_left(&served.kernel, "the route and the call ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L3, cycle 4 through a route: an answer's route parked on its store read holds its site instance, and the frame
// of that very store call reaches the instance (the driver's `HOP` to a row of its frame tells `Keeper`). No park breaks
// the wait, so the frame's step is refused naming the store edge; that named end of the route's call reaches its failure
// route with the refusal (EXEC-STEP-7 amended 2026-12-01).
#[test]
fn a_store_call_that_reaches_the_instance_its_parked_route_holds_is_refused_naming_the_store_edge() {
    let served = served_for(routes(true));
    // One picking thread: the frame's pass runs only once the route's turn has ended, parked.
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    {
        let scope = served.sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&|r| served.answer.answer(&orbital_core_runtime::kernel::Answering::outside(), r), request);
        let started = served.kernel.program_turn().start_dispatch("Keeper", None, "KICK", Value::Null, None, None).expect("KICK started");
        drive_blocking(&served.kernel, started, &ask).expect("KICK ran to its end");
    }
    let (key, site) = served.asked.lock().unwrap().first().cloned().expect("KICK deferred its ask");
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
    complete_driver_asks(&served, "the route ended and its frame's ask with it", || report_of(&served, "KF").is_some() && left_over(&served.kernel).is_empty());
    assert!(report_of(&served, "KF").unwrap().is_ok(), "the failure route failed: {:?}", report_of(&served, "KF"));
    let payloads = served.payloads.lock().unwrap().clone();
    let error = payloads.iter().find(|(event, _)| event == "KF").and_then(|(_, payload)| payload["error"].as_str().map(str::to_string)).unwrap_or_else(|| panic!("the failure route carries no error: {payloads:?}"));
    assert!(error.contains("store ask") && error.contains("Keeper"), "the refusal does not name the store edge: {error}");
    assert_eq!(keeper(&served).0, "failed", "the refused route did not end on its failure route");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L5: a store driver's pass is the program's own work. Its frame's message calls the owner of the program state
// its work reaches, parks on that call holding only its frame, and steps only the frame's own rows in its turn.

/// A viewer's `View` sends `PEEK` to the program's singleton `Peeker`, which reads the `Rows`-stored `Ticket` t1. The
/// `Rows` driver's read sends `HOP` to the keyed `Hop` row of its own frame, which tells the program's singleton `Audit`
/// (`HOPPED`); `Audit` reads the `Plain`-stored `Card` c1 and then counts a hop. Both drivers answer once their keyed
/// `os/wait` completes. `peeker_hears_hops`: `Peeker` hears `HOPPED` too, so the frame its parked unit waits on reaches it.
fn audited_program(peeker_hears_hops: bool) -> OrbitalSchema {
    let outcome = json!([{ "name": "outcome", "type": "string" }]);
    let key = json!([{ "name": "key", "type": "string" }]);
    let mut peeker_listens = vec![json!({ "event": "PEEK", "triggers": "PEEK", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } })];
    if peeker_hears_hops {
        peeker_listens.push(json!({ "event": "HOPPED", "triggers": "HOPPED", "source": { "kind": "orbital", "orbital": "Side", "trait": "Hop" } }));
    }
    let driver = |name: &str, entity: &str, read: serde_json::Value, row: &str| json!({ "name": name,
        "entity": { "name": entity, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": format!("{name}Driver"), "linkedEntity": entity,
            "emits": [{ "event": "HOP", "scope": "external", "payloadSchema": key }],
            "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                "transitions": [
                    { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": read },
                    { "from": "ready", "to": "ready", "event": "WAITED",
                      "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": row, "title": "from the driver" } }]] },
                    { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                      "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
        "pages": [{ "name": name, "path": "", "protocol": "boot", "traits": [{ "ref": format!("{name}Driver") }] }] });
    let wait = json!(["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]);
    from_json_value(&json!({ "name": "frame-calls", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Cards",
          "entity": { "name": "Card", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Plain",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string", "default": "" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "PEEK", "scope": "external" }],
              "listens": [{ "event": "PEEKED", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Peeker" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ASKPEEK", "effects": [["emit", "PEEK", {}]] },
                  { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.outcome"]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Peeker", "linkedEntity": "Job",
              "emits": [{ "event": "PEEKED", "scope": "external", "payloadSchema": outcome }],
              "listens": peeker_listens,
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "PEEK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "PEEKED", { "outcome": "seen" }]] },
                  { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "PEEKED", { "outcome": ["str/concat", "unseen: ", "@payload.error"] }]] },
                  { "from": "idle", "to": "idle", "event": "HOPPED" }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Peeker" }] }] },
        { "name": "Ledger",
          "entity": { "name": "Tally", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "hops", "type": "number", "default": 0 }] },
          "traits": [{ "name": "Audit", "linkedEntity": "Tally",
              "listens": [{ "event": "HOPPED", "triggers": "HOPPED", "source": { "kind": "orbital", "orbital": "Side", "trait": "Hop" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "HOPPED", "effects": [["fetch", "Card", { "id": "c1", "emit": { "success": "TALLIED", "failure": "TALLIED" } }]] },
                  { "from": "idle", "to": "idle", "event": "TALLIED", "effects": [["set", "@entity.hops", ["+", "@entity.hops", 1]]] }] } }],
          "pages": [{ "name": "Ledger", "path": "", "protocol": "boot", "traits": [{ "ref": "Audit" }] }] },
        { "name": "Side",
          "entity": { "name": "Hopper", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Hop", "linkedEntity": "Hopper",
              "emits": [{ "event": "HOPPED", "scope": "external" }],
              "listens": [{ "event": "HOP", "triggers": "HOP", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Rows", "trait": "RowsDriver" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "HOP", "effects": [["emit", "HOPPED", {}]] }] } }],
          "pages": [{ "name": "Side", "path": "", "protocol": "boot", "traits": [{ "ref": "Hop" }] }] },
        driver("Rows", "Mirror", json!([["emit", "HOP", { "key": "@payload.key" }], wait.clone()]), "t1"),
        driver("Plain", "PlainMirror", json!([wait]), "c1")
    ] }))
    .unwrap()
}

fn hops(kernel: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Audit", None).entity).unwrap()["hops"].clone()
}

/// One picking thread runs every mailbox, left to run freely: its points record the order.
fn picking(served: &Served) -> Arc<Schedule> {
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    schedule
}

/// The peek `begun`, once every driver ask was completed as it came.
fn peek_ended(served: &Served, begun: Receiver<Begun>) -> Result<DispatchOutcomes, String> {
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None]);
    complete_asks_until(served, "the peek ended", || collect(std::slice::from_ref(&begun), &results));
    let (sent, outcomes) = results.into_inner().unwrap().remove(0).expect("the peek ended");
    assert!(sent);
    outcomes
}

// P-058 L5, the earlier implementer's deadlock made a scenario (decided by the schedule: every mailbox on one picking
// thread). A viewer's call to the program's singleton `Peeker` parks on its store read; its driver's pass reaches the
// program's `Audit`, which reads a store in turn. The frame's message calls the program for it and parks, so the
// program's mailbox runs the call; nothing steps the program's state in place, and the peek completes with `Audit`
// having counted the hop once. Control: the frame's own `Hop` row steps in the frame's turn, never called.
#[test]
fn a_store_call_whose_work_reaches_the_program_calls_it_and_the_viewers_call_completes() {
    let served = served_for(audited_program(false));
    let schedule = picking(&served);
    let owner_parks = table(&served.kernel, "parksOnOwnerCalls");
    let outcomes = peek_ended(&served, begin_call(&served.kernel, "audit-a", "ASKPEEK", json!({}))).unwrap_or_else(|error| panic!("the peek failed: {error}"));
    assert_eq!(peeked(&outcomes), Some("seen".to_string()));
    assert_eq!(hops(&served.kernel), json!(1), "the driver's work did not reach the program's Audit once");
    assert!(table(&served.kernel, "parksOnOwnerCalls") >= owner_parks + 2, "the frame's message did not park on its call to the program");
    assert!(schedule.passed().iter().any(|p| p == "program:message:call:Audit:HOPPED"), "the frame did not call the program: {:?}", schedule.passed());
    assert!(!schedule.passed().iter().any(|p| p.ends_with(":message:call:Hop:HOP")), "the frame's own row was called, not stepped in its turn");
    nothing_left(&served.kernel, "the peek ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L5, failure twin: the driver crashes in the pass whose work would call the program. The viewer's peek ends with
// the crash, as waiting in place does; the program's `Audit` was never reached, and nothing is left, the frame's mailbox
// included.
#[test]
fn a_store_driver_that_crashes_in_a_pass_that_would_call_the_program_fails_the_peek_and_leaves_nothing() {
    let served = served_for(audited_program(false));
    served.crash.store(true, Ordering::SeqCst);
    let peek = begin_call(&served.kernel, "crash-audit", "ASKPEEK", json!({}));
    until("the driver is inside its ask", || served.asked.lock().unwrap().len() == 1);
    served.crash_gate.open();
    let (sent, result) = peek.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the caller heard nothing within {BOUND:?} of its driver crashing"));
    assert!(sent);
    assert!(
        result.as_ref().is_err_and(|error| error.contains("crashed")) || result.as_ref().is_ok_and(|outcomes| peeked(outcomes).is_some_and(|outcome| outcome.contains("crashed"))),
        "{result:?}"
    );
    nothing_left(&served.kernel, "the driver crashed");
    assert_eq!(hops(&served.kernel), serde_json::Value::Null, "the crashed pass reached the program");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L5, failure twin: the asker's session ends while the store call is parked on its call to the program (held there
// by `Audit`'s own store read). The asker's waiter hears the error at once; the store call is the program's work, not the
// session's, so it is not dropped: once the drivers answer, `Audit` counts the hop, the store call's pass ends and its
// call with it, and nothing is left.
#[test]
fn a_frame_parked_on_its_call_to_the_program_outlives_its_askers_session() {
    let served = served_for(audited_program(false));
    let peek = begin_call(&served.kernel, "ending-audit", "ASKPEEK", json!({}));
    until("the frame is parked on its call and Audit on its own store read", || {
        served.asked.lock().unwrap().len() == 2 && served.kernel.recent_parks().iter().any(|(_, what)| what.starts_with("store-call:") && what.ends_with(":Audit:HOPPED"))
    });
    served.kernel.free_session("ending-audit");
    let (sent, result) = peek.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the caller's waiter heard nothing within {BOUND:?} of its session's end"));
    assert!(sent);
    assert!(result.is_err(), "a dispatch whose session ended while it was parked answered {result:?}");
    complete_asks_until(&served, "the parked frame went on and ended", || hops(&served.kernel) == json!(1) && left_over(&served.kernel).is_empty());
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// G-ORBITAL-CORE-339 (one process per owner): a store call's step into program state is a message to the Program through
// its one mailbox, so it waits behind a Program message that is held on its own store read; the store call's own I/O is its
// own process's and does not queue there (the driver's ask is in flight beside the held Program message). Pinned by the
// call's name in the schedule, with no kind branch: the step ends only once the held message's read is answered.
#[test]
fn a_store_calls_program_step_waits_behind_a_held_program_message_while_its_own_io_does_not() {
    let served = served_for(audited_program(false));
    let peek = begin_call(&served.kernel, "held-audit", "ASKPEEK", json!({}));
    until("the store call is parked on its call to the program and Audit on its own store read", || {
        served.asked.lock().unwrap().len() == 2 && served.kernel.recent_parks().iter().any(|(_, what)| what.starts_with("store-call:") && what.ends_with(":Audit:HOPPED"))
    });
    assert_eq!(hops(&served.kernel), serde_json::Value::Null, "the store call's step ran in place as the program while its message was held");
    assert_eq!(served.asked.lock().unwrap().len(), 2, "the store call's own I/O queued behind the program's held message");
    let outcomes = peek_ended(&served, peek).unwrap_or_else(|error| panic!("the peek failed: {error}"));
    assert_eq!(peeked(&outcomes), Some("seen".to_string()));
    assert_eq!(hops(&served.kernel), json!(1));
    nothing_left(&served.kernel, "the held step ran");
}

// P-058 L5, failure twin: the program is registered again while a frame is parked on its call to the program. The peek
// still ends, with the reply or a failure, never a hang, and nothing is left.
#[test]
fn a_frame_parked_on_its_call_to_the_program_while_the_driver_is_registered_again_still_ends() {
    let served = served_for(audited_program(false));
    let peek = begin_call(&served.kernel, "reloaded-audit", "ASKPEEK", json!({}));
    until("the frame is parked on its call and Audit on its own store read", || {
        served.asked.lock().unwrap().len() == 2 && served.kernel.recent_parks().iter().any(|(_, what)| what.starts_with("store-call:") && what.ends_with(":Audit:HOPPED"))
    });
    served.kernel.reregister_schema(audited_program(false)).expect("the program registered again");
    let _ = peek_ended(&served, peek);
    nothing_left(&served.kernel, "the peek ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

// P-058 L5, cycle 4 through a frame onto the program: `Peeker`'s called unit is parked on its store read, holding its
// instance, and that read's frame reaches `Peeker` (`HOPPED`). No park breaks the wait, so the frame's step is refused
// naming the store edge, and the caller hears the refusal.
#[test]
fn a_store_call_that_reaches_the_program_instance_its_parked_caller_holds_is_refused_naming_the_store_edge() {
    let served = served_for(audited_program(true));
    let _schedule = picking(&served);
    let result = peek_ended(&served, begin_call(&served.kernel, "cycle-audit", "ASKPEEK", json!({})));
    let error = result.expect_err("the store call reaching its waiter's instance was not refused");
    assert!(error.contains("store ask") && error.contains("Peeker"), "the refusal does not name the store edge: {error}");
    complete_asks_until(&served, "the refused frame's asks ended", || left_over(&served.kernel).is_empty());
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}

/// `event` to `Line` on the keyed row `row`, begun on a host's thread of its own with no viewer and addressed to that row
/// (a hosted app's keyed `program/dispatch { guest, entityId }`, as the shell hands it to the kernel).
fn begin_on_row(kernel: &Arc<RuntimeKernel>, row: &str, event: &'static str) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, row) = (Arc::clone(kernel), row.to_string());
    std::thread::spawn(move || {
        let target = row.clone();
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = orbital_core_runtime::kernel::viewer_dispatch::event_start("Line".to_string(), Some(target.clone()), event.to_string(), payload(json!({ "key": target })), None, None, None);
        let begun = match kernel.program_turn().send_program_dispatch(ViewerDispatch::new(None, None, start).addressed_to("Line", &row)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

/// `event` to `Line` on `row` driven to its end by a host's thread in place, never as a message.
fn row_in_place(served: &Served, row: &str, event: &'static str) -> DispatchOutcomes {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer, row) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), row.to_string());
    std::thread::spawn(move || {
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
        let result = kernel.program_turn().start_dispatch("Line", Some(&row), event, payload(json!({ "key": row })), None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
        drop(scope);
        let _ = tx.send(result.map_err(|e| e.to_string()));
    });
    let waited: Mutex<Option<Result<DispatchOutcomes, String>>> = Mutex::new(None);
    complete_asks_until(served, "the dispatch waited out in place ended", || {
        let mut waited = waited.lock().unwrap();
        if waited.is_none() {
            *waited = rx.try_recv().ok();
        }
        waited.is_some()
    });
    waited.into_inner().unwrap().unwrap().expect("the dispatch waited out in place succeeded")
}

// P-058 L8b: a dispatch a host's thread addresses to a keyed row (a hosted app's `program/dispatch { guest, entityId }`)
// is a message to that row's owner, never to the program's mailbox. Parked on its store read it holds its own row
// only: a dispatch to another row on the same row kernel ends meanwhile, while one to the parked row itself waits for
// the parked one's rest (one instance's steps stay in order, EXEC-CONC-9). No host's thread enters an owner or steps
// one in place, and each ends as the same dispatch driven in place.
#[test]
fn a_keyed_dispatch_from_a_hosts_thread_runs_on_its_rows_owner_and_another_rows_dispatch_ends_while_it_is_parked() {
    let served = served_for(owner_store_program());
    ended(&begin_call(&served.kernel, "warm-k", "HIT", json!({})), "the warm-up");
    let row_place = served.kernel.place_of_site("Line", "y");
    let z = row_on(&served.kernel, row_place, "z", &["y"]);
    let read = begin_on_row(&served.kernel, "y", "POKE_READ");
    until("the row's dispatch is parked on its store read and holds its row only", || {
        table(&served.kernel, "parkedCalls") == 1 && table(&served.kernel, "rowInstancesHeldByParks") == 1 && served.asked.lock().unwrap().len() == 1
    });
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0, "the keyed dispatch's park holds a whole owner");
    let same = begin_on_row(&served.kernel, "y", "TOUCH");
    let other = ended(&begin_on_row(&served.kernel, &z, "TOUCH"), "the dispatch to another row while the first is parked");
    assert_eq!(line_state(&served.kernel, &z), "touched");
    assert!(same.try_recv().is_err(), "the dispatch to the parked row ran ahead of the parked one's rest");
    assert_eq!(table(&served.kernel, "parkedCalls"), 1, "the parked dispatch ran before its reply landed");
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None, None]);
    let pending = [read, same];
    complete_asks_until(&served, "the parked dispatch and the one behind it ended", || collect(&pending, &results));
    let mut results = results.into_inner().unwrap().into_iter().map(|begun| begun.expect("ended"));
    let (sent_read, parked) = results.next().unwrap();
    let (sent_same, behind) = results.next().unwrap();
    assert!(sent_read && sent_same, "a keyed dispatch was answered back to run in place");
    let (parked, behind) = (parked.expect("the parked dispatch succeeded"), behind.expect("the dispatch behind it succeeded"));
    assert_eq!(line_state(&served.kernel, "y"), "read", "the parked row's own dispatch did not wait for its rest");
    nothing_left(&served.kernel, "the keyed dispatches ended");
    assert_eq!(table(&served.kernel, "rowInstancesHeldByParks"), 0);
    let read_in_place = row_in_place(&served, "w", "POKE_READ");
    let touch_in_place = row_in_place(&served, "w", "TOUCH");
    let other_in_place = row_in_place(&served, "v", "TOUCH");
    assert_eq!(
        vec![steps_of(&parked), steps_of(&behind), steps_of(&other)],
        vec![steps_of(&read_in_place), steps_of(&touch_in_place), steps_of(&other_in_place)],
        "the row's messages differ from the same dispatches driven in place"
    );
}

// A host's answerer for an UNKEYED ask that itself dispatches to the very trait and session that is waiting on the ask
// before it answers, and waits for that dispatch. The asking process admits that thread's dispatch beside the parked turn,
// as it admits a call (P-058 W19b, EXEC-CONC-1): it runs as a message, never in place, and the answer then lands. Any
// other thread's request queues behind the turn (see the control below). The deadline makes a hang fail.
#[test]
fn a_hosts_answerer_that_dispatches_to_the_trait_waiting_on_its_unkeyed_ask_before_answering_runs_it_beside_the_parked_turn() {
    const DEADLINE: Duration = Duration::from_secs(10);
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(store_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let program = Arc::downgrade(&kernel);
    let dispatched: Arc<Mutex<Vec<Result<(), String>>>> = Arc::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let dispatched = Arc::clone(&dispatched);
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::CallService { key: None, .. } => {
                if let Some(kernel) = program.upgrade() {
                    let turn = kernel.host_turn(Some("dl")).answering(ask);
                    let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = orbital_core_runtime::kernel::viewer_dispatch::event_start("Outer".to_string(), None, "TOUCH".to_string(), Value::Null, None, None, None);
                    let ran = match turn.send_viewer_dispatch(ViewerDispatch::new(Some("dl".to_string()), None, start)) {
                        Ok(reply) => reply.wait().map(|_| ()).map_err(|error| error.to_string()),
                        Err(_) => Err("answered back to run in place".to_string()),
                    };
                    dispatched.lock().unwrap().push(ran);
                }
                IoAnswer::Service(Ok(Value::Null))
            }
            _ => IoAnswer::Service(Ok(Value::Null)),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    let ask = begin(&kernel, "dl", "Outer", "ASK");
    let ended = ask.recv_timeout(DEADLINE + Duration::from_secs(2));
    assert!(ended.is_ok(), "the parked ask and the answerer's own dispatch to the same trait waited on each other: deadlock");
    let dispatched = dispatched.lock().unwrap().clone();
    assert_eq!(dispatched, vec![Ok(())], "the answerer's dispatch to the waiting trait did not run beside the parked turn");
}

// Control: a request from another thread while the ask is open is a message to a busy process: it queues, and runs after
// the ask ended, whatever the host's answerer does meanwhile.
#[test]
fn a_request_from_another_thread_during_an_unkeyed_ask_queues_and_runs_after_it() {
    const DEADLINE: Duration = Duration::from_secs(10);
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(store_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let program = Arc::downgrade(&kernel);
    let queued: Arc<Mutex<Option<Receiver<Begun>>>> = Arc::default();
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let (queued, order) = (Arc::clone(&queued), Arc::clone(&order));
        crate::support::answers(move |_: &_, request: &IoRequest| match request {
            IoRequest::CallService { key: None, .. } => {
                if let Some(kernel) = program.upgrade() {
                    *queued.lock().unwrap() = Some(begin(&kernel, "dl", "Outer", "TOUCH"));
                    std::thread::sleep(Duration::from_millis(300));
                    order.lock().unwrap().push("answered");
                }
                IoAnswer::Service(Ok(Value::Null))
            }
            _ => IoAnswer::Service(Ok(Value::Null)),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    let ask = begin(&kernel, "dl", "Outer", "ASK");
    assert!(ask.recv_timeout(DEADLINE).is_ok(), "the ask did not end");
    order.lock().unwrap().push("ask ended");
    let touch = queued.lock().unwrap().take().expect("the answerer sent no request");
    let (sent, result) = touch.recv_timeout(DEADLINE).expect("the queued request never ran");
    assert!(sent && result.is_ok(), "the queued request was refused or answered back (sent: {sent})");
    assert_eq!(*order.lock().unwrap(), vec!["answered", "ask ended"]);
}

// EXEC-CONC-9a: a viewer's turn that calls a row's owner parks on the reply; no scheduler thread blocks for it.
#[test]
fn a_call_to_another_owner_parks_the_calling_turn() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    let (parks, blocked) = (table(&served.kernel, "parksOnOwnerCalls"), table(&served.kernel, "blockedInPlaceWaits"));
    let call = begin_call(&served.kernel, "parking-call", "GATE", json!({ "key": "kp" }));
    until("the caller parked while its callee is held", || table(&served.kernel, "parkedOwnerCalls") == 1 && served.held.load(Ordering::SeqCst) == 1);
    assert_eq!(table(&served.kernel, "parksOnOwnerCalls"), parks + 1);
    served.hold.open();
    ended(&call, "the parked call");
    assert_eq!(table(&served.kernel, "blockedInPlaceWaits"), blocked, "a scheduler thread blocked for the call's reply");
    no_call_left(&served.kernel, "the parked call ended");
}

#[test]
fn control_a_dispatch_that_calls_no_owner_parks_on_none() {
    let served = call_served();
    let parks = table(&served.kernel, "parksOnOwnerCalls");
    ended(&begin_call(&served.kernel, "no-call", "READ", json!({})), "the read");
    assert_eq!(table(&served.kernel, "parksOnOwnerCalls"), parks);
}

// EXEC-CONC-9a, pillar 1: a list that mixes another owner's commands with the asker's own parks the asker, and each own
// command runs on a turn of the asker.
mod own_legs {
    use super::*;
    use crate::support::client::Client;
    use orbital_core_runtime::kernel::viewer_dispatch::{DispatchStart, PostTo};

    /// A deadline no run of these tests reaches.
    const FAR: f64 = 4_000_000_000_000.0;

    fn walking_guest() -> serde_json::Value {
        json!({ "name": "walking", "typeContractVersion": 1, "orbitals": [{ "name": "Back",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Walker", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "WALK" }] } }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Walker" }] }] }] })
    }

    struct Opened {
        kernel: Arc<RuntimeKernel>,
        guest: Arc<RuntimeKernel>,
        handle: String,
        _sink: Arc<KernelCompletionSink>,
        _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
    }

    fn entity(kernel: &RuntimeKernel) -> serde_json::Value {
        serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap()
    }

    /// A served opener with a host-less guest open; its `SUBMIT` runs `@payload.cmds` as one `clock/submit`.
    fn opened() -> Opened {
        let program: OrbitalSchema = from_json_value(&json!({
            "name": "Opener", "typeContractVersion": 1,
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "clock": [{ "target": "deadline", "kinds": ["arm"] }] },
            "orbitals": [{ "name": "Main",
                "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Run",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                        { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                        { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["clock/submit", "@payload.cmds", { "emit": { "success": "ANSWERED", "failure": "REFUSED" } }]] },
                        { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] },
                        { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                        { "from": "idle", "to": "idle", "event": "NOOP" }] } }] }]
        }))
        .unwrap();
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
        let answer: Arc<dyn CompletionAnswerer> = native;
        let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
        handles.completions.set_sink(sink.clone());
        let _ = kernel.start_owners();
        let open: Value = from_json_value(&json!({ "program": walking_guest() })).unwrap();
        crate::support::door::run(&kernel.program_turn(), "Opener", None, "OPEN", open).unwrap();
        let handle = entity(&kernel)["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {}", entity(&kernel))).to_string();
        let guest = kernel.guest_kernel(&handle).expect("the guest is open");
        Opened { kernel, guest, handle, _sink: sink, _handles: handles }
    }

    fn arm(key: &str, trait_name: &str, event: &str, guest: Option<&str>) -> serde_json::Value {
        let mut arm = json!({ "key": key, "at": FAR, "trait": trait_name, "event": event });
        if let Some(guest) = guest {
            arm["guest"] = json!(guest);
        }
        json!({ "arm": arm })
    }

    /// `SUBMIT` of `cmds` as a message of the opener's program mailbox; the receiver hears how it ended.
    fn submitted(kernel: &Arc<RuntimeKernel>, cmds: serde_json::Value) -> Receiver<Result<(), String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let kernel = Arc::clone(kernel);
        let payload: Value = from_json_value(&json!({ "cmds": cmds })).unwrap();
        std::thread::spawn(move || {
            let start: DispatchStart = orbital_core_runtime::kernel::viewer_dispatch::event_start("Opener".to_string(), None, "SUBMIT".to_string(), payload, None, None, None);
            let _ = tx.send(kernel.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string()));
        });
        rx
    }

    fn follow(kernel: &RuntimeKernel) -> Arc<Schedule> {
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(schedule.clone(), "opener");
        schedule
    }

    fn parks(kernel: &RuntimeKernel) -> u64 {
        let tables = value_to_json(&kernel.tables_fact());
        tables.as_array().unwrap().iter().find(|t| t["table"] == "parksOnHostAsks").map_or(0, |t| t["entries"].as_f64().unwrap() as u64)
    }

    fn answered_both(kernel: &RuntimeKernel) {
        let entity = entity(kernel);
        assert!(entity["refused"].is_null(), "{entity}");
        assert!(entity["got"]["failed"].is_null(), "{entity}");
        assert_eq!(entity["got"]["answers"].as_array().map(Vec::len), Some(2), "{entity}");
    }

    #[test]
    fn an_own_clock_command_after_a_guest_one_runs_on_the_askers_turn() {
        let opened = opened();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        opened.guest.post_host_run(None, false, Box::new(move |_| {
            let _ = entered_tx.send(());
            let _ = released.recv_timeout(BOUND);
        }));
        entered.recv_timeout(BOUND).expect("the holding message never ran");
        let schedule = follow(&opened.kernel);
        let queued = opened.guest.queued_program_messages();
        let ended = submitted(&opened.kernel, json!([arm("theirs", "Walker", "WALK", Some(&opened.handle)), arm("own", "Opener", "NOOP", None)]));
        until("the guest's command waits in the guest's mailbox", || opened.guest.queued_program_messages() > queued);
        assert!(opened.kernel.next_deadline_in_ms().is_none(), "the asker's arm ran before the guest answered");
        assert!(ended.try_recv().is_err(), "the list ended while the guest was held");
        release.send(()).expect("the guest is still held");
        ended.recv_timeout(BOUND).expect("the parked asker resumed").expect("the submit ended");
        answered_both(&opened.kernel);
        assert!(opened.kernel.next_deadline_in_ms().is_some(), "the asker's arm never ran");
        until("the asker's resume is recorded", || schedule.recorded().iter().any(|e| e.message() == RecordedMessage::Continue));
        let ran = schedule.recorded();
        let asked = ran.iter().position(|e| e.message() == RecordedMessage::Dispatch).unwrap_or_else(|| panic!("the asking turn: {ran:?}"));
        let resumed = ran.iter().position(|e| e.message() == RecordedMessage::Continue).unwrap_or_else(|| panic!("the resume: {ran:?}"));
        assert!(asked < resumed, "{ran:?}");
        assert_eq!(ran[resumed].process, ran[asked].process, "the asker resumes on its own process: {ran:?}");
    }

    #[test]
    fn control_a_list_of_only_own_commands_answers_in_place() {
        let opened = opened();
        let schedule = follow(&opened.kernel);
        let resumes = || schedule.recorded().iter().filter(|e| e.message() == RecordedMessage::Continue).count();
        let submit = |cmds: serde_json::Value| {
            let (parked, resumed) = (parks(&opened.kernel), resumes());
            submitted(&opened.kernel, cmds).recv_timeout(BOUND).expect("the submit ended").expect("the submit succeeded");
            until("the resume of every park is recorded", || (resumes() - resumed) as u64 >= parks(&opened.kernel) - parked);
            (parks(&opened.kernel) - parked, resumes() - resumed)
        };
        // The dispatch parks on the asker's own row write, which an empty list does too.
        let empty = submit(json!([]));
        let own = submit(json!([arm("first", "Opener", "NOOP", None), arm("second", "Opener", "NOOP", None)]));
        answered_both(&opened.kernel);
        assert_eq!(own, empty, "a list of own commands parked its asker (parks, resumes)");
    }

    #[test]
    fn two_self_steps_in_one_list_each_run_and_answer_in_order() {
        let program: OrbitalSchema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "dispatchKernel": { "trait": "K", "mount": ["K"] },
            "orbitals": [{ "name": "Main",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "last", "type": "string" }] },
                "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
                "traits": [
                    { "name": "Ui", "linkedEntity": "Cell", "dispatch": "client", "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "bumped" }],
                        "events": [{ "key": "BUMP", "name": "Bump" }, { "key": "RESET", "name": "Reset" }],
                        "transitions": [{ "from": "idle", "to": "bumped", "event": "BUMP" }, { "from": "bumped", "to": "idle", "event": "RESET" }] } },
                    { "name": "K", "linkedEntity": "Cell", "dispatch": "client", "stateMachine": {
                        "states": [{ "name": "ready", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init" }, { "key": "KERNEL_DISPATCH", "name": "Kernel dispatch", "payloadSchema": [{ "name": "trait", "type": "string", "required": true }, { "name": "event", "type": "string", "required": true }, { "name": "payload", "type": "object" }] }, { "key": "KEPT", "name": "Kept" }],
                        "transitions": [
                            { "from": "ready", "to": "ready", "event": "INIT" },
                            { "from": "ready", "to": "ready", "event": "KERNEL_DISPATCH", "effects": [["kernel/submit", "self", [
                                { "commit": { "trait": "Ui", "event": "BUMP", "payload": {} } },
                                { "commit": { "trait": "Ui", "event": "RESET", "payload": {} } }], { "emit": { "success": "KEPT" } }]] },
                            { "from": "ready", "to": "ready", "event": "KEPT", "effects": [["set", "@entity.last", ["json/stringify", "@payload.value"]]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Ui" }] }] }]
        }))
        .unwrap();
        let client = Client::new(program, None).unwrap();
        client.dispatch("Ui", "BUMP", Value::Null).unwrap();
        let last = serde_json::to_value(&client.snapshot_trait("K", None).entity).unwrap()["last"].clone();
        let kept: serde_json::Value = from_json_str(last.as_str().expect("K kept the list's answer")).unwrap();
        assert!(kept["failed"].is_null(), "{kept}");
        let stepped: Vec<_> = kept["answers"].as_array().unwrap_or_else(|| panic!("{kept}")).iter().map(|answer| answer["step"]["to"].clone()).collect();
        assert_eq!(stepped, vec![json!("bumped"), json!("idle")], "{kept}");
        assert_eq!(client.snapshot_trait("Ui", None).state, "idle");
    }
}

// EXEC-STEP-1b, EXEC-DIST-7: a keyed row another owner called judges and drops itself in its own turn, before it
// replies; its instance stays held while the delete waits on the store. The rows are store-bound, so every create,
// update and delete of one is an op the store driver is asked for, and a delete can be left waiting on the host.

/// A viewer's `View` sends to the keyed row `Line` on `@payload.key`: `PING` does nothing, `MARK` sets `sum`, `NOPE`
/// is refused by its listen guard (`n` is never 99), `REPORT` sends `sum` back. `PING_MARK_ROW` sends `PING` and then
/// `MARK` in one step. The `Rows` driver asks the host `read` and `write`; a write the host answers with `hold` waits on
/// a keyed `os/wait` before it reports the row deleted.
fn dropped_rows_program() -> OrbitalSchema {
    let key = json!([{ "name": "key", "type": "string" }]);
    let keyed_n = json!([{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }]);
    let source = json!({ "kind": "orbital", "orbital": "Ui", "trait": "View" });
    let hears = |event: &str| json!({ "event": event, "triggers": event, "key": "@payload.key", "source": source });
    let mut nope = hears("NOPE");
    nope["guard"] = json!(["=", "@payload.n", 99]);
    let on = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let ready = |event: &str, effects: serde_json::Value| json!({ "from": "ready", "to": "ready", "event": event, "effects": effects });
    let asks = |method: &str, args: serde_json::Value, then: &str| json!(["call-service", "rows", method, args, { "emit": { "success": then } }]);
    let keep = json!(["set", "@entity.key", "@payload.key"]);
    let mut wrote = ready("WROTE", json!([["emit", "ROWS_WRITTEN", { "key": "@entity.key", "outcomes": "@payload.value.outcomes" }]]));
    wrote["guard"] = json!(["!=", "@payload.value.hold", true]);
    let mut held = ready("WROTE", json!([["os/wait", 7, { "key": "@entity.key", "emit": { "success": "WAITED" } }]]));
    held["guard"] = json!(["=", "@payload.value.hold", true]);
    let events: Vec<serde_json::Value> = ["ROW_READ", "ROWS_WRITE", "FOUND", "WROTE", "WAITED"].iter().map(|e| json!({ "key": e, "name": e })).collect();
    from_json_value(&json!({ "name": "dropped-called-rows", "typeContractVersion": 1, "orbitals": [
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number", "default": 0 }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [
                  { "event": "PING", "scope": "external", "payloadSchema": key },
                  { "event": "MARK", "scope": "external", "payloadSchema": keyed_n },
                  { "event": "NOPE", "scope": "external", "payloadSchema": keyed_n },
                  { "event": "REPORT", "scope": "external", "payloadSchema": key }],
              "listens": [{ "event": "DONE", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Line" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  on("READ", json!([])),
                  on("PING_ROW", json!([["emit", "PING", { "key": "@payload.key" }]])),
                  on("MARK_ROW", json!([["emit", "MARK", { "key": "@payload.key", "n": "@payload.n" }]])),
                  on("PING_MARK_ROW", json!([["emit", "PING", { "key": "@payload.key" }], ["emit", "MARK", { "key": "@payload.key", "n": "@payload.n" }]])),
                  on("NOPE_ROW", json!([["emit", "NOPE", { "key": "@payload.key", "n": "@payload.n" }]])),
                  on("REPORT_ROW", json!([["emit", "REPORT", { "key": "@payload.key" }]])),
                  on("SAW", json!([["set", "@entity.seen", "@payload.sum"]]))] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
          "traits": [{ "name": "Line", "linkedEntity": "Job",
              "emits": [{ "event": "DONE", "scope": "external", "payloadSchema": [{ "name": "sum", "type": "number" }] }],
              "listens": [hears("PING"), hears("MARK"), nope, hears("REPORT")],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  on("PING", json!([])),
                  on("MARK", json!([["set", "@entity.sum", "@payload.n"]])),
                  on("NOPE", json!([])),
                  on("REPORT", json!([["emit", "DONE", { "sum": "@entity.sum" }]]))] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "key", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "events": events, "transitions": [
                  ready("ROW_READ", json!([keep, asks("read", json!({ "id": "@payload.id" }), "FOUND")])),
                  ready("FOUND", json!([["emit", "ROW_FOUND", { "key": "@entity.key", "row": "@payload.value.row" }]])),
                  ready("ROWS_WRITE", json!([keep, asks("write", json!({ "batch": "@payload.batch" }), "WROTE")])),
                  wrote,
                  held,
                  ready("WAITED", json!([["emit", "ROWS_WRITTEN", { "key": "@payload.key", "outcomes": [{ "kind": "deleted" }] }]]))] } }],
          "pages": [{ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

struct DroppedRows {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    /// Each write op the store was asked for, in order.
    ops: Arc<Mutex<Vec<String>>>,
    /// The driver's deferred waits.
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    /// Armed: the next delete waits until its `os/wait` is completed.
    hold_delete: Arc<AtomicBool>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn dropped_rows_served() -> DroppedRows {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(dropped_rows_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let ops: Arc<Mutex<Vec<String>>> = Arc::default();
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let hold_delete = Arc::new(AtomicBool::new(false));
    let answer: Arc<dyn CompletionAnswerer> = {
        let (ops, asked, hold_delete) = (Arc::clone(&ops), Arc::clone(&asked), Arc::clone(&hold_delete));
        let rows: Mutex<std::collections::BTreeMap<String, serde_json::Value>> = Mutex::default();
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::CallService { key: None, method, args, .. } => {
                let args = value_to_json(args);
                let out = match method.as_str() {
                    "read" => json!({ "row": rows.lock().unwrap().get(args["id"].as_str().unwrap()) }),
                    "write" => {
                        let mut rows = rows.lock().unwrap();
                        let (mut outcomes, mut hold) = (Vec::new(), false);
                        for op in args["batch"]["ops"].as_array().unwrap() {
                            let kind = op["kind"].as_str().unwrap();
                            ops.lock().unwrap().push(kind.to_string());
                            outcomes.push(match kind {
                                "create" => {
                                    rows.insert(op["data"]["id"].as_str().unwrap().to_string(), op["data"].clone());
                                    json!({ "kind": "created", "row": op["data"] })
                                }
                                "delete" => {
                                    rows.remove(op["id"].as_str().unwrap());
                                    hold |= hold_delete.swap(false, Ordering::SeqCst);
                                    json!({ "kind": "deleted" })
                                }
                                other => panic!("an unexpected write op {other}: {op}"),
                            });
                        }
                        json!({ "outcomes": outcomes, "hold": hold })
                    }
                    other => panic!("an unexpected call: {other}"),
                };
                IoAnswer::Service(Ok(payload(out)))
            }
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            other => native.answer(ask, other),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    DroppedRows { kernel, sink, ops, asked, hold_delete, _handles: handles }
}

impl DroppedRows {
    fn ops(&self) -> Vec<String> {
        self.ops.lock().unwrap().clone()
    }

    fn send(&self, viewer: &str, event: &'static str, body: serde_json::Value) -> DispatchOutcomes {
        ended(&begin_call(&self.kernel, viewer, event, body), event)
    }

    /// The `sum` the row `key` holds now, as it reports it itself. A row that was dropped reports the default.
    fn sum_of(&self, key: &str) -> Option<f64> {
        let outcomes = self.send("reporter", "REPORT_ROW", json!({ "key": key }));
        outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
            Effect::Emit { event, payload } if event == "DONE" => serde_json::to_value(payload).ok()?.get("sum")?.as_f64(),
            _ => None,
        })
    }

    fn settled(&self, after: &str) {
        no_call_left(&self.kernel, after);
        nothing_left(&self.kernel, after);
    }
}

/// EXEC-DIST-7: the frame the row leaves is the caller's to tell, of whatever session its step worked in.
#[test]
fn a_quiet_called_row_is_dropped_and_its_callers_session_is_told_of_the_removed_frame() {
    let served = dropped_rows_served();
    served.send("caller", "PING_ROW", json!({ "key": "k1" }));
    assert_eq!(served.ops(), ["create", "delete"], "the quiet row was not dropped once, after its step");
    assert_eq!(table(&served.kernel, "removedRows"), 1, "nobody was told");
    served.kernel.program_turn().response_for(&[], "View", "READ");
    assert_eq!(table(&served.kernel, "removedRows"), 1, "the program's own answer took it");
    served.kernel.host_turn(Some("caller")).response_for(&[], "View", "READ");
    assert_eq!(table(&served.kernel, "removedRows"), 0, "the caller's next answer does not tell it");
    served.settled("the quiet row was dropped");
}

#[test]
fn a_message_for_a_called_row_whose_delete_waits_steps_a_fresh_row_after_the_delete() {
    let served = dropped_rows_served();
    served.hold_delete.store(true, Ordering::SeqCst);
    let first = begin_call(&served.kernel, "dropper", "PING_ROW", json!({ "key": "k3" }));
    until("the row's delete waits on the host", || served.asked.lock().unwrap().len() == 1);
    assert_eq!(served.ops(), ["create", "delete"]);
    let second = begin_call(&served.kernel, "marker", "MARK_ROW", json!({ "key": "k3", "n": 7 }));
    let early: Mutex<Option<Begun>> = Mutex::new(None);
    until("the second message waits or has run", || {
        let mut early = early.lock().unwrap();
        if early.is_none() {
            *early = second.try_recv().ok();
        }
        early.is_some() || table(&served.kernel, "parkedOwnerCalls") == 2
    });
    assert!(early.into_inner().unwrap().is_none(), "a message for a row whose delete waits was stepped before the delete ended");
    assert!(first.try_recv().is_err(), "the caller was answered before its row's delete ended");
    let (key, site) = served.asked.lock().unwrap()[0].clone();
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
    ended(&first, "the dropping call");
    ended(&second, "the marking call");
    assert_eq!(served.ops(), ["create", "delete", "create"], "the second message did not make a fresh row after the delete");
    assert_eq!(served.sum_of("k3"), Some(7.0), "the second message stepped the row that was being deleted: its state is gone");
    served.settled("the delete ended and the queued message ran");
}

#[test]
fn a_called_row_whose_listen_guard_said_no_is_dropped_when_quiet() {
    let served = dropped_rows_served();
    let outcomes = served.send("caller", "NOPE_ROW", json!({ "key": "k4", "n": 1 }));
    assert!(!call_steps(&outcomes).iter().any(|(t, event, _, fired, _)| t == "Line" && event == "NOPE" && *fired), "the guard did not block: {:?}", call_steps(&outcomes));
    assert_eq!(served.ops(), ["create", "delete"], "the refused row was left behind");
    served.settled("the refused row was dropped");
}

#[test]
fn control_a_called_row_that_is_not_quiet_stays() {
    let served = dropped_rows_served();
    served.send("caller", "MARK_ROW", json!({ "key": "k5", "n": 7 }));
    assert_eq!(served.ops(), ["create"], "a row holding state was dropped");
    assert_eq!(served.sum_of("k5"), Some(7.0), "the row lost its state");
    served.settled("the row was marked");
}
