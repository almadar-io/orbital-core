//! `persist batch` on the kernel: every op runs in order through the same
//! checks as the single forms; success emits `{ operations, completedCount,
//! totalCount }`, the first failure emits `{ error, code, index, completedCount }` and stops. Twin of the
//! JS runtime's `EffectExecutor` / `ServerEffectHandlers` batch branch.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::effect_types::Effect;
use orbital_core_runtime::kernel::RuntimeKernel;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};

fn arm(event: &str, effects: Json) -> Json {
    json!({ "from": "idle", "to": "idle", "event": event, "effects": effects })
}

fn kernel() -> std::sync::Arc<RuntimeKernel> {
    let emit = json!({ "emit": { "success": "SAVED", "failure": "FAILED" } });
    let list = json!({ "emit": { "success": "LISTED" } });
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "persist-batch",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string", "required": true }, { "name": "status", "type": "string" }] },
            "traits": [{
                "name": "Notes", "linkedEntity": "Note",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        arm("SEED", json!([["persist", "batch", [
                            ["create", "Note", { "id": "a", "title": "A", "status": "new" }],
                            ["create", "Note", { "id": "b", "title": "B", "status": "new" }],
                            ["update", "Note", "a", { "status": "done" }],
                            ["delete", "Note", "b"]
                        ], emit]])),
                        arm("MAPPED", json!([["persist", "batch",
                            ["array/map", "@payload.ids", ["fn", "i", ["create", "Note", { "id": ["str/concat", "n-", "@i"], "title": "t" }]]],
                            emit]])),
                        arm("BAD_SECOND", json!([["persist", "batch", [
                            ["create", "Note", { "id": "ok", "title": "fine" }],
                            ["create", "Note", { "id": "nope" }],
                            ["create", "Note", { "id": "never", "title": "x" }]
                        ], emit]])),
                        arm("NULL_REQUIRED", json!([["persist", "batch", [
                            ["create", "Note", { "id": "g1", "title": null, "status": "new" }]
                        ], emit]])),
                        arm("DUP", json!([["persist", "batch", [
                            ["create", "Note", { "id": "d", "title": "first" }],
                            ["create", "Note", { "id": "d", "title": "again" }]
                        ], emit]])),
                        arm("BAD_ACTION", json!([["persist", "batch", [["rekey", "Note", { "id": "z", "title": "z" }]], emit]])),
                        arm("NOT_ARRAY", json!([["persist", "batch", "@payload.nothing", emit]])),
                        arm("EMPTY", json!([["persist", "batch", [], emit]])),
                        arm("SILENT", json!([["persist", "batch", [["create", "Note", { "id": "q", "title": "q" }]]]])),
                        arm("LIST", json!([["fetch", "Note", list]]))
                    ]
                }
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn send(k: &RuntimeKernel, event: &str, payload: Json) -> Vec<(String, Json)> {
    k.program_turn().dispatch(
        "Notes",
        None,
        event,
        from_json_value::<Value>(&payload).unwrap(),
    )
    .unwrap()
    .iter()
    .flat_map(|(_, r)| r.effect_results.iter())
    .filter_map(|er| match &er.effect {
        Effect::Emit { event, payload } => {
            Some((event.clone(), serde_json::to_value(payload).unwrap()))
        }
        _ => None,
    })
    .collect()
}

fn ids(k: &RuntimeKernel) -> Vec<String> {
    let out = send(k, "LIST", Json::Null);
    let mut ids: Vec<String> = out[0].1["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

#[test]
fn every_op_runs_in_order_and_success_carries_the_summary() {
    let k = kernel();
    let out = send(&k, "SEED", Json::Null);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].0, "SAVED");
    assert_eq!(out[0].1["completedCount"].as_f64(), Some(4.0));
    assert_eq!(out[0].1["totalCount"].as_f64(), Some(4.0));
    assert_eq!(out[0].1["operations"].as_array().unwrap().len(), 4);
    assert_eq!(out[0].1["operations"][2]["action"], json!("update"));
    assert_eq!(out[0].1["operations"][3]["deleted"], json!(true));
    assert_eq!(ids(&k), vec!["a".to_string()], "b was created then deleted");
}

#[test]
fn an_array_map_of_op_tuples_writes_one_row_per_element() {
    let k = kernel();
    let out = send(&k, "MAPPED", json!({ "ids": ["1", "2", "3"] }));
    assert_eq!(out[0].0, "SAVED", "{out:?}");
    assert_eq!(out[0].1["completedCount"].as_f64(), Some(3.0));
    assert_eq!(ids(&k), vec!["n-1", "n-2", "n-3"]);
}

#[test]
fn a_failing_op_fails_the_whole_batch_and_routes_failure() {
    let k = kernel();
    let out = send(&k, "BAD_SECOND", Json::Null);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].0, "FAILED");
    let error = out[0].1["error"].as_str().unwrap();
    assert!(
        error.contains("[create, Note]") && error.contains("required"),
        "{error}"
    );
    assert!(
        ids(&k).is_empty(),
        "a batch is all or nothing (owner ruling Q2, 2026-10-13): the op before the failure did not land either"
    );
}

#[test]
fn an_unknown_action_fails_the_batch() {
    let out = send(&kernel(), "BAD_ACTION", Json::Null);
    assert_eq!(out[0].0, "FAILED");
    assert!(
        out[0].1["error"]
            .as_str()
            .unwrap()
            .contains("Unknown batch operation action: rekey"),
        "{out:?}"
    );
}

