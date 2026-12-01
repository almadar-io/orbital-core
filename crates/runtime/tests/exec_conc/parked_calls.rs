//! P-058 P5-4: a viewer's dispatch run as its session's message that must wait on a store call's reply parks: its turn
//! ends, its scheduler thread goes back to the pool, its session keeps its turn, and whatever lands the reply puts the
//! rest of the dispatch at the front of its owner's mailbox. A dispatch that is not such a message waits in place as
//! before. Order is decided by the host's answers and a controlled schedule; a bounded wait only says that something
//! which must end did end.

use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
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

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// Every table a parked dispatch, its session's turn, its store call or its driver's frame holds.
const PARK_TABLES: [&str; 11] = [
    "parkedCalls",
    "sessionsWaitingOnCalls",
    "dispatchesWaitingOnSessions",
    "viewerDispatchesOpen",
    "viewerDispatchesQueued",
    "viewerSessionsDispatching",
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
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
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
    answer: Arc<CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    crash: Arc<AtomicBool>,
    crash_gate: Arc<Gate>,
    nested: Arc<Mutex<Vec<Looked>>>,
    /// Each owner message's cascade as its runner reported it: its first event and its outcomes or failure.
    reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    served_for(store_program())
}

fn served_for(program: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(program).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let (asked, nested): (Arc<Mutex<Vec<(String, CallSite)>>>, Arc<Mutex<Vec<Looked>>>) = Default::default();
    let (crash, crash_gate) = (Arc::new(AtomicBool::new(false)), Arc::new(Gate::default()));
    let answer: Arc<CompletionAnswerer> = {
        let (asked, nested, crash, crash_gate, program) = (Arc::clone(&asked), Arc::clone(&nested), Arc::clone(&crash), Arc::clone(&crash_gate), Arc::downgrade(&kernel));
        Arc::new(move |request: &IoRequest| match request {
            IoRequest::CallService { key: None, .. } => {
                if let Some(kernel) = program.upgrade() {
                    let inner = |inner: &IoRequest| native.answer(inner);
                    let result = kernel
                        .start_dispatch("Desk", None, "LOOK", Value::Null, None, None)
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
            other => native.answer(other),
        })
    };
    let reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let reports = Arc::clone(&reports);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            reports.lock().unwrap().push((event.to_string(), result.map_err(|e| e.to_string())));
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, crash, crash_gate, nested, reports, _handles: handles }
}

/// What a begun dispatch came to: whether it was sent to its owner, and its outcomes or failure.
type Begun = (bool, Result<DispatchOutcomes, String>);

/// `event` to `trait_name` for `viewer`, begun as a host's request thread begins it (a message to the viewer's session
/// kernel), on a thread of its own.
fn begin(kernel: &Arc<RuntimeKernel>, viewer: &str, trait_name: &'static str, event: &'static str) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(kernel), viewer.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&viewer);
        let program = Arc::clone(&kernel);
        let start = Box::new(move || program.start_dispatch(trait_name, None, event, Value::Null, None, None));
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

/// `Desk`'s `LOOK` in `session` driven to its end on a thread of its own as a host's thread drives a request in place,
/// never as a message: the dispatch the parked ones are compared with.
fn look_in_place(served: &Served, session: &str) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer, session) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), session.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&session);
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&*answer, request);
        let result = kernel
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
    let blocked = table(&served.kernel, "schedulerBlockedStoreCall");
    assert!(blocked < count as u64, "{blocked} scheduler threads are blocked on store calls while {count} dispatches wait on theirs: the waiting dispatches hold their threads");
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
    let in_place = look_in_place(&served, "in-place");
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
        ["sessionsWaitingOnCalls", "viewerDispatchesOpen", "viewerSessionsDispatching"].iter().all(|name| table(&served.kernel, name) == 0)
    });
    assert!(served.kernel.session_ended("ending"));
    complete_asks_until(&served, "the driver answered and the call's frame ended", || left_over(&served.kernel).is_empty());
    until("the session's end ran", || !served.kernel.owner_work_in_flight());
    assert!(table(&served.kernel, "endedSessions") >= 1);
}

