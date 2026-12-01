//! P-058 L7: a child run of EXEC-CONC-1a calls the owner of the state it reaches and parks on the call, so its siblings
//! go on meanwhile; once every child is parked, the run waits on all of their replies with one wake: a viewer's message
//! parks, a host's thread waits in place. No child steps another owner's state in place.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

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

/// A viewer's `Desk` sends `ASK` to the keyed rows `k1` and `k2` of the `boot` trait `Worker`, each of which reads the
/// store-bound `Ticket` named by its key; the `Rows` driver answers only once its keyed `os/wait` completes.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "child-calls", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "note", "type": "string", "default": "" }] },
          "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ASK", { "key": "k1" }], ["emit", "ASK", { "key": "k2" }]] }] } },
            { "name": "Worker", "linkedEntity": "Job",
              "listens": [{ "event": "ASK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "reading" }], "transitions": [
                  { "from": "idle", "to": "reading", "event": "WORK", "effects": [["set", "@entity.note", "@payload.key"], ["fetch", "Ticket", { "id": "@payload.key", "emit": { "success": "GOT", "failure": "MISSED" } }]] },
                  { "from": "reading", "to": "idle", "event": "GOT", "effects": [["set", "@entity.note", "got"]] },
                  { "from": "reading", "to": "idle", "event": "MISSED", "effects": [["set", "@entity.note", "missed"]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] },
                    { "name": "Work", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }] }] },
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

/// The program on a kernel whose host runs its owners; every keyed, routed `os/*` ask is recorded and deferred.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let answer: Arc<CompletionAnswerer> = {
        let asked = Arc::clone(&asked);
        Arc::new(move |request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            other => native.answer(other),
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        answer,
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, asked, _handles: handles }
}

/// Complete every driver ask the host was given, as it is given, until `done`.
fn complete_asks_until(served: &Served, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    let mut completed = 0;
    loop {
        let fresh: Vec<(String, CallSite)> = served.asked.lock().unwrap()[completed..].to_vec();
        for (key, site) in fresh {
            let sink = Arc::clone(&served.sink);
            std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
            completed += 1;
        }
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// `GO` for `viewer`, begun as a host's request thread begins it (a message to the viewer's session kernel) when
/// `message`, else driven to its end on a host's thread of its own.
fn go(served: &Served, viewer: &str, message: bool) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, viewer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), viewer.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&viewer);
        let result = if message {
            let program = Arc::clone(&kernel);
            let start = Box::new(move || program.start_dispatch("Desk", None, "GO", Value::Null, None, None));
            match kernel.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, None, start)) {
                Ok(reply) => reply.wait().map_err(|e| e.to_string()),
                Err(_) => Err("answered back to run in place".to_string()),
            }
        } else {
            kernel.start_dispatch("Desk", None, "GO", Value::Null, None, None).and_then(|progress| sink.drive(progress)).map_err(|e| e.to_string())
        };
        let _ = tx.send(result);
    });
    rx
}

/// Each executed step, trait and event, in a fixed order: the children's rows answer in whichever order their reads land.
fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
    let mut steps: Vec<(String, String, String)> = outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect();
    steps.sort();
    steps
}

fn got(outcomes: &DispatchOutcomes) -> usize {
    outcomes.iter().filter(|(t, r)| t == "Worker" && r.executed && r.event.as_deref() == Some("GOT")).count()
}

const FOREIGN: [&str; 3] = ["lockPathForeignSteps", "lockPathForeignChild", "lockPathHeldLaneFallbacks"];

fn counts(kernel: &RuntimeKernel) -> Vec<u64> {
    FOREIGN.iter().map(|name| table(kernel, name)).collect()
}

/// `GO` run as `message` or on a host's thread: both rows' reads are in flight together before either is answered, no
/// child stepped another owner's state in place, and it ends with each row's fetch answered on its own route.
fn both_rows_read_together(message: bool) -> (Served, DispatchOutcomes, u64) {
    let served = served();
    let warm = go(&served, "warm", true);
    complete_asks_until(&served, "the warm-up ended", || warm.try_recv().is_ok());
    served.asked.lock().unwrap().clear();
    let before = counts(&served.kernel);
    let parks = table(&served.kernel, "parksOnOwnerCalls");
    let viewer = if message { "child-message" } else { "child-host" };
    let done = go(&served, viewer, message);
    until("both rows' reads are in flight together", || served.asked.lock().unwrap().len() == 2);
    assert!(done.try_recv().is_err(), "the dispatch ended before either read was answered");
    let ended: Mutex<Option<Result<DispatchOutcomes, String>>> = Mutex::new(None);
    complete_asks_until(&served, "the dispatch ended", || {
        let mut ended = ended.lock().unwrap();
        if ended.is_none() {
            *ended = done.try_recv().ok();
        }
        ended.is_some()
    });
    let outcomes = ended.into_inner().unwrap().unwrap().expect("GO succeeded");
    let deltas: Vec<(&str, u64)> = FOREIGN.iter().zip(counts(&served.kernel).iter().zip(&before)).map(|(name, (now, was))| (*name, now - was)).collect();
    assert_eq!(deltas, FOREIGN.iter().map(|name| (*name, 0)).collect::<Vec<_>>(), "a child stepped another owner's state in place");
    assert_eq!(got(&outcomes), 2, "each row's fetch answered on its own route: {:?}", steps(&outcomes));
    until("nothing is left", || table(&served.kernel, "parkedCalls") == 0 && table(&served.kernel, "ownerCallsOpen") == 0 && !served.kernel.owner_work_in_flight());
    let parked = table(&served.kernel, "parksOnOwnerCalls") - parks;
    (served, outcomes, parked)
}

// P-058 L7: a viewer's dispatch run as its session's message whose program deliveries reach two keyed rows calls each
// row's kernel from a child of its own; each child parks on its call and the dispatch parks on both with one wake, so
// both reads are in flight together, nothing is stepped in place, and nothing parks in the tables once it ends.
#[test]
fn a_viewers_message_whose_children_call_two_rows_parks_on_both_and_reads_them_together() {
    let (_served, outcomes, parked) = both_rows_read_together(true);
    assert!(parked >= 1, "the dispatch never parked on its children's calls");
    let (_twin, waited, _) = both_rows_read_together(false);
    assert_eq!(steps(&outcomes), steps(&waited), "the parked dispatch differs from the same dispatch waited out in place");
}

// Control: the same dispatch driven by a host's thread calls each row from its child the same way and waits in place for
// the first reply; nothing parks.
#[test]
fn control_a_hosts_thread_whose_children_call_two_rows_waits_in_place_and_reads_them_together() {
    let (_served, _outcomes, parked) = both_rows_read_together(false);
    assert_eq!(parked, 0, "a host's thread parked");
}
