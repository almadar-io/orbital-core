//! EXEC-CONC-14 (owner 2026-12-01, "Refuse, Erlang's way"): on a kernel whose host serves owners, a dispatch nested in
//! place that would step another owner's state is refused naming the edge, on the program's and a row kernel as on a
//! session kernel; it steps nothing in place and no foreign step is counted. A kernel no host serves owners for runs
//! the same nesting in place, as the one-kernel schedule always has.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::{DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
use orbital_core_runtime::resumable::{drive_asked, drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

const BOUND: std::time::Duration = std::time::Duration::from_secs(30);

fn joined<T>(what: &str, handle: std::thread::JoinHandle<T>) -> T {
    let deadline = std::time::Instant::now() + BOUND;
    while !handle.is_finished() {
        assert!(std::time::Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    handle.join().unwrap()
}

/// `Outer`'s `ASK` makes an unkeyed `call-service` the host answers in place; `Desk`'s `GO` sends `WORK` to the keyed row
/// `Line` its payload names. All three are the program's (`boot`).
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "nested-crossings", "typeContractVersion": 1, "orbitals": [
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
              { "name": "Desk", "linkedEntity": "Job",
                "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
              { "name": "Line", "linkedEntity": "Job",
                "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "worked" }], "transitions": [
                    { "from": "idle", "to": "worked", "event": "WORK" }] } },
              { "name": "Outer", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "ASK", "effects": [["call-service", "gate", "wait", {}]] }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }, { "ref": "Outer" }] }] }
    ] }))
    .unwrap()
}

fn config() -> orbital_core_runtime::config::KernelConfig {
    orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    }
}

/// The program on a kernel whose host serves its owners, and the host's answerer.
fn served() -> (Arc<RuntimeKernel>, Arc<dyn CompletionAnswerer>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config());
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let answer: Arc<dyn CompletionAnswerer> = native;
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        Arc::clone(&answer),
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    (kernel, answer, sink, handles)
}

fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
    outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect()
}

/// `Outer`'s `ASK` driven to its end on this thread in the program session, its `call-service` answered in place by
/// `Desk`'s `GO` to row `k1`, started beside the parked outer: the outer's end and what the nested `GO` came to.
fn nested_go(kernel: &RuntimeKernel, other: &dyn Fn(&IoRequest) -> IoAnswer) -> (Result<(), String>, Option<Result<Vec<(String, String, String)>, String>>) {
    let nested = RefCell::new(None);
    let answer = |ask: &orbital_core_runtime::kernel::Answering, request: &IoRequest| match request {
        IoRequest::CallService { key: None, .. } => {
            let go = kernel.program_turn()
                .answering(ask)
                .start_dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap(), None, None)
                .and_then(|progress| drive_blocking(kernel, progress, other));
            *nested.borrow_mut() = Some(go.map(|outcomes| steps(&outcomes)).map_err(|e| e.to_string()));
            IoAnswer::Service(Ok(Value::Null))
        }
        request => other(request),
    };
    let outer = kernel.program_turn().start_dispatch("Outer", None, "ASK", Value::Null, None, None).and_then(|progress| drive_asked(kernel, progress, &answer));
    (outer.map(|_| ()).map_err(|e| e.to_string()), nested.into_inner())
}

fn line_state(kernel: &RuntimeKernel) -> Option<String> {
    kernel.program_turn().get_state("Line", Some("k1")).map(|state| state.current_state)
}

