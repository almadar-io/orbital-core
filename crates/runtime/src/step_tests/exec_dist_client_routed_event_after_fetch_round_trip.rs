// G-CROSS-973: a client trait whose arm for an event leaves for `loading` on a delegated fetch and returns on the fetch's
// own answer takes the same event again, each time.
use crate::support::door;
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

fn schema(dispatch: &str) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Chart", "linkedEntity": "Item", "dispatch": dispatch,
                "stateMachine": {
                    "states": [{ "name": "chart", "isInitial": true }, { "name": "loading" }],
                    "transitions": [
                        { "from": "chart", "to": "loading", "event": "APPLY", "effects": [["fetch", "Item", { "emit": { "success": "Loaded", "failure": "LoadFailed" } }]] },
                        { "from": "loading", "to": "chart", "event": "Loaded" }
                    ]
                }
            }]
        }]
    }))
    .unwrap()
}

fn server() -> Arc<RuntimeKernel> {
    let cache = Arc::new(InMemoryEntityCache::new());
    cache.write("Item", "i-1", &from_json_value(&json!({ "id": "i-1" })).unwrap()).unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema("server")).unwrap();
    kernel
}

fn client() -> Arc<RuntimeKernel> {
    let collector = Arc::new(ServerLegCollector::new());
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig { environment: RuntimeEnvironment::Client, delegate: Some(collector as Arc<dyn EffectDelegate>), ..KernelConfig::new(crate::support::SCHEDULER) },
    );
    kernel.register_schema(schema("client")).unwrap();
    kernel
}

fn state(kernel: &RuntimeKernel) -> String {
    kernel.program_turn().get_state("Chart", None).map(|s| s.current_state).unwrap()
}

fn server_answer() -> EventResponse {
    let s = server();
    let outcomes = door::run(&s.program_turn(), "Chart", None, "APPLY", Value::Null).unwrap();
    let mut response = EventResponse::from_process_results(&outcomes, "Chart", "APPLY");
    s.stamp_hops(&mut response, &outcomes);
    response
}

fn apply_once(c: &RuntimeKernel) {
    let dispatch = c.program_turn().dispatch_with_server_leg("App", "Chart", None, "APPLY", Value::Null, None).unwrap();
    assert_eq!(state(c), "loading", "the event took its arm");
    c.program_turn().apply_server_response(&server_answer(), &already_delivered_from(&dispatch)).unwrap();
    assert_eq!(state(c), "chart", "the fetch's answer brought it back");
}

#[test]
fn a_routed_event_is_taken_again_after_the_trait_returned_on_its_fetch_answer() {
    let c = client();
    c.program_turn().remount_traits(["Chart"]);
    apply_once(&c);
    apply_once(&c);
    apply_once(&c);
}
