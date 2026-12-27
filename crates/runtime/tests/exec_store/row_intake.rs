//! G-CROSS-335: a row a host answers is checked once, where it arrives, against its entity's declared fields; a row
//! that does not fit fails the asking effect as a store failure.

use crate::support::door::run;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{IoAnswer, IoRequest};
use serde_json::json;
use std::sync::Arc;

fn kernel() -> std::sync::Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema()).unwrap();
    kernel
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [
                { "name": "id", "type": "string" },
                { "name": "ownerId", "type": "string", "required": true },
                { "name": "count", "type": "number" },
                { "name": "note", "type": "string", "nullable": true },
                { "name": "tags", "type": "array", "items": { "type": "string" } },
                { "name": "replies", "type": "relation", "relation": { "entity": "Note", "cardinality": "many" } }
            ] },
            "traits": [{
                "name": "Browse",
                "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Note", { "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "LOADED" },
                        { "from": "idle", "to": "idle", "event": "LOAD_FAILED" }
                    ]
                }
            }]
        }]
    }))
    .unwrap()
}

/// The events the fetch answered with, when the host lists `rows`.
fn answered(rows: serde_json::Value) -> Vec<String> {
    let kernel = kernel();
    let rows: Vec<Value> = from_json_value(&rows).unwrap();
    let _sink = crate::support::hosted(&kernel, Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| match request {
        IoRequest::ListRows { .. } => {
            IoAnswer::Rows(Ok(rows.iter().cloned().map(Arc::new).collect()))
        }
        IoRequest::QueryRows { .. } => IoAnswer::QueryUnsupported("listed".into()),
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        other => panic!("unexpected ask {other:?}"),
    })));
    let outcomes = run(&kernel.program_turn(), "Browse", None, "LOAD", Value::Null).unwrap();
    outcomes
        .iter()
        .filter_map(|(_, result)| result.event.clone())
        .collect()
}

#[test]
fn a_row_whose_field_contradicts_its_declaration_fails_the_fetch() {
    let events = answered(json!([{ "id": "n1", "ownerId": "u1", "count": 5 }, { "id": "n2", "ownerId": "u1", "count": "5" }]));
    assert!(events.iter().any(|e| e == "LOAD_FAILED"), "{events:?}");
    assert!(!events.iter().any(|e| e == "LOADED"), "{events:?}");
}

/// The events a fetch answers with when the host runs the query itself and returns `rows` as a page (G-ORBITAL-CORE-160).
fn answered_by_page(effect: serde_json::Value, rows: serde_json::Value) -> Vec<String> {
    let mut schema = serde_json::to_value(schema()).unwrap();
    schema["orbitals"][0]["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "createdAt", "type": "instant" }));
    schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] = json!([effect]);
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(from_json_value(&schema).unwrap()).unwrap();
    let rows: Vec<Value> = from_json_value(&rows).unwrap();
    let _sink = crate::support::hosted(&kernel, Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| match request {
        IoRequest::QueryRows { .. } => IoAnswer::Page(Ok(orbital_core_runtime::row_query::RowPage { rows: rows.clone(), total: rows.len() })),
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(rows.iter().cloned().map(Arc::new).collect())),
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(rows.first().cloned().unwrap_or(Value::Null))),
        other => panic!("unexpected ask {other:?}"),
    })));
    let outcomes = run(&kernel.program_turn(), "Browse", None, "LOAD", Value::Null).unwrap();
    outcomes.iter().filter_map(|(_, result)| result.event.clone()).collect()
}

