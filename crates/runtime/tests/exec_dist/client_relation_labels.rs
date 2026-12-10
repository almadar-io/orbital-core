// A browser-run render labels a relation column from the related rows its own rows carry (`fetch … { include }`),
// read by the relation's declared `display` field (G-CROSS-1087).

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::{config::KernelConfig, effects::executor::EffectDelegate, kernel::RuntimeKernel, ServerLegCollector};
use {orbital_core_base::client_effect::ClientEffect, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};
use std::sync::Arc;

fn schema(field: &str, node: Json) -> orbital_core_base::schema::types::OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Task", "persistence": "persistent", "fields": [
                { "name": "id", "type": "string" },
                { "name": "title", "type": "string" },
                { "name": field, "type": "relation", "relation": { "entity": "Person", "cardinality": "one", "display": "name" } }
            ] },
            "auxiliaryEntities": [{ "name": "Person", "persistence": "persistent", "fields": [
                { "name": "id", "type": "string" }, { "name": "name", "type": "string" }] }],
            "traits": [{
                "name": "List", "linkedEntity": "Task", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "waiting", "isInitial": true }, { "name": "shown" }],
                    "transitions": [{ "from": "waiting", "to": "shown", "event": "SHOW", "effects": [["render-ui", "main", node]] }]
                }
            }]
        }]
    }))
    .unwrap()
}

fn painted(field: &str, node: Json, rows: Json) -> Json {
    let collector = Arc::new(ServerLegCollector::new());
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig {
            environment: RuntimeEnvironment::Client,
            delegate: Some(collector as Arc<dyn EffectDelegate>),
            ..KernelConfig::default()
        },
    );
    kernel.register_schema(schema(field, node)).unwrap();
    let payload: Value = from_json_value(&json!({ "rows": rows })).unwrap();
    let d = kernel.dispatch_with_server_leg("App", "List", None, "SHOW", payload, None).unwrap();
    assert!(d.server_legs.is_empty(), "{:?}", d.server_legs);
    d.response
        .client_effects_by_trait
        .iter()
        .flatten()
        .find_map(|e| match &e.effect {
            ClientEffect::RenderUi { .. } => e.effect.render_ui_value().map(|v| serde_json::to_value(v).unwrap()),
            _ => None,
        })
        .expect("a paint")
}

fn table(field: &str) -> Json {
    json!({ "type": "table-view", "entity": "@payload.rows", "columns": ["title", field] })
}

#[test]
fn a_column_of_included_rows_is_labelled_by_the_relation_display() {
    let rows = json!([
        { "id": "t1", "title": "a", "owner": { "id": "p1", "name": "Ana" } },
        { "id": "t2", "title": "b", "owner": { "id": "p2", "name": "Mia" } },
        { "id": "t3", "title": "c", "owner": { "id": "p1", "name": "Ana" } }
    ]);
    let node = painted("owner", table("owner"), rows);
    assert_eq!(
        node["relationsData"],
        json!({ "owner": [{ "value": "p1", "label": "Ana" }, { "value": "p2", "label": "Mia" }] })
    );
}

#[test]
fn an_id_field_reads_its_rows_under_the_name_without_id() {
    let rows = json!([{ "id": "t1", "title": "a", "ownerId": "p1", "owner": { "id": "p1", "name": "Ana" } }]);
    let node = painted("ownerId", table("ownerId"), rows);
    assert_eq!(node["relationsData"], json!({ "ownerId": [{ "value": "p1", "label": "Ana" }] }));
}

#[test]
fn control_bare_ids_give_no_options() {
    let rows = json!([{ "id": "t1", "title": "a", "owner": "p1" }]);
    let node = painted("owner", table("owner"), rows);
    assert!(node.get("relationsData").is_none(), "{node}");
}

#[test]
fn control_a_column_that_is_not_a_relation_gets_none() {
    let rows = json!([{ "id": "t1", "title": "a", "owner": { "id": "p1", "name": "Ana" } }]);
    let node = json!({ "type": "table-view", "entity": "@payload.rows", "columns": ["title"] });
    let node = painted("owner", node, rows);
    assert!(node.get("relationsData").is_none(), "{node}");
}

#[test]
fn edge_authored_options_are_kept() {
    let rows = json!([{ "id": "t1", "title": "a", "owner": { "id": "p1", "name": "Ana" } }]);
    let mut node = table("owner");
    node["relationsData"] = json!({ "owner": [{ "value": "p1", "label": "Authored" }] });
    let node = painted("owner", node, rows);
    assert_eq!(node["relationsData"], json!({ "owner": [{ "value": "p1", "label": "Authored" }] }));
}

#[test]
fn edge_a_related_row_without_its_display_value_is_labelled_by_its_id() {
    let rows = json!([{ "id": "t1", "title": "a", "owner": { "id": "p1" } }]);
    let node = painted("owner", table("owner"), rows);
    assert_eq!(node["relationsData"], json!({ "owner": [{ "value": "p1", "label": "p1" }] }));
}

#[test]
fn edge_a_to_many_column_labels_each_related_row() {
    let rows = json!([{ "id": "t1", "title": "a", "owner": [{ "id": "p1", "name": "Ana" }, { "id": "p2", "name": "Mia" }] }]);
    let node = painted("owner", table("owner"), rows);
    assert_eq!(
        node["relationsData"],
        json!({ "owner": [{ "value": "p1", "label": "Ana" }, { "value": "p2", "label": "Mia" }] })
    );
}
