//! P-058 L7: a child run of EXEC-CONC-1a calls the owner of the state it reaches and parks on the call, so its siblings
//! go on meanwhile; once every child is parked, the run waits on all of their replies with one wake: a viewer's message
//! parks, a host's thread waits in place. No child steps another owner's state in place.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, ViewerDispatch};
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
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows", "read_policy": true,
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
        "entity": { "name": entity, "persistence": "persistent", "store": store, "read_policy": true, "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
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
    let mut config = orbital_core_runtime::config::KernelConfig::default();
    config.service_handler = Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>);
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
        let start = event_start("Desk".into(), None, "GO".into(), Value::Null, None, None, None);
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
    let start = event_start("Desk".into(), None, "GO".into(), Value::Null, None, None, None);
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

/// [`ordered_program`] whose two rows each tell one `Board` when their read has landed, each by an event of its own.
fn told_program() -> OrbitalSchema {
    let mut program = serde_json::to_value(ordered_program(false)).unwrap();
    let work = &mut program["orbitals"][2];
    for (at, told) in [(1, "WORKER_READ"), (2, "OTHER_READ")] {
        work["traits"][at]["emits"] = json!([{ "event": told, "scope": "external", "payloadSchema": [] }]);
        work["traits"][at]["stateMachine"]["transitions"][1]["effects"] = json!([["emit", told, {}]]);
    }
    let from = |reader: &str, event: &str| json!({ "event": event, "triggers": event, "source": { "kind": "trait", "trait": reader } });
    let step = |from: &str, event: &str, to: &str| json!({ "from": from, "to": to, "event": event });
    work["traits"].as_array_mut().unwrap().push(json!({ "name": "Board", "linkedEntity": "Job",
        "listens": [from("Worker", "WORKER_READ"), from("Other", "OTHER_READ")],
        "stateMachine": { "states": [{ "name": "waiting", "isInitial": true }, { "name": "half" }, { "name": "full" }], "transitions": [
            step("waiting", "WORKER_READ", "half"), step("waiting", "OTHER_READ", "half"),
            step("half", "WORKER_READ", "full"), step("half", "OTHER_READ", "full")] } }));
    work["pages"][1]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Board" }));
    from_json_value(&program).unwrap()
}

/// `GO` of [`told_program`], the reads answered in the order `drivers` names: the `Board`'s steps as the dispatch
/// reports them, and the state the `Board` is left in.
fn board_told(drivers: [&str; 2]) -> (Vec<(String, String)>, String) {
    let served = served_with(told_program());
    let done = go(&served, "told-message");
    until("both children's reads are in flight", || served.asked.lock().unwrap().len() == 2);
    let ask_of = |driver: &str| served.asked.lock().unwrap().iter().find(|(_, site)| site.trait_name == driver).cloned().unwrap_or_else(|| panic!("no ask of {driver}"));
    let board = || served.kernel.program_turn().get_state("Board", None).map(|s| s.current_state).unwrap_or_default();
    let (key, site) = ask_of(drivers[0]);
    complete(&served, key, site);
    until("the board heard the first read", || board() == "half");
    let (key, site) = ask_of(drivers[1]);
    complete(&served, key, site);
    let outcomes = done.recv_timeout(BOUND).expect("GO ended").expect("GO succeeded");
    let told = steps(&outcomes).into_iter().filter(|(t, ..)| t == "Board").map(|(_, event, to)| (event, to)).collect();
    (told, board())
}

// EXEC-CONC-1a: one instance's own steps are reported in the order it ran them, so the last one a dispatch reports is
// the state, and the drawing, the instance is left with.
#[test]
fn two_children_that_step_one_instance_report_its_steps_in_the_order_it_ran_them() {
    let (told, left) = board_told(["NotesDriver", "RowsDriver"]);
    assert_eq!(left, "full");
    assert_eq!(told, [("OTHER_READ".to_string(), "half".to_string()), ("WORKER_READ".to_string(), "full".to_string())]);
}

#[test]
fn control_two_children_answered_in_declared_order_report_one_instance_the_same_way() {
    let (told, left) = board_told(["RowsDriver", "NotesDriver"]);
    assert_eq!(left, "full");
    assert_eq!(told, [("WORKER_READ".to_string(), "half".to_string()), ("OTHER_READ".to_string(), "full".to_string())]);
}