#[test]
fn a_misfit_row_in_a_queried_page_or_a_row_read_answers_the_failure_event() {
    let routes = json!({ "success": "LOADED", "failure": "LOAD_FAILED" });
    let stale = json!([{ "id": "n1", "ownerId": "u1", "createdAt": 1762732800000i64 }]);
    for effect in [
        json!(["fetch", "Note", { "limit": 10, "emit": routes }]),
        json!(["fetch", "Note", { "filter": ["=", "@entity.count", 1], "limit": 10, "emit": routes }]),
        json!(["fetch", "Note", { "id": "n1", "emit": routes }]),
    ] {
        let events = answered_by_page(effect.clone(), stale.clone());
        assert!(events.iter().any(|e| e == "LOAD_FAILED"), "{effect}: {events:?}");
        assert!(!events.iter().any(|e| e == "LOADED"), "{effect}: {events:?}");
        let fits = answered_by_page(effect.clone(), json!([{ "id": "n1", "ownerId": "u1", "count": 1, "createdAt": "2026-11-10T00:00:00.000Z" }]));
        assert!(fits.iter().any(|e| e == "LOADED") && !fits.iter().any(|e| e == "LOAD_FAILED"), "control {effect}: {fits:?}");
    }
}

#[test]
fn a_list_field_is_checked_element_by_element() {
    let events = answered(json!([{ "id": "n1", "ownerId": "u1", "count": 1, "tags": ["a", 2] }]));
    assert!(events.iter().any(|e| e == "LOAD_FAILED"), "{events:?}");
}

#[test]
fn control_rows_that_fit_absent_or_nullable_fields_and_undeclared_extras_load() {
    let events = answered(json!([
        { "id": "n1", "ownerId": "u1", "count": 5, "tags": ["a"] },
        { "id": "n2", "ownerId": "u1" },
        { "id": "n3", "ownerId": "u1", "note": null, "createdAt": "2026-10-27" }
    ]));
    assert!(events.iter().any(|e| e == "LOADED"), "{events:?}");
    assert!(!events.iter().any(|e| e == "LOAD_FAILED"), "{events:?}");
}

#[test]
fn a_null_in_a_field_not_declared_nullable_fails_the_fetch() {
    let events = answered(json!([{ "id": "n1", "ownerId": "u1", "count": null }]));
    assert!(events.iter().any(|e| e == "LOAD_FAILED"), "{events:?}");
    assert!(!events.iter().any(|e| e == "LOADED"), "{events:?}");
}

#[test]
fn a_store_row_without_a_required_field_is_a_misfit_and_a_present_wrong_kind_still_fails() {
    // EXEC-EVAL-10 (G-CROSS-724): a row a store answers is whole; a required field with no default it lacks is a misfit.
    let absent = answered(json!([{ "id": "n1", "count": 1 }]));
    assert!(absent.iter().any(|e| e == "LOAD_FAILED"), "an absent required field is a misfit: {absent:?}");
    let wrong = answered(json!([{ "id": "n1", "ownerId": 7 }]));
    assert!(wrong.iter().any(|e| e == "LOAD_FAILED"), "control: a present value of the wrong kind fails: {wrong:?}");
}

#[test]
fn a_relation_holds_ids_or_rows_that_fit_the_related_entity() {
    let events = answered(
        json!([{ "id": "n1", "ownerId": "u1", "count": 1, "replies": ["n2", { "id": "n3", "count": 2 }] }]),
    );
    assert!(events.iter().any(|e| e == "LOADED"), "{events:?}");
    let events =
        answered(json!([{ "id": "n1", "ownerId": "u1", "count": 1, "replies": [{ "id": "n3", "count": "2" }] }]));
    assert!(
        events.iter().any(|e| e == "LOAD_FAILED"),
        "a hydrated row is checked as its entity: {events:?}"
    );
    let events = answered(json!([{ "id": "n1", "ownerId": "u1", "replies": [7] }]));
    assert!(
        events.iter().any(|e| e == "LOAD_FAILED"),
        "an id is a string: {events:?}"
    );
}

