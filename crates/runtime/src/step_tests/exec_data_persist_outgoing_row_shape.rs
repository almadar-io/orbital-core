//! A row is checked against its entity's declaration BEFORE it is written, with the checker a store's answer is read
//! through (G-CROSS-925): a misfit row is refused, never stored for every later read of the entity to fail on.

use crate::support::door::run;
use orbital_core_runtime::kernel::Turn;
use orbital_core_runtime::process_result::ProcessEventResult;
use orbital_core_base::effect_types::{Effect, EffectOutcome, EffectResult, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{BlockingHost, IoAnswer, IoReply, IoRequest};
use serde_json::json;
use std::sync::Arc;

const MISFIT: &str = "store row Message \"m1\" does not fit its declaration: Message.senderName is null";

fn v(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn schema() -> OrbitalSchema {
    let message = json!({ "name": "Message", "persistence": "persistent", "collection": "messages", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
        "fields": [
            { "name": "id", "type": "string" },
            { "name": "body", "type": "string", "required": true },
            { "name": "senderName", "type": "string" },
            { "name": "nickname", "type": "string", "default": "guest" }
        ] });
    let send = |event: &str, op: &str| json!({ "from": "idle", "to": "idle", "event": event,
        "effects": [["persist", op, "Message", "@payload.data", { "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } }]] });
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": message.clone(),
            "traits": [{
                "name": "Composer", "linkedEntity": "Message",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [send("SEND", "create"), send("EDIT", "update"),
                        { "from": "idle", "to": "idle", "event": "LIST", "effects": [["fetch", "Message", { "emit": { "success": "LISTED", "failure": "LIST_FAILED" } }]] }] }
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Composer" }] }]
        }, {
            "name": "Jobs",
            "entity": message,
            "traits": [{
                "name": "Writer", "linkedEntity": "Message",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [send("WRITE", "create")] }
            }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }]
        }]
    }))
    .unwrap()
}

fn kernel(cache: &Arc<InMemoryEntityCache>) -> std::sync::Arc<RuntimeKernel> {
    kernel_on(cache, crate::support::config())
}

fn kernel_on(cache: &Arc<InMemoryEntityCache>, config: orbital_core_runtime::config::KernelConfig) -> std::sync::Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, config);
    kernel.register_schema(schema()).unwrap();
    kernel
}

fn step(turn: &Turn<'_>, trait_name: &str, event: &str, payload: Value) -> ProcessEventResult {
    let outcomes = run(turn, trait_name, None, event, payload).unwrap();
    outcomes.into_iter().find(|(t, _)| t == trait_name).expect("the step is reported").1
}

fn persist_of(results: &[EffectResult]) -> &EffectResult {
    results.iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported")
}

fn data(row: serde_json::Value) -> Value {
    v(json!({ "data": row }))
}

fn misfit_row() -> serde_json::Value {
    json!({ "id": "m1", "body": "hi", "senderName": null })
}

#[test]
fn a_create_whose_non_nullable_field_is_null_is_refused_before_the_store_is_asked() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache);
    let turn = kernel.host_turn(Some("s1"));
    let result = step(&turn, "Composer", "SEND", data(misfit_row()));
    let persist = persist_of(&result.effect_results);
    assert!(matches!(persist.outcome, EffectOutcome::Failed), "{persist:?}");
    assert_eq!(persist.error.as_deref(), Some(MISFIT));
    assert!(cache.find("Message", "m1").unwrap().is_none(), "nothing is written");
    assert!(
        result.effect_results.iter().any(|r| matches!(&r.effect, Effect::Emit { event, .. } if event == "SAVE_FAILED")),
        "the declared failure route fires: {:?}",
        result.effect_results
    );
}

#[test]
fn control_the_same_row_already_stored_fails_the_read_with_the_same_message() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel_on(&cache, crate::support::threads_config());
    let _sink = crate::support::hosted(&kernel, Arc::new(crate::support::Answers(|_: &_, request: &IoRequest| match request {
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(vec![Arc::new(v(misfit_row()))])),
        IoRequest::QueryRows { .. } => IoAnswer::QueryUnsupported("listed".into()),
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        other => panic!("unexpected ask {other:?}"),
    })));
    let outcomes = run(&kernel.program_turn(), "Composer", None, "LIST", Value::Null).unwrap();
    let fetch = outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .find(|r| matches!(r.effect, Effect::Fetch { .. }))
        .expect("the fetch is reported");
    assert!(fetch.error.as_deref().is_some_and(|e| e.contains(MISFIT)), "{fetch:?}");
}

