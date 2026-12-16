// An unset `@config` knob in a render prop is an absent prop, not `null` (twin of the JS evaluator; ui `Chat.realtime-chat` lost its Send button to `placeholder: null`).

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use serde_json::{json, Value as Json};
use std::sync::Arc;
use {
    orbital_core_base::client_effect::ClientEffect,
    orbital_core_base::effect_types::RuntimeEnvironment,
    orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value,
    orbital_core_runtime::effects::response::EventResponse,
};
use {
    orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache},
    orbital_core_runtime::kernel::RuntimeKernel,
};

fn response(config: Json, slot: &str, props: Json) -> EventResponse {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "O",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "T", "linkedEntity": "E",
                "config": config,
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", slot, props]] }]
                }
            }]
        }]
    }))
    .unwrap();
    let k = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        Default::default(),
    );
    k.register_schema(schema).unwrap();
    let outcomes = k.program_turn().dispatch("T", None, "INIT", Value::Null).unwrap();
    EventResponse::from_process_results(&outcomes, "T", "INIT")
}

fn painted_slots(config: Json, slot: &str) -> Vec<String> {
    response(
        config,
        slot,
        json!({ "type": "typography", "content": "x" }),
    )
    .client_effects()
    .into_iter()
    .filter_map(|e| match e {
        ClientEffect::RenderUi { slot, .. } => Some(slot.clone()),
        _ => None,
    })
    .collect()
}

fn rendered(config: Json, props: Json) -> Json {
    let pattern = response(config, "main", props)
        .client_effects()
        .into_iter()
        .find_map(|e| match e {
            ClientEffect::RenderUi { config, .. } => config.clone(),
            _ => None,
        })
        .expect("a render-ui effect");
    serde_json::to_value(pattern).unwrap()
}

#[test]
fn an_unset_config_knob_is_an_absent_prop() {
    let pattern = rendered(
        json!({ "hint": { "type": "string" } }),
        json!({ "type": "input-group", "placeholder": "@config.hint", "value": "x" }),
    );
    assert!(pattern.get("placeholder").is_none(), "{pattern}");
    assert_eq!(pattern["value"], "x");
}

#[test]
fn a_set_knob_renders_and_a_declared_null_default_is_absent() {
    let set = rendered(
        json!({ "hint": { "type": "string", "default": "Type" } }),
        json!({ "type": "input-group", "placeholder": "@config.hint" }),
    );
    assert_eq!(set["placeholder"], "Type");
    let declared_null = rendered(
        json!({ "hint": { "type": "string", "default": null } }),
        json!({ "type": "input-group", "placeholder": "@config.hint" }),
    );
    assert!(declared_null.get("placeholder").is_none(), "{declared_null}");
}

#[test]
fn an_unset_knob_nested_in_children_is_absent_too() {
    let pattern = rendered(
        json!({ "hint": { "type": "string" } }),
        json!({ "type": "stack", "children": [{ "type": "input", "placeholder": "@config.hint" }] }),
    );
    assert!(
        pattern["children"][0].get("placeholder").is_none(),
        "{pattern}"
    );
}

#[test]
fn a_slot_bound_to_a_knob_paints_into_the_knobs_value() {
    assert_eq!(
        painted_slots(
            json!({ "detailSlot": { "type": "slot", "default": "modal" } }),
            "@config.detailSlot"
        ),
        ["modal"]
    );
}

#[test]
fn control_a_literal_slot_paints_into_itself() {
    assert_eq!(painted_slots(json!({}), "main"), ["main"]);
}

#[test]
fn edge_a_slot_bound_to_an_unset_knob_paints_nothing() {
    assert!(painted_slots(
        json!({ "detailSlot": { "type": "slot" } }),
        "@config.detailSlot"
    )
    .is_empty());
}

#[test]
fn a_null_optional_prop_is_absent_from_the_emitted_pattern() {
    let pattern = rendered(
        json!({}),
        json!({ "type": "typography", "size": null, "content": "x" }),
    );
    assert!(pattern.get("size").is_none(), "{pattern}");
    assert_eq!(pattern["content"], "x");
}

#[test]
fn a_null_optional_prop_in_a_nested_node_is_absent_too() {
    let pattern = rendered(
        json!({}),
        json!({ "type": "stack", "children": [{ "type": "typography", "size": null, "content": "x" }] }),
    );
    assert!(pattern["children"][0].get("size").is_none(), "{pattern}");
}

#[test]
fn control_a_null_field_of_a_data_object_stays_null() {
    let pattern = rendered(
        json!({}),
        json!({ "type": "typography", "content": "x", "row": { "id": "r1", "note": null } }),
    );
    assert!(pattern["row"].as_object().is_some_and(|row| row.contains_key("note") && row["note"].is_null()), "{pattern}");
}

// A data row whose own `type` field names a pattern is data: only props the registry types as nodes are walked.
#[test]
fn a_data_row_whose_type_names_a_pattern_keeps_its_nulls() {
    let pattern = rendered(
        json!({}),
        json!({ "type": "data-list", "entity": [{ "id": "r1", "type": "badge", "label": null }], "fields": [] }),
    );
    assert!(pattern["entity"][0].as_object().is_some_and(|row| row.contains_key("label") && row["label"].is_null()), "{pattern}");
}
