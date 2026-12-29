//! EXEC-STORE-4 / EXEC-CONC-10: a store ask whose driver defers its own keyed ask, pinned before the ask becomes a call
//! by reference. The driver's answer comes only from a deferred host ask this test completes; order is decided by a
//! controlled schedule, and a bounded wait only says that something which must end did end.
use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, DispatchScope, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_asked, drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::cell::RefCell;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// What `Desk` reported of its `LOOK`: `seen`, or `unseen: <error>`; `Err` when the dispatch itself failed.
type Looked = Result<Option<String>, String>;

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

/// `Desk` fetches the store-bound `Ticket` t1 and reports what it saw as `LOOKED`. `Outer` asks an unkeyed
/// `call-service` the host answers in place, and does nothing on `TOUCH`. The `Rows` driver answers `ROW_READ` only
/// once its keyed `os/wait` completes.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "store-calls", "typeContractVersion": 1, "orbitals": [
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
                  { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "LOOKED", { "outcome": ["str/concat", "unseen: ", "@payload.error"] }]] },
                  { "from": "idle", "to": "idle", "event": "TOUCH" }] } },
            { "name": "Outer", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ASK", "effects": [["call-service", "gate", "wait", {}]] },
                  { "from": "idle", "to": "idle", "event": "TOUCH" }] } }],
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

/// The program on a kernel whose host runs its owners: every keyed, routed `os/*` ask defers and is recorded with its
/// call site, and every completion's dispatch is reported by its event.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    ran: Arc<Mutex<Vec<String>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    serving(crate::support::threads_config())
}

/// `call-service` reaches the host only on a kernel configured with a service handler: without one the executor fails
/// the call in the kernel ("no service handler configured") and the host is never asked.
fn served_answering_calls() -> Served {
    serving(orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    })
}

fn serving(config: orbital_core_runtime::config::KernelConfig) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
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
    let ran: Arc<Mutex<Vec<String>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let ran = Arc::clone(&ran);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {
            ran.lock().unwrap().push(event.to_string());
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, ran, _handles: handles }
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

/// Wait for a state another thread is about to reach; nothing is asserted on how long it took.
fn until(what: &str, ready: impl Fn() -> bool) {
    assert!(within_bound(ready), "never reached: {what}");
}

fn within_bound(ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + BOUND;
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn passes(schedule: &Schedule, point: &str) -> usize {
    schedule.passed().iter().filter(|p| p.as_str() == point).count()
}

/// Let each kernel stopped at a point pass, one at a time, until one is stopped at `point` (left stopped there).
fn step_until_parked_at(schedule: &Schedule, point: &str) {
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|p| p == point) {
            return;
        }
        let next = parked[0].clone();
        let before = passes(schedule, &next);
        schedule.allow(&next);
        until(&format!("{next} passed"), || passes(schedule, &next) > before);
    }
}

/// Let every stopped point but a `:reply-wait` pass, one at a time, until `done`: a driver's pass runs on its frame's
/// worker, on the row kernel the frame's key chose, while its asker waits for the reply.
fn step_others_until(schedule: &Schedule, done: impl Fn() -> bool) {
    until("the stepped kernels reached the state", || {
        if done() {
            return true;
        }
        if let Some(next) = schedule.await_parked(0).into_iter().find(|p| !p.ends_with(":reply-wait")) {
            let before = passes(schedule, &next);
            schedule.allow(&next);
            until(&format!("{next} passed"), || passes(schedule, &next) > before);
        }
        false
    });
}

/// The driver deferred its keyed ask and its pass, a message of the frame's mailbox, has ended.
fn driver_pass_ended(served: &Served) -> bool {
    !served.asked.lock().unwrap().is_empty() && store_tables(served)[2] == 0
}

/// The driver's deferred keyed ask: its key and call site.
fn deferred(served: &Served) -> (String, CallSite) {
    until("the store driver deferred its keyed ask", || !served.asked.lock().unwrap().is_empty());
    served.asked.lock().unwrap()[0].clone()
}

fn complete_on_a_thread(served: &Served, (key, site): (String, CallSite)) -> std::thread::JoinHandle<()> {
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 })))))
}