// A dispatch a host starts into the program's process while it answers that process's own parked dispatch in place
// (S9f, owner 2026-12-02): a process runs one message at a time, so a raw host start into a held process is refused as
// `ProcessBusy` (DISPATCH_REFUSED), never run beside the parked one. The outer dispatch ends whole, the refused dispatch
// reached no row (the row stays idle), and no foreign step, nested step or held-lane fallback is counted (those keys
// read 0). Nested crossings stay refused for a raw start answering its holder's host ask (`owners.rs`,
// `an_entry_on_a_stepping_thread_is_refused_unless_it_answers_its_holders_ask`); a dispatch posted from a turn is a
// message to its process (EXEC-CONC-14), never a run in place.
#[test]
fn a_dispatch_started_into_the_program_process_while_its_parked_dispatch_is_answered_is_refused_as_busy() {
    let (kernel, answer, sink, _handles) = served();
    let _ = kernel.start_owners();
    let (outer, nested) = {
        let scope = sink.begin_dispatch();
        let other = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
        nested_go(&kernel, &other)
    };
    assert_eq!(outer, Ok(()), "the outer dispatch did not end (nested: {nested:?})");
    match nested {
        Some(Err(refused)) => assert!(refused.contains("busy with a host-driven dispatch"), "the host's dispatch was refused for another reason: {refused}"),
        other => panic!("the host's dispatch was not refused as busy: {other:?}"),
    }
    assert_eq!(line_state(&kernel), None, "the refused dispatch reached the keyed row");
}

// Control: on a served kernel the same `GO` from an outermost dispatch on the program's kernel, nested in nothing, is not
// refused: it reaches the row.
#[test]
fn control_an_outermost_program_dispatch_reaching_the_row_is_not_refused() {
    let (kernel, answer, sink, _handles) = served();
    let _ = kernel.start_owners();
    let scope = sink.begin_dispatch();
    let other = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
    let go = kernel.program_turn()
        .start_dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap(), None, None)
        .and_then(|progress| drive_blocking(&kernel, progress, &other));
    assert!(go.is_ok(), "an outermost dispatch was refused: {go:?}");
    drop(scope);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while line_state(&kernel).as_deref() != Some("worked") {
        assert!(std::time::Instant::now() < deadline, "the row never stepped: {:?}", line_state(&kernel));
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// A viewer's `View` sends `WORK` to the keyed row `Mid` (which asks the host as `mid`, then emits `INNER` to the keyed row
/// `Leaf`, which asks the host as `leaf`) and `SOLO` straight to `Leaf`.
fn nested_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "nested-asks", "typeContractVersion": 1, "orbitals": [
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [
                  { "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "leaf", "type": "string" }] },
                  { "event": "SOLO", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "WORK", { "key": "@payload.key", "leaf": "@payload.leaf" }]] },
                  { "from": "idle", "to": "idle", "event": "ALONE", "effects": [["emit", "SOLO", { "key": "@payload.key" }]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
              { "name": "Mid", "linkedEntity": "Job",
                "emits": [{ "event": "INNER", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }], "transitions": [
                    { "from": "idle", "to": "asked", "event": "WORK", "effects": [
                        ["call-service", "svc", "ask", { "who": "mid" }],
                        ["emit", "INNER", { "key": "@payload.leaf" }]] }] } },
              { "name": "Leaf", "linkedEntity": "Job",
                "listens": [
                    { "event": "INNER", "triggers": "ASK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Mid" } },
                    { "event": "SOLO", "triggers": "ASK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }], "transitions": [
                    { "from": "idle", "to": "asked", "event": "ASK", "effects": [["call-service", "svc", "ask", { "who": "leaf" }]] }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Mid" }, { "ref": "Leaf" }] }] }
    ] }))
    .unwrap()
}

/// The program on a kernel whose host serves its owners (or runs them on the calling thread), with a host that answers
/// every `svc.ask` with the name its asker gave and records each ask.
struct Asking {
    kernel: Arc<RuntimeKernel>,
    asked: Arc<Mutex<Vec<String>>>,
    _sink: Arc<KernelCompletionSink>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn asking(calling_thread: bool) -> Asking {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config());
    kernel.register_schema(nested_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let asked = Arc::clone(&asked);
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::CallService { method, args, .. } if method == "ask" => {
                let who = serde_json::to_value(args).ok().and_then(|args| args["who"].as_str().map(str::to_string)).unwrap_or_default();
                asked.lock().unwrap().push(who.clone());
                IoAnswer::Service(Ok(Value::from(who.as_str())))
            }
            other => native.answer(ask, other),
        })
    };
    let sink = KernelCompletionSink::new(
        kernel.clone(),
        Arc::clone(&answer),
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    );
    let sink = Arc::new(if calling_thread { sink.on_calling_thread() } else { sink });
    handles.completions.set_sink(sink.clone());
    if !calling_thread {
        let _ = kernel.start_owners();
    }
    Asking { kernel, asked, _sink: sink, _handles: handles }
}

