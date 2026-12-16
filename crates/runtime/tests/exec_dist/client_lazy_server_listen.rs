// EXEC-DIST-2 with `uses lazy` (G-CROSS-732): a client step whose emit a server trait of a lazy page not loaded in the
// browser hears leaves that step as a leg, as when the page was eager (Friday's client drawer asks ClientPortalDesk).

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};

fn kernel(loader_mode: &str) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Clients",
            "entity": { "name": "Client", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Files", "linkedEntity": "Client", "dispatch": "client",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "LOAD", "effects": [["emit", "PORTAL_LOAD", { "clientId": "c1" }]] }]
                },
                "emits": [{ "event": "PORTAL_LOAD", "scope": "external" }]
            }],
            "pages": [{ "name": "Clients", "path": "/clients", "traits": [{ "ref": "Files" }] }]
        }],
        "lazyPages": [{
            "path": "/portal", "orbital": "Desk", "orbRef": "lazy/Desk.orb",
            "traits": [{ "name": "Loader", "dispatchMode": loader_mode,
                "listens": [{ "event": "PORTAL_LOAD", "triggers": "PORTAL_LOAD", "source": { "kind": "any" } }] }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::client().register(schema)
}

#[test]
fn g_cross_732_a_client_step_a_server_trait_of_an_unloaded_lazy_page_hears_is_left_as_a_leg() {
    let d = kernel("persistedAwaited").program_turn().dispatch_with_server_leg("Clients", "Files", None, "LOAD", Value::Null, Some("c1")).unwrap();
    assert_eq!(d.server_legs.len(), 1, "{:?}", d.server_legs);
    assert_eq!(d.server_legs[0].target_trait.as_deref(), Some("Files"));
}

#[test]
fn control_a_client_step_only_a_client_trait_of_a_lazy_page_hears_posts_nothing() {
    let d = kernel("hybridClientOnly").program_turn().dispatch_with_server_leg("Clients", "Files", None, "LOAD", Value::Null, Some("c1")).unwrap();
    assert!(d.server_legs.is_empty(), "{:?}", d.server_legs);
}
