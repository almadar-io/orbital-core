// EXEC-DIST-2 with `uses lazy` (G-CROSS-732): a client step whose emit a server trait of a lazy page not loaded in the
// browser hears leaves that step as a leg, as when the page was eager (Friday's client drawer asks ClientPortalDesk).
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
            "path": "/portal", "name": "Portal", "orbital": "Desk", "orbRef": "lazy/Desk.orb",
            "traits": [{ "name": "Loader", "dispatchMode": loader_mode, "embeds": [],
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

/// The mount plan of "/clients", whose program holds a page not loaded yet: its `Loader` hears every `$MOUNT` (G-CROSS-1346).
fn mount_beside_an_unloaded_listener(loader_mode: &str) -> Result<orbital_core_runtime::embed::wire::MountWire, String> {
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
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
                }
            }],
            "pages": [{ "name": "Clients", "path": "/clients", "traits": [{ "ref": "Files" }] }]
        }],
        "lazyPages": [{
            "path": "/portal", "name": "Portal", "orbital": "Desk", "orbRef": "lazy/Desk.orb", "places": ["Loader"],
            "traits": [{ "name": "Loader", "dispatchMode": loader_mode, "embeds": [], "listens": [{ "event": "$MOUNT", "triggers": "OPENED" }] }]
        }]
    }))
    .unwrap();
    let embedded = orbital_core_runtime::embed::EmbeddedKernel::with_lazy_source(schema, "c1", Some(std::sync::Arc::new(orbital_core_runtime::HostReadLazy)), crate::support::SCHEDULER).unwrap();
    let seeds = embedded.route_mounts("/clients");
    assert_eq!(seeds.len(), 1, "{seeds:?}");
    embedded.dispatch_route_mount(Some("/clients"), &seeds, None, Value::Null)
}

#[test]
fn g_cross_1346_a_page_opens_beside_an_unloaded_page_whose_browser_trait_hears_every_mount() {
    let wire = mount_beside_an_unloaded_listener("hybridClientOnly").expect("the page opens");
    assert!(wire.legs.is_empty(), "a listener the browser runs asks nothing of the server: {:?}", wire.legs);
}

#[test]
fn control_an_unloaded_pages_server_trait_that_hears_the_mount_is_sent_it() {
    let wire = mount_beside_an_unloaded_listener("persistedAwaited").expect("the page opens");
    assert_eq!(wire.legs.iter().map(|group| group.orbital.as_str()).collect::<Vec<_>>(), ["Desk"]);
}
