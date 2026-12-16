// A `[client]` trait that hears a server trait's emit in a folded server answer and emits to itself runs that self-emit in
// the same fold, so what it paints is never one answer behind (the launchpad's GuestStage: GUEST_PAINTS then GUEST_SHOWN).

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::effects::{EffectDelegate, EventResponse};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::{already_delivered_from, RuntimeKernel};
use orbital_core_runtime::ServerLegCollector;
use serde_json::json;
use std::sync::Arc;

fn schema(self_emits: bool) -> OrbitalSchema {
    let heard = if self_emits { json!([["emit", "SHOWN", {}]]) } else { json!([]) };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Session",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } },
                { "name": "Stage", "dispatch": "client",
                  "listens": [{ "event": "PAINTS", "triggers": "PAINTS", "source": { "kind": "trait", "trait": "Session" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "painted" }, { "name": "shown" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT" },
                          { "from": "idle", "to": "painted", "event": "PAINTS", "effects": heard },
                          { "from": "painted", "to": "shown", "event": "SHOWN" }
                      ] } }
            ]
        }]
    }))
    .unwrap()
}

fn client(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig {
            environment: RuntimeEnvironment::Client,
            delegate: Some(Arc::new(ServerLegCollector::new()) as Arc<dyn EffectDelegate>),
            ..KernelConfig::default()
        },
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn answer() -> EventResponse {
    EventResponse {
        success: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "PAINTS".to_string(),
            payload: Some(from_json_value(&json!({ "guest": "guest-1" })).unwrap()),
            source: Some(BusEventSource { r#trait: Some("Session".to_string()), orbital: Some("Main".to_string()), ..Default::default() }),
        }],
        ..Default::default()
    }
}

fn stage_after_fold(self_emits: bool) -> String {
    let c = client(schema(self_emits));
    c.program_turn().remount_traits(["Session", "Stage"]);
    c.program_turn().dispatch("Stage", None, "INIT", Value::Null).unwrap();
    let dispatch = c.program_turn().dispatch_with_server_leg("App", "Session", None, "INIT", Value::Null, None).unwrap();
    let already = already_delivered_from(&dispatch);
    c.program_turn().apply_server_response(&answer(), &already).unwrap();
    c.program_turn().get_state("Stage", None).unwrap().current_state
}

#[test]
fn a_client_trait_runs_its_own_emit_in_the_fold_that_delivered_the_server_emit() {
    assert_eq!(stage_after_fold(true), "shown", "the self-emit SHOWN runs in the same fold as PAINTS");
}

#[test]
fn control_without_a_self_emit_the_fold_stops_at_the_delivered_event() {
    assert_eq!(stage_after_fold(false), "painted");
}
