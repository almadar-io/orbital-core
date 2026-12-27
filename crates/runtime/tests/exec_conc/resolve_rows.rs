//! P-058 L8: a row-set reference resolved for a host's thread reads only the store and the session's identity, so on a
//! served program it is a plain store read on that thread: it steps no owner's state, and it
//! answers the page an unserved kernel answers.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::row_set::RowSetRef;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::effects::executor::{SubstrateFailure, SubstrateHandler};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes};
use orbital_core_runtime::row_query::RowPage;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "resolve-rows", "typeContractVersion": 1, "orbitals": [{
        "name": "Tickets",
        "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "tickets", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string", "default": "" }] },
        "traits": [{ "name": "Desk", "linkedEntity": "Ticket",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "READ" }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }]
    }] }))
    .unwrap()
}

fn with_rows(kernel: &RuntimeKernel) {
    for (id, title) in [("t1", "one"), ("t2", "two"), ("t3", "three")] {
        let row: Value = from_json_value(&json!({ "id": id, "title": title })).unwrap();
        kernel.entity_source().create("Ticket", &row).unwrap();
    }
}

fn served() -> (Arc<RuntimeKernel>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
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
        answer,
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    (kernel, sink, handles)
}

fn reference() -> RowSetRef {
    from_json_value(&json!({ "entityType": "Ticket", "ids": ["t3", "t1", "gone"], "total": 3, "query": {} })).unwrap()
}

/// `reference` resolved on a host's thread of its own, in `session` when one is named.
fn resolved_from_a_host(kernel: &Arc<RuntimeKernel>, session: Option<&str>) -> RowPage {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, session) = (Arc::clone(kernel), session.map(str::to_string));
    std::thread::spawn(move || {
        let turn = kernel.host_turn(session.as_deref());
        let _ = tx.send(turn.resolve_rows(&reference()));
    });
    rx.recv_timeout(Duration::from_secs(30)).expect("the resolve ended").expect("the resolve answered")
}

// P-058 L8: a host's thread resolves a reference on a served program, signed out and in a session. Neither enters an
// owner's state, and both answer the page the same resolve answers on a kernel no host serves owners for.
#[test]
fn a_host_threads_resolve_on_a_served_program_steps_no_owners_state_and_answers_the_unserved_page() {
    let (kernel, _sink, _handles) = served();
    let _ = kernel.start_owners();
    with_rows(&kernel);
    let signed_out = resolved_from_a_host(&kernel, None);
    let in_session = resolved_from_a_host(&kernel, Some("viewer-r"));
    let alone = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
    alone.register_schema(program()).unwrap();
    with_rows(&alone);
    let unserved = alone.program_turn().resolve_rows(&reference()).unwrap();
    assert_eq!(signed_out, unserved);
    assert_eq!(in_session, unserved);
    assert_eq!(unserved.rows.len(), 2, "the gone row is omitted: {unserved:?}");
}

// Control: on a kernel no host serves owners for, a resolve from a host's thread runs in place as before
// (EXEC-CONC-0's ticket queue) and answers the same page, in a session too; no owner pool is made for it.
#[test]
fn control_an_unserved_resolve_answers_the_same_page_and_makes_no_owners() {
    let alone = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
    alone.register_schema(program()).unwrap();
    with_rows(&alone);
    let signed_out = resolved_from_a_host(&alone, None);
    let in_session = resolved_from_a_host(&alone, Some("viewer-r"));
    assert_eq!(signed_out, in_session);
    assert_eq!(signed_out.rows.len(), 2, "{signed_out:?}");
}

#[derive(Default)]
struct AskedOps(std::sync::Mutex<Vec<String>>);

impl SubstrateHandler for AskedOps {
    fn run(&self, op: &str, _args: &[Value]) -> Result<Value, SubstrateFailure> {
        self.0.lock().unwrap().push(op.to_string());
        Ok(Value::Null)
    }
}

/// A step of session `mine` asking the rows of session `theirs` under `grants`: the state it ends in, and the host's asks.
fn resolve_naming_theirs(grants: serde_json::Value) -> (String, Vec<String>) {
    let reference = json!({ "entityType": "Ticket", "ids": [], "total": 0, "query": {} });
    let program: OrbitalSchema = from_json_value(&json!({ "name": "resolve-named", "typeContractVersion": 1, "orbitals": [{
        "name": "Tickets",
        "entity": { "name": "Ticket", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Asker", "linkedEntity": "Ticket",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }, { "name": "resolved" }, { "name": "refused" }], "transitions": [
                { "from": "idle", "to": "asked", "event": "ASK", "effects": [["program/resolve-rows", reference, { "clientId": "theirs", "emit": { "success": "RESOLVED", "failure": "REFUSED" } }]] },
                { "from": "asked", "to": "resolved", "event": "RESOLVED" },
                { "from": "asked", "to": "refused", "event": "REFUSED" }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Asker" }] }],
        "osGrants": grants
    }] }))
    .unwrap();
    let asked = Arc::new(AskedOps::default());
    let mut config = KernelConfig::new(crate::support::SCHEDULER);
    config.substrate_handler = Some(asked.clone() as Arc<dyn SubstrateHandler>);
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(program).unwrap();
    crate::support::door::run_as(&kernel.host_turn(Some("mine")), Some("mine"), "Asker", None, "ASK", from_json_value(&json!({})).unwrap()).unwrap();
    let state = kernel.host_turn(Some("mine")).get_state("Asker", None).map(|s| s.current_state).unwrap_or_default();
    let ops = asked.0.lock().unwrap().clone();
    (state, ops)
}

// EXEC-BOUND-7, Q4
#[test]
fn q4_resolve_rows_naming_another_client_without_the_grant_is_refused() {
    let (state, asked) = resolve_naming_theirs(json!({}));
    assert_eq!(state, "refused");
    assert_eq!(asked, Vec::<String>::new());
}

#[test]
fn control_q4_the_granted_orbital_resolves_rows_for_another_client() {
    let (state, asked) = resolve_naming_theirs(json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] }));
    assert_eq!(state, "resolved");
    assert_eq!(asked, ["program/resolve-rows"]);
}