// Control: a dispatch nested in place inside a viewer's dispatch that parks (its host ask answered on the scheduler
// thread by a second dispatch of the same session) does not park: it waits on its store call in place and gets the
// driver's reply, and the outer dispatch ends after it.
#[test]
fn control_a_dispatch_nested_in_place_inside_a_viewers_message_waits_on_its_call_and_gets_the_reply() {
    let served = served();
    let ask = begin(&served.kernel, "nest", "Outer", "ASK");
    until("the nested look's driver asked", || !served.asked.lock().unwrap().is_empty() && table(&served.kernel, "sharedReads") == 1);
    assert_eq!(table(&served.kernel, "parkedCalls"), 0, "the nested dispatch parked");
    assert!(served.nested.lock().unwrap().is_empty(), "the nested look ended before its driver answered");
    complete_asks_until(&served, "the outer ask ended", || !served.nested.lock().unwrap().is_empty());
    ended(&ask, "the outer ask");
    assert_eq!(*served.nested.lock().unwrap(), vec![Ok(Some("seen".to_string()))]);
    nothing_left(&served.kernel, "the nested look");
}

// Control: a dispatch a host's thread drives on a served kernel, never a message, waits on its store call in place: its
// session keeps its turn and nothing parks.
#[test]
fn control_a_dispatch_a_hosts_thread_drives_waits_on_its_store_call_in_place() {
    let served = served();
    let look = look_in_place(&served, "host-thread");
    until("the look waits on its call", || table(&served.kernel, "sessionsWaitingOnCalls") == 1);
    assert_eq!(table(&served.kernel, "parkedCalls"), 0, "a dispatch a host's thread drives parked");
    complete_asks_until(&served, "the look ended", || table(&served.kernel, "sessionsWaitingOnCalls") == 0 && table(&served.kernel, "sharedReads") == 0);
    let outcomes = look.recv_timeout(BOUND).expect("the look ended").expect("the look succeeded");
    assert_eq!(looked(&outcomes), Some("seen".to_string()));
    nothing_left(&served.kernel, "the look waited out in place");
}

// Control: on a kernel with no owners served a viewer's dispatch is answered back to run in place, and nothing parks.
#[test]
fn control_an_unserved_kernel_answers_a_viewers_dispatch_back_and_parks_nothing() {
    let kernel = Arc::new(crate::support::TestKernel::server().register(store_program()));
    let _viewer = kernel.enter_session("tab-u");
    let program = Arc::clone(&kernel);
    let start = Box::new(move || program.start_dispatch("Outer", None, "TOUCH", Value::Null, None, None));
    assert!(kernel.send_viewer_dispatch(ViewerDispatch::new(Some("tab-u".to_string()), None, None, start)).is_err(), "an unserved kernel sent a viewer's dispatch to an owner");
    assert_eq!(table(&kernel, "parkedCalls"), 0);
}

// P5-4, owner calls: a viewer's dispatch run as its session's message whose unit must step another owner's state sends
// the unit to that owner and parks until the reply, which its next unit applies where it popped the delivery.

