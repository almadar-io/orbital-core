//! EXEC-QUEUE-8a on store-bound entities: the independent fetches of one step send their driver asks together, each
//! driver answering in a frame of its own, and the step goes on once every answer has landed.

use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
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
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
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

/// `Page.OPEN` fetches `Ticket`; the driver answers its rows only when `admits` holds in its own step.
fn fetch_through_guarded_driver(admits: serde_json::Value, session: Option<&str>) -> (String, Vec<String>) {
    let mut program = serde_json::to_value(program(json!([["fetch", "Ticket", { "emit": { "success": "LOADED", "failure": "MISSED" } }]]))).unwrap();
    let page = &mut program["orbitals"][0]["traits"][0]["stateMachine"];
    page["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "loaded" }, { "name": "missed" }]);
    page["events"] = json!([{ "key": "OPEN", "name": "OPEN" }, { "key": "LOADED", "name": "LOADED" }, { "key": "MISSED", "name": "MISSED" }]);
    page["transitions"].as_array_mut().unwrap().extend([
        json!({ "from": "idle", "to": "loaded", "event": "LOADED" }),
        json!({ "from": "idle", "to": "missed", "event": "MISSED" }),
    ]);
    program["orbitals"][2]["traits"][0]["stateMachine"]["transitions"] = json!([
        { "from": "ready", "to": "ready", "event": "ROW_LIST", "guard": admits,
          "effects": [["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": [{ "id": "r1", "title": "t" }] }]] },
        { "from": "ready", "to": "ready", "event": "ROW_LIST", "guard": ["not", admits],
          "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "refused" }]] }
    ]);
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
    kernel.register_schema(from_json_value(&program).unwrap()).unwrap();
    // Signed in either way: the asking tab, or the program session itself.
    let turn = match session {
        Some(session) => kernel.host_turn(Some(session)),
        None => kernel.program_turn(),
    };
    turn.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
    let progress = turn.start_dispatch("Page", None, "OPEN", Value::Null, None, None).expect("OPEN starts");
    let outcomes = drive_blocking(&kernel, progress, &|request| panic!("the host was asked {request:?}")).expect("the dispatch ends");
    let failures = outcomes
        .iter()
        .flat_map(|(_, result)| result.effect_results.iter())
        .filter_map(|ran| match &ran.effect {
            Effect::Emit { event, payload } if event == "MISSED" || event == "STORE_FAILED" => {
                Some(format!("{event} {}", serde_json::to_value(payload).unwrap()))
            }
            _ => None,
        })
        .collect();
    (turn.snapshot_trait("Page", None).state, failures)
}

#[test]
fn c13_a_store_driver_sees_no_viewer_whoever_asked() {
    let program_only = json!(["and", ["=", "@user.id", "anonymous"], ["=", "@user.program", true]]);
    for asker in [Some("tab-1"), None] {
        assert_eq!(fetch_through_guarded_driver(program_only.clone(), asker), ("loaded".to_string(), Vec::new()), "asked by {asker:?}");
    }
}

/// `Ticket` is readable by the row its title names; the driver answers one row of the asker's and one of another's.
#[test]
fn control_c13_the_row_gate_filters_the_drivers_rows_for_the_asker() {
    let mut program = serde_json::to_value(program(json!([["fetch", "Ticket", { "emit": { "success": "LOADED", "failure": "MISSED" } }]]))).unwrap();
    program["orbitals"][0]["entity"]["read_policy"] = json!(["=", "@entity.title", "@user.id"]);
    let page = &mut program["orbitals"][0]["traits"][0]["stateMachine"];
    page["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "own" }, { "name": "other" }]);
    page["events"] = json!([{ "key": "OPEN", "name": "OPEN" }, { "key": "LOADED", "name": "LOADED" }]);
    let one = json!(["=", ["array/count", "@payload.data"], 1]);
    page["transitions"].as_array_mut().unwrap().extend([
        json!({ "from": "idle", "to": "own", "event": "LOADED", "guard": one }),
        json!({ "from": "idle", "to": "other", "event": "LOADED", "guard": ["not", one] }),
    ]);
    program["orbitals"][2]["traits"][0]["stateMachine"]["transitions"] = json!([
        { "from": "ready", "to": "ready", "event": "ROW_LIST",
          "effects": [["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": [{ "id": "r1", "title": "u1" }, { "id": "r2", "title": "u2" }] }]] }
    ]);
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
    kernel.register_schema(from_json_value(&program).unwrap()).unwrap();
    let turn = kernel.host_turn(Some("tab-1"));
    turn.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
    let progress = turn.start_dispatch("Page", None, "OPEN", Value::Null, None, None).expect("OPEN starts");
    drive_blocking(&kernel, progress, &|request| panic!("the host was asked {request:?}")).expect("the dispatch ends");
    assert_eq!(turn.snapshot_trait("Page", None).state, "own");
}

#[test]
fn exec_queue_8a_the_independent_fetches_of_one_step_send_their_driver_asks_together() {
    assert_eq!(open(json!([["fetch", "Ticket", {}], ["fetch", "Note", {}]]), 2), 2);
}

#[test]
fn control_exec_queue_8a_a_fetch_after_another_effect_waits_for_the_first_driver_answer() {
    assert_eq!(open(json!([["fetch", "Ticket", {}], ["set", "@entity.title", "x"], ["fetch", "Note", {}]]), 2), 1);
}
