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
              "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" } },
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
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(program(defers)).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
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
    std::thread::spawn(move || drop(tx.send(kernel.host_turn(None).start_resolve_rows(&reference(), None))));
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
        progress = served.kernel.host_turn(None).resume_resolve_rows(continuation, Vec::new()).expect("the resolve resumed");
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
                progress = served.kernel.host_turn(None).resume_resolve_rows(continuation, Vec::new()).expect("the resolve resumed");
            }
        }
    }
    assert!(served.asked.lock().unwrap().is_empty());
}
