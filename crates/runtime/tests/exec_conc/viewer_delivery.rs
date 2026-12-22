//! EXEC-DIST-9 (G-CROSS-1142 stream twin, G-CROSS-1073): the viewer a step works for travels with what the step sends and
//! with the completion of an ask it made. A stream item whose arm self-emits an event whose arm emits to a listener in
//! another orbital steps that listener in the viewer's session; a browser-run trait's server-answered ask, made by a
//! step a server trait drove, completes in the viewer's session.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::{DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, Completions, KernelCompletionSink, OsCompletionSink, StreamPoll};
use orbital_core_runtime::os_host::stream_pump::wake_streams;
use orbital_core_runtime::os_host::OsHandles;
use orbital_core_runtime::process_result::RUNTIME_SINGLETON;
use orbital_core_runtime::resumable::{host_call_key, CallRoutes, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    handles: Arc<OsHandles>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    failures: Arc<Mutex<Vec<String>>>,
}

fn serve(program: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        store.clone(),
        orbital_core_runtime::config::KernelConfig { service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>), ..Default::default() },
    );
    kernel.register_schema(program).unwrap();
    let handles = Arc::new(OsHandles::default());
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
    let failures: Arc<Mutex<Vec<String>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let failures = Arc::clone(&failures);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            if let Err(error) = result {
                failures.lock().unwrap().push(format!("{event}: {error}"));
            }
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, handles, asked, failures }
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn no_failures(served: &Served) -> bool {
    let failures = served.failures.lock().unwrap();
    assert!(failures.is_empty(), "a completion dispatch failed: {failures:?}");
    true
}

fn state_in(kernel: &RuntimeKernel, session: &str, trait_name: &str) -> Option<String> {
    kernel.host_turn(Some(session)).get_state(trait_name, None).map(|s| s.current_state)
}

fn dispatch_in(kernel: &RuntimeKernel, session: &str, trait_name: &str, event: &str) {
    let (trait_name, event) = (trait_name.to_string(), event.to_string());
    let start: DispatchStart = Box::new(move |t| t.start_dispatch(&trait_name, None, &event, Value::Null, None, None));
    kernel.host_turn(Some(session)).post_dispatch(ViewerDispatch::new(Some(session.to_string()), None, start), PostTo::Viewer).wait().expect("the dispatch ran to its end");
}

/// `View`'s stream item `ITEM` self-emits `ACTED`; `ACTED` emits `CLIENT`, which `Stage` of the other orbital listens to.
fn stream_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "stream-twin", "typeContractVersion": 1, "orbitals": [
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "CLIENT", "scope": "external" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "streamed" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "TOUCH" },
                  { "from": "idle", "to": "streamed", "event": "ITEM", "effects": [["emit", "ACTED", {}]] },
                  { "from": "streamed", "to": "streamed", "event": "ITEM", "effects": [["emit", "ACTED", {}]] },
                  { "from": "streamed", "to": "streamed", "event": "ACTED", "effects": [["emit", "CLIENT", {}]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Staging",
          "entity": { "name": "Mark", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Stage", "linkedEntity": "Mark",
              "listens": [{ "event": "CLIENT", "triggers": "STAGED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "staged" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "TOUCH" },
                  { "from": "idle", "to": "staged", "event": "STAGED" }] } }],
          "pages": [{ "name": "Stage", "path": "/stage", "traits": [{ "ref": "Stage" }] }] }] }))
    .unwrap()
}