/// `Desk`'s `LOOK` driven to its end on a thread of its own, as a host drives a request: an outermost dispatch in
/// `session` (`None`: the program session).
fn look_on_a_thread(served: &Served, session: Option<&'static str>) -> Receiver<Looked> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
    std::thread::spawn(move || {
        let turn = kernel.host_turn(session);
        let result = if session.is_some() {
            let start: DispatchStart = event_start("Desk".into(), None, "LOOK".into(), Value::Null, None, None, None);
            turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait()
        } else {
            let scope = sink.begin_dispatch();
            let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
            turn.start_dispatch("Desk", None, "LOOK", Value::Null, None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask))
        };
        let _ = tx.send(result.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
    });
    rx
}

/// The host answers `Outer`'s unkeyed `call-service` in place by starting `Desk`'s `LOOK` on the same thread: a start into
/// the process whose parked dispatch it is answering. `held` records whether the session's own next message, sent by the
/// answering thread as the nesting began, was refused with a named end (the thread's wait on it would be its own answer's
/// wait) rather than queued.
fn serve_nesting(kernel: &Arc<RuntimeKernel>, scope: &DispatchScope, answer: &dyn CompletionAnswerer, nested: &RefCell<Option<Looked>>, held: &std::cell::Cell<Option<bool>>, session: Option<&str>, ask: &orbital_core_runtime::kernel::Answering, request: &IoRequest) -> IoAnswer {
    match request {
        IoRequest::CallService { key: None, .. } => {
            let own_next = match (held.get().is_none(), session) {
                (true, Some(session)) => {
                    let start = event_start("Outer".into(), None, "TOUCH".into(), Value::Null, None, None, None);
                    kernel.host_turn(Some(session)).answering(ask).send_viewer_dispatch(ViewerDispatch::new(Some(session.to_string()), None, start)).ok()
                }
                _ => None,
            };
            let result = kernel.host_turn(session)
                .answering(ask)
                .start_dispatch("Desk", None, "LOOK", Value::Null, None, None)
                .and_then(|progress| drive_asked(kernel, progress, &|ask, inner| serve_nesting(kernel, scope, answer, nested, held, session, ask, inner)));
            if let Some(reply) = own_next {
                let refused = reply.wait().err().is_some_and(|error| error.to_string().contains("waits on the host's answer"));
                held.set(Some(refused));
            }
            *nested.borrow_mut() = Some(result.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
            IoAnswer::Service(Ok(Value::Null))
        }
        other => scope.answer(&|inner| answer.answer(ask, inner), other),
    }
}

fn queued_dispatches(kernel: &RuntimeKernel) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == "viewerDispatchesQueued").unwrap_or_else(|| panic!("no viewer dispatch table: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// `Outer`'s `ASK` in `session` on a thread of its own: its end, what the nested `LOOK` reported, and whether the
/// session's own next message waited behind the parked outer.
fn nested_look_on_a_thread(served: &Served, session: &'static str) -> Receiver<(Result<(), String>, Option<Looked>, Option<bool>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(session));
        let scope = sink.begin_dispatch();
        let nested = RefCell::new(None);
        let held = std::cell::Cell::new(None);
        let outer = turn
            .start_dispatch("Outer", None, "ASK", Value::Null, None, None)
            .and_then(|progress| drive_asked(&kernel, progress, &|ask, request| serve_nesting(&kernel, &scope, &*answer, &nested, &held, Some(session), ask, request)));
        drop(scope);
        let _ = tx.send((outer.map(|_| ()).map_err(|e| e.to_string()), nested.into_inner(), held.get()));
    });
    rx
}

