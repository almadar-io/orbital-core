//! EXEC-CONC-1: a tick parked on its store write goes on from the state it parked with, and no message loses its change to it.

use orbital_core_base::bus_event::tick_event_key;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::json_value::value_to_json;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::owners::DueTickSent;
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The program's `Recorder` holds `items`; its tick `flush` writes them to the store-bound `Log`, whose `Rows` driver
/// answers only once its keyed `os/wait` completes, then clears them. A viewer's `View` reaches
/// `Recorder` by `BUMP` (`HIT`) and the program's `Counter` by `POKE`.
fn program() -> OrbitalSchema {
    let id = json!({ "name": "id", "type": "string" });
    let items = json!({ "name": "items", "type": "array", "items": { "type": "string" }, "default": ["a"] });
    let idle = json!({ "name": "idle", "isInitial": true });
    let arm = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let add = json!([["set", "@entity.items", ["array/append", "@entity.items", "b"]]]);
    let heard = |event: &str| json!([{ "event": event, "triggers": event, "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }]);
    from_json_value(&json!({ "name": "parked-state", "typeContractVersion": 1, "orbitals": [
        { "name": "Logs",
          "entity": { "name": "Log", "persistence": "persistent", "collection": "logs", "store": "Rows", "read_policy": true, "create_policy": true, "fields": [id, items] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [id] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "BUMP", "scope": "external" }, { "event": "POKE", "scope": "external" }],
              "stateMachine": { "states": [idle], "transitions": [
                  arm("HIT", json!([["emit", "BUMP", {}]])),
                  arm("TAP", json!([["emit", "POKE", {}]])) ] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Book", "persistence": "runtime", "fields": [id, items,
              { "name": "failed", "type": "string", "default": "" },
              { "name": "hits", "type": "number", "default": 0 }] },
          "traits": [
              { "name": "Recorder", "linkedEntity": "Book",
                "listens": heard("BUMP"),
                "stateMachine": { "states": [idle], "transitions": [
                    arm("BUMP", add.clone()),
                    arm("ADD", add),
                    arm("WRITTEN", json!([])),
                    arm("UNWRITTEN", json!([["set", "@entity.failed", "yes"]])) ] },
                "ticks": [{ "name": "flush", "interval": 1000, "runsInBackground": true, "effects": [
                    ["persist", "create", "Log", { "id": "w", "items": "@entity.items" }, { "emit": { "success": "WRITTEN", "failure": "UNWRITTEN" } }],
                    ["set", "@entity.items", []] ] }] },
              { "name": "Counter", "linkedEntity": "Book",
                "listens": heard("POKE"),
                "stateMachine": { "states": [idle], "transitions": [
                    arm("POKE", json!([["set", "@entity.hits", ["+", "@entity.hits", 1]]])) ] } }],
          "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Recorder" }, { "ref": "Counter" }] }] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [id] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "config": { "writeCapabilities": { "type": "object", "default": {
                  "guards": { "leaves": [], "combinators": [], "compareOps": [] },
                  "conditional": true, "returnsRow": true, "stopRuns": true, "atomicBatch": true } } },
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROWS_WRITE", "name": "ROWS_WRITE" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROWS_WRITE",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROWS_WRITTEN", { "key": "@payload.key", "outcomes": [{ "kind": "created", "row": { "id": "w", "items": ["a"] } }] }]] },
                      { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig::default();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(program()).unwrap();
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
    let reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let reports = Arc::clone(&reports);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            reports.lock().unwrap().push((event.to_string(), result.map_err(|e| e.to_string())));
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, asked, reports, _handles: handles }
}

fn reports_of(served: &Served, event: &str) -> Vec<Result<DispatchOutcomes, String>> {
    served.reports.lock().unwrap().iter().filter(|(first, _)| first == event).map(|(_, result)| result.clone()).collect()
}

fn field(kernel: &RuntimeKernel, trait_name: &str, field: &str) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait(trait_name, None).entity).unwrap()[field].clone()
}

type Begun = (bool, Result<DispatchOutcomes, String>);

