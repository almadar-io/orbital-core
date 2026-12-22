//! EXEC-QUEUE-8a on store-bound entities: the independent fetches of one step send their driver asks together, each
//! driver answering in a frame of its own, and the step goes on once every answer has landed.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::{RuntimeKernel, TurnSteps};
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `Ticket` and `Note` are bound to the `Rows` driver, which answers `ROW_LIST` only once its keyed `os/wait` completes.
/// `Page.OPEN` fetches them with `effects`.
fn program(effects: serde_json::Value) -> OrbitalSchema {
    let entity = |name: &str| json!({ "name": name, "persistence": "persistent", "store": "Rows",
        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }],
        "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true });
    from_json_value(&json!({ "name": "fetch-group-drivers", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets", "entity": entity("Ticket"),
          "traits": [{ "name": "Page", "linkedEntity": "Ticket",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "events": [{ "key": "OPEN", "name": "OPEN" }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": effects }] } }],
          "pages": [] },
        { "name": "Notes", "entity": entity("Note"), "traits": [], "pages": [] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_LIST",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": [{ "id": "r1", "title": "from the driver" }] }]] },
                      { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }
                  ] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served(effects: serde_json::Value) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default());
    kernel.register_schema(program(effects)).unwrap();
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
    let done = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, asked, _handles: handles }
}

/// How many driver asks are in flight once `within` has passed or `want` have been made, none of them answered.
fn in_flight(served: &Served, want: usize, within: Duration) -> usize {
    let deadline = Instant::now() + within;
    loop {
        let made = served.asked.lock().unwrap().len();
        if made >= want || Instant::now() >= deadline {
            return made;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Start `Page.OPEN` on a thread of its own, then answer the driver asks one at a time until the dispatch ends. Answers
/// how many asks were in flight before the first was answered.
fn open(effects: serde_json::Value, want: usize) -> usize {
    let served = served(effects);
    let (tx, rx) = channel();
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || {
        let progress = kernel.program_turn().start_dispatch("Page", None, "OPEN", Value::Null, None, None);
        let ended = progress.and_then(|progress| drive_blocking(&kernel, progress, &|request| panic!("the host was asked {request:?}")));
        drop(tx.send(ended.map(|_| ())));
    });
    let together = in_flight(&served, want, Duration::from_secs(5));
    let mut answered = 0;
    let ended = loop {
        if let Ok(ended) = rx.try_recv() {
            break ended;
        }
        if let Some((key, site)) = served.asked.lock().unwrap().get(answered).cloned() {
            let payload: Value = from_json_value(&json!({ "code": 0 })).unwrap();
            served.sink.complete(&site, &key, Ok(payload));
            answered += 1;
        }
        assert!(answered <= want, "more driver asks than fetches");
        std::thread::sleep(Duration::from_millis(2));
    };
    ended.unwrap_or_else(|error| panic!("the dispatch failed: {error}"));
    assert_eq!(answered, want, "every fetch asked its driver once");
    together
}

#[test]
fn exec_queue_8a_the_independent_fetches_of_one_step_send_their_driver_asks_together() {
    assert_eq!(open(json!([["fetch", "Ticket", {}], ["fetch", "Note", {}]]), 2), 2);
}

#[test]
fn control_exec_queue_8a_a_fetch_after_another_effect_waits_for_the_first_driver_answer() {
    assert_eq!(open(json!([["fetch", "Ticket", {}], ["set", "@entity.title", "x"], ["fetch", "Note", {}]]), 2), 1);
}