// EXEC-CONC-1 (S9f, owner 2026-12-02): a process runs one message at a time. The host answers `Outer`'s unkeyed ask by
// starting a dispatch into the very session whose parked dispatch it is answering: that start is refused as busy (it would
// run beside the parked one), never run in place, so no store ask of it is ever made and no driver defers. The session's own
// next message the answering thread sends is admitted beside the parked dispatch, as a call, and runs (EXEC-CONC-3, amended
// 2026-12-05), never queued behind the answer it keeps waiting for.
// The outer dispatch ends whole. (Replaces the pre-S9f test that a nested in-place dispatch's store ask waits for the
// driver's deferred reply; an outermost dispatch's does, see the control below.)
#[test]
fn a_dispatch_a_host_starts_into_the_session_whose_parked_dispatch_it_answers_is_refused_busy() {
    let served = served_answering_calls();
    let asker = nested_look_on_a_thread(&served, "tab-a");
    let (outer, nested, held) = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asking dispatch did not end within {BOUND:?}"));
    assert_eq!(outer, Ok(()), "the outer dispatch ran to its end (nested: {nested:?})");
    match nested {
        Some(Err(refused)) => assert!(refused.contains("busy with a host-driven dispatch"), "the host's dispatch was refused for another reason: {refused}"),
        other => panic!("the host's dispatch into the held session was not refused as busy: {other:?}"),
    }
    assert_eq!(held, Some(false), "the session's own next message, sent by the answering thread, did not run beside the parked dispatch");
    assert!(served.asked.lock().unwrap().is_empty(), "a refused dispatch reached its store driver");
}

/// `Outer`'s `ASK` in the program session on a thread of its own, its `call-service` answered in place by a nested
/// `LOOK` on the program's kernel: the outer's end and what the nested `LOOK` ended with.
fn nested_program_look_on_a_thread(served: &Served) -> Receiver<(Result<(), String>, Option<Looked>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, sink, answer) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer));
    std::thread::spawn(move || {
        let scope = sink.begin_dispatch();
        let nested = RefCell::new(None);
        let held = std::cell::Cell::new(None);
        let outer = kernel.program_turn()
            .start_dispatch("Outer", None, "ASK", Value::Null, None, None)
            .and_then(|progress| drive_asked(&kernel, progress, &|ask, request| serve_nesting(&kernel, &scope, &*answer, &nested, &held, None, ask, request)));
        drop(scope);
        let _ = tx.send((outer.map(|_| ()).map_err(|e| e.to_string()), nested.into_inner()));
    });
    rx
}

// EXEC-CONC-1 (S9f, owner 2026-12-02): the same on the program's process. A dispatch the host starts into the Program while
// it answers the Program's own parked dispatch is refused busy; it reaches no store driver, so none defers.
#[test]
fn a_dispatch_a_host_starts_into_the_program_whose_parked_dispatch_it_answers_is_refused_busy() {
    let served = served_answering_calls();
    let asker = nested_program_look_on_a_thread(&served);
    let (outer, nested) = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the outer dispatch did not end within {BOUND:?}"));
    assert_eq!(outer, Ok(()), "the outer dispatch ran to its end (nested: {nested:?})");
    match nested {
        Some(Err(refused)) => assert!(refused.contains("busy with a host-driven dispatch"), "the host's dispatch was refused for another reason: {refused}"),
        other => panic!("the host's dispatch into the held program was not refused as busy: {other:?}"),
    }
    assert!(served.asked.lock().unwrap().is_empty(), "a refused dispatch reached its store driver");
}

// Control: the same ask from an outermost dispatch in the same session parks until the driver replies.
#[test]
fn control_an_outermost_dispatchs_store_ask_parks_until_the_driver_replies_from_deferred_work() {
    let served = served();
    let asker = look_on_a_thread(&served, Some("tab-a"));
    let completer = complete_on_a_thread(&served, deferred(&served));
    let seen = asker
        .recv_timeout(BOUND)
        .unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after its driver's ask completed"));
    completer.join().unwrap();
    assert_eq!(seen, Ok(Some("seen".to_string())));
}

// The guarantee `a_deferred_driver_completion_waits_in_its_owners_mailbox_while_that_owner_is_inside_another_unit` pinned
// on the program's kernel holds on the frame's row kernel now: `store_calls::a_deferred_driver_completion_waits_while_
// its_frames_kernel_is_inside_another_frames_unit`.

// Control: with the owner idle, the driver's completion runs and the asker has its reply without waiting on anything
// the test holds.
#[test]
fn control_a_deferred_driver_completion_with_its_owner_idle_replies_promptly() {
    let served = served();
    let asker = look_on_a_thread(&served, None);
    complete_on_a_thread(&served, deferred(&served)).join().unwrap();
    let seen = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after its driver's ask completed"));
    assert_eq!(seen, Ok(Some("seen".to_string())));
}

