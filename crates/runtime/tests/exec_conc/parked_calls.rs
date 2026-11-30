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
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(store_program()).unwrap();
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
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, crash, crash_gate, nested, _handles: handles }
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
    until("the nested look's driver asked and the nested look waits on its call", || {
        !served.asked.lock().unwrap().is_empty() && table(&served.kernel, "schedulerBlockedStoreCall") >= 1
    });
    assert_eq!(table(&served.kernel, "parkedCalls"), 0, "the nested dispatch parked");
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
