//! EXEC-STORE-4 (G-ORBITAL-CORE-258 (a)): a store ask made by a dispatch nested in place under its holder waits for the
//! reply its driver's deferred work sends, as an outermost dispatch's does, instead of failing with "sent no reply".

use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, DispatchScope, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::cell::RefCell;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// What `Desk` reported of its `LOOK`: `seen`, or `unseen: <error>`; `Err` when the dispatch itself failed.
type Looked = Result<Option<String>, String>;

/// `Desk` fetches the store-bound `Ticket` t1 and reports what it saw as `LOOKED`. `Outer` asks an unkeyed
/// `call-service` the host answers in place. The `Rows` driver answers `ROW_READ` only once its keyed `os/wait` completes.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "store-ask-nested", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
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
                  { "from": "idle", "to": "idle", "event": "ASK", "effects": [["call-service", "gate", "wait", {}]] }] } }],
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

/// The same program whose driver, after deferring its keyed `os/wait`, goes on to a `HOLD` step that asks the host a
/// `call-service`:
/// its run goes on after its pass commits, while its deferred work may already have replied.
fn program_driver_works_on() -> OrbitalSchema {
    let mut schema = serde_json::to_value(program()).unwrap();
    let machine = &mut schema["orbitals"][2]["traits"][0]["stateMachine"];
    machine["transitions"][0]["effects"].as_array_mut().unwrap().push(json!(["emit", "HOLD", {}]));
    machine["events"].as_array_mut().unwrap().push(json!({ "key": "HOLD", "name": "HOLD" }));
    machine["transitions"].as_array_mut().unwrap().push(json!({ "from": "ready", "to": "ready", "event": "HOLD", "effects": [["call-service", "gate", "hold", {}]] }));
    from_json_value(&schema).unwrap()
}

/// The program on a server kernel whose host answers `call-service`: every keyed, routed `os/*` ask defers and is
/// recorded with its call site.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    serving(program(), false)
}

/// The driver's `hold` call is answered only once its deferred `os/wait` has completed and that completion's dispatch
/// has run: the reply lands while the driver's own run is still going.
fn served_driver_works_on() -> Served {
    serving(program_driver_works_on(), true)
}

fn serving(schema: OrbitalSchema, complete_before_hold: bool) -> Served {
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let ran: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink_slot: Arc<Mutex<Option<std::sync::Weak<KernelCompletionSink>>>> = Arc::default();
    let answer: Arc<CompletionAnswerer> = {
        let (asked, ran, sink_slot) = (Arc::clone(&asked), Arc::clone(&ran), Arc::clone(&sink_slot));
        Arc::new(move |request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            IoRequest::CallService { .. } if complete_before_hold => {
                let (key, site) = asked.lock().unwrap()[0].clone();
                let sink = sink_slot.lock().unwrap().as_ref().and_then(std::sync::Weak::upgrade).expect("the sink is set");
                let completer = std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap())));
                assert!(within_bound(|| ran.lock().unwrap().iter().any(|event| event == "WAITED")), "the driver's completion did not run while its run was held");
                completer.join().unwrap();
                IoAnswer::Service(Ok(Value::Null))
            }
            other => native.answer(other),
        })
    };
    let done: Arc<orbital_core_runtime::os_host::completion::CompletionDone> = {
        let ran = Arc::clone(&ran);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {
            ran.lock().unwrap().push(event.to_string());
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    *sink_slot.lock().unwrap() = Some(Arc::downgrade(&sink));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, _handles: handles }
}

fn looked(outcomes: &DispatchOutcomes) -> Option<String> {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
        Effect::Emit { event, payload } if event == "LOOKED" => {
            let value = serde_json::to_value(payload).ok()?;
            value.get("outcome")?.as_str().map(str::to_string)
        }
        _ => None,
    })
}

/// True once `ready` holds; false when it has not within the bound.
fn within_bound(ready: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < BOUND {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    ready()
}

/// The driver's deferred keyed ask: its key and call site.
fn deferred(served: &Served) -> (String, CallSite) {
    assert!(within_bound(|| !served.asked.lock().unwrap().is_empty()), "the store driver never deferred its keyed ask");
    served.asked.lock().unwrap()[0].clone()
}

fn complete_on_a_thread(served: &Served, (key, site): (String, CallSite)) -> std::thread::JoinHandle<()> {
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap())))
}