/// A program-session `LOOK` held by the schedule until it is parked on its driver's reply, then let run free: the
/// asker's channel and the driver's deferred ask.
/// What the asker heard once its call ended by `ending`: the reply, the host ending the driver's ask, or the program registered again.
fn assert_call_ended(looked: &Looked, ending: &str) {
    match ending {
        "reply" => assert_eq!(looked, &Ok(Some("seen".to_string())), "the replied call did not answer the reply"),
        "ended" => assert!(matches!(looked, Ok(Some(text)) if text.starts_with("unseen: ") && text.contains("store driver Rows")), "the ended call did not fail on its route naming its driver: {looked:?}"),
        _ => assert_ne!(looked, &Ok(Some("seen".to_string())), "no completion came, yet the call was answered after {ending}"),
    }
}

fn asker_parked_on_its_driver(served: &Served) -> (Receiver<Looked>, (String, CallSite)) {
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    for index in 0..16 {
        schedule.let_pass(&format!("scheduler-{index}"));
    }
    let asker = look_on_a_thread(served, None);
    step_until_parked_at(&schedule, "program:reply-wait");
    step_others_until(&schedule, || driver_pass_ended(served));
    let asked = deferred(served);
    schedule.run_free();
    (asker, asked)
}

// EXEC-STORE-4: a store ask whose driver's deferred work can no longer answer (its program registered again while the
// driver's keyed ask is open, the completion never coming) ends with a failure naming the ask instead of blocking its
// asker forever.
#[test]
fn a_store_ask_whose_driver_program_is_registered_again_ends_instead_of_waiting_forever() {
    let served = served();
    let (asker, (_, site)) = asker_parked_on_its_driver(&served);
    served.kernel.reregister_schema(program()).expect("the program registers again");
    let ended = asker.recv_timeout(BOUND);
    let looked = ended.unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after its driver's program was registered again; its ask `{}` never ended", site.entity_id));
    assert_ne!(looked, Ok(Some("seen".to_string())), "no completion came, yet the ask was answered");
    let text = format!("{looked:?}");
    assert!(text.contains(&site.entity_id) || text.contains("store driver Rows"), "the failure does not name the store ask `{}`: {text}", site.entity_id);
}

// Control: the same parked ask whose driver's completion does arrive ends with the driver's reply.
#[test]
fn control_a_parked_store_ask_whose_driver_completion_arrives_ends_with_the_reply() {
    let served = served();
    let (asker, asked) = asker_parked_on_its_driver(&served);
    complete_on_a_thread(&served, asked).join().unwrap();
    let seen = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after its driver's ask completed"));
    assert_eq!(seen, Ok(Some("seen".to_string())));
}

// EXEC-STORE-4: the host ending the driver's keyed ask without an outcome settles the driver's work with no reply, and
// the store ask fails naming its driver.
#[test]
fn a_parked_store_ask_whose_driver_ask_the_host_ends_without_an_outcome_fails() {
    let served = served();
    let (asker, (key, site)) = asker_parked_on_its_driver(&served);
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.ended(&site, &key)).join().unwrap();
    let looked = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after the host ended its driver's ask"));
    match looked {
        Ok(Some(text)) => assert!(text.starts_with("unseen: ") && text.contains("store driver Rows"), "{text}"),
        other => panic!("the ask did not fail on its route: {other:?}"),
    }
}

/// What the store call tables hold: open calls, their booked work, frame mailboxes and store calls.
fn store_tables(served: &Served) -> [u64; 4] {
    let tables = value_to_json(&served.kernel.tables_fact());
    let entries = |table: &str| {
        tables.as_array().unwrap().iter().find(|t| t["table"] == table).unwrap_or_else(|| panic!("no table {table}: {tables}"))["entries"]
            .as_f64()
            .unwrap() as u64
    };
    [entries("sharedReads"), entries("storeCallBookings"), entries("storeFrameMailboxes"), entries("storeAskFrames")]
}

fn tables_return_to_zero(served: &Served, path: &str) {
    let emptied = within_bound(|| store_tables(served) == [0; 4]);
    assert!(emptied, "after {path} the store call tables still hold [calls, bookings, frame mailboxes, frames] {:?}", store_tables(served));
}

