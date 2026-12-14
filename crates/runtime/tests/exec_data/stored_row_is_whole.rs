//! A row a store answers is a whole value of its entity (G-CROSS-724, G-CROSS-759): a declared non-null field the
//! stored row lacks reads as its declared default, and one with no default is a misfit, never a hole a reader typed by
//! the entity meets as null.

use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{drive_blocking, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::Arc;

fn v(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Task", "persistence": "persistent", "collection": "tasks",
                "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
                "fields": [
                    { "name": "id", "type": "string" },
                    { "name": "title", "type": "string", "required": true },
                    { "name": "priority", "type": "string", "required": true, "default": "normal" },
                    { "name": "note", "type": "string", "nullable": true }
                ] },
            "traits": [{
                "name": "TaskList", "linkedEntity": "Task",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "LIST",
                        "effects": [["fetch", "Task", { "emit": { "success": "LISTED", "failure": "LIST_FAILED" } }]] }] }
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "TaskList" }] }]
        }]
    }))
    .unwrap()
}

/// The fetch's effect result and the rows its success emit delivered, for one stored row.
fn list_one(row: serde_json::Value) -> (Option<String>, Option<Value>) {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, Default::default());
    kernel.register_schema(schema()).unwrap();
    let progress = kernel.program_turn().start_dispatch("TaskList", None, "LIST", Value::Null, None, None).unwrap();
    let outcomes = drive_blocking(&kernel, progress, &|request| match request {
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(vec![Arc::new(v(row.clone()))])),
        IoRequest::QueryRows { .. } => IoAnswer::QueryUnsupported("listed".into()),
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        other => panic!("unexpected ask {other:?}"),
    })
    .unwrap();
    let results: Vec<_> = outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).collect();
    let error = results.iter().find(|r| matches!(r.effect, Effect::Fetch { .. })).and_then(|r| r.error.clone());
    let listed = results.iter().find_map(|r| match &r.effect {
        Effect::Emit { event, payload } if event == "LISTED" => payload.get_path("data").cloned(),
        _ => None,
    });
    (error, listed)
}

#[test]
fn a_stored_row_lacking_a_defaulted_field_reads_with_its_declared_default() {
    let (error, listed) = list_one(json!({ "id": "t1", "title": "Write" }));
    assert_eq!(error, None);
    let row = listed.expect("LISTED delivers the rows");
    assert_eq!(
        row.get_path("0.priority"),
        Some(&Value::string("normal")),
        "a reader typed by Task is promised `priority`: {row:?}"
    );
}

#[test]
fn a_stored_row_lacking_a_required_field_with_no_default_is_a_misfit() {
    let (error, _) = list_one(json!({ "id": "t1", "priority": "high" }));
    assert!(
        error.as_deref().is_some_and(|e| e.contains("does not fit its declaration") && e.contains("title")),
        "Task.title is required and has no default: {error:?}"
    );
}

#[test]
fn control_a_whole_row_reads_as_stored() {
    let (error, listed) = list_one(json!({ "id": "t1", "title": "Write", "priority": "high" }));
    assert_eq!(error, None);
    let row = listed.expect("LISTED delivers the rows");
    assert_eq!(row.get_path("0.priority"), Some(&Value::string("high")));
    assert_eq!(row.get_path("0.note"), None, "an optional field the row lacks stays absent");
}

#[test]
fn a_stored_null_under_a_declared_default_reads_as_the_default() {
    let (error, listed) = list_one(json!({ "id": "t1", "title": "Write", "priority": null }));
    assert_eq!(error, None);
    let row = listed.expect("LISTED delivers the rows");
    assert_eq!(row.get_path("0.priority"), Some(&Value::string("normal")));
}

#[test]
fn control_a_stored_null_in_a_nullable_field_stays_null() {
    let (error, listed) = list_one(json!({ "id": "t1", "title": "Write", "priority": "high", "note": null }));
    assert_eq!(error, None);
    let row = listed.expect("LISTED delivers the rows");
    assert_eq!(row.get_path("0.note"), Some(&Value::Null));
}

#[test]
fn control_a_stored_null_in_a_required_field_with_no_default_is_still_a_misfit() {
    let (error, _) = list_one(json!({ "id": "t1", "title": null, "priority": "high" }));
    assert!(
        error.as_deref().is_some_and(|e| e.contains("does not fit its declaration") && e.contains("title")),
        "Task.title declares no null and no default: {error:?}"
    );
}
