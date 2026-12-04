//! P-058 L8: a row-set reference resolved for a host's thread reads only the store and the session's identity, so on a
//! served program it is a plain store read on that thread: it steps no owner's state, and it
//! answers the page an unserved kernel answers.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::row_set::RowSetRef;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoRequest};
use orbital_core_runtime::row_query::RowPage;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "resolve-rows", "typeContractVersion": 1, "orbitals": [{
        "name": "Tickets",
        "entity": { "name": "Ticket", "persistence": "persistent", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" }, "collection": "tickets", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string", "default": "" }] },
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
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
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

const LOCK_PATH: [&str; 4] = ["lockPathHostEntries", "lockPathLaneWaits", "lockPathForeignSteps", "lockPathHeldLaneFallbacks"];

fn lock_path(kernel: &RuntimeKernel) -> Vec<u64> {
    LOCK_PATH.iter().map(|name| table(kernel, name)).collect()
}

// P-058 L8: a host's thread resolves a reference on a served program, signed out and in a session. Neither enters an
// owner's state, and both answer the page the same resolve answers on a kernel no host serves owners for.
#[test]
fn a_host_threads_resolve_on_a_served_program_steps_no_owners_state_and_answers_the_unserved_page() {
    let (kernel, _sink, _handles) = served();
    let _ = kernel.viewer_owner("warm");
    with_rows(&kernel);
    let before = lock_path(&kernel);
    let signed_out = resolved_from_a_host(&kernel, None);
    let in_session = resolved_from_a_host(&kernel, Some("viewer-r"));
    let deltas: Vec<(&str, u64)> = LOCK_PATH.iter().zip(lock_path(&kernel).iter().zip(&before)).map(|(name, (now, was))| (*name, now - was)).collect();
    assert_eq!(deltas, LOCK_PATH.iter().map(|name| (*name, 0)).collect::<Vec<_>>(), "a host's resolve stepped an owner's state");
    let alone = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default()));
    alone.register_schema(program()).unwrap();
    with_rows(&alone);
    let unserved = alone.host_turn(None).resolve_rows(&reference()).unwrap();
    assert_eq!(signed_out, unserved);
    assert_eq!(in_session, unserved);
    assert_eq!(unserved.rows.len(), 2, "the gone row is omitted: {unserved:?}");
}

// Control: on a kernel no host serves owners for, a resolve from a host's thread runs in place as before
// (EXEC-CONC-0's ticket queue) and answers the same page, in a session too; no owner pool is made for it.
#[test]
fn control_an_unserved_resolve_answers_the_same_page_and_makes_no_owners() {
    let alone = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default()));
    alone.register_schema(program()).unwrap();
    with_rows(&alone);
    let signed_out = resolved_from_a_host(&alone, None);
    let in_session = resolved_from_a_host(&alone, Some("viewer-r"));
    assert_eq!(signed_out, in_session);
    assert_eq!(signed_out.rows.len(), 2, "{signed_out:?}");
    assert_eq!(lock_path(&alone), vec![0; LOCK_PATH.len()], "an unserved kernel counts no lock path");
}
