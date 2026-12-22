//! P-058 L7: a child run of EXEC-CONC-1a calls the owner of the state it reaches and parks on the call, so its siblings
//! go on meanwhile; once every child is parked, the run waits on all of their replies with one wake: a viewer's message
//! parks, a host's thread waits in place. No child steps another owner's state in place.

use orbital_core_runtime::kernel::TurnSteps;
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
    program_with(false)
}

/// [`program`], with `Desk` on the `boot` page too when `desk_boot`: its `GO` then steps in the program session.
fn program_with(desk_boot: bool) -> OrbitalSchema {
    let pages = if desk_boot {
        json!([{ "name": "Work", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Worker" }] }])
    } else {
        json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] },
               { "name": "Work", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }] }])
    };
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
          "pages": pages },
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
    served_with(program())
}

/// A store driver orbital `name` for `entity`: it answers a read only once its keyed `os/wait` completes, or at once.
fn driver(name: &str, entity: &str, at_once: bool) -> serde_json::Value {
    let found = json!(["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]);
    let read = if at_once { found.clone() } else { json!(["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]) };
    json!({ "name": name,
        "entity": { "name": entity, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": format!("{name}Driver"), "linkedEntity": entity,
            "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                "transitions": [
                    { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [read] },
                    { "from": "ready", "to": "ready", "event": "WAITED", "effects": [found] },
                    { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                      "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
        "pages": [{ "name": name, "path": "", "protocol": "boot", "traits": [{ "ref": format!("{name}Driver") }] }] })
}

/// A keyed `boot` trait `name` that, on `trigger` from `Desk`, reads the `entity` row named by its key and ends `done`.
fn reader(name: &str, trigger: &str, entity: &str) -> serde_json::Value {
    json!({ "name": name, "linkedEntity": "Job",
        "listens": [{ "event": trigger, "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "reading" }, { "name": "done" }], "transitions": [
            { "from": "idle", "to": "reading", "event": "WORK", "effects": [["fetch", entity, { "id": "@payload.key", "emit": { "success": "GOT", "failure": "MISSED" } }]] },
            { "from": "reading", "to": "done", "event": "GOT" },
            { "from": "reading", "to": "done", "event": "MISSED" }] } })
}

/// A viewer's `Desk` sends `ASK` to the keyed row `k1` of `Worker`, then `ASK2` to the keyed row `k2` of `Other`: two
/// children, declared in that order. `Worker` reads a `Ticket` from the `Rows` driver, `Other` a `Note` from the `Notes`
/// driver, so a test can answer either first.
fn ordered_program(at_once: bool) -> OrbitalSchema {
    let key = json!([{ "name": "key", "type": "string" }]);
    let stored = |entity: &str, store: &str| json!({ "name": format!("{entity}s"),
        "entity": { "name": entity, "persistence": "persistent", "store": store, "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
        "traits": [], "pages": [] });
    from_json_value(&json!({ "name": "child-order", "typeContractVersion": 1, "orbitals": [
        stored("Ticket", "Rows"),
        stored("Note", "Notes"),
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": key }, { "event": "ASK2", "scope": "external", "payloadSchema": key }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ASK", { "key": "k1" }], ["emit", "ASK2", { "key": "k2" }]] }] } },
            reader("Worker", "ASK", "Ticket"),
            reader("Other", "ASK2", "Note")],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] },
                    { "name": "Work", "path": "", "protocol": "boot", "traits": [{ "ref": "Worker" }, { "ref": "Other" }] }] },
        driver("Rows", "Mirror", at_once),
        driver("Notes", "Echo", at_once)
    ] }))
    .unwrap()
}

fn served_with(program: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(program).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let asked = Arc::clone(&asked);
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            other => native.answer(ask, other),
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

/// `GO` for `viewer`, begun as a host's request thread begins it: a message to the viewer's session.
fn go(served: &Served, viewer: &str) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(&served.kernel), viewer.to_string());
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(&viewer));
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = Box::new(move |turn| turn.start_dispatch("Desk", None, "GO", Value::Null, None, None));
        let result = match turn.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, start)) {
            Ok(reply) => reply.wait().map_err(|e| e.to_string()),
            Err(_) => Err("answered back to run in place".to_string()),
        };
        let _ = tx.send(result);
    });
    rx
}

/// Each executed step, trait, event and state reached, in the order the dispatch reports them.
fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
    outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect()
}

fn got(outcomes: &DispatchOutcomes) -> usize {
    outcomes.iter().filter(|(t, r)| t == "Worker" && r.executed && r.event.as_deref() == Some("GOT")).count()
}