#[test]
fn ops_that_do_not_evaluate_to_an_array_fail_the_batch() {
    let out = send(&kernel(), "NOT_ARRAY", Json::Null);
    assert_eq!(out[0].0, "FAILED");
    assert!(
        out[0].1["error"].as_str().unwrap().contains("array"),
        "{out:?}"
    );
}

#[test]
fn an_empty_batch_fails_rather_than_reporting_success() {
    let out = send(&kernel(), "EMPTY", Json::Null);
    assert_eq!(out[0].0, "FAILED");
    assert!(
        out[0].1["error"].as_str().unwrap().contains("non-empty"),
        "{out:?}"
    );
}

#[test]
fn control_a_batch_that_declares_no_emit_fires_nothing_but_still_writes() {
    let k = kernel();
    assert!(send(&k, "SILENT", Json::Null).is_empty());
    assert_eq!(ids(&k), vec!["q".to_string()]);
}

#[test]
fn a_failure_names_the_failing_operation_and_how_many_ran_before_it() {
    let k = kernel();
    let out = send(&k, "BAD_SECOND", Json::Null);
    assert_eq!(out[0].0, "FAILED");
    assert_eq!(out[0].1["index"].as_f64(), Some(1.0), "{out:?}");
    assert_eq!(out[0].1["completedCount"].as_f64(), Some(1.0));
    assert!(out[0].1.get("code").is_none(), "a missing required column has no store code: absent, never null");
}

#[test]
fn a_failure_carries_the_store_code_of_the_failing_operation() {
    let k = kernel();
    let out = send(&k, "DUP", Json::Null);
    assert_eq!(out[0].0, "FAILED", "{out:?}");
    assert_eq!(out[0].1["code"], json!("duplicate-id"));
    assert_eq!(out[0].1["index"].as_f64(), Some(1.0));
    assert_eq!(out[0].1["completedCount"].as_f64(), Some(1.0));
    assert!(ids(&k).is_empty(), "control: the first create was rolled back");
}

#[test]
fn control_a_failure_no_single_operation_caused_has_no_index_and_nothing_completed() {
    let out = send(&kernel(), "NOT_ARRAY", Json::Null);
    assert_eq!(out[0].0, "FAILED");
    assert!(out[0].1.get("index").is_none(), "no single operation at fault: absent, never null");
    assert_eq!(out[0].1["completedCount"].as_f64(), Some(0.0));
    let ok = send(&kernel(), "SEED", Json::Null);
    assert!(ok[0].1.get("index").is_none(), "control: a success carries no failure fields");
}

/// One plan makes the row: a create with declared defaults, stamps and a derived field stores the same row through a
/// single persist (the read-then-write path) and through a batch (the pushed path).
#[test]
fn a_create_stores_the_same_row_through_a_single_persist_and_through_a_batch() {
    use orbital_core_runtime::config::KernelConfig;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let now = 1_792_972_800_000.0;
    let cache = std::sync::Arc::new(InMemoryEntityCache::new());
    let kernel = crate::support::TestKernel::server()
        .source(cache.clone())
        .config(KernelConfig { clock: Some(std::sync::Arc::new(move || now)), ..KernelConfig::default() })
        .build(json!({
            "name": "persist-plan",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Item", "persistence": "persistent", "collection": "items", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
                    "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" },
                        { "name": "qty", "type": "number", "default": 1 }, { "name": "tag", "type": "string", "default": "x" },
                        { "name": "createdAt", "type": "number" }, { "name": "updatedAt", "type": "number" },
                        { "name": "label", "type": "string", "derived": ["str/lower", ["object/get", "@entity", "name"]] }] },
                "traits": [{ "name": "Items", "linkedEntity": "Item",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        arm("ONE", json!([["persist", "create", "Item", { "id": "one", "name": "AbC" }]])),
                        arm("MANY", json!([["persist", "batch", [["create", "Item", { "id": "many", "name": "AbC" }]]]]))
                    ] } }]
            }]
        }));
    kernel.program_turn().dispatch("Items", None, "ONE", Value::Null).unwrap();
    kernel.program_turn().dispatch("Items", None, "MANY", Value::Null).unwrap();
    let stored = |id: &str| {
        let mut row = serde_json::to_value(&*cache.read("Item", id).expect("the row is stored")).unwrap();
        row["id"] = Json::Null;
        row
    };
    assert_eq!(stored("one"), stored("many"), "the same data makes the same row on both paths");
    let row = stored("one");
    assert_eq!(row["label"], json!("abc"), "the derived field");
    assert_eq!(row["qty"].as_f64(), Some(1.0), "the number default");
    assert_eq!(row["tag"], json!("x"), "the text default");
    assert_eq!(row["createdAt"].as_f64(), Some(now), "the stamp, on the configured clock");
    assert_eq!(row["updatedAt"].as_f64(), Some(now));
}

#[test]
fn a_create_with_a_null_required_field_leaves_no_row_behind_and_reads_stay_clean() {
    let k = kernel();
    let out = send(&k, "NULL_REQUIRED", Json::Null);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].0, "FAILED", "{out:?}");
    assert!(ids(&k).is_empty(), "the refused row is not in the store, and the fetch after it succeeds");
}