/// Every table a dispatch parked on a call to another owner, its session's turn or the call holds.
const CALL_TABLES: [&str; 9] = [
    "parkedCalls",
    "parkedOwnerCalls",
    "ownerCallsOpen",
    "ownerCallersWaiting",
    "sessionsWaitingOnCalls",
    "dispatchesWaitingOnSessions",
    "viewerDispatchesOpen",
    "viewerSessionsDispatching",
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
struct CallServed {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<CompletionAnswerer>,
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

fn call_served() -> CallServed {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(call_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let (hold, held) = (Arc::new(Gate::default()), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let answer: Arc<CompletionAnswerer> = {
        let (hold, held) = (Arc::clone(&hold), Arc::clone(&held));
        Arc::new(move |request: &IoRequest| match request {
            IoRequest::CallService { key: None, method, .. } if method == "boom" => panic!("an injected callee crash"),
            IoRequest::CallService { key: None, .. } => {
                held.fetch_add(1, Ordering::SeqCst);
                hold.wait();
                IoAnswer::Service(Ok(Value::Null))
            }
            other => native.answer(other),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    CallServed { kernel, sink, answer, hold, held, _handles: handles }
}

/// `event` with `body` to `View` for `viewer`, begun as a host's request thread begins it, on a thread of its own.
fn begin_call(kernel: &Arc<RuntimeKernel>, viewer: &str, event: &'static str, body: serde_json::Value) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(kernel), viewer.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&viewer);
        let program = Arc::clone(&kernel);
        let start = Box::new(move || program.start_dispatch("View", None, event, payload(body), None, None));
        let begun = match kernel.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

/// The same dispatch driven to its end by a host's thread in place, never as a message: its call waits in place.
fn call_in_place(served: &CallServed, session: &str, event: &'static str, body: serde_json::Value) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer, session) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), session.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&session);
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&*answer, request);
        let result = kernel.start_dispatch("View", None, event, payload(body), None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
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
    let blocked = table(&served.kernel, "schedulerBlockedOwnerCall");
    assert!(blocked < count as u64, "{blocked} scheduler threads are blocked on owner calls while {count} dispatches wait on theirs: the waiting dispatches hold their threads");
    ended(&begin_call(&served.kernel, "call-light", "READ", json!({})), "another session's light request");
    assert!(calls.iter().all(|call| call.try_recv().is_err()), "a caller ended before the row's owner went on");
    served.hold.open();
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new((0..count).map(|_| None).collect());
    until("every parked caller ended", || collect(&calls, &results));
    no_call_left(&served.kernel, "every parked caller ended");
    let twin = call_in_place(&served, "call-twin", "GATE", json!({ "key": "k1" })).recv_timeout(BOUND).expect("the call waited out in place ended").expect("the call waited out in place succeeded");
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
            let _viewer = unserved.enter_session("twin");
            unserved.dispatch("View", None, "HIT", payload(json!({ "key": key, "n": n }))).expect("the twin ran")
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
    let in_place = call_in_place(&served, "crash-twin", "CRASH", json!({ "key": "kb" })).recv_timeout(BOUND).expect("the caller in place ended");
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
        ["sessionsWaitingOnCalls", "viewerDispatchesOpen", "viewerSessionsDispatching"].iter().all(|name| table(&served.kernel, name) == 0)
    });
    served.hold.open();
    no_call_left(&served.kernel, "the callee replied to a dropped caller");
    until("the session's end ran", || !served.kernel.owner_work_in_flight());
    assert!(served.kernel.session_ended("ending-call"));
}

// Control: a dispatch a host's thread drives, never a message, waits on its call in place: nothing parks, its caller is
// counted as waiting until the callee replies.
#[test]
fn control_a_dispatch_a_hosts_thread_drives_waits_on_its_owner_call_in_place() {
    let _one_held = held_one_at_a_time();
    let served = call_served();
    let call = call_in_place(&served, "host-call", "GATE", json!({ "key": "kh" }));
    until("the caller waits on its call and its callee is held", || table(&served.kernel, "ownerCallersWaiting") == 1 && served.held.load(Ordering::SeqCst) == 1);
    assert_eq!(table(&served.kernel, "parkedOwnerCalls"), 0, "a dispatch a host's thread drives parked");
    served.hold.open();
    let outcomes = call.recv_timeout(BOUND).expect("the call ended").expect("the call succeeded");
    assert!(call_steps(&outcomes).iter().any(|(t, event, ..)| t == "Line" && event == "HOLDW"), "{:?}", call_steps(&outcomes));
    no_call_left(&served.kernel, "the call waited out in place");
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
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Fasts",
          "entity": { "name": "Fast", "persistence": "persistent", "store": "Quick",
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
    let _detached = orbital_core_runtime::kernel::owners::DetachedScope::enter();
    kernel.dispatch(trait_name, None, event, payload(body)).unwrap();
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

fn counter(kernel: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&kernel.snapshot_trait("Counter", None).entity).unwrap()["count"].clone()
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
    assert_eq!(counter(&served.kernel), json!(1.0), "the viewer's call did not reach the program's singleton");
    assert_eq!(table(&served.kernel, "parkedCalls"), 1, "the parked delivery ran before its reply landed");
    complete_asks_until(&served, "the parked delivery ended", || report_of(&served, "BACK").is_some());
    let parked = report_of(&served, "BACK").unwrap().expect("the parked delivery succeeded");
    assert_eq!(looked(&parked), Some("seen".to_string()));
    let in_place = {
        let (tx, rx) = std::sync::mpsc::channel();
        let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
        std::thread::spawn(move || {
            let scope = sink.begin_dispatch();
            let ask = |request: &IoRequest| scope.answer(&*answer, request);
            let result = kernel.start_dispatch("Reader", None, "BACK", Value::Null, None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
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
fn row_on(kernel: &Arc<RuntimeKernel>, owner: &Arc<RuntimeKernel>, prefix: &str, apart_from: &[&str]) -> String {
    (0..4096).map(|i| format!("{prefix}{i}")).find(|row| !apart_from.contains(&row.as_str()) && Arc::ptr_eq(&kernel.owner_of_site("Line", row), owner)).expect("another row on the same row kernel")
}

// Control, P-058 L1: a row kernel's delivery that reads a store parks and holds its kernel. A viewer's call to another
// row on that kernel is answered meanwhile; a delivery to a third row on it, sent before the call, waits behind the
// parked one and runs once that one's rest has run.
#[test]
fn a_row_kernel_delivery_that_reads_a_store_parks_and_another_rows_call_on_that_kernel_is_answered() {
    let served = served_for(owner_store_program());
    ended(&begin_call(&served.kernel, "warm-r", "HIT", json!({})), "the warm-up");
    let row_kernel = served.kernel.owner_of_site("Line", "y");
    let (z, touched) = (row_on(&served.kernel, &row_kernel, "z", &["y"]), row_on(&served.kernel, &row_kernel, "t", &["y"]));
    detached(&served.kernel, "Sender", "SEND_READ", json!({ "key": "y" }));
    until("the row's delivery is parked on its store call and holds its kernel", || {
        table(&served.kernel, "parkedCalls") == 1 && table(&served.kernel, "ownersHeldByParks") == 1 && served.asked.lock().unwrap().len() == 1
    });
    detached(&served.kernel, "Sender", "SEND_TOUCH", json!({ "key": touched }));
    ended(&begin_call(&served.kernel, "pr", "POKE_ROW", json!({ "key": z })), "the viewer's call to another row on the held kernel");
    assert_eq!(line_state(&served.kernel, &z), "worked");
    assert_eq!(line_state(&served.kernel, &touched), "", "a delivery to the held kernel ran ahead of the parked one's rest");
    complete_asks_until(&served, "the parked delivery and the one behind it ended", || line_state(&served.kernel, &touched) == "touched" && report_of(&served, "POKE_READ").is_some());
    assert!(report_of(&served, "POKE_READ").unwrap().is_ok());
    assert_eq!(line_state(&served.kernel, "y"), "read");
    nothing_left(&served.kernel, "the parked row delivery ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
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
    ended(&begin_call(&served.kernel, "warm-q", "HIT", json!({})), "the warm-up");
    let calls = table(&served.kernel, "parksOnOwnerCalls");
    let rounds: u32 = 40;
    for round in 0..rounds {
        ended(&begin_call(&served.kernel, &format!("quick-{round}"), "READ_BUMP", json!({})), "a quick read and its call");
    }
    assert_eq!(counter(&served.kernel), json!(f64::from(rounds + 1)));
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
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string", "default": "" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "PEEK", "scope": "external" }, { "event": "BUMP", "scope": "external" }],
              "listens": [{ "event": "PEEKED", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Peeker" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "PEEK", "effects": [["emit", "PEEK", {}]] },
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
    let peek = begin_call(&served.kernel, "peek-a", "PEEK", json!({}));
    until("the called unit is parked on its store call, holding the program, and its caller on the call", || {
        table(&served.kernel, "parkedCalls") == 2 && table(&served.kernel, "parksOnStoreCalls") == parks + 1 && table(&served.kernel, "ownersHeldByParks") == 1 && served.asked.lock().unwrap().len() == 1
    });
    ended(&begin_call(&served.kernel, "bump-b", "HIT", json!({})), "another viewer's call to another program singleton");
    assert_eq!(counter(&served.kernel), json!(2.0), "the call to the program's other singleton did not run while the peek was parked");
    assert!(peek.try_recv().is_err(), "the peek ended before its driver answered");
    let results: Mutex<Vec<Option<Begun>>> = Mutex::new(vec![None]);
    complete_asks_until(&served, "the peek ended", || collect(std::slice::from_ref(&peek), &results));
    let (sent, outcomes) = results.into_inner().unwrap().remove(0).expect("the peek ended");
    assert!(sent);
    let parked = outcomes.unwrap_or_else(|error| panic!("the parked peek failed: {error}"));
    assert_eq!(peeked(&parked), Some("seen".to_string()));
    let twin = call_in_place_on(&served, "peek-twin", "PEEK");
    assert_eq!(steps_of(&parked), steps_of(&twin), "the parked call differs from the same call waited out in place");
    nothing_left(&served.kernel, "the parked peek ended");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked unit was resumed before its reply landed");
}

/// `event` to `View` in `session` driven to its end by a host's thread, its store asks completed as they come.
fn call_in_place_on(served: &Served, session: &str, event: &'static str) -> DispatchOutcomes {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer, session) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), session.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&session);
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&*answer, request);
        let result = kernel.start_dispatch("View", None, event, Value::Null, None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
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
    let first = begin_call(&served.kernel, "hold-a", "PEEK", json!({}));
    until("the first peek's unit is parked on its store call", || table(&served.kernel, "parkedCalls") == 2 && served.asked.lock().unwrap().len() == 1);
    let second = begin_call(&served.kernel, "hold-b", "PEEK", json!({}));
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
    let peek = begin_call(&served.kernel, "crash-peek", "PEEK", json!({}));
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
// once, the callee (which steps for that session) is dropped with it and gives its owner and instance back, and once the
// driver answers nothing is left; the next call to the same instance runs.
#[test]
fn a_callers_session_ended_while_its_callee_is_parked_drops_both_and_frees_the_instance() {
    let served = served_for(called_store_program());
    ended(&begin_call(&served.kernel, "warm-e", "HIT", json!({})), "the warm-up");
    let peek = begin_call(&served.kernel, "ending-peek", "PEEK", json!({}));
    until("the called unit is parked", || table(&served.kernel, "parkedCalls") == 2 && served.asked.lock().unwrap().len() == 1);
    served.kernel.free_session("ending-peek");
    let (sent, result) = peek.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the caller's waiter heard nothing within {BOUND:?} of its session's end"));
    assert!(sent);
    assert!(result.is_err(), "a dispatch whose session ended while its callee was parked answered {result:?}");
    until("the callee gave its owner back", || table(&served.kernel, "ownersHeldByParks") == 0 && table(&served.kernel, "sessionsWaitingOnCalls") == 0);
    complete_asks_until(&served, "the driver answered and the call's frame ended", || left_over(&served.kernel).is_empty());
    let next = begin_call(&served.kernel, "after-peek", "PEEK", json!({}));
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
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Nudger",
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

// P-058 L2, cycle 4: a called unit parked on its store read holds its row, and the store frame it waits on reaches that
// very row. No park breaks the wait, so it is refused loudly, naming the store edge, and the caller hears the refusal
// instead of the row's state being stepped under its suspended unit.
#[test]
fn a_store_frame_that_reaches_the_row_its_parked_caller_holds_is_refused_naming_the_store_edge() {
    let served = served_for(nudge_program());
    // One picking thread: the frame's pass runs only once the called unit's turn has ended, parked.
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let (sent, result) = begin_call(&served.kernel, "nudged", "POKE_ROW", json!({ "key": "k1" })).recv_timeout(BOUND).unwrap_or_else(|_| panic!("the caller heard nothing within {BOUND:?}"));
    assert!(sent);
    let error = result.expect_err("the store frame reaching its waiter's row was not refused");
    assert!(error.contains("store ask") && error.contains("Line"), "the refusal does not name the store edge: {error}");
    nothing_left(&served.kernel, "the refused frame");
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
}