/// `GO` as a viewer's message: both rows' reads are in flight together before either is answered, no
/// child stepped another owner's state in place, and it ends with each row's fetch answered on its own route.
fn both_rows_read_together() -> (Served, DispatchOutcomes, u64) {
    let served = served();
    let warm = go(&served, "warm");
    complete_asks_until(&served, "the warm-up ended", || warm.try_recv().is_ok());
    served.asked.lock().unwrap().clear();
    let parks = table(&served.kernel, "parksOnOwnerCalls");
    let done = go(&served, "child-message");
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
    let (_served, outcomes, parked) = both_rows_read_together();
    assert!(parked >= 1, "the dispatch never parked on its children's calls");
    assert_eq!(got(&outcomes), 2);
}

fn complete(served: &Served, key: String, site: CallSite) {
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
}

fn state(kernel: &RuntimeKernel, trait_name: &str, row: &str) -> String {
    kernel.program_turn().get_state(trait_name, Some(row)).map(|s| s.current_state).unwrap_or_default()
}

/// `GO` of [`ordered_program`] as a viewer's message, the second child's read answered and its row done
/// before the first child's read is answered.
fn second_child_answered_first() -> DispatchOutcomes {
    let served = served_with(ordered_program(false));
    let done = go(&served, "order-message");
    until("both children's reads are in flight", || served.asked.lock().unwrap().len() == 2);
    let ask_of = |driver: &str| served.asked.lock().unwrap().iter().find(|(_, site)| site.trait_name == driver).cloned().unwrap_or_else(|| panic!("no ask of {driver}"));
    let (key, site) = ask_of("NotesDriver");
    complete(&served, key, site);
    until("the second child's row is done", || state(&served.kernel, "Other", "k2") == "done");
    assert!(done.try_recv().is_err(), "the dispatch ended before its first child's read was answered");
    assert_ne!(state(&served.kernel, "Worker", "k1"), "done", "the first child's row ended before its read was answered");
    let (key, site) = ask_of("RowsDriver");
    complete(&served, key, site);
    done.recv_timeout(BOUND).expect("GO ended").expect("GO succeeded")
}

/// `GO` of [`ordered_program`] on a kernel no host serves owners for, its drivers answering in their own step: each child
/// runs to its end in turn.
fn unserved() -> DispatchOutcomes {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
    kernel.register_schema(ordered_program(true)).unwrap();
    let rows = InMemoryEntityCache::new();
    let _ = rows;
    let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = Box::new(|turn| turn.start_dispatch("Desk", None, "GO", Value::Null, None, None));
    kernel.host_turn(Some("order-alone")).post_dispatch(ViewerDispatch::new(Some("order-alone".to_string()), None, start), orbital_core_runtime::kernel::viewer_dispatch::PostTo::Viewer).wait().unwrap()
}

// P-058 L7, order: the order of a dispatch's outcomes is the program's, never its replies'. The second child's read is
// answered first and its row ends first, yet the dispatch reports its first child's steps, then its second's, exactly
// as the same dispatch on a kernel with no owners does, as a viewer's message and on a host's thread alike.
#[test]
fn children_whose_second_reply_lands_first_report_in_declared_order() {
    let alone = steps(&unserved());
    let order: Vec<&str> = alone.iter().map(|(t, ..)| t.as_str()).filter(|t| *t != "Desk").collect();
    assert_eq!(order.first().copied(), Some("Worker"), "the twin did not run its first child first: {alone:?}");
    assert_eq!(order.last().copied(), Some("Other"), "the twin did not run its second child last: {alone:?}");
    assert_eq!(steps(&second_child_answered_first()), alone);
}

/// `GO` begun on a host's thread with no viewer: a message to the program's mailbox.
fn go_program(served: &Served) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || {
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = Box::new(move |turn| turn.start_dispatch("Desk", None, "GO", Value::Null, None, None));
        let result = match kernel.program_turn().send_program_dispatch(ViewerDispatch::new(None, None, start)) {
            Ok(reply) => reply.wait().map_err(|e| e.to_string()),
            Err(_) => Err("answered back to run in place".to_string()),
        };
        let _ = tx.send(result);
    });
    rx
}

// EXEC-CONC-1a for a program-scope seed (owner 2026-12-14): a dispatch with no viewer whose worklist reaches two keyed
// rows of a `boot` trait runs each row's deliveries as a child run, so both rows' reads are in flight together before
// either is answered, and each row's fetch is answered on its own route.
#[test]
fn a_program_dispatch_whose_worklist_reaches_two_keyed_rows_runs_them_as_children_and_reads_them_together() {
    let served = served_with(program_with(true));
    let warm = go_program(&served);
    complete_asks_until(&served, "the warm-up ended", || warm.try_recv().is_ok());
    served.asked.lock().unwrap().clear();
    let done = go_program(&served);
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
    assert_eq!(got(&outcomes), 2, "each row's fetch answered on its own route: {:?}", steps(&outcomes));
}