// Every way a store call ends leaves none of its tables behind: the reply, the host ending the driver's ask, the
// driver registered again, the asking session freed while it waits.
#[test]
fn the_store_call_tables_return_to_zero_once_the_driver_replies() {
    let served = served();
    let (asker, asked) = asker_parked_on_its_driver(&served);
    assert_ne!(store_tables(&served)[..2], [0, 0], "the parked call and its booked work are counted");
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_call_ended(&asker.recv_timeout(BOUND).expect("the asker ended"), "reply");
    tables_return_to_zero(&served, "the reply");
}

#[test]
fn the_store_call_tables_return_to_zero_once_the_host_ends_the_drivers_ask() {
    let served = served();
    let (asker, (key, site)) = asker_parked_on_its_driver(&served);
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.ended(&site, &key)).join().unwrap();
    assert_call_ended(&asker.recv_timeout(BOUND).expect("the asker ended"), "ended");
    tables_return_to_zero(&served, "the host ended the driver's ask");
}

#[test]
fn the_store_call_tables_return_to_zero_once_the_driver_is_registered_again() {
    let served = served();
    let (asker, _) = asker_parked_on_its_driver(&served);
    served.kernel.reregister_schema(program()).expect("the program registers again");
    assert_call_ended(&asker.recv_timeout(BOUND).expect("the asker ended"), "registered");
    tables_return_to_zero(&served, "the driver registered again");
}

#[test]
fn the_store_call_tables_return_to_zero_once_the_asking_session_is_freed_while_it_waits() {
    let served = served();
    let asker = look_on_a_thread(&served, Some("tab-a"));
    let asked = deferred(&served);
    until("the call is parked on its driver's work", || store_tables(&served)[1] > 0);
    served.kernel.free_session("tab-a");
    complete_on_a_thread(&served, asked).join().unwrap();
    // P5-4: the asker is its session's message parked on the call, and a free nobody waits on drops it.
    assert_call_ended(&asker.recv_timeout(BOUND).expect("the asker ended"), "the asking session freed");
    tables_return_to_zero(&served, "the asking session freed");
}

/// The recorded points naming `frame`'s mailbox messages, in the order they started, on whichever kernel ran them.
fn frame_messages(schedule: &Schedule, frame: &str) -> Vec<String> {
    let infix = format!(":store-call:{frame}:");
    schedule.passed().into_iter().filter_map(|p| p.find(&infix).map(|at| p[at + infix.len()..].to_string())).collect()
}

// EXEC-STORE-4: the driver's pass is the first message of its frame's mailbox, so a completion of the frame's ask that
// the host delivers while the pass is still inside its unit waits behind the pass and runs right after it, with no gate.
// Every kernel is held, the frame's row kernel included.
#[test]
fn a_completion_mailed_before_the_drivers_pass_commits_runs_after_it() {
    let served = served();
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let asker = look_on_a_thread(&served, None);
    step_others_until(&schedule, || !served.asked.lock().unwrap().is_empty());
    let deadline = Instant::now() + BOUND;
    let inside = loop {
        if let Some(point) = schedule.await_parked(1).into_iter().find(|p| !p.ends_with(":reply-wait")) {
            break point;
        }
        assert!(Instant::now() < deadline, "the driver's pass never stopped inside its unit after it asked");
        std::thread::sleep(Duration::from_millis(2));
    };
    let asked = deferred(&served);
    let frame = asked.1.entity_id.clone();
    let completer = complete_on_a_thread(&served, asked);
    let returned = within_bound(|| completer.is_finished());
    let ran_early = served.ran.lock().unwrap().iter().any(|event| event == "WAITED");
    schedule.run_free();
    assert!(returned, "the host's completion call did not return while the driver's pass was held at {inside}");
    assert!(!ran_early, "the completion ran while the driver's pass was held at {inside}");
    let seen = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after the pass and the completion"));
    assert_eq!(seen, Ok(Some("seen".to_string())));
    let messages = frame_messages(&schedule, &frame);
    assert_eq!(messages.first().map(String::as_str), Some("pass"), "the driver's pass was not its frame's first message: {messages:?}");
    assert!(messages.get(1).is_some_and(|m| m.starts_with("completion:complete:")), "the completion did not follow the pass in the frame's mailbox: {messages:?}");
}

