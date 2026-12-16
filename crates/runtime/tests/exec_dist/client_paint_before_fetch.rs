// A browser dispatch of a host-backed trait's opening step paints that step's frame locally and posts the step as its
// leg, whether the step fetches itself or leaves the fetch to a later step of its own (G-CROSS-1093).

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::{config::KernelConfig, effects::executor::EffectDelegate, kernel::RuntimeKernel, ServerLegCollector, ClientDispatch};
use {orbital_core_base::client_effect::ClientEffect, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};
use std::sync::Arc;

fn open(init_effects: Json, extra: Json) -> ClientDispatch {
    let mut transitions = vec![json!({ "from": "loading", "to": "loading", "event": "INIT", "effects": init_effects })];
    if let Json::Array(more) = extra {
        transitions.extend(more);
    }
    let schema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Task", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "List", "linkedEntity": "Task",
                "emits": [{ "event": "LOAD", "scope": "internal" }],
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "browsing" }],
                    "transitions": transitions
                }
            }]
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
    kernel.program_turn().dispatch_with_server_leg("App", "List", None, "INIT", Value::Null, None).unwrap()
}

fn painted(d: &ClientDispatch) -> Vec<String> {
    d.response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|e| match &e.effect {
            ClientEffect::RenderUi { .. } => e.effect.render_ui_value().map(|v| serde_json::to_value(v).unwrap()["type"].to_string()),
            _ => None,
        })
        .collect()
}

fn skeleton() -> Json {
    json!(["render-ui", "main", { "type": "skeleton" }])
}

fn fetch() -> Json {
    json!(["fetch", "Task", { "emit": { "success": "Loaded" } }])
}

#[test]
#[ignore = "G-CROSS-1093 on erlang: on erlang a host-backed trait's browser step waits for the host (G-CROSS-1032); main paints it first"]
fn an_opening_step_whose_fetch_is_its_own_next_step_paints_and_posts() {
    let d = open(json!([skeleton(), ["emit", "LOAD"]]), json!([{ "from": "loading", "to": "loading", "event": "LOAD", "effects": [fetch()] }]));
    assert_eq!(painted(&d), vec!["\"skeleton\"".to_string()]);
    assert_eq!(d.server_legs.iter().map(|l| l.event.as_str()).collect::<Vec<_>>(), vec!["INIT"]);
}

#[test]
#[ignore = "G-CROSS-1093 on erlang: on erlang a host-backed trait's browser step waits for the host (G-CROSS-1032); main paints it first"]
fn an_opening_step_that_fetches_paints_and_posts() {
    let d = open(json!([skeleton(), fetch()]), json!([]));
    assert_eq!(painted(&d), vec!["\"skeleton\"".to_string()]);
    assert_eq!(d.server_legs.iter().map(|l| l.event.as_str()).collect::<Vec<_>>(), vec!["INIT"]);
}

#[test]
#[ignore = "G-CROSS-1093 on erlang: on erlang a host-backed trait's browser step waits for the host (G-CROSS-1032); main paints it first"]
fn control_an_opening_step_with_no_host_work_posts_nothing() {
    let d = open(json!([skeleton()]), json!([]));
    assert_eq!(painted(&d), vec!["\"skeleton\"".to_string()]);
    assert!(d.server_legs.is_empty(), "{:?}", d.server_legs);
}

fn open_with_cache(list_effects: Json) -> ClientDispatch {
    let schema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Task", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "List", "linkedEntity": "Task",
                "emits": [{ "event": "ASK", "scope": "external" }],
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }],
                    "transitions": [{ "from": "loading", "to": "loading", "event": "INIT", "effects": list_effects }]
                }
            }, {
                "name": "Cache", "linkedEntity": "Task", "dispatch": "client",
                "listens": [{ "event": "ASK", "triggers": "ASKED", "source": { "kind": "any" } }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }],
                    "transitions": [{ "from": "idle", "to": "asked", "event": "ASKED", "effects": [["render-ui", "aside", { "type": "badge" }]] }]
                }
            }]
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
    kernel.program_turn().dispatch_with_server_leg("App", "List", None, "INIT", Value::Null, None).unwrap()
}

#[test]
#[ignore = "G-CROSS-1093 on erlang: on erlang a host-backed trait's browser step waits for the host (G-CROSS-1032); main paints it first"]
fn an_opening_step_that_fetches_delivers_its_ask_to_a_browser_listener_before_the_host_answers() {
    let d = open_with_cache(json!([skeleton(), ["emit", "ASK", { "key": "k" }], fetch()]));
    assert!(painted(&d).contains(&"\"badge\"".to_string()), "{:?}", painted(&d));
}

#[test]
#[ignore = "G-CROSS-1093 on erlang: on erlang a host-backed trait's browser step waits for the host (G-CROSS-1032); main paints it first"]
fn control_an_opening_step_with_no_host_work_delivers_its_ask() {
    let d = open_with_cache(json!([skeleton(), ["emit", "ASK", { "key": "k" }]]));
    assert!(painted(&d).contains(&"\"badge\"".to_string()), "{:?}", painted(&d));
}