#[test]
fn a_host_seed_whose_row_contradicts_its_entity_is_refused_and_writes_nothing() {
    let mut runtime = serde_json::to_value(schema()).unwrap();
    runtime["orbitals"][0]["entity"]["persistence"] = json!("runtime");
    let server =
        orbital_core_runtime::embed::EmbeddedServer::new(from_json_value(&runtime).unwrap(), crate::support::SCHEDULER)
            .unwrap();
    let rows = |v: serde_json::Value| -> Vec<Value> { from_json_value(&v).unwrap() };
    let refused = server.seed_rows(
        "Note",
        &rows(json!([{ "id": "n1", "count": 1 }, { "id": "n2", "count": "2" }])),
    );
    assert!(refused.is_err_and(|e| e.contains("Note.count")));
    assert!(
        server.kernel().entity_source().read("Note", "n1").is_err(),
        "nothing was written"
    );
    server
        .seed_rows("Note", &rows(json!([{ "id": "n1", "count": 1 }])))
        .unwrap();
    assert!(
        server.kernel().entity_source().read("Note", "n1").is_ok(),
        "control: a fitting seed is written"
    );
}

fn stamped_kernel() -> (Arc<InMemoryEntityCache>, Arc<RuntimeKernel>) {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel
        .register_schema(
            from_json_value(&json!({
                "name": "Stamps",
                "typeContractVersion": 1, "orbitals": [{
                    "name": "Main",
                    "entity": { "name": "Mark", "persistence": "persistent", "collection": "marks",
                        "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                        "fields": [{ "name": "id", "type": "string" }, { "name": "at", "type": "datetime" },
                            { "name": "seen", "type": "instant" }, { "name": "label", "type": "string" }, { "name": "echo", "type": "string" }] },
                    "traits": [{ "name": "Writer", "linkedEntity": "Mark",
                        "stateMachine": {
                            "states": [{ "name": "on", "isInitial": true }],
                            "events": [
                                { "key": "SAVE", "name": "SAVE", "payloadSchema": [
                                    { "name": "id", "type": "string" }, { "name": "seen", "type": "instant" }, { "name": "text", "type": "string" }] }
                            ],
                            "transitions": [
                                { "from": "on", "to": "on", "event": "SAVE", "effects": [
                                    ["persist", "create", "Mark", { "id": "@payload.id", "at": "@payload.text", "seen": "@payload.seen", "label": "@payload.text", "echo": "@payload.seen" }]] }
                            ]
                        } }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
    (cache, kernel)
}

#[test]
fn instants_are_written_and_delivered_in_the_rendered_form() {
    let (cache, kernel) = stamped_kernel();
    let payload = |v: serde_json::Value| -> Value { from_json_value(&v).unwrap() };
    for (id, text) in [("utc", "2026-01-01T00:00:00Z"), ("offset", "2026-01-01T01:00:00+01:00")] {
        run(&kernel.program_turn(), "Writer", None, "SAVE", payload(json!({ "id": id, "seen": text, "text": text }))).unwrap();
        let row = cache.read("Mark", id).expect("written");
        let rendered = Value::from("2026-01-01T00:00:00.000Z");
        assert_eq!(row.get_path("at").as_deref(), Some(&rendered), "{id}: a datetime field");
        assert_eq!(row.get_path("seen").as_deref(), Some(&rendered), "{id}: an instant payload field");
        assert_eq!(row.get_path("echo").as_deref(), Some(&rendered), "{id}: the instant payload field is delivered rendered");
        assert_eq!(row.get_path("label").as_deref(), Some(&Value::from(text)), "control: a string is untouched");
    }
}

#[test]
fn a_text_that_is_no_instant_is_refused_in_a_row_and_in_a_payload() {
    let (cache, kernel) = stamped_kernel();
    let payload = |v: serde_json::Value| -> Value { from_json_value(&v).unwrap() };
    let _ = run(&kernel.program_turn(), "Writer", None, "SAVE", payload(json!({ "id": "row", "seen": "2026-01-01T00:00:00Z", "text": "soon" })));
    assert!(cache.read("Mark", "row").is_err(), "the row is not written");
    let refused = run(&kernel.program_turn(), "Writer", None, "SAVE", payload(json!({ "id": "event", "seen": "2026-01-01", "text": "x" })));
    assert!(refused.is_err(), "a date is no instant");
    assert!(cache.read("Mark", "event").is_err());
}