// Control: a completion the host delivers once the driver's pass has ended runs at once, after the pass.
#[test]
fn control_a_completion_mailed_after_the_drivers_pass_ended_runs_at_once() {
    let served = served();
    let schedule = Schedule::new();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let asker = look_on_a_thread(&served, None);
    until("the driver's pass ended", || driver_pass_ended(&served));
    let asked = deferred(&served);
    let frame = asked.1.entity_id.clone();
    complete_on_a_thread(&served, asked).join().unwrap();
    let seen = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after its driver's ask completed"));
    assert_eq!(seen, Ok(Some("seen".to_string())));
    let messages = frame_messages(&schedule, &frame);
    assert_eq!(messages.first().map(String::as_str), Some("pass"), "{messages:?}");
}

fn table(served: &Served, name: &str) -> u64 {
    let tables = value_to_json(&served.kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

/// `Desk`'s `TOUCH` in `session` on a thread of its own: its end.
fn touch_on_a_thread(served: &Served, session: String) -> Receiver<Result<(), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(&session));
        let _ = tx.send(crate::support::door::run(&turn, "Desk", None, "TOUCH", Value::Null).map(|_| ()).map_err(|e| e.to_string()));
    });
    rx
}

/// A session other than `tab-a` whose dispatches run on `tab-a`'s session kernel.
fn neighbour_of_tab_a(served: &Served) -> String {
    let place = served.kernel.place_of_viewer("tab-a");
    assert!(place.is_some(), "a served program has session places");
    (0..512).map(|i| format!("b{i}")).find(|b| served.kernel.place_of_viewer(b) == place).expect("a session on tab-a's place")
}

// EXEC-CONC-13 (owner 2026-11-30, Q1: a process in a call handles nothing else): while a session's dispatch waits on a
// call to another owner, a second dispatch of the same session's trait does not step until the first has ended.
#[test]
fn a_sessions_second_dispatch_waits_while_its_first_waits_on_a_call() {
    let served = served();
    let asker = look_on_a_thread(&served, Some("tab-a"));
    let asked = deferred(&served);
    until("the asker waits on its call holding its session's turn", || table(&served, "sessionsWaitingOnCalls") == 1);
    let second = touch_on_a_thread(&served, "tab-a".to_string());
    until("the second dispatch waits in its session's mailbox", || queued_dispatches(&served.kernel) == 1);
    assert!(second.try_recv().is_err(), "the session's second dispatch ran while its first waited on a call");
    complete_on_a_thread(&served, asked).join().unwrap();
    let seen = asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked {BOUND:?} after its driver's ask completed"));
    assert_eq!(seen, Ok(Some("seen".to_string())));
    assert_eq!(second.recv_timeout(BOUND).expect("the second dispatch ran once the first had ended"), Ok(()));
    until("the session tables return to zero", || table(&served, "sessionsWaitingOnCalls") == 0 && table(&served, "dispatchesWaitingOnSessions") == 0);
}

// Control: a dispatch of another session on the same session kernel runs to its end while the first waits on its call.
#[test]
fn control_another_sessions_dispatch_on_the_same_kernel_runs_while_one_waits_on_a_call() {
    let served = served();
    let neighbour = neighbour_of_tab_a(&served);
    let asker = look_on_a_thread(&served, Some("tab-a"));
    let asked = deferred(&served);
    until("the asker waits on its call", || table(&served, "sessionsWaitingOnCalls") == 1);
    let other = touch_on_a_thread(&served, neighbour);
    assert_eq!(other.recv_timeout(BOUND).expect("the other session's dispatch ran while the first waited"), Ok(()));
    assert!(asker.try_recv().is_err(), "the asker ended before its driver's ask completed");
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    until("the session tables return to zero", || table(&served, "sessionsWaitingOnCalls") == 0 && table(&served, "dispatchesWaitingOnSessions") == 0);
}