/// The host answers `Outer`'s unkeyed `call-service` in place by driving `Desk`'s `LOOK` to its end on the same
/// thread: that dispatch re-enters the lane its parked holder keeps, so it is not the outermost one.
fn serve_nesting(kernel: &RuntimeKernel, scope: &DispatchScope, answer: &CompletionAnswerer, nested: &RefCell<Option<Looked>>, request: &IoRequest) -> IoAnswer {
    match request {
        IoRequest::CallService { key: None, .. } => {
            let result = kernel
                .start_dispatch("Desk", None, "LOOK", Value::Null, None, None)
                .and_then(|progress| drive_blocking(kernel, progress, &|inner| serve_nesting(kernel, scope, answer, nested, inner)));
            *nested.borrow_mut() = Some(result.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
            IoAnswer::Service(Ok(Value::Null))
        }
        other => scope.answer(answer, other),
    }
}

/// `Outer`'s `ASK` in `tab-a` on a thread of its own: its end and what the nested `LOOK` reported.
fn nested_look_on_a_thread(served: &Served) -> Receiver<(Result<(), String>, Option<Looked>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session("tab-a");
        let scope = sink.begin_dispatch();
        let nested = RefCell::new(None);
        let outer = kernel
            .start_dispatch("Outer", None, "ASK", Value::Null, None, None)
            .and_then(|progress| drive_blocking(&kernel, progress, &|request| serve_nesting(&kernel, &scope, &*answer, &nested, request)));
        drop(scope);
        let _ = tx.send((outer.map(|_| ()).map_err(|e| e.to_string()), nested.into_inner()));
    });
    rx
}

/// `Desk`'s `LOOK` driven to its end on a thread of its own in `tab-a`: an outermost dispatch.
fn look_on_a_thread(served: &Served) -> Receiver<Looked> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink) = (Arc::clone(&served.kernel), Arc::clone(&served.sink));
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session("tab-a");
        let result = kernel.start_dispatch("Desk", None, "LOOK", Value::Null, None, None).map_err(DispatchError::from).and_then(|progress| sink.drive(progress));
        let _ = tx.send(result.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
    });
    rx
}

#[test]
fn a_nested_in_place_dispatch_whose_store_driver_defers_gets_the_drivers_reply() {
    let served = served();
    let asker = nested_look_on_a_thread(&served);
    let completer = complete_on_a_thread(&served, deferred(&served));
    let (outer, nested) = asker
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("the asking dispatch is still blocked {BOUND:?} after its driver's ask completed"));
    completer.join().unwrap();
    assert_eq!(outer, Ok(()), "the outer dispatch ran to its end (nested: {nested:?})");
    assert_eq!(nested, Some(Ok(Some("seen".to_string()))), "the nested dispatch's store ask did not wait for its driver's deferred reply");
}

#[test]
fn a_nested_in_place_dispatch_whose_driver_ask_fails_reports_the_drivers_failure() {
    let served = served();
    let asker = nested_look_on_a_thread(&served);
    let (key, site) = deferred(&served);
    let sink = Arc::clone(&served.sink);
    let completer = std::thread::spawn(move || {
        sink.complete(&site, &key, Err(orbital_core_base::os::OsError::new(orbital_core_base::os::OsErrorKind::Io, "the wait broke")))
    });
    let (outer, nested) = asker
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("the asking dispatch is still blocked {BOUND:?} after its driver's ask failed"));
    completer.join().unwrap();
    assert_eq!(outer, Ok(()), "the outer dispatch ran to its end (nested: {nested:?})");
    let reported = nested.and_then(|n| n.ok()).flatten().unwrap_or_default();
    assert!(reported.starts_with("unseen: ") && reported.contains("the wait broke"), "the nested dispatch did not report its driver's own failure: {reported}");
}

// Control: the same ask from an outermost dispatch parks until the driver replies.
#[test]
fn control_an_outermost_dispatchs_store_ask_waits_for_the_drivers_deferred_reply() {
    let served = served();
    let asker = look_on_a_thread(&served);
    let completer = complete_on_a_thread(&served, deferred(&served));
    let seen = asker
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after its driver's ask completed"));
    completer.join().unwrap();
    assert_eq!(seen, Ok(Some("seen".to_string())));
}

/// `Desk`'s `LOOK` in the program session on a scheduler kernel of the served program, as a hosted request's work runs:
/// its store driver's completion runs on the program's kernel, beside the asker's run.
fn look_on_a_scheduler(served: &Served) -> Receiver<Looked> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
    std::thread::spawn(move || {
        let owner = kernel.viewer_owner("scheduler-of-a-request").expect("a served program has schedulers");
        assert!(!Arc::ptr_eq(&owner, &kernel), "the scheduler is a kernel of its own");
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&*answer, request);
        let result = owner.start_dispatch("Desk", None, "LOOK", Value::Null, None, None).and_then(|progress| drive_blocking(&owner, progress, &ask));
        drop(scope);
        let _ = tx.send(result.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
    });
    rx
}

// The reply the driver's deferred work sent while the driver's own run was still going is the ask's answer.
#[test]
fn a_reply_that_lands_before_the_drivers_run_ends_answers_the_ask() {
    let served = served_driver_works_on();
    let seen = look_on_a_scheduler(&served)
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("the asker did not end within {BOUND:?}"));
    assert_eq!(seen, Ok(Some("seen".to_string())));
}
