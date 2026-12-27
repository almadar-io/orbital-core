//! EXEC-RENDER-3 / EXEC-STORE-4: a row-set resolve whose store driver has not answered parks instead of blocking its
//! caller. It returns `Await` with no request, the host is woken once the driver's reply lands, and the resume ends
//! with the rows. The driver's answer comes only from a deferred keyed ask this test completes.
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::row_set::RowSetRef;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest, ResolveProgress};
use orbital_core_runtime::row_query::row_id;
use serde_json::json;
use std::sync::mpsc::{channel, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// `Ticket` is store-bound to `Rows`. With `defers`, the driver answers `ROW_LIST` only once its keyed `os/wait`
/// completes; without, it answers at once.
fn program(defers: bool) -> OrbitalSchema {
    let found = json!(["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": [{ "id": "t1", "title": "from the driver" }] }]);
    let transitions = if defers {
        json!([
            { "from": "ready", "to": "ready", "event": "ROW_LIST",
              "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
            { "from": "ready", "to": "ready", "event": "WAITED", "effects": [found] },
            { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
              "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }
        ])
    } else {
        json!([{ "from": "ready", "to": "ready", "event": "ROW_LIST", "effects": [found] }])
    };
    from_json_value(&json!({ "name": "resolve-parks", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }],
              "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true },
          "traits": [], "pages": [] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": transitions } }],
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

/// A kernel whose host defers every keyed, routed `os/*` ask and records it with its call site.
fn served(defers: bool) -> Served {
    served_with(program(defers))
}

fn served_with(schema: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(schema).unwrap();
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

fn reference() -> RowSetRef {
    from_json_value(&json!({ "entityType": "Ticket", "ids": ["t1"], "total": 1, "query": {} })).unwrap()
}

/// The first resolve step on a thread of its own, so a step that blocked would show as no answer within `BOUND`.
fn start_on_a_thread(kernel: &Arc<RuntimeKernel>) -> ResolveProgress {
    let (tx, rx) = channel();
    let kernel = Arc::clone(kernel);
    std::thread::spawn(move || drop(tx.send(kernel.program_turn().start_resolve_rows(&reference(), None))));
    rx.recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("the resolve blocked its caller for {BOUND:?} instead of parking"))
        .expect("the resolve started")
}

/// The `n`th keyed ask the store driver deferred, once it has made it.
fn deferred(served: &Served, n: usize) -> (String, CallSite) {
    let deadline = Instant::now() + BOUND;
    loop {
        if let Some(ask) = served.asked.lock().unwrap().get(n).cloned() {
            return ask;
        }
        assert!(Instant::now() < deadline, "the store driver never deferred its keyed ask {n}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A resolve reads its set twice (the ids, then the count), each a store ask the driver answers in a frame of its own
/// (EXEC-STORE-4), so the resolve parks once per ask with no request and goes on when that ask's reply lands.
#[test]
fn a_resolve_whose_store_call_has_not_answered_parks_with_no_request_and_completes_after_the_reply() {
    let served = served(true);
    let mut progress = start_on_a_thread(&served.kernel);
    let mut parks = 0;
    let page = loop {
        let (continuation, requests) = match progress {
            ResolveProgress::Done(page) => break page,
            ResolveProgress::Await { continuation, requests } => (continuation, requests),
        };
        assert!(requests.is_empty(), "a parked resolve asks the host nothing: {requests:?}");
        let (key, site) = deferred(&served, parks);
        assert!(!continuation.reply_ready(), "the driver has not answered, yet the resolve reports its reply ready");
        let (woken, wake) = channel();
        continuation.when_reply_ready(Box::new(move || { let _ = woken.send(()); }));
        assert_eq!(wake.try_recv(), Err(TryRecvError::Empty), "the wake fired before the reply landed");

        let sink = Arc::clone(&served.sink);
        let payload: Value = from_json_value(&json!({ "code": 0 })).unwrap();
        std::thread::spawn(move || sink.complete(&site, &key, Ok(payload))).join().unwrap();
        wake.recv_timeout(BOUND).expect("the wake never fired after the reply landed");
        assert!(continuation.reply_ready());
        parks += 1;
        progress = served.kernel.program_turn().resume_resolve_rows(continuation, Vec::new()).expect("the resolve resumed");
    };
    assert!(parks >= 1, "the driver had not answered when the resolve started, yet it did not park");
    assert_eq!(page.rows.iter().map(row_id).collect::<Vec<_>>(), vec!["t1"]);
    assert_eq!(page.total, 1);
}

// Control: a driver that answers at once still answers in a frame of its own, so the resolve parks with no request, is
// woken by the reply and ends with the rows, and the host is asked nothing.
#[test]
fn control_an_immediately_answered_resolve_parks_for_its_frames_reply_and_is_done_once_it_lands() {
    let served = served(false);
    let mut progress = start_on_a_thread(&served.kernel);
    loop {
        match progress {
            ResolveProgress::Done(page) => {
                assert_eq!(page.rows.iter().map(row_id).collect::<Vec<_>>(), vec!["t1"]);
                break;
            }
            ResolveProgress::Await { continuation, requests } => {
                assert!(requests.is_empty(), "a parked resolve asks the host nothing: {requests:?}");
                let (landed, wait) = channel();
                continuation.when_reply_ready(Box::new(move || { let _ = landed.send(()); }));
                wait.recv_timeout(BOUND).expect("the reply never landed");
                progress = served.kernel.program_turn().resume_resolve_rows(continuation, Vec::new()).expect("the resolve resumed");
            }
        }
    }
    assert!(served.asked.lock().unwrap().is_empty());
}

/// `program(true)` whose driver also states a schema, so `Ticket`'s table is ensured, by host work, before it is read.
fn ensured_program() -> OrbitalSchema {
    let mut schema = serde_json::to_value(program(true)).unwrap();
    let driver = &mut schema["orbitals"][1]["traits"][0];
    driver["config"] = json!({ "queryCapabilities": { "type": "object", "default": { "leaves": ["compare"], "combinators": ["all"], "compareOps": ["=="], "orderableFields": { "kind": "every-field" }, "window": true, "exactTotal": true, "indexes": "runtime", "schema": true } } });
    let machine = &mut driver["stateMachine"];
    for event in ["ROWS_ENSURE_INDEXES", "ENSURED", "ROWS_QUERY"] {
        machine["events"].as_array_mut().unwrap().push(json!({ "key": event, "name": event }));
    }
    machine["transitions"].as_array_mut().unwrap().extend([
        json!({ "from": "ready", "to": "ready", "event": "ROWS_ENSURE_INDEXES",
            "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "ENSURED", "failure": "WAIT_FAILED" } }]] }),
        json!({ "from": "ready", "to": "ready", "event": "ENSURED", "effects": [["emit", "ROWS_INDEXES_ENSURED", { "key": "@payload.key" }]] }),
        json!({ "from": "ready", "to": "ready", "event": "ROWS_QUERY",
            "effects": [["emit", "ROWS_PAGE", { "key": "@payload.key", "rows": [{ "id": "t1", "title": "from the driver" }], "total": 1 }]] }),
    ]);
    from_json_value(&schema).unwrap()
}

/// `resolves` driven to their ends side by side, the host answering every ask as it comes: how many rows each read.
fn drive_together(served: &Served, mut open: Vec<ResolveProgress>) -> Vec<Result<usize, String>> {
    let deadline = Instant::now() + BOUND;
    let (mut answered, mut ended) = (0, Vec::new());
    while !open.is_empty() {
        assert!(Instant::now() < deadline, "a resolve never ended");
        let next = served.asked.lock().unwrap().get(answered).cloned();
        if let Some((key, site)) = next {
            answered += 1;
            let sink = Arc::clone(&served.sink);
            std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
        }
        let mut waiting = Vec::new();
        for progress in open {
            match progress {
                ResolveProgress::Done(page) => ended.push(Ok(page.rows.len())),
                ResolveProgress::Await { continuation, requests } if continuation.reply_ready() => {
                    assert!(requests.is_empty(), "{requests:?}");
                    match served.kernel.program_turn().resume_resolve_rows(continuation, Vec::new()) {
                        Ok(progress) => waiting.push(progress),
                        Err(error) => ended.push(Err(error.to_string())),
                    }
                }
                parked => waiting.push(parked),
            }
        }
        open = waiting;
        std::thread::sleep(Duration::from_millis(1));
    }
    ended
}

// EXEC-STORE-4: resolves that start while a table is being ensured share that one ensure, and each reads its answer: the
// one that shared it is not told the table was never made.
#[test]
fn a_resolve_that_shares_another_runs_table_ensure_reads_its_answer() {
    let served = served_with(ensured_program());
    let first = start_on_a_thread(&served.kernel);
    let _ensuring = deferred(&served, 0);
    let second = start_on_a_thread(&served.kernel);
    assert_eq!(served.asked.lock().unwrap().len(), 1, "the second resolve ensured the table for itself");
    assert_eq!(drive_together(&served, vec![first, second]), vec![Ok(1), Ok(1)]);
}

#[test]
fn control_a_resolve_that_ensures_the_table_itself_reads_its_rows() {
    let served = served_with(ensured_program());
    let only = start_on_a_thread(&served.kernel);
    assert_eq!(drive_together(&served, vec![only]), vec![Ok(1)]);
}