#[test]
fn an_update_that_would_leave_a_misfit_row_is_refused_and_the_stored_row_is_unchanged() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache);
    cache.write("Message", "m1", &v(json!({ "id": "m1", "body": "hi", "senderName": "Ada", "nickname": "guest" }))).unwrap();
    let turn = kernel.host_turn(Some("s1"));
    let result = step(&turn, "Composer", "EDIT", data(json!({ "id": "m1", "senderName": null })));
    let persist = persist_of(&result.effect_results);
    assert!(matches!(persist.outcome, EffectOutcome::Failed), "{persist:?}");
    assert_eq!(persist.error.as_deref(), Some(MISFIT));
    let stored = cache.find("Message", "m1").unwrap().expect("the row is kept");
    assert_eq!(stored.get_path("senderName").as_deref(), Some(&Value::string("Ada")), "the stored row is unchanged");
}

#[test]
fn control_a_valid_write_and_a_default_left_unset_are_accepted() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache);
    let turn = kernel.host_turn(Some("s1"));
    let result = step(&turn, "Composer", "SEND", data(json!({ "id": "m1", "body": "hi", "senderName": "Ada" })));
    assert!(matches!(persist_of(&result.effect_results).outcome, EffectOutcome::Executed), "{:?}", result.effect_results);
    let stored = cache.find("Message", "m1").unwrap().expect("the row is written");
    assert_eq!(stored.get_path("nickname").as_deref(), Some(&Value::string("guest")), "the declared default fills the unset field");
    let edited = step(&turn, "Composer", "EDIT", data(json!({ "id": "m1", "senderName": "Grace" })));
    assert!(matches!(persist_of(&edited.effect_results).outcome, EffectOutcome::Executed), "{:?}", edited.effect_results);
    assert_eq!(cache.find("Message", "m1").unwrap().unwrap().get_path("senderName").as_deref(), Some(&Value::string("Grace")));
}

#[test]
fn control_a_field_left_out_of_a_create_is_not_a_misfit() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache);
    let turn = kernel.host_turn(Some("s1"));
    let result = step(&turn, "Composer", "SEND", data(json!({ "id": "m1", "body": "hi" })));
    assert!(matches!(persist_of(&result.effect_results).outcome, EffectOutcome::Executed), "{:?}", result.effect_results);
}

#[test]
fn a_program_session_write_is_checked_the_same() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache);
    let ran = run(&kernel.program_turn(), "Writer", None, "WRITE", data(misfit_row())).unwrap();
    let persist = ran
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .find(|r| matches!(r.effect, Effect::Persist { .. }))
        .expect("the program step persisted");
    assert_eq!(persist.error.as_deref(), Some(MISFIT));
    assert!(cache.find("Message", "m1").unwrap().is_none(), "the program session writes no misfit row either");
}

fn served(row: serde_json::Value) -> (InMemoryEntityCache, Vec<IoRequest>) {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let store = InMemoryEntityCache::new();
    let request = EventRequest {
        event: "SEND".to_string(),
        target_trait: Some("Composer".to_string()),
        payload: Some(data(row)),
        ..Default::default()
    };
    let mut asked = Vec::new();
    let mut progress = server.start("Main", request).unwrap();
    for _ in 0..16 {
        match progress {
            ServerProgress::Done(_) => return (store, asked),
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .iter()
                    .map(|p| {
                        asked.push(p.request.clone());
                        IoReply {
                            id: p.id,
                            answer: BlockingHost { source: &store as &dyn EntitySource, service: None, substrate: None }.answer(&p.request),
                        }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
    panic!("the flight does not settle");
}

fn writes(asked: &[IoRequest]) -> usize {
    asked
        .iter()
        .filter(|r| matches!(r, IoRequest::CreateRow { .. } | IoRequest::WriteRow { .. } | IoRequest::WriteRows { .. }))
        .count()
}

#[test]
fn twin_the_embedded_server_asks_its_store_for_no_write_of_a_misfit_row_from_a_request_with_no_bearer() {
    let (store, asked) = served(misfit_row());
    assert_eq!(writes(&asked), 0, "{asked:?}");
    assert!(store.find("messages", "m1").unwrap().is_none());
}

#[test]
fn control_the_embedded_server_writes_a_row_that_fits() {
    let (store, asked) = served(json!({ "id": "m1", "body": "hi", "senderName": "Ada" }));
    assert!(writes(&asked) > 0, "{asked:?}");
    assert!(store.find("messages", "m1").unwrap().is_some());
}

/// `Snapshot.before` is a bare `object` (no properties, items or additionalProperties): `orb validate` refuses it as a
/// generic type, so only an unvalidated JSON program reaches the kernel with it.
fn shapeless_kernel(cache: &Arc<InMemoryEntityCache>) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Snapshot", "persistence": "persistent", "collection": "snapshots", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "before", "type": "object" }] },
            "traits": [{ "name": "Recorder", "linkedEntity": "Snapshot",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SEND", "effects": [["persist", "create", "Snapshot", "@payload.data"]] },
                    { "from": "idle", "to": "idle", "event": "LIST", "effects": [["fetch", "Snapshot", { "emit": { "success": "LISTED", "failure": "LIST_FAILED" } }]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Recorder" }] }]
        }]
    }))
    .unwrap();
    // Report: Enforce refuses this shapeless program at load; the subject is the run-time path it reaches under Report.
    let config = orbital_core_runtime::config::KernelConfig { load_check: orbital_core_runtime::config::LoadCheck::Report, ..crate::support::threads_config() };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, config);
    kernel.register_schema(schema).unwrap();
    kernel
}

fn skipped(kernel: &RuntimeKernel) -> f64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == "rowChecksSkippedNoShape").expect("the table is reported")["entries"].as_f64().unwrap()
}