type Played = Vec<(String, String, String, Vec<(String, serde_json::Value)>)>;

/// Every executed step of the viewer's `event` with the `who` of each `svc.ask` it made and what the host answered it.
fn play(world: &Asking, event: &str, body: serde_json::Value) -> Played {
    let outcomes = world.kernel.host_turn(Some("s1")).dispatch("View", None, event, from_json_value(&body).unwrap()).expect("the viewer's dispatch ended");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while world.kernel.owner_work_in_flight() {
        assert!(std::time::Instant::now() < deadline, "owner work never ended");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    outcomes
        .iter()
        .filter(|(_, r)| r.executed)
        .map(|(t, r)| {
            let asks = r
                .effect_results
                .iter()
                .filter_map(|er| match &er.effect {
                    Effect::CallService { args, .. } => {
                        let who = serde_json::to_value(args).ok()?["who"].as_str()?.to_string();
                        Some((who, er.return_value.as_ref().and_then(|v| serde_json::to_value(v).ok()).unwrap_or(serde_json::Value::Null)))
                    }
                    _ => None,
                })
                .collect();
            (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone(), asks)
        })
        .collect()
}

fn asks_of(played: &Played) -> Vec<(String, serde_json::Value)> {
    played.iter().flat_map(|(.., asks)| asks.clone()).collect()
}

fn asked_sorted(world: &Asking) -> Vec<String> {
    let mut asked = world.asked.lock().unwrap().clone();
    asked.sort();
    asked
}

// EXEC-CALL-1, EXEC-CONC-2: a called unit that itself calls another owner's unit, both asking the host, ends the same on a
// served kernel and on one that runs its owners on the calling thread, and each ask is answered to the unit that made it.
#[test]
fn a_called_unit_that_calls_another_owners_unit_gives_the_same_outcomes_on_both_schedulers_and_each_ask_is_answered_to_its_asker() {
    let body = json!({ "key": "m1", "leaf": "l1" });
    let (served, here) = (asking(false), asking(true));
    let (on_served, on_here) = (play(&served, "HIT", body.clone()), play(&here, "HIT", body));
    assert_eq!(on_here, on_served, "the two schedulers gave different outcomes");
    for (played, world) in [(&on_served, &served), (&on_here, &here)] {
        let mut asks = asks_of(played);
        asks.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(asks, vec![("leaf".to_string(), json!("leaf")), ("mid".to_string(), json!("mid"))], "an ask was answered to another unit: {played:?}");
        assert_eq!(asked_sorted(world), vec!["leaf".to_string(), "mid".to_string()], "each unit asked the host once");
        assert!(played.iter().any(|(t, _, state, _)| t == "Mid" && state == "asked"), "the called unit did not step: {played:?}");
        assert!(played.iter().any(|(t, _, state, _)| t == "Leaf" && state == "asked"), "the unit the called unit called did not step: {played:?}");
    }
}

// Control: one called unit asking the host, nothing nested, gives the same outcomes on both and its ask is answered to it.
#[test]
fn control_a_called_unit_that_asks_the_host_alone_gives_the_same_outcomes_on_both_schedulers() {
    let body = json!({ "key": "l2" });
    let (served, here) = (asking(false), asking(true));
    let (on_served, on_here) = (play(&served, "ALONE", body.clone()), play(&here, "ALONE", body));
    assert_eq!(on_here, on_served, "the two schedulers gave different outcomes");
    for (played, world) in [(&on_served, &served), (&on_here, &here)] {
        assert_eq!(asks_of(played), vec![("leaf".to_string(), json!("leaf"))], "the ask was not answered to its asker: {played:?}");
        assert_eq!(asked_sorted(world), vec!["leaf".to_string()]);
    }
}

// G-ORBITAL-CORE-323 (b): a host's raw start into a process another host run holds is deposited in that process's mailbox
// (`post_host_run`), never run beside the holder and never a thread blocked: it has not run while the holder holds, and
// runs once the holder has released.
#[test]
fn a_host_run_posted_to_a_process_a_host_run_holds_runs_after_the_holder_releases() {
    let (kernel, answer, sink, _handles) = served();
    let _ = kernel.start_owners();
    let (holding_tx, holding_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (ran_tx, ran_rx) = std::sync::mpsc::channel::<bool>();
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let holder = {
        let (kernel, sink, answer) = (Arc::clone(&kernel), Arc::clone(&sink), Arc::clone(&answer));
        std::thread::spawn(move || {
            let scope = sink.begin_dispatch();
            let other = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
            let answered = |request: &IoRequest| match request {
                IoRequest::CallService { key: None, .. } => {
                    holding_tx.send(()).unwrap();
                    release_rx.recv_timeout(BOUND).expect("the test releases the holder");
                    IoAnswer::Service(Ok(Value::Null))
                }
                request => other(request),
            };
            let run = kernel.program_turn().start_dispatch("Outer", None, "ASK", Value::Null, None, None).and_then(|progress| drive_blocking(&kernel, progress, &answered));
            drop(scope);
            run.map(|_| ()).map_err(|e| e.to_string())
        })
    };
    holding_rx.recv_timeout(BOUND).expect("the holder reached its host ask");
    assert!(kernel.host_run_waits(None), "control: the holder's run holds the program's process");
    let seen = Arc::clone(&released);
    kernel.post_host_run(None, false, Box::new(move |_| ran_tx.send(seen.load(std::sync::atomic::Ordering::SeqCst)).unwrap()));
    assert_eq!(kernel.queued_program_messages(), 1, "the posted run does not wait in the program's mailbox");
    assert!(matches!(ran_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)), "the posted run ran beside the holder");
    released.store(true, std::sync::atomic::Ordering::SeqCst);
    release_tx.send(()).unwrap();
    assert_eq!(joined("the holder ended", holder), Ok(()), "the holding dispatch ended whole");
    assert!(ran_rx.recv_timeout(BOUND).expect("the posted run ran once the holder released"), "the posted run ran before the holder was released");
}

// G-ORBITAL-CORE-323 (b): a dispatch posted into a process a host run holds is a message in that process's mailbox, never
// refused: it waits there and runs once the holder has released.
#[test]
fn a_dispatch_posted_to_a_process_a_host_run_holds_runs_after_the_holder_releases() {
    let (kernel, answer, sink, _handles) = served();
    let _ = kernel.start_owners();
    let (holding_tx, holding_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = {
        let (kernel, sink, answer) = (Arc::clone(&kernel), Arc::clone(&sink), Arc::clone(&answer));
        std::thread::spawn(move || {
            let scope = sink.begin_dispatch();
            let other = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
            let answered = |request: &IoRequest| match request {
                IoRequest::CallService { key: None, .. } => {
                    holding_tx.send(()).unwrap();
                    release_rx.recv_timeout(BOUND).expect("the test releases the holder");
                    IoAnswer::Service(Ok(Value::Null))
                }
                request => other(request),
            };
            let run = kernel.program_turn().start_dispatch("Outer", None, "ASK", Value::Null, None, None).and_then(|progress| drive_blocking(&kernel, progress, &answered));
            drop(scope);
            run.map(|_| ()).map_err(|e| e.to_string())
        })
    };
    holding_rx.recv_timeout(BOUND).expect("the holder reached its host ask");
    let payload = from_json_value(&json!({ "key": "k1" })).unwrap();
    let start: DispatchStart = Box::new(move |turn| turn.start_dispatch("Desk", None, "GO", payload, None, None));
    let reply = kernel.program_turn().post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program);
    assert_eq!(kernel.queued_program_messages(), 1, "the posted dispatch waits in the program's mailbox");
    assert_eq!(line_state(&kernel), None, "the posted dispatch ran beside the holder");
    release_tx.send(()).unwrap();
    assert_eq!(joined("the holder ended", holder), Ok(()), "the holding dispatch ended whole");
    let (replied_tx, replied_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || replied_tx.send(reply.wait().map(|_| ()).map_err(|e| e.to_string())));
    replied_rx.recv_timeout(BOUND).expect("the posted dispatch was never answered").expect("the posted dispatch ran once the holder released");
    assert_eq!(line_state(&kernel).as_deref(), Some("worked"));
}