// G-CROSS-1142 (stream twin): a stream item's self-emit, then its emit to another orbital, reaches the listener in the
// session that opened the stream.
#[test]
fn a_stream_items_self_emit_reaches_a_listener_in_another_orbital_in_the_viewers_session() {
    let served = serve(stream_program());
    for trait_name in ["View", "Stage"] {
        dispatch_in(&served.kernel, "v1", trait_name, "TOUCH");
    }
    let queue: Arc<Mutex<VecDeque<Value>>> = Arc::default();
    let feed = Arc::clone(&queue);
    let source: Box<dyn FnMut() -> StreamPoll + Send> = Box::new(move || match feed.lock().unwrap().pop_front() {
        Some(item) => StreamPoll::Item(item),
        None => StreamPoll::Waiting,
    });
    let host_key = host_call_key(Some("v1"), "View", RUNTIME_SINGLETON, "feed");
    let site = CallSite {
        orbital: None,
        trait_name: "View".to_string(),
        follow_on: false,
        entity_id: RUNTIME_SINGLETON.to_string(),
        emit: CallRoutes { on_message: Some("ITEM".to_string()), ..CallRoutes::default() },
    };
    let scope = served.sink.begin_dispatch_as(Some("v1"), None, Some(Arc::from("v1")));
    let completions = Arc::clone(&served.handles.completions);
    let source = Mutex::new(Some(source));
    let inner = |request: &IoRequest| match request {
        IoRequest::Substrate { key: Some(key), site: Some(site), .. } => {
            let next = source.lock().unwrap().take().expect("one stream per booking");
            Completions::open_substrate_stream(&completions, key, site, next)
        }
        _ => panic!("only the stream is asked"),
    };
    let request = IoRequest::Substrate { op: "program/live".to_string(), args: Vec::new(), key: Some(host_key), site: Some(site), asker: Default::default() };
    assert!(matches!(scope.answer(&inner, &request), IoAnswer::ServiceDeferred), "the stream opened");
    drop(scope);
    queue.lock().unwrap().push_back(from_json_value(&json!({ "n": 1 })).unwrap());
    wake_streams();
    until("the item stepped the viewer's View and its emit reached Stage", || no_failures(&served) && state_in(&served.kernel, "v1", "Stage").as_deref() == Some("staged"));
    assert_eq!(state_in(&served.kernel, "v1", "View").as_deref(), Some("streamed"));
    assert_ne!(served.kernel.program_turn().get_state("Stage", None).map(|s| s.current_state).as_deref(), Some("staged"), "the emit stepped the program session's Stage");
}

/// `Driver` (boot only) emits `ASK_CLIENT` to the browser-run `Asker`, which waits on a host ask whose answer is `DONE`.
fn ask_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "client-ask", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Driver", "linkedEntity": "Note",
              "emits": [{ "event": "ASK_CLIENT" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ASK_CLIENT", {}]] }] } },
            { "name": "Asker", "linkedEntity": "Note", "dispatch": "client",
              "listens": [{ "event": "ASK_CLIENT", "triggers": "ASK", "source": { "kind": "trait", "trait": "Driver" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "done" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "TOUCH" },
                  { "from": "idle", "to": "waiting", "event": "ASK", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]] },
                  { "from": "waiting", "to": "done", "event": "DONE" }] } }],
        "pages": [
            { "name": "Home", "path": "/", "traits": [{ "ref": "Asker" }] },
            { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Driver" }] }] }] }))
    .unwrap()
}

// G-CROSS-1073: a server trait drives a client trait that makes a server-answered ask; the completion steps the client
// trait in the viewer's session.
#[test]
fn a_client_traits_ask_made_under_a_server_trait_completes_in_the_viewers_session() {
    let served = serve(ask_program());
    dispatch_in(&served.kernel, "v2", "Asker", "TOUCH");
    dispatch_in(&served.kernel, "v2", "Driver", "GO");
    // EXEC-ENDPOINT-3a: a host leaves the delivery to a browser-run [client] trait to the browser; its step reaches the host as the browser's leg.
    dispatch_in(&served.kernel, "v2", "Asker", "ASK");
    until("the client trait asked the host", || !served.asked.lock().unwrap().is_empty());
    assert_eq!(state_in(&served.kernel, "v2", "Asker").as_deref(), Some("waiting"));
    let (key, site) = served.asked.lock().unwrap()[0].clone();
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
    until("the answer stepped the viewer's Asker", || no_failures(&served) && state_in(&served.kernel, "v2", "Asker").as_deref() == Some("done"));
}
