//! EXEC-CONC-14 (owner 2026-12-01, "Refuse, Erlang's way"): on a kernel whose host serves owners, a dispatch nested in
//! place that would step another owner's state is refused naming the edge, on the program's and a row kernel as on a
//! session kernel; it steps nothing in place and no foreign step is counted. A kernel no host serves owners for runs
//! the same nesting in place, as the one-kernel schedule always has.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::cell::RefCell;
use std::sync::Arc;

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
fn served() -> (Arc<RuntimeKernel>, Arc<CompletionAnswerer>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config()));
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
        Arc::clone(&answer),
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    (kernel, answer, sink, handles)
}

/// The program on a kernel no host serves owners for, and the native host that answers its asks.
fn unserved() -> (Arc<RuntimeKernel>, Arc<orbital_core_runtime::native_host::NativeHost>) {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config()));
    kernel.register_schema(program()).unwrap();
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        Arc::new(orbital_core_runtime::os_host::OsHandles::default()),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    (kernel, native)
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

const ALARMS: [&str; 4] = ["lockPathForeignSteps", "lockPathForeignNested", "lockPathHeldLaneFallbacks", "lockPathForeignProgramHost"];

fn alarms(kernel: &RuntimeKernel) -> Vec<(&'static str, u64)> {
    ALARMS.iter().map(|name| (*name, table(kernel, name))).collect()
}

fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
    outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect()
}

/// `Outer`'s `ASK` driven to its end on this thread in the program session, its `call-service` answered in place by
/// `Desk`'s `GO` to row `k1`, started beside the parked outer: the outer's end and what the nested `GO` came to.
fn nested_go(kernel: &RuntimeKernel, other: &dyn Fn(&IoRequest) -> IoAnswer) -> (Result<(), String>, Option<Result<Vec<(String, String, String)>, String>>) {
    let nested = RefCell::new(None);
    let answer = |request: &IoRequest| match request {
        IoRequest::CallService { key: None, .. } => {
            let go = kernel.host_turn(None)
                .start_dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap(), None, None)
                .and_then(|progress| drive_blocking(kernel, progress, other));
            *nested.borrow_mut() = Some(go.map(|outcomes| steps(&outcomes)).map_err(|e| e.to_string()));
            IoAnswer::Service(Ok(Value::Null))
        }
        request => other(request),
    };
    let outer = kernel.host_turn(None).start_dispatch("Outer", None, "ASK", Value::Null, None, None).and_then(|progress| drive_blocking(kernel, progress, &answer));
    (outer.map(|_| ()).map_err(|e| e.to_string()), nested.into_inner())
}

fn line_state(kernel: &RuntimeKernel) -> Option<String> {
    kernel.host_turn(None).get_state("Line", Some("k1")).map(|state| state.current_state)
}

// A dispatch a host starts into the program's process while it answers that process's own parked dispatch in place
// (S9f, owner 2026-12-02): a process runs one message at a time, so a raw host start into a held process is refused as
// `ProcessBusy` (DISPATCH_REFUSED), never run beside the parked one. The outer dispatch ends whole, the refused dispatch
// reached no row (the row stays idle), and no foreign step, nested step or held-lane fallback is counted (those keys
// read 0). Nested crossings stay refused for a run under a `NestedRun` token (`owners.rs`,
// `an_untokened_entry_on_a_stepping_thread_is_refused_and_a_tokened_nested_run_is_admitted`).
#[test]
fn a_dispatch_started_into_the_program_process_while_its_parked_dispatch_is_answered_is_refused_as_busy() {
    let (kernel, answer, sink, _handles) = served();
    let _ = kernel.viewer_owner("warm");
    let before = alarms(&kernel);
    let (outer, nested) = {
        let scope = sink.begin_dispatch();
        let other = |request: &IoRequest| scope.answer(&*answer, request);
        nested_go(&kernel, &other)
    };
    assert_eq!(outer, Ok(()), "the outer dispatch did not end (nested: {nested:?})");
    match nested {
        Some(Err(refused)) => assert!(refused.contains("busy with a host-driven dispatch"), "the host's dispatch was refused for another reason: {refused}"),
        other => panic!("the host's dispatch was not refused as busy: {other:?}"),
    }
    assert_eq!(line_state(&kernel), None, "the refused dispatch reached the keyed row");
    assert_eq!(alarms(&kernel), before, "a crossing was counted as stepped in place");
}

// Control: on a kernel no host serves owners for, the same nested dispatch steps the keyed row in place.
#[test]
fn control_an_unserved_kernel_runs_the_same_nested_dispatch_in_place() {
    let (kernel, native) = unserved();
    let other = |request: &IoRequest| native.answer(request);
    let (outer, nested) = nested_go(&kernel, &other);
    assert_eq!(outer, Ok(()));
    let nested = nested.expect("the host ran the nested dispatch").expect("the nested dispatch ran in place");
    assert!(nested.iter().any(|(trait_name, event, to)| trait_name == "Line" && event == "WORK" && to == "worked"), "{nested:?}");
    assert_eq!(line_state(&kernel).as_deref(), Some("worked"));
}

// Control: on a served kernel the same `GO` from an outermost dispatch on the program's kernel, nested in nothing, is not
// refused: it reaches the row.
#[test]
fn control_an_outermost_program_dispatch_reaching_the_row_is_not_refused() {
    let (kernel, answer, sink, _handles) = served();
    let _ = kernel.viewer_owner("warm");
    let scope = sink.begin_dispatch();
    let other = |request: &IoRequest| scope.answer(&*answer, request);
    let go = kernel.host_turn(None)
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
