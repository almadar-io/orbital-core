//! Owner 2026-11-30 night (R3, G-ORBITAL-CORE-263): a message that panics in an owner's mailbox is dropped with a
//! `crashed` error and the owner goes on with its next message; before, the mailbox's running flag stayed set and no
//! message of that owner ever ran again. The panic comes from the host's answerer, as a real host's would.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `Boom` and `Fine` each wait on a keyed `os/wait`; `Boom`'s completion then asks `os/getenv BOOM`, which the host's
/// answerer panics on; `Fine`'s completion ends in `done`.
fn program() -> OrbitalSchema {
    let waiter = |name: &str, key: &str, waited: serde_json::Value| json!({ "name": name, "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "done" }],
            "events": [{ "key": "WAIT", "name": "WAIT" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" },
                       { "key": "ENV_OK", "name": "ENV_OK" }, { "key": "ENV_BAD", "name": "ENV_BAD" }],
            "transitions": [
                { "from": "idle", "to": "waiting", "event": "WAIT", "effects": [["os/wait", 7, { "key": key, "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                waited,
                { "from": "waiting", "to": "idle", "event": "WAIT_FAILED" },
                { "from": "done", "to": "done", "event": "ENV_OK" },
                { "from": "done", "to": "done", "event": "ENV_BAD" }] } });
    from_json_value(&json!({ "name": "mailbox-crash", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            waiter("Boom", "b", json!({ "from": "waiting", "to": "done", "event": "WAITED", "effects": [["os/getenv", "BOOM", { "emit": { "success": "ENV_OK", "failure": "ENV_BAD" } }]] })),
            waiter("Fine", "f", json!({ "from": "waiting", "to": "done", "event": "WAITED" }))],
        "pages": [] }] }))
    .unwrap()
}

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    boomed: Arc<AtomicBool>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

/// The program on a kernel whose host runs its owners: every keyed, routed `os/*` ask defers and is recorded, and the
/// answerer panics when asked for `BOOM`.
fn served() -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store.clone(), Default::default());
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let boomed = Arc::new(AtomicBool::new(false));
    let answer: Arc<dyn CompletionAnswerer> = {
        let (asked, boomed) = (Arc::clone(&asked), Arc::clone(&boomed));
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            IoRequest::Os { key: None, .. } if format!("{request:?}").contains("BOOM") => {
                boomed.store(true, Ordering::SeqCst);
                panic!("the host's answerer panicked on BOOM");
            }
            other => native.answer(ask, other),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, boomed, _handles: handles }
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// `trait_name`'s `WAIT` run to its end by the host in the program session: its deferred ask.
fn wait(served: &Served, trait_name: &str) -> (String, CallSite) {
    let before = served.asked.lock().unwrap().len();
    {
        let scope = served.sink.begin_dispatch();
        let answer = Arc::clone(&served.answer);
        let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
        served
            .kernel
            .program_turn().start_dispatch(trait_name, None, "WAIT", Value::Null, None, None)
            .and_then(|progress| drive_blocking(&served.kernel, progress, &ask))
            .expect("WAIT ran to its end");
    }
    until("the wait was deferred", || served.asked.lock().unwrap().len() > before);
    served.asked.lock().unwrap()[before].clone()
}

fn complete(served: &Served, (key, site): (String, CallSite)) {
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
}

fn state(served: &Served, trait_name: &str) -> String {
    served.kernel.program_turn().get_state(trait_name, None).map(|s| s.current_state).unwrap_or_default()
}

#[test]
fn a_panicking_message_leaves_its_mailbox_serving() {
    let served = served();
    let boom = wait(&served, "Boom");
    let fine = wait(&served, "Fine");
    complete(&served, boom);
    until("the owner ran the completion that panics", || served.boomed.load(Ordering::SeqCst));
    complete(&served, fine);
    until("the owner ran its next message after the crash", || state(&served, "Fine") == "done");
    until("the owner's mailbox is idle again", || !served.kernel.owner_work_in_flight());
}

// Control: with no panic, both completions run in turn on the owner.
#[test]
fn control_a_mailbox_whose_messages_do_not_panic_runs_each() {
    let served = served();
    let first = wait(&served, "Fine");
    complete(&served, first);
    until("the first completion ran", || state(&served, "Fine") == "done");
    until("the owner's mailbox is idle again", || !served.kernel.owner_work_in_flight());
    assert!(!served.boomed.load(Ordering::SeqCst));
}
