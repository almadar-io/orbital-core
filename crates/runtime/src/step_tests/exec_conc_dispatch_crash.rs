//! Owner 2026-12-01 ("contain per dispatch"): on a host that runs the kernel in place, a dispatch that panics answers a
//! `crashed` error, what its completed units wrote stands, and the kernel serves the next dispatch. The panics come from
//! host-supplied callbacks the kernel calls inside a dispatch: the service handler, the dispatch clock and the dispatch
//! observer.
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::dispatch_trace::{DispatchObserver, DispatchTraceRecord};
use orbital_core_runtime::effects::{EventRequest, ServiceCaller, ServiceHandler};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{drive_blocking, BlockingHost, CallRoutes, CallSite, IoAnswer, IoRequest};
use serde_json::json;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

fn step(name: &str, effects: serde_json::Value) -> serde_json::Value {
    json!({ "name": name, "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
            "events": [{ "key": "GO", "name": "GO" }],
            "transitions": [
                { "from": "idle", "to": "done", "event": "GO", "effects": effects },
                { "from": "done", "to": "done", "event": "GO", "effects": [] }] } })
}

/// `First` marks its row and arms the host's hooks; `Boom`'s effect is a service call the host panics on; `Nest`'s
/// service call dispatches `Boom` in place; `Plain` only marks its row; `Waiter` waits on a route; `Ticker` ticks.
fn program() -> OrbitalSchema {
    let waiter = json!({ "name": "Waiter", "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "done" }],
            "events": [{ "key": "WAIT", "name": "WAIT" }, { "key": "WAITED", "name": "WAITED" }],
            "transitions": [
                { "from": "idle", "to": "waiting", "event": "WAIT", "effects": [] },
                { "from": "waiting", "to": "done", "event": "WAITED", "effects": [] }] } });
    let ticker = json!({ "name": "Ticker", "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] },
        "ticks": [{ "name": "beat", "interval": 1000, "effects": [["log", "tick"]] }] });
    from_json_value(&json!({ "name": "dispatch-crash", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" }, { "name": "first", "type": "string" },
            { "name": "boom", "type": "string" }, { "name": "plain", "type": "string" }] },
        "traits": [
            step("First", json!([["set", "@entity.first", "yes"], ["call-service", "svc", "arm", {}]])),
            step("Boom", json!([["set", "@entity.boom", "yes"], ["call-service", "svc", "boom", {}]])),
            step("Nest", json!([["call-service", "svc", "nest", {}]])),
            step("Plain", json!([["set", "@entity.plain", "yes"]])),
            step("Keyed", json!([["call-service", "svc", "work", {}, { "key": "k1", "emit": { "success": "GO" } }]])),
            waiter,
            ticker],
        "pages": [] }] }))
    .unwrap()
}

fn plain_program() -> OrbitalSchema {
    plain_program_of(None)
}

fn plain_program_of(dispatch: Option<&str>) -> OrbitalSchema {
    let mut plain = step("Plain", json!([["set", "@entity.plain", "yes"]]));
    if let Some(dispatch) = dispatch {
        plain["dispatch"] = json!(dispatch);
    }
    from_json_value(&json!({ "name": "dispatch-crash-plain", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "plain", "type": "string" }] },
        "traits": [plain],
        "pages": [] }] }))
    .unwrap()
}

/// The host's service handler: `arm` arms the hooks, `boom` panics, `nest` dispatches `Boom` in place.
struct Svc {
    armed: Arc<AtomicBool>,
    kernel: OnceLock<Weak<RuntimeKernel>>,
}