// The waiting session's turn is given back on every way its call ends: the host ending the driver's ask (the queued
// dispatch then runs), and the program registered again (the queued dispatch ends naming the registration).
#[test]
fn a_sessions_turn_held_for_a_call_is_given_back_when_the_call_ends_without_a_reply() {
    for ending in ["ended", "registered"] {
        let served = served();
        let asker = look_on_a_thread(&served, Some("tab-a"));
        let (key, site) = deferred(&served);
        until("the asker waits on its call", || table(&served, "sessionsWaitingOnCalls") == 1);
        let second = touch_on_a_thread(&served, "tab-a".to_string());
        until("the second dispatch waits in its session's mailbox", || queued_dispatches(&served.kernel) == 1);
        match ending {
            "ended" => {
                let sink = Arc::clone(&served.sink);
                std::thread::spawn(move || sink.ended(&site, &key)).join().unwrap();
            }
            _ => served.kernel.reregister_schema(program()).map(|_| ()).expect("the program registers again"),
        }
        assert_call_ended(&asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked after its call {ending}")), ending);
        let second = second.recv_timeout(BOUND).expect("the second dispatch was answered once the first had ended");
        match ending {
            "ended" => assert_eq!(second, Ok(()), "the second dispatch ran once the first had ended"),
            // Registering the program again ends the program: every dispatch still queued for it ends with the named end.
            _ => assert!(second.as_ref().err().is_some_and(|why| why.contains("registered again")), "the queued dispatch was not ended naming the registration: {second:?}"),
        }
        until("the session tables return to zero", || table(&served, "sessionsWaitingOnCalls") == 0 && table(&served, "dispatchesWaitingOnSessions") == 0);
    }
}

/// The program on a kernel whose dispatch clock the test moves, from 1000 ms, with the host's per-key tables reported.
fn served_on_a_clock() -> (Served, Arc<std::sync::atomic::AtomicU64>) {
    let now = Arc::new(std::sync::atomic::AtomicU64::new(1_000));
    let read = Arc::clone(&now);
    let clock: orbital_core_runtime::config::DispatchClock = Arc::new(move || read.load(std::sync::atomic::Ordering::SeqCst) as f64);
    let served = serving(orbital_core_runtime::config::KernelConfig { clock: Some(clock), ..crate::support::threads_config() });
    served.kernel.set_session_pending(Arc::new(orbital_core_runtime::os_host::completion::OsSessionPending::new(
        Arc::clone(&served._handles.completions),
        Arc::clone(&served.sink),
    )));
    (served, now)
}

/// The age of the oldest open store call and of the oldest open keyed ask.
fn oldest(served: &Served) -> [u64; 2] {
    [table(served, "storeCallsOldestMs"), table(served, "keyedAsksOldestMs")]
}

// Silence is not safe (owner 2026-11-30): an open store call and its driver's open keyed ask report their age by the
// kernel's clock, and the age is gone once the call ends, whichever way it ends.
#[test]
fn an_open_store_call_and_its_drivers_keyed_ask_report_their_age_until_the_call_ends() {
    for ending in ["reply", "ended", "registered"] {
        let (served, now) = served_on_a_clock();
        let (asker, (key, site)) = asker_parked_on_its_driver(&served);
        assert_eq!(table(&served, "keyedAsksOpen"), 1, "{ending}");
        assert_eq!(oldest(&served), [0, 0], "{ending}");
        now.store(1_400, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(oldest(&served), [400, 400], "{ending}");
        now.store(2_250, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(oldest(&served), [1_250, 1_250], "{ending}");
        match ending {
            "reply" => complete_on_a_thread(&served, (key, site)).join().unwrap(),
            "ended" => {
                let sink = Arc::clone(&served.sink);
                std::thread::spawn(move || sink.ended(&site, &key)).join().unwrap();
            }
            _ => served.kernel.reregister_schema(program()).map(|_| ()).expect("the program registers again"),
        }
        assert_call_ended(&asker.recv_timeout(BOUND).unwrap_or_else(|_| panic!("the asker is still blocked after its call {ending}")), ending);
        until(&format!("the store call's age returns to 0 after {ending}"), || oldest(&served)[0] == 0);
        if ending != "registered" {
            until(&format!("the keyed ask's age returns to 0 after {ending}"), || oldest(&served)[1] == 0 && table(&served, "keyedAsksOpen") == 0);
        }
    }
}

// Control: with nothing open, however late the clock, both ages are 0.
#[test]
fn control_with_nothing_open_both_ages_are_zero() {
    let (served, now) = served_on_a_clock();
    now.store(90_000, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(oldest(&served), [0, 0]);
    assert_eq!(table(&served, "keyedAsksOpen"), 0);
}