/// `GO` begun on a host's thread with no viewer: a message to the program's mailbox.
fn go_program(served: &Served) -> Receiver<Result<DispatchOutcomes, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || {
        let start = event_start("Desk".into(), None, "GO".into(), Value::Null, None, None, None);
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

/// [`told_program`] with every trait on the `boot` page, so `GO` is a program dispatch and each child steps `Board` in
/// place in the program's process (a viewer's children would call it, and a parked called unit holds its instance).
/// `Board`'s first step reads a `Slow` row from a driver that answers later; every arm draws the state it enters.
fn parked_board_program() -> OrbitalSchema {
    let mut program = serde_json::to_value(told_program()).unwrap();
    let work = &mut program["orbitals"][2];
    work["pages"] = json!([{ "name": "Work", "path": "", "protocol": "boot",
        "traits": [{ "ref": "Desk" }, { "ref": "Worker" }, { "ref": "Other" }, { "ref": "Board" }] }]);
    let draw = |state: &str| json!(["render-ui", "main", { "type": "typography", "content": format!("board-{state}") }]);
    let read = json!(["fetch", "Slow", { "id": "s1", "emit": { "success": "SEEN", "failure": "LOST" } }]);
    let arm = |from: &str, event: &str, to: &str, effects: Vec<serde_json::Value>| json!({ "from": from, "to": to, "event": event, "effects": effects });
    work["traits"][3]["stateMachine"] = json!({
        "states": [{ "name": "waiting", "isInitial": true }, { "name": "half" }, { "name": "ready" }, { "name": "full" }],
        "transitions": [
            arm("waiting", "WORKER_READ", "half", vec![read.clone(), draw("half")]),
            arm("waiting", "OTHER_READ", "half", vec![read.clone(), draw("half")]),
            arm("half", "SEEN", "ready", vec![draw("ready")]),
            arm("half", "WORKER_READ", "full", vec![draw("full")]),
            arm("half", "OTHER_READ", "full", vec![draw("full")]),
            arm("ready", "WORKER_READ", "full", vec![draw("full")]),
            arm("ready", "OTHER_READ", "full", vec![draw("full")]),
        ] });
    let orbitals = program["orbitals"].as_array_mut().unwrap();
    orbitals.push(json!({ "name": "Slows",
        "entity": { "name": "Slow", "persistence": "persistent", "store": "Lag", "read_policy": true,
            "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
        "traits": [], "pages": [] }));
    orbitals.push(driver("Lag", "Held", false));
    from_json_value(&program).unwrap()
}

/// What one run of [`parked_board_program`] reports of `Board`: each executed step, the drawing of the last one, and
/// the state `Board` is left in.
struct BoardRun {
    told: Vec<(String, String)>,
    last_drawing: String,
    left: String,
}

/// `GO` of [`parked_board_program`]: `first`'s read is answered, `Board` takes its first step and parks on its own read;
/// with `read_first` that read is answered (and `Board` hears it) before `second`'s read is, else after `second`'s child
/// has stepped `Board` past it.
fn parked_board_told(first: &str, second: &str, read_first: bool) -> BoardRun {
    let served = served_with(parked_board_program());
    let done = go_program(&served);
    let asks = |driver: &str| served.asked.lock().unwrap().iter().find(|(_, site)| site.trait_name == driver).cloned();
    let answer = |driver: &str| {
        until(&format!("{driver} was asked"), || asks(driver).is_some());
        let (key, site) = asks(driver).unwrap();
        complete(&served, key, site);
    };
    let board = || served.kernel.program_turn().get_state("Board", None).map(|s| s.current_state).unwrap_or_default();
    until("both children's reads are in flight", || served.asked.lock().unwrap().len() == 2);
    answer(first);
    until("Board's own read is in flight", || asks("LagDriver").is_some());
    assert_eq!(board(), "half", "Board's first transition is committed while its step waits");
    if read_first {
        answer("LagDriver");
        until("Board heard its own read", || board() == "ready");
        answer(second);
    } else {
        answer(second);
        until("the second child stepped Board while its first step was parked", || board() == "full");
        assert!(done.try_recv().is_err(), "the dispatch ended before Board's read was answered");
        answer("LagDriver");
    }
    let outcomes = done.recv_timeout(BOUND).expect("GO ended").expect("GO succeeded");
    let told = steps(&outcomes).into_iter().filter(|(t, ..)| t == "Board").map(|(_, event, to)| (event, to)).collect();
    let last_drawing = outcomes.iter().rev().find(|(t, r)| t == "Board" && r.executed).map(|(_, r)| format!("{:?}", r.effect_results)).unwrap_or_default();
    BoardRun { told, last_drawing, left: board() }
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(event, to)| (event.to_string(), to.to_string())).collect()
}

fn assert_ends_full(run: &BoardRun) {
    assert_eq!(run.left, "full");
    assert_eq!(run.told.last().map(|(_, to)| to.as_str()), Some("full"), "the last reported step is stale: {:?}", run.told);
    assert!(run.last_drawing.contains("board-full"), "the last reported drawing is stale: {}", run.last_drawing);
}

// EXEC-CONC-1a: the first child's own step of `Board` commits, then parks on a read; the second child steps `Board`
// before that read is answered. The order is the order of the commits.
#[test]
fn a_step_parked_on_its_own_read_is_reported_before_the_step_that_ran_meanwhile() {
    let run = parked_board_told("RowsDriver", "NotesDriver", false);
    assert_ends_full(&run);
    assert_eq!(run.told, pairs(&[("WORKER_READ", "half"), ("OTHER_READ", "full")]));
}

#[test]
fn a_second_childs_parked_step_is_reported_before_the_first_childs_step_that_ran_meanwhile() {
    let run = parked_board_told("NotesDriver", "RowsDriver", false);
    assert_ends_full(&run);
    assert_eq!(run.told, pairs(&[("OTHER_READ", "half"), ("WORKER_READ", "full")]));
}

#[test]
fn control_a_parked_step_answered_before_its_sibling_reports_in_declared_order() {
    let run = parked_board_told("RowsDriver", "NotesDriver", true);
    assert_ends_full(&run);
    assert_eq!(run.told, pairs(&[("WORKER_READ", "half"), ("SEEN", "ready"), ("OTHER_READ", "full")]));
}
