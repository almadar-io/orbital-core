//! G-ORBITAL-CORE-260: a keyed stream's requester in a served kernel's completion sink lives no longer than its ask. A
//! stream cancelled by `cancel-call` (the live feed of a viewer that went away) or booked by a session that ended leaves
//! no requester behind; a live session's stream keeps its requester and its later items still run as that viewer.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::os::OsOp;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{Completions, CompletionAnswerer, CompletionDone, KernelCompletionSink, OsSessionPending, StreamPoll};
use orbital_core_runtime::os_host::stream_pump::wake_streams;
use orbital_core_runtime::os_host::OsHandles;
use orbital_core_runtime::process_result::RUNTIME_SINGLETON;
use orbital_core_runtime::resumable::{host_call_key, CallRoutes, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Source = Box<dyn FnMut() -> StreamPoll + Send>;

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    handles: Arc<OsHandles>,
    failures: Arc<Mutex<Vec<String>>>,
}

/// A viewer's `View`: `TOUCH` makes its instance, each `ITEM` of its stream moves it to `streamed`.
fn viewing_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "streams", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "streamed" }], "transitions": [
                { "from": "idle", "to": "idle", "event": "TOUCH" },
                { "from": "idle", "to": "streamed", "event": "ITEM" },
                { "from": "streamed", "to": "streamed", "event": "ITEM" }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] }] }))
    .unwrap()
}

/// The program served as a native host serves it: its completion sink installed and reporting work per session.
fn served() -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(viewing_program()).unwrap();
    let handles = Arc::new(OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let answer: Arc<dyn CompletionAnswerer> = native;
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
    kernel.set_session_pending(Arc::new(OsSessionPending::new(Arc::clone(&handles.completions), Arc::clone(&sink))));
    Served { kernel, sink, handles, failures }
}

