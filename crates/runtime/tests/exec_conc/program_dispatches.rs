//! P-058 L8: a dispatch a host's thread begins on the program's own state with no viewer is a message to the program's
//! mailbox; its crossing into a keyed row is a call from the program's turn, which parks, so no host's thread steps a
//! row or holds the program's turn. The caller waits on the reply; a kernel no host serves owners for runs it in place.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoRequest};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(30);

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// The program's `boot` singleton `Sender` sends `TOUCH` to the keyed row `Line` its payload names; a row touched again
/// goes on to `again`.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "program-dispatches", "typeContractVersion": 1, "orbitals": [
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
              { "name": "Sender", "linkedEntity": "Job",
                "emits": [{ "event": "TOUCH", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SEND_TOUCH", "effects": [["emit", "TOUCH", { "key": "@payload.key" }]] }] } },
              { "name": "Line", "linkedEntity": "Job",
                "listens": [{ "event": "TOUCH", "triggers": "TOUCH", "key": "@payload.key", "source": { "kind": "trait", "trait": "Sender" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "touched" }, { "name": "again" }], "transitions": [
                    { "from": "idle", "to": "touched", "event": "TOUCH" },
                    { "from": "touched", "to": "again", "event": "TOUCH" }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Sender" }, { "ref": "Line" }] }] }
    ] }))
    .unwrap()
}

/// The program on a kernel whose host runs its owners.
fn served() -> (Arc<RuntimeKernel>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let answer: Arc<CompletionAnswerer> = Arc::new(move |request: &IoRequest| native.answer(request));
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        answer,
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    (kernel, sink, handles)
}

/// `SEND_TOUCH` to `key` begun on a host's thread of its own with no viewer: whether it was sent to the program's
/// mailbox, and what it came to.
fn touch_from_a_host(kernel: &Arc<RuntimeKernel>, key: &str) -> (bool, DispatchOutcomes) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, key) = (Arc::clone(kernel), key.to_string());
    std::thread::spawn(move || {
        let program = Arc::clone(&kernel);
        let payload: Value = from_json_value(&json!({ "key": key })).unwrap();
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = Box::new(move |_| program.start_dispatch("Sender", None, "SEND_TOUCH", payload, None, None));
        let ran = match kernel.host_turn(None).send_program_dispatch(ViewerDispatch::new(None, None, None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(ran);
    });
    let (sent, result) = rx.recv_timeout(BOUND).expect("the host's dispatch ended");
    (sent, result.expect("the host's dispatch succeeded"))
}

fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
    outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect()
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.host_turn(None).get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

/// The same `SEND_TOUCH`s on a kernel no host serves owners for: each run in place.
fn unserved(keys: &[&str]) -> Vec<Vec<(String, String, String)>> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
    kernel.register_schema(program()).unwrap();
    keys.iter().map(|key| steps(&kernel.host_turn(None).dispatch("Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": key })).unwrap()).unwrap())).collect()
}

const LOCK_PATH: [&str; 5] = ["lockPathForeignProgramHost", "lockPathForeignHeldLane", "lockPathHostEntries", "lockPathForeignSteps", "lockPathHeldLaneFallbacks"];

fn lock_path(kernel: &RuntimeKernel) -> Vec<u64> {
    LOCK_PATH.iter().map(|name| table(kernel, name)).collect()
}

// P-058 L8, the box's shape: a host's thread begins a program-session dispatch on the `boot` singleton `Sender`, whose
// step sends `TOUCH` per key to a keyed row a row kernel owns. It is sent to the program's mailbox; the program's turn
// steps on the store seam and calls the row's kernel, parking on the call; no host's thread steps an owner's state and
// nothing steps another owner in place. Two in sequence from the thread keep their order and end as the same dispatches
// on a kernel with no owners.
#[test]
fn a_host_threads_program_dispatch_reaching_a_keyed_row_is_a_program_message_whose_crossing_is_a_call() {
    let (kernel, _sink, _handles) = served();
    let _ = kernel.viewer_owner("warm");
    let before = lock_path(&kernel);
    let (sent_first, first) = touch_from_a_host(&kernel, "h1");
    let (sent_second, second) = touch_from_a_host(&kernel, "h1");
    assert!(sent_first && sent_second, "a host's thread's program dispatch was answered back to run in place");
    let deltas: Vec<(&str, u64)> = LOCK_PATH.iter().zip(lock_path(&kernel).iter().zip(&before)).map(|(name, (now, was))| (*name, now - was)).collect();
    assert_eq!(deltas, LOCK_PATH.iter().map(|name| (*name, 0)).collect::<Vec<_>>(), "a host's thread entered an owner or stepped one in place");
    assert_eq!(line_state(&kernel, "h1"), "again");
    assert_eq!(vec![steps(&first), steps(&second)], unserved(&["h1", "h1"]), "the program's messages differ from the same dispatches in place");
}

// Control: a thread with a viewer is the viewer's dispatch, and a kernel no host serves owners for runs it in place:
// neither is sent to the program's mailbox.
#[test]
fn control_a_viewers_thread_and_an_unserved_kernel_are_answered_back() {
    let (kernel, _sink, _handles) = served();
    let start = |kernel: &Arc<RuntimeKernel>| {
        let program = Arc::clone(kernel);
        Box::new(move |_: &orbital_core_runtime::kernel::Turn<'_>| program.start_dispatch("Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": "c1" })).unwrap(), None, None)) as orbital_core_runtime::kernel::viewer_dispatch::DispatchStart
    };
    {
        let turn = kernel.host_turn(Some("viewer-c"));
        assert!(turn.send_program_dispatch(ViewerDispatch::new(None, None, None, start(&kernel))).is_err());
    }
    let alone = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default()));
    alone.register_schema(program()).unwrap();
    assert!(alone.host_turn(None).send_program_dispatch(ViewerDispatch::new(None, None, None, start(&alone))).is_err());
}
