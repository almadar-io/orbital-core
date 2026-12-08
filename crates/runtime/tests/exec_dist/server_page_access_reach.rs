// G-ORBITAL-CORE-351 / 350: a client starts a trait (a mount seed or a lifecycle event) only when a route page the
// viewer may open binds it, itself or through `@trait.X`. A signed-out client that names a trait of an authenticated
// page, or a `boot` trait, is refused before anything runs, so no read on that trait's chain (its first fetch or a
// continuation's) ever answers it.

use crate::support::identity;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use serde_json::json;
use std::collections::BTreeMap;

fn init(trait_name: &str, went: &str) -> serde_json::Value {
    json!({ "name": trait_name, "linkedEntity": "Rec",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.went", went]] }] } })
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Gate", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [
                { "name": "Front", "linkedEntity": "Rec",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                          ["set", "@entity.went", "front"], ["render-ui", "main", { "type": "stack", "children": ["@trait.Shown"] }]] }] } },
                init("Shown", "shown"),
                init("Admin", "admin"),
                init("Bg", "boot"),
                init("Loose", "loose")
            ],
            "pages": [
                { "name": "Home", "path": "/", "traits": [{ "ref": "Front" }] },
                { "name": "Back", "path": "/admin", "access": "authenticated", "traits": [{ "ref": "Admin" }] },
                { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Bg" }] }
            ]
        }]
    }))
    .expect("the fixture parses")
}

fn served() -> EmbeddedServer {
    let server = EmbeddedServer::new(schema()).unwrap();
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    server
}

fn mount(trait_name: &str) -> EventRequest {
    EventRequest {
        client_id: Some("tab".to_string()),
        mount: Some(vec![MountSeed { r#trait: trait_name.to_string(), event: LifecycleEvent::Init }]),
        ..Default::default()
    }
}

fn lifecycle(trait_name: &str) -> EventRequest {
    EventRequest { event: "INIT".to_string(), target_trait: Some(trait_name.to_string()), client_id: Some("tab".to_string()), ..Default::default() }
}

fn finish(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    match server.start_client("Shop", request).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    }
}

fn code(response: &EventResponse) -> Option<String> {
    response.rejections.as_ref().and_then(|r| r.first()).map(|r| serde_json::to_value(r.code).unwrap().as_str().unwrap_or_default().to_string())
}

fn went(response: &EventResponse, trait_name: &str) -> serde_json::Value {
    let mut frames = BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()[trait_name]["went"].clone()
}

#[test]
fn attack_a_signed_out_client_mounting_a_trait_of_an_authenticated_page_is_refused() {
    let server = served();
    let refused = finish(&server, mount("Admin"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
    assert_ne!(went(&refused, "Admin"), json!("admin"), "nothing ran");
}

#[test]
fn attack_a_signed_out_client_sending_init_to_a_trait_of_an_authenticated_page_is_refused() {
    let server = served();
    let refused = finish(&server, lifecycle("Admin"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

// G-ORBITAL-CORE-350's path: the boot trait's INIT, and the continuation fetches its chain makes, never start for a client.
#[test]
fn attack_a_client_mounting_a_boot_trait_is_refused() {
    let server = served();
    for request in [mount("Bg"), lifecycle("Bg")] {
        let refused = finish(&server, request);
        assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
        assert_ne!(went(&refused, "Bg"), json!("boot"), "nothing ran");
    }
}

#[test]
fn attack_a_client_mounting_a_trait_no_page_binds_is_refused() {
    let server = served();
    let refused = finish(&server, mount("Loose"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

#[test]
fn control_a_signed_out_client_mounts_a_public_page_and_what_it_embeds() {
    let server = served();
    for (name, value) in [("Front", "front"), ("Shown", "shown")] {
        let admitted = finish(&server, mount(name));
        assert_eq!(code(&admitted), None, "{name}: {admitted:?}");
        assert_eq!(went(&admitted, name), json!(value), "{name}");
    }
}

#[test]
fn control_a_signed_in_client_mounts_a_trait_of_an_authenticated_page() {
    let server = served();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    let admitted = finish(&server, mount("Admin"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(went(&admitted, "Admin"), json!("admin"));
}

#[test]
fn control_the_programs_own_mount_of_a_boot_trait_still_runs() {
    let server = served();
    let ran = match server.start("Shop", mount("Bg")).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    };
    assert_eq!(code(&ran), None, "{ran:?}");
}
