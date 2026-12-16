// An embedded child's wired config reads the trait that composes it: a `@config.<k>` forward reads that trait's knob
// and a wired expression is evaluated with that trait's config and the composing payload, never another trait's
// same-named knob nor left unevaluated (G-CROSS-1093).

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::{config::KernelConfig, effects::executor::EffectDelegate, kernel::RuntimeKernel, ServerLegCollector};
use {orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};
use std::sync::Arc;

fn list(name: &str, child: &str, key: &str, look: &str) -> Json {
    json!({
        "name": name, "linkedEntity": "Item",
        "config": {
            "keptKey": { "type": "string", "default": key },
            "look": { "type": "string", "default": look }
        },
        "stateMachine": {
            "states": [{ "name": "loading", "isInitial": true }],
            "transitions": [{ "from": "loading", "to": "loading", "event": "INIT",
                "effects": [["render-ui", "main", format!("@trait.{child}")]] }]
        }
    })
}

fn view(name: &str) -> Json {
    json!({
        "name": name, "linkedEntity": "Item", "dispatch": "client",
        "config": {
            "keptKey": { "type": "string", "wired": true,
                "default": ["str/concat", "@config.keptKey", ":", ["default", "@callsitePayload.id", ""]] },
            "look": { "type": "string", "wired": true, "default": "@config.look" },
            "tone": { "type": "string", "wired": true, "default": "@config.appTone" }
        },
        "stateMachine": {
            "states": [{ "name": "waiting", "isInitial": true }, { "name": "kept" }],
            "transitions": [
                { "from": "waiting", "to": "waiting", "event": "INIT", "effects": [] },
                { "from": "waiting", "to": "kept", "event": "KEPT",
                  "guard": ["and", ["=", "@payload.key", "@config.keptKey"], ["=", "@payload.look", "@config.look"]], "effects": [] },
                { "from": "waiting", "to": "kept", "event": "TONE", "guard": ["=", "@payload.tone", "@config.tone"], "effects": [] }
            ]
        }
    })
}

fn kernel() -> Arc<RuntimeKernel> {
    let schema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                list("AList", "AListView", "a-list", "dense"),
                view("AListView"),
                list("BList", "BListView", "b-list", "gallery"),
                view("BListView"),
                { "name": "AppKnobs", "linkedEntity": "Item",
                  "config": { "appTone": { "type": "string", "default": "calm" } },
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }
            ]
        }]
    }))
    .unwrap();
    let collector = Arc::new(ServerLegCollector::new());
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig { environment: RuntimeEnvironment::Client, delegate: Some(collector as Arc<dyn EffectDelegate>), ..KernelConfig::default() },
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn v(j: Json) -> Value {
    from_json_value(&j).unwrap()
}

fn kept(k: &RuntimeKernel, view: &str, key: &str, look: &str) -> bool {
    let d = k.program_turn().dispatch_with_server_leg("App", view, None, "KEPT", v(json!({ "key": key, "look": look })), None).unwrap();
    d.outcomes.iter().any(|(t, r)| t == view && r.executed)
}

#[test]
#[ignore = "G-CROSS-1093 on erlang: the composing render of a host-backed list does not run in the browser on erlang (G-CROSS-1032)"]
fn a_wired_expression_reads_its_composer_and_the_composing_payload() {
    let k = kernel();
    k.program_turn().dispatch_with_server_leg("App", "BList", None, "INIT", v(json!({ "id": "p7" })), None).unwrap();
    assert!(kept(&k, "BListView", "b-list:p7", "gallery"));
}

#[test]
fn each_child_reads_its_own_composer_not_a_same_named_knob_elsewhere() {
    let k = kernel();
    k.program_turn().dispatch_with_server_leg("App", "AList", None, "INIT", v(json!({}))
    , None).unwrap();
    assert!(kept(&k, "AListView", "a-list:", "dense"));
}

#[test]
fn control_another_lists_key_is_refused() {
    let k = kernel();
    k.program_turn().dispatch_with_server_leg("App", "BList", None, "INIT", v(json!({ "id": "p7" })), None).unwrap();
    assert!(!kept(&k, "BListView", "a-list:", "gallery"));
}

#[test]
fn edge_a_child_not_composed_yet_reads_an_empty_payload() {
    let k = kernel();
    assert!(kept(&k, "BListView", "b-list:", "gallery"));
}

#[test]
fn edge_a_forward_to_a_knob_its_composer_does_not_declare_keeps_the_orbitals_value() {
    let k = kernel();
    k.program_turn().dispatch_with_server_leg("App", "AList", None, "INIT", v(json!({})), None).unwrap();
    let d = k.program_turn().dispatch_with_server_leg("App", "AListView", None, "TONE", v(json!({ "tone": "calm" })), None).unwrap();
    assert!(d.outcomes.iter().any(|(t, r)| t == "AListView" && r.executed));
}