/// The stated exemption (G-CROSS-925 remainder): a declaration with no checkable shape is written unchecked and every
/// such write is counted; its rows are still refused where they are read, as they always were.
#[test]
fn a_write_of_an_entity_with_no_checkable_shape_is_unchecked_counted_and_its_rows_still_cannot_be_read() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = shapeless_kernel(&cache);
    assert_eq!(skipped(&kernel), 0.0);
    let turn = kernel.host_turn(Some("s1"));
    for id in ["s1", "s2"] {
        let result = turn.process_event("Recorder", None, "SEND", data(json!({ "id": id, "before": { "a": 1 } }))).unwrap();
        assert!(matches!(persist_of(&result.effect_results).outcome, EffectOutcome::Executed), "{:?}", result.effect_results);
    }
    assert_eq!(skipped(&kernel), 2.0, "each unchecked write is counted");
    assert!(cache.find("Snapshot", "s1").unwrap().is_some());
    let in_kernel = turn.process_event("Recorder", None, "LIST", Value::Null).unwrap();
    let read = in_kernel.effect_results.iter().find(|r| matches!(r.effect, Effect::Fetch { .. })).expect("the fetch is reported");
    assert!(matches!(read.outcome, EffectOutcome::Executed), "a row the kernel's own source holds is read unchecked too: {read:?}");
    let stored = cache.find("Snapshot", "s1").unwrap().expect("the row is written");
    let _sink = crate::support::hosted(&kernel, Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| match request {
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(vec![stored.clone()])),
        IoRequest::QueryRows { .. } => IoAnswer::QueryUnsupported("listed".into()),
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        other => panic!("unexpected ask {other:?}"),
    })));
    let outcomes = run(&kernel.program_turn(), "Recorder", None, "LIST", Value::Null).unwrap();
    let fetch = outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find(|r| matches!(r.effect, Effect::Fetch { .. })).expect("the fetch is reported");
    assert!(fetch.error.as_deref().is_some_and(|e| e.contains("store row Snapshot cannot be checked")), "a store's answer is refused: {fetch:?}");
}

#[test]
fn control_a_write_of_an_entity_with_a_checkable_shape_is_not_counted() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache);
    let turn = kernel.host_turn(Some("s1"));
    let result = step(&turn, "Composer", "SEND", data(json!({ "id": "m1", "body": "hi", "senderName": "Ada" })));
    assert!(matches!(persist_of(&result.effect_results).outcome, EffectOutcome::Executed), "{:?}", result.effect_results);
    assert_eq!(skipped(&kernel), 0.0);
}

// G-CROSS-986: a to-one relation holds an id or null, never the empty text.
fn relation_kernel() -> (Arc<InMemoryEntityCache>, Arc<RuntimeKernel>) {
    let mut program = serde_json::to_value(schema()).unwrap();
    for orbital in program["orbitals"].as_array_mut().unwrap() {
        orbital["entity"]["fields"].as_array_mut().unwrap().push(json!({
            "name": "parentId", "type": "relation", "nullable": true, "relation": { "entity": "Message", "cardinality": "one" }
        }));
    }
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, crate::support::config());
    kernel.register_schema(from_json_value(&program).unwrap()).unwrap();
    (cache, kernel)
}

#[test]
fn a_to_one_relation_written_as_the_empty_text_is_refused() {
    let (cache, kernel) = relation_kernel();
    let result = step(&kernel.host_turn(Some("s1")), "Composer", "SEND", data(json!({ "id": "m1", "body": "hi", "parentId": "" })));
    let persist = persist_of(&result.effect_results);
    assert!(matches!(persist.outcome, EffectOutcome::Failed), "{persist:?}");
    assert!(persist.error.as_deref().is_some_and(|e| e.contains("Message.parentId is an empty id")), "{persist:?}");
    assert!(cache.find("Message", "m1").unwrap().is_none());
}

#[test]
fn control_a_to_one_relation_written_as_an_id_or_null_is_accepted() {
    let (_, kernel) = relation_kernel();
    let turn = kernel.host_turn(Some("s1"));
    for (id, parent) in [("m1", json!("m0")), ("m2", json!(null))] {
        let result = step(&turn, "Composer", "SEND", data(json!({ "id": id, "body": "hi", "parentId": parent })));
        assert!(matches!(persist_of(&result.effect_results).outcome, EffectOutcome::Executed), "{:?}", result.effect_results);
    }
}