fn begin_call(kernel: &Arc<RuntimeKernel>, target: &'static str, event: &'static str) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let kernel = Arc::clone(kernel);
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some("viewer"));
        let start = orbital_core_runtime::kernel::viewer_dispatch::event_start(target.into(), None, event.into(), Value::Null, None, None, None);
        let begun = match turn.send_viewer_dispatch(ViewerDispatch::new(Some("viewer".to_string()), None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

fn succeeded((sent, result): Begun, what: &str) {
    assert!(sent, "{what} was not sent to its owner");
    if let Err(error) = result {
        panic!("{what} failed: {error}");
    }
}

fn ended(begun: &Receiver<Begun>, what: &str) {
    succeeded(begun.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{what} did not end")), what);
}

fn complete_asks_until(served: &Served, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut completed = 0;
    loop {
        let fresh: Vec<(String, CallSite)> = served.asked.lock().unwrap()[completed..].to_vec();
        for (key, site) in fresh {
            let sink = Arc::clone(&served.sink);
            let (completed_tx, landed) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))));
                let _ = completed_tx.send(());
            });
            landed.recv_timeout(Duration::from_secs(5)).expect("the completion was handed to the kernel");
            completed += 1;
        }
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn parked_flush() -> Served {
    let served = served();
    ended(&begin_call(&served.kernel, "View", "TAP"), "the warm-up");
    assert_eq!(served.kernel.send_due_tick("Recorder", "flush"), DueTickSent::Sent);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (parked, held) = (table(&served.kernel, "parkedCalls"), table(&served.kernel, "ownersHeldByParks"));
        let asked = served.asked.lock().unwrap().len();
        if (parked, held, asked) == (1, 1, 1) {
            return served;
        }
        let failed = field(&served.kernel, "Recorder", "failed");
        assert!(
            Instant::now() < deadline,
            "the tick is not parked on its store write: parked {parked}, held {held}, asked {asked}, failed {failed}, ended {:?}",
            served.reports.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn finish_flush(served: &Served) {
    let flush = tick_event_key("flush");
    complete_asks_until(served, "the parked tick ended", || !reports_of(served, &flush).is_empty());
    until("the program is quiet", || !served.kernel.owner_work_in_flight());
    let reports = reports_of(served, &flush);
    assert!(reports[0].is_ok(), "the tick failed: {:?}", reports[0]);
    assert_ne!(field(&served.kernel, "Recorder", "failed"), json!("yes"), "the tick's write was reported failed: {:?}", reports[0]);
}

fn appended_item_survives(target: &'static str, event: &'static str) {
    let served = parked_flush();
    let call = begin_call(&served.kernel, target, event);
    let early = call.recv_timeout(Duration::from_millis(500)).ok();
    finish_flush(&served);
    match early {
        Some(begun) => succeeded(begun, "the viewer's event"),
        None => ended(&call, "the viewer's event"),
    }
    until("the program is quiet", || !served.kernel.owner_work_in_flight());
    assert_eq!(field(&served.kernel, "Recorder", "items"), json!(["b"]), "the item appended while the tick was parked");
}

#[test]
fn a_listened_event_during_a_parked_tick_write_keeps_the_write_and_its_own_change() {
    appended_item_survives("View", "HIT");
}

#[test]
fn a_direct_event_during_a_parked_tick_write_keeps_the_write_and_its_own_change() {
    appended_item_survives("Recorder", "ADD");
}

#[test]
fn control_a_parked_tick_with_no_other_event_writes_and_clears_its_list() {
    let served = parked_flush();
    finish_flush(&served);
    assert_eq!(field(&served.kernel, "Recorder", "items"), json!([]));
}

#[test]
fn control_an_event_to_another_program_trait_is_answered_while_the_tick_is_parked() {
    let served = parked_flush();
    ended(&begin_call(&served.kernel, "View", "TAP"), "the event to the other trait");
    assert_eq!(field(&served.kernel, "Counter", "hits"), json!(2));
    assert_eq!(table(&served.kernel, "parkedCalls"), 1, "the tick ran before its write was answered");
    finish_flush(&served);
}