impl ServiceHandler for Svc {
    fn call(&self, _service: &str, method: &str, _args: &Value, _key: Option<&str>, _caller: Option<&ServiceCaller>) -> Result<Value, String> {
        match method {
            "arm" => {
                self.armed.store(true, Ordering::SeqCst);
                Ok(Value::Null)
            }
            "boom" => panic!("the host's service panicked inside the effect"),
            "nest" => {
                let kernel = self.kernel.get().and_then(Weak::upgrade).expect("the kernel is alive");
                crate::support::door::run(&kernel.program_turn(), "Boom", None, "GO", Value::Null).map(|_| Value::Null).map_err(|e| e.to_string())
            }
            _ => Ok(Value::Null),
        }
    }

    fn cancel(&self, _key: &str) -> Result<(), String> {
        Ok(())
    }
}

struct Bare {
    kernel: Arc<RuntimeKernel>,
    armed: Arc<AtomicBool>,
    store: Arc<dyn EntitySource>,
}

/// A bare kernel, no owners served, every dispatch in place on the caller's thread. The dispatch clock panics while armed.
fn bare() -> Bare {
    let armed = Arc::new(AtomicBool::new(false));
    let svc = Arc::new(Svc { armed: Arc::clone(&armed), kernel: OnceLock::new() });
    let clock_armed = Arc::clone(&armed);
    let config = KernelConfig {
        service_handler: Some(svc.clone() as Arc<dyn ServiceHandler>),
        clock: Some(Arc::new(move || {
            if clock_armed.load(Ordering::SeqCst) {
                panic!("the host's clock panicked");
            }
            1_000.0
        })),
        ..crate::support::config()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, Arc::clone(&store), config);
    kernel.register_schema(program()).unwrap();
    let _ = svc.kernel.set(Arc::downgrade(&kernel));
    Bare { kernel, armed, store }
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// The tables a dispatch holds entries in only while it runs or parks: back where they were once it crashed.
const HELD: [&str; 15] = [
    "askIdentities", "deferredAsks", "mailboxes",
    "programInbox", "askerInbox", "renderScopes", "keyedParks", "mountHeld", "mountAwaiting",
    "ownerCallsOpen", "ownerCallersWaiting", "parkedCalls", "memEntries", "dispatchPeaks", "yieldedTurns",
];

fn held(kernel: &RuntimeKernel) -> Vec<(&'static str, u64)> {
    HELD.iter().map(|name| (*name, table(kernel, name))).collect()
}

fn state(kernel: &RuntimeKernel, trait_name: &str) -> String {
    kernel.program_turn().get_state(trait_name, None).map(|s| s.current_state).unwrap_or_default()
}

fn field(kernel: &RuntimeKernel, trait_name: &str, name: &str) -> serde_json::Value {
    value_to_json(&kernel.program_turn().snapshot_trait(trait_name, None).entity)[name].clone()
}

/// The answer of a dispatch that should have crashed: a `crashed` error, never a panic out of the kernel.
fn crashed<T, E: std::fmt::Display>(what: &str, ran: std::thread::Result<Result<T, E>>) -> String {
    match ran {
        Err(_) => panic!("{what}: the panic unwound out of the kernel instead of answering crashed"),
        Ok(Ok(_)) => panic!("{what}: the dispatch succeeded"),
        Ok(Err(error)) => {
            let error = error.to_string();
            assert!(error.contains("crashed"), "{what}: the error names the crash: {error}");
            error
        }
    }
}

/// The kernel serves the next dispatch, from another thread so anything the crash left held would block it.
fn serves_next(kernel: &Arc<RuntimeKernel>) {
    let (sent, got) = std::sync::mpsc::channel();
    let next = Arc::clone(kernel);
    std::thread::spawn(move || {
        let ran = crate::support::door::run(&next.program_turn(), "Plain", None, "GO", Value::Null).map(|outcomes| outcomes.iter().any(|(t, r)| t == "Plain" && r.executed)).map_err(|e| e.to_string());
        let _ = sent.send(ran);
    });
    let ran = got.recv_timeout(Duration::from_secs(30)).expect("the next dispatch ran: the crash left nothing held");
    assert_eq!(ran, Ok(true), "the next dispatch stepped");
}

/// The host's answers: each ask of its own kind from the kernel's store; the call `arm` arms the hooks.
fn answer(bare: &Bare) -> impl Fn(&IoRequest) -> IoAnswer {
    let (armed, store) = (Arc::clone(&bare.armed), Arc::clone(&bare.store));
    move |request: &IoRequest| match request {
        IoRequest::CallService { method, .. } if method == "arm" => {
            armed.store(true, Ordering::SeqCst);
            IoAnswer::Service(Ok(Value::Null))
        }
        other => BlockingHost { source: &*store, service: None, substrate: None }.answer(other),
    }
}

#[test]
fn a_dispatch_whose_second_unit_panics_answers_crashed_and_the_kernel_serves_the_next() {
    let bare = bare();
    let before = held(&bare.kernel);
    let traits = ["First".to_string(), "Boom".to_string()];
    let ran = catch_unwind(AssertUnwindSafe(|| {
        let start = orbital_core_runtime::kernel::viewer_dispatch::each_event_start(traits.to_vec(), None, "GO".to_string(), Value::Null);
        crate::support::door::run_start(&bare.kernel.program_turn(), None, start)
    }));
    crashed("Boom's seed began on an armed clock", ran);
    bare.armed.store(false, Ordering::SeqCst);
    assert_eq!(state(&bare.kernel, "First"), "done", "the unit that completed before the panic stands");
    assert_eq!(field(&bare.kernel, "First", "first"), "yes", "its write stands");
    assert_ne!(state(&bare.kernel, "Boom"), "done", "the panicking unit stepped nothing");
    assert_eq!(table(&bare.kernel, "dispatchesCrashed"), 1);
    assert_eq!(held(&bare.kernel), before, "no table keeps what the crashed dispatch held");
    serves_next(&bare.kernel);
    assert_eq!(held(&bare.kernel), before);
}

// EXEC-STEP-7: a step's transition commits before its effects run, so a panic in an effect leaves the new state standing,
// as a thrown effect does; the step's own `set` writes never reach its row.
#[test]
fn a_panic_inside_an_effect_answers_crashed_and_the_steps_writes_stay_unwritten() {
    let bare = bare();
    let before = held(&bare.kernel);
    let ran = catch_unwind(AssertUnwindSafe(|| crate::support::door::run(&bare.kernel.program_turn(), "Boom", None, "GO", Value::Null)));
    crashed("the service panicked inside Boom's effect", ran);
    assert_eq!(state(&bare.kernel, "Boom"), "done", "the transition committed before its effects, as for a thrown effect");
    assert!(field(&bare.kernel, "Boom", "boom").is_null(), "the panicking step's set never reached its row");
    assert_eq!(held(&bare.kernel), before);
    serves_next(&bare.kernel);
}

// EXEC-CONC-14 (W19b): a service answered inside Nest's step dispatches back into the program that step holds. Nothing
// could answer it while the step waits, so it is refused, never run in place: Boom never runs, nothing crashes, and the
// outer dispatch ends.
#[test]
fn a_dispatch_a_service_posts_into_the_program_its_step_holds_is_refused_and_never_runs_in_place() {
    let bare = bare();
    let before = held(&bare.kernel);
    let outcomes = crate::support::door::run(&bare.kernel.program_turn(), "Nest", None, "GO", Value::Null).expect("Nest's dispatch ends");
    assert!(outcomes.iter().any(|(t, r)| t == "Nest" && r.effect_results.iter().any(|e| e.is_failed())), "the service's dispatch was not refused");
    assert!(field(&bare.kernel, "Boom", "boom").is_null(), "the refused dispatch ran Boom in place");
    assert_eq!(table(&bare.kernel, "dispatchesCrashed"), 0);
    serves_next(&bare.kernel);
    assert!(field(&bare.kernel, "Boom", "boom").is_null() && state(&bare.kernel, "Boom") != "done", "the refused dispatch ran later");
    assert_eq!(held(&bare.kernel), before, "the refused dispatch is still queued");
}

#[test]
fn a_parked_dispatch_that_crashes_after_resuming_answers_crashed() {
    let bare = bare();
    let before = held(&bare.kernel);
    let traits = ["First".to_string(), "Boom".to_string()];
    let ask = answer(&bare);
    let ran = catch_unwind(AssertUnwindSafe(|| {
        bare.kernel.program_turn().start_dispatch_each(&traits, None, "GO", Value::Null, None, None).and_then(|progress| drive_blocking(&bare.kernel, progress, &ask))
    }));
    crashed("the resume that began Boom's seed on an armed clock", ran);
    bare.armed.store(false, Ordering::SeqCst);
    assert_eq!(state(&bare.kernel, "First"), "done", "the unit that completed before the panic stands");
    assert_ne!(state(&bare.kernel, "Boom"), "done");
    assert_eq!(held(&bare.kernel), before);
    serves_next(&bare.kernel);
}

#[test]
fn a_panic_inside_a_tick_answers_crashed() {
    let bare = bare();
    let before = held(&bare.kernel);
    bare.armed.store(true, Ordering::SeqCst);
    let ran = catch_unwind(AssertUnwindSafe(|| bare.kernel.program_turn().start_dispatch_tick("Ticker", Some("t1"), "beat")));
    crashed("the tick read an armed clock", ran);
    bare.armed.store(false, Ordering::SeqCst);
    assert_eq!(held(&bare.kernel), before);
    let ask = answer(&bare);
    bare.kernel.program_turn().start_dispatch_tick("Ticker", Some("t1"), "beat").and_then(|progress| drive_blocking(&bare.kernel, progress, &ask)).expect("the next tick ran");
    serves_next(&bare.kernel);
}

#[test]
fn a_panic_inside_a_completions_route_answers_crashed() {
    let bare = bare();
    crate::support::door::run(&bare.kernel.program_turn(), "Waiter", None, "WAIT", Value::Null).unwrap();
    let before = held(&bare.kernel);
    let site = CallSite {
        orbital: Some("Work".to_string()),
        trait_name: "Waiter".to_string(),
        follow_on: false,
        entity_id: orbital_core_runtime::process_result::RUNTIME_SINGLETON.to_string(),
        emit: CallRoutes { success: Some("WAITED".to_string()), ..Default::default() },
    };
    let ask = answer(&bare);
    bare.armed.store(true, Ordering::SeqCst);
    let delivered = catch_unwind(AssertUnwindSafe(|| bare.kernel.program_turn().dispatch_route(&site, "k", "WAITED".to_string(), Value::Null, false, &ask).result));
    crashed("the route's seed began on an armed clock", delivered);
    bare.armed.store(false, Ordering::SeqCst);
    assert_eq!(state(&bare.kernel, "Waiter"), "waiting", "the route stepped nothing");
    assert_eq!(held(&bare.kernel), before);
    bare.kernel.program_turn().dispatch_route(&site, "k", "WAITED".to_string(), Value::Null, false, &ask).result.expect("the route runs again");
    assert_eq!(state(&bare.kernel, "Waiter"), "done");
}

// A host's answerer runs on the host's own thread between the kernel's entries: its panic is the host's and unwinds to
// the host, and the dispatch it dropped leaves the kernel serving.
#[test]
fn a_panic_in_the_hosts_answerer_leaves_the_kernel_serving() {
    let bare = bare();
    let before = held(&bare.kernel);
    let store = Arc::clone(&bare.store);
    let ask = move |request: &IoRequest| -> IoAnswer {
        match request {
            IoRequest::CallService { method, .. } if method == "arm" => panic!("the host's answerer panicked"),
            other => BlockingHost { source: &*store, service: None, substrate: None }.answer(other),
        }
    };
    let ran = catch_unwind(AssertUnwindSafe(|| {
        bare.kernel.program_turn().start_dispatch("First", None, "GO", Value::Null, None, None).and_then(|progress| drive_blocking(&bare.kernel, progress, &ask))
    }));
    assert!(ran.is_err(), "the host's own panic reaches the host");
    bare.kernel.settle_host_work();
    assert_eq!(state(&bare.kernel, "First"), "idle", "the dropped dispatch's provisional transition went back");
    assert_eq!(table(&bare.kernel, "dispatchesCrashed"), 0, "the kernel did not crash");
    assert_eq!(held(&bare.kernel), before);
    serves_next(&bare.kernel);
}

fn observer(armed: &Arc<AtomicBool>) -> Arc<DispatchObserver> {
    let armed = Arc::clone(armed);
    Arc::new(DispatchObserver {
        connect: Box::new(|switch| switch.want(true)),
        enabled: Box::new(|| true),
        cost: Box::new(|| false),
        steps: Box::new(|| false),
        completed: Box::new(move |_: DispatchTraceRecord| {
            if armed.load(Ordering::SeqCst) {
                panic!("the host's dispatch observer panicked");
            }
        }),
    })
}

#[test]
fn a_request_to_the_embedded_server_that_panics_answers_an_error_and_the_server_serves_the_next() {
    let server = EmbeddedServer::new(plain_program(), crate::support::SCHEDULER).unwrap();
    let armed = Arc::new(AtomicBool::new(true));
    server.kernel().set_dispatch_observer(Some(observer(&armed)));
    let request = || EventRequest { event: "GO".to_string(), target_trait: Some("Plain".to_string()), ..Default::default() };
    let ran = catch_unwind(AssertUnwindSafe(|| server.start("Work", request())));
    let error = crashed("the observer panicked as the request's dispatch ended", ran);
    assert!(error.contains("crashed:"), "a stable code: {error}");
    armed.store(false, Ordering::SeqCst);
    let next = server.start("Work", request()).expect("the server serves the next request");
    assert!(matches!(next, ServerProgress::Done(response) if response.success));
}

#[test]
fn a_dispatch_of_the_embedded_client_kernel_that_panics_answers_an_error_and_it_serves_the_next() {
    let client = EmbeddedKernel::new(plain_program_of(Some("client")), "viewer", crate::support::SCHEDULER).unwrap();
    let armed = Arc::new(AtomicBool::new(true));
    client.kernel().set_dispatch_observer(Some(observer(&armed)));
    let ran = catch_unwind(AssertUnwindSafe(|| client.dispatch("Plain", None, "GO", Value::Null)));
    crashed("the observer panicked as the client's dispatch ended", ran);
    armed.store(false, Ordering::SeqCst);
    client.dispatch("Plain", None, "GO", Value::Null).expect("the client kernel serves the next dispatch");
}

// Control: a dispatch that does not panic answers as before.
#[test]
fn control_a_dispatch_that_does_not_panic_is_unchanged() {
    let bare = bare();
    let before = held(&bare.kernel);
    let outcomes = crate::support::door::run(&bare.kernel.program_turn(), "Plain", None, "GO", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Plain" && r.executed));
    assert_eq!(field(&bare.kernel, "Plain", "plain"), "yes");
    assert_eq!(table(&bare.kernel, "dispatchesCrashed"), 0);
    assert_eq!(held(&bare.kernel), before);
}

#[test]
fn a_panic_inside_process_event_answers_crashed() {
    let bare = bare();
    let before = held(&bare.kernel);
    let ran = catch_unwind(AssertUnwindSafe(|| {
        let start = orbital_core_runtime::kernel::viewer_dispatch::isolated_step_start("Boom".to_string(), None, "GO".to_string(), Value::Null, None, None);
        crate::support::door::run_start(&bare.kernel.program_turn(), None, start)
    }));
    crashed("the service panicked inside Boom's effect", ran);
    assert_eq!(held(&bare.kernel), before);
    serves_next(&bare.kernel);
}

#[test]
fn a_panic_inside_process_tick_answers_crashed() {
    let bare = bare();
    let before = held(&bare.kernel);
    bare.armed.store(true, Ordering::SeqCst);
    let ran = catch_unwind(AssertUnwindSafe(|| {
        let start = orbital_core_runtime::kernel::viewer_dispatch::isolated_step_start("Ticker".to_string(), Some("t1".to_string()), "beat".to_string(), Value::Null, Some("beat".to_string()), None);
        crate::support::door::run_start(&bare.kernel.program_turn(), None, start)
    }));
    crashed("the tick read an armed clock", ran);
    bare.armed.store(false, Ordering::SeqCst);
    assert_eq!(held(&bare.kernel), before);
    serves_next(&bare.kernel);
}

#[test]
fn a_panic_inside_dispatch_tick_answers_crashed() {
    let bare = bare();
    let before = held(&bare.kernel);
    bare.armed.store(true, Ordering::SeqCst);
    let ran = catch_unwind(AssertUnwindSafe(|| bare.kernel.program_turn().dispatch_tick("Work", "Ticker", Some("t1"), "beat", None)));
    crashed("the tick read an armed clock", ran);
    bare.armed.store(false, Ordering::SeqCst);
    assert_eq!(held(&bare.kernel), before);
    serves_next(&bare.kernel);
}

/// `trait_name`'s GO started and its row reads answered, until it is parked on its service call.
fn parked_on_its_call(bare: &Bare, trait_name: &str) -> orbital_core_runtime::resumable::DispatchContinuation {
    use orbital_core_runtime::resumable::{IoReply, Progress};
    let ask = answer(bare);
    let mut progress = bare.kernel.program_turn().start_dispatch(trait_name, None, "GO", Value::Null, None, None).unwrap();
    loop {
        let Progress::Await { continuation, requests } = progress else { panic!("{trait_name} ended before its call") };
        if requests.iter().any(|p| matches!(p.request, IoRequest::CallService { .. })) {
            return continuation;
        }
        let replies = requests.iter().map(|p| IoReply { id: p.id, answer: ask(&p.request) }).collect();
        progress = bare.kernel.resume(continuation, replies).unwrap();
    }
}

#[test]
fn a_parked_dispatch_dropped_by_its_host_leaves_no_provisional_state_and_no_held_ask() {
    let bare = bare();
    let before = held(&bare.kernel);
    let parked = parked_on_its_call(&bare, "First");
    assert_eq!(state(&bare.kernel, "First"), "done", "the step committed its transition before its call answered");
    drop(parked);
    bare.kernel.settle_host_work();
    assert_eq!(state(&bare.kernel, "First"), "idle", "dropped, the step's transition went back");

    let parked = parked_on_its_call(&bare, "Keyed");
    assert_eq!(table(&bare.kernel, "askIdentities"), 1, "the keyed ask is held as the parked dispatch's");
    drop(parked);
    bare.kernel.settle_host_work();
    assert_eq!(held(&bare.kernel), before, "dropped, its keyed ask is let go");
    serves_next(&bare.kernel);
}

#[test]
fn a_late_answer_to_an_ask_of_a_dropped_parked_dispatch_is_refused_and_steps_nothing() {
    let bare = bare();
    let before = held(&bare.kernel);
    drop(parked_on_its_call(&bare, "Keyed"));
    bare.kernel.settle_host_work();
    assert_eq!(state(&bare.kernel, "Keyed"), "idle");
    let site = CallSite {
        orbital: Some("Work".to_string()),
        trait_name: "Keyed".to_string(),
        follow_on: false,
        entity_id: orbital_core_runtime::process_result::RUNTIME_SINGLETON.to_string(),
        emit: CallRoutes { success: Some("GO".to_string()), ..Default::default() },
    };
    let key = orbital_core_runtime::resumable::host_call_key(None, "Keyed", "", "k1");
    let ask = answer(&bare);
    let late = bare.kernel.program_turn().dispatch_route(&site, &key, "GO".to_string(), Value::Null, false, &ask).result;
    let refusal = late.err().expect("the late answer is refused").to_string();
    assert!(refusal.contains("dropped while parked"), "the refusal names why: {refusal}");
    assert_eq!(state(&bare.kernel, "Keyed"), "idle", "the late answer stepped nothing");
    assert_eq!(held(&bare.kernel), before, "the late answer made no ask and held nothing");
}

// Control: a parked dispatch that resumes keeps the transition its step committed.
#[test]
fn control_a_parked_dispatch_that_resumes_keeps_its_transition() {
    let bare = bare();
    let ask = answer(&bare);
    let progress = bare.kernel.program_turn().start_dispatch("First", None, "GO", Value::Null, None, None).unwrap();
    assert!(matches!(progress, orbital_core_runtime::resumable::Progress::Await { .. }), "the dispatch parked");
    drive_blocking(&bare.kernel, progress, &ask).unwrap();
    assert_eq!(state(&bare.kernel, "First"), "done");
}

#[test]
fn a_crashed_dispatch_is_reported_to_the_dispatch_observer() {
    let bare = bare();
    let seen: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
    let record = Arc::clone(&seen);
    bare.kernel.set_dispatch_observer(Some(Arc::new(DispatchObserver {
        connect: Box::new(|switch| switch.want(true)),
        enabled: Box::new(|| true),
        cost: Box::new(|| false),
        steps: Box::new(|| false),
        completed: Box::new(move |done: DispatchTraceRecord| record.lock().unwrap().push(done.error)),
    })));
    let ran = catch_unwind(AssertUnwindSafe(|| crate::support::door::run(&bare.kernel.program_turn(), "Boom", None, "GO", Value::Null)));
    crashed("the service panicked inside Boom's effect", ran);
    let seen = seen.lock().unwrap();
    assert!(seen.iter().flatten().any(|error| error.contains("crashed")), "the observer heard the crash: {seen:?}");
}

#[test]
fn a_parked_commit_dropped_on_another_thread_is_undone_by_its_process() {
    let bare = bare();
    // A host with a hook is told and drains later: the undo stays queued after the drop.
    bare.kernel.on_landed(Arc::new(|| {}));
    let parked = parked_on_its_call(&bare, "First");
    std::thread::spawn(move || drop(parked)).join().expect("the drop ran");
    assert_eq!(state(&bare.kernel, "First"), "done", "the dropping thread wrote the program's record");
    bare.kernel.settle_host_work();
    assert_eq!(state(&bare.kernel, "First"), "idle", "the program's turn did not undo the step");
}

#[test]
fn a_host_that_drops_a_parked_dispatch_finds_it_undone_at_once() {
    let bare = bare();
    drop(parked_on_its_call(&bare, "First"));
    assert_eq!(state(&bare.kernel, "First"), "idle", "the undo waited for the host's next call");
}

#[test]
fn a_start_after_a_drop_on_another_thread_is_not_taken_back_by_the_undo() {
    let bare = bare();
    // A host with a hook is told and drains later: the undo stays queued after the drop.
    bare.kernel.on_landed(Arc::new(|| {}));
    let parked = parked_on_its_call(&bare, "First");
    std::thread::spawn(move || drop(parked)).join().expect("the drop ran");
    let _next = parked_on_its_call(&bare, "First");
    bare.kernel.settle_host_work();
    assert_eq!(state(&bare.kernel, "First"), "done", "the undo of the dropped dispatch took the next one's step back");
}

#[test]
fn control_a_parked_commit_not_dropped_stays() {
    let bare = bare();
    let _parked = parked_on_its_call(&bare, "First");
    bare.kernel.settle_host_work();
    assert_eq!(state(&bare.kernel, "First"), "done");
}