/// No completion dispatch failed: asserted while waiting, so a failed item names its error instead of timing out.
fn no_failures(served: &Served) -> bool {
    let failures = served.failures.lock().unwrap();
    assert!(failures.is_empty(), "a completion dispatch failed: {failures:?}");
    true
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

fn stream_requesters(served: &Served) -> u64 {
    table(&served.kernel, "completionStreamRequesters")
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A source that yields what the test queues, and waits otherwise.
fn queued() -> (Arc<Mutex<VecDeque<Value>>>, Source) {
    let queue: Arc<Mutex<VecDeque<Value>>> = Arc::default();
    let feed = Arc::clone(&queue);
    (queue, Box::new(move || match feed.lock().unwrap().pop_front() {
        Some(item) => StreamPoll::Item(item),
        None => StreamPoll::Waiting,
    }))
}

fn push_item(queue: &Mutex<VecDeque<Value>>) {
    queue.lock().unwrap().push_back(from_json_value(&json!({ "n": 1 })).unwrap());
    wake_streams();
}

fn touch(kernel: &RuntimeKernel, session: &str) {
    let turn = kernel.host_turn(Some(session));
    crate::support::door::run(&turn, "View", None, "TOUCH", Value::Null).unwrap();
}

fn view_state_in(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("View", None).map(|s| s.current_state)
}

/// `View` in `session` (the program session when `None`) opens the keyed stream `key` routed `onMessage: ITEM`, served by
/// `source` on the host's stream pump, as a dispatch the sink tracks: the host key it was booked under.
fn book_stream(served: &Served, session: Option<&str>, key: &str, source: Source) -> String {
    let host_key = host_call_key(session, "View", RUNTIME_SINGLETON, key);
    let request = IoRequest::Substrate { op: "program/live".to_string(), args: Vec::new(), key: Some(host_key.clone()), site: Some(stream_site()), asker: Default::default() };
    book(served, session, &request, source);
    host_key
}

fn stream_site() -> CallSite {
    CallSite {
        orbital: None,
        trait_name: "View".to_string(),
        follow_on: false,
        entity_id: RUNTIME_SINGLETON.to_string(),
        emit: CallRoutes { on_message: Some("ITEM".to_string()), ..CallRoutes::default() },
    }
}

/// `request`, asked by a dispatch of `session`, answered by opening `source` as its stream.
fn book(served: &Served, session: Option<&str>, request: &IoRequest, source: Source) {
    let scope = served.sink.begin_dispatch_as(session, None, session.map(Arc::from));
    let completions = Arc::clone(&served.handles.completions);
    let source = Mutex::new(Some(source));
    let inner = |request: &IoRequest| match request {
        IoRequest::Substrate { key: Some(key), site: Some(site), .. } | IoRequest::Os { key: Some(key), site: Some(site), .. } => {
            let next = source.lock().unwrap().take().expect("one stream per booking");
            Completions::open_substrate_stream(&completions, key, site, next)
        }
        _ => panic!("only the stream is asked"),
    };
    assert!(matches!(scope.answer(&inner, request), IoAnswer::ServiceDeferred), "the stream opened");
    drop(scope);
}

// EXEC-DIST-9: a session that ends while its own keyed stream is open leaves no requester of that stream behind.
#[test]
fn a_freed_sessions_stream_leaves_no_requester_behind() {
    let served = served();
    let before = stream_requesters(&served);
    touch(&served.kernel, "v1");
    let (_queue, source) = queued();
    book_stream(&served, Some("v1"), "feed", source);
    assert_eq!(stream_requesters(&served), before + 1, "the viewer's stream is booked");
    served.kernel.free_session("v1");
    until("the session's end ran", || !served.kernel.owner_work_in_flight());
    assert!(served.kernel.session_ended("v1"));
    assert_eq!(stream_requesters(&served), before, "the ended session's stream requester was kept");
}

// EXEC-DIST-9: watching is not work. A `program/live` watch ends with its session, so it never keeps a closed tab's
// session (and the guests that session opened) alive.
#[test]
fn a_closed_tabs_session_ends_while_its_program_live_watch_is_still_open() {
    let served = served();
    let before = stream_requesters(&served);
    let tab = served.kernel.open_session_stream("watcher");
    touch(&served.kernel, "watcher");
    let (_queue, source) = queued();
    book_stream(&served, Some("watcher"), "watch", source);
    assert_eq!(stream_requesters(&served), before + 1, "the watch is booked");
    drop(tab);
    until("the closed tab's session ended and its watch went", || {
        served.kernel.settle_host_work();
        served.kernel.session_ended("watcher") && stream_requesters(&served) == before
    });
}

// Any other stream, such as a followed process, still keeps its closed tab's session until it ends.
#[test]
fn control_a_closed_tabs_session_is_kept_by_the_process_it_follows_and_ends_after_it() {
    let served = served();
    let tab = served.kernel.open_session_stream("runner");
    touch(&served.kernel, "runner");
    let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ends = Arc::clone(&over);
    let source: Source = Box::new(move || if ends.load(std::sync::atomic::Ordering::Acquire) { StreamPoll::Ended } else { StreamPoll::Waiting });
    let site = stream_site();
    let request = IoRequest::Os { op: OsOp::WatchProcess, args: Vec::new(), key: Some(host_call_key(Some("runner"), "View", RUNTIME_SINGLETON, "process")), site: Some(site), principal: None, orbital: None };
    book(&served, Some("runner"), &request, source);
    drop(tab);
    served.kernel.free_quiet_sessions();
    assert!(!served.kernel.session_ended("runner"), "the running process kept its session");
    over.store(true, std::sync::atomic::Ordering::Release);
    wake_streams();
    until("the session ended once its process did", || {
        served.kernel.free_quiet_sessions();
        served.kernel.session_ended("runner")
    });
}

#[test]
fn control_a_connected_tabs_session_is_kept_with_its_program_live_watch() {
    let served = served();
    let before = stream_requesters(&served);
    let _tab = served.kernel.open_session_stream("connected");
    touch(&served.kernel, "connected");
    let (queue, source) = queued();
    book_stream(&served, Some("connected"), "watch", source);
    served.kernel.settle_host_work();
    push_item(&queue);
    until("the watch's item ran", || no_failures(&served) && view_state_in(&served.kernel, "connected").as_deref() == Some("streamed"));
    assert!(!served.kernel.session_ended("connected"));
    assert_eq!(stream_requesters(&served), before + 1, "a connected tab's watch stays open");
}

// G-ORBITAL-CORE-260, the measured path: a viewer's live feed is a program-session stream holding the viewer's session
// stream; the viewer goes away, the feed is cancelled (`cancel-call`), the session ends quietly, and the requester goes.
#[test]
fn a_cancelled_live_feed_whose_viewer_ended_leaves_no_requester_behind() {
    let served = served();
    let before = stream_requesters(&served);
    let ended_before = table(&served.kernel, "endedSessions");
    let viewer_stream = served.kernel.open_session_stream("v2");
    let source: Source = Box::new(move || {
        let _held = &viewer_stream;
        StreamPoll::Waiting
    });
    let key = book_stream(&served, None, "live-1", source);
    assert_eq!(stream_requesters(&served), before + 1, "the live feed is booked");
    assert!(served.handles.cancel_completion(&key), "cancel-call reached the open feed");
    wake_streams();
    until("the viewer's session ended once its feed dropped", || {
        served.kernel.settle_host_work();
        table(&served.kernel, "endedSessions") == ended_before + 1
    });
    assert!(served.kernel.session_ended("v2"));
    assert_eq!(stream_requesters(&served), before, "the cancelled feed's requester was kept");
}

// Control: a live session's stream keeps its requester, and its later item runs as that viewer.
#[test]
fn control_a_live_sessions_stream_keeps_its_requester_and_its_items_run_as_that_viewer() {
    let served = served();
    let before = stream_requesters(&served);
    touch(&served.kernel, "v3");
    let (queue, source) = queued();
    book_stream(&served, Some("v3"), "feed", source);
    served.kernel.free_quiet_sessions();
    assert!(!served.kernel.session_ended("v3"));
    push_item(&queue);
    until("the item stepped the viewer's View", || no_failures(&served) && view_state_in(&served.kernel, "v3").as_deref() == Some("streamed"));
    push_item(&queue);
    until("the second item drained", || queue.lock().unwrap().is_empty() && !served.kernel.owner_work_in_flight());
    assert_eq!(stream_requesters(&served), before + 1, "a live session's stream requester was dropped");
    assert_ne!(served.kernel.program_turn().get_state("View", None).map(|s| s.current_state).as_deref(), Some("streamed"), "the item ran in the program session");
}

// Control: one session's end leaves another session's stream requester and its items alone.
#[test]
fn control_one_sessions_end_leaves_another_sessions_stream_alone() {
    let served = served();
    let before = stream_requesters(&served);
    touch(&served.kernel, "v4");
    touch(&served.kernel, "v5");
    let (_gone, gone_source) = queued();
    let (kept, kept_source) = queued();
    book_stream(&served, Some("v4"), "feed", gone_source);
    book_stream(&served, Some("v5"), "feed", kept_source);
    assert_eq!(stream_requesters(&served), before + 2);
    served.kernel.free_session("v4");
    assert!(stream_requesters(&served) > before, "the other session's requester went with the ended one");
    push_item(&kept);
    until("the other session's item stepped its View", || no_failures(&served) && view_state_in(&served.kernel, "v5").as_deref() == Some("streamed"));
    assert!(!served.kernel.session_ended("v5"));
}

// G-ORBITAL-CORE-260: a stream that ends by failing leaves no requester behind, as one that ends does.
#[test]
fn a_stream_that_fails_leaves_no_requester_behind() {
    let served = served();
    let before = stream_requesters(&served);
    let mut polls = VecDeque::from([StreamPoll::Failed("the source broke".to_string())]);
    let gate = Arc::new(Mutex::new(false));
    let armed = Arc::clone(&gate);
    let source: Source = Box::new(move || if *armed.lock().unwrap() { polls.pop_front().unwrap_or(StreamPoll::Waiting) } else { StreamPoll::Waiting });
    book_stream(&served, None, "failing", source);
    assert_eq!(stream_requesters(&served), before + 1, "the stream is booked");
    *gate.lock().unwrap() = true;
    wake_streams();
    until("the failed stream's requester went", || stream_requesters(&served) == before);
}
