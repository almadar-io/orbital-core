// G-ORBITAL-CORE-351 / 350: a client starts a trait (a mount seed or a lifecycle event) only when a route page the
// viewer may open binds it, itself or through `@trait.X`. A signed-out client that names a trait of an authenticated
// page, or a `boot` trait, is refused before anything runs, so no read on that trait's chain (its first fetch or a
// continuation's) ever answers it.

use crate::support::identity;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::kernel::request::RequestCaller;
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

// An ordinary event (no mount, no lifecycle) addressed to a trait that only a restricted page mounts. Page access has
// two spellings, `public` and `authenticated`, so "may not open `/staff`" is a signed-out client.
fn vault_served() -> EmbeddedServer {
    let schema = from_json_value(&json!({
        "name": "Safe", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [
                init("Lobby", "lobby"),
                { "name": "Vault", "linkedEntity": "Rec",
                  "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
                      "transitions": [
                          { "from": "closed", "to": "closed", "event": "INIT", "effects": [
                              ["render-ui", "main", { "type": "button", "label": "Open safe", "action": "OPEN_SAFE" }]] },
                          { "from": "closed", "to": "open", "event": "OPEN_SAFE", "effects": [["set", "@entity.went", "opened"]] }] } }
            ],
            "pages": [
                { "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] },
                { "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Vault" }] }
            ]
        }]
    }))
    .expect("the fixture parses");
    let server = EmbeddedServer::new(schema).unwrap();
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    server
}

fn open_route(server: &EmbeddedServer, route: &str, trait_name: &str) {
    let opened = finish(server, EventRequest { route: Some(route.to_string()), ..mount(trait_name) });
    assert_eq!(code(&opened), None, "{route}: {opened:?}");
}

fn open_safe(server: &EmbeddedServer) -> EventResponse {
    let event = EventRequest { event: "OPEN_SAFE".to_string(), target_trait: Some("Vault".to_string()), client_id: Some("tab".to_string()), ..Default::default() };
    finish(server, event)
}

fn vault_state(server: &EmbeddedServer) -> Option<String> {
    server.kernel().host_turn(Some("tab")).get_state("Vault", None).map(|state| state.current_state)
}

fn assert_vault_refused(server: &EmbeddedServer, answered: EventResponse) {
    assert_eq!(code(&answered).as_deref(), Some("not-client-sendable"), "{answered:?}");
    assert_ne!(went(&answered, "Vault"), json!("opened"), "nothing ran");
    // A viewer who could not open the page never started Vault, so it has no state; it must not be open.
    assert_ne!(vault_state(server).as_deref(), Some("open"), "Vault did not move");
}

#[test]
fn a_viewer_who_may_not_open_a_page_cannot_step_a_trait_only_that_page_mounts() {
    // EXEC-ENDPOINT-3: page access guards the event endpoint (the rule names starts; none names an ordinary event).
    let server = vault_served();
    open_route(&server, "/open", "Lobby");
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
}

#[test]
fn a_visitor_cannot_step_a_trait_only_a_restricted_page_mounts() {
    // EXEC-ENDPOINT-6: `access` on a route gates the viewer (no rule names an ordinary event).
    let server = vault_served();
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
}

#[test]
fn a_visitors_event_naming_no_trait_cannot_step_a_trait_only_a_restricted_page_mounts() {
    // EXEC-ENDPOINT-6: the kernel finding the handlers itself is no way round the page's access line.
    let server = vault_served();
    let event = EventRequest { event: "OPEN_SAFE".to_string(), client_id: Some("tab".to_string()), ..Default::default() };
    let answered = finish(&server, event);
    assert_vault_refused(&server, answered);
}

#[test]
fn control_a_signed_in_viewers_event_naming_no_trait_steps_it() {
    // EXEC-ENDPOINT-6
    let server = vault_served();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    open_route(&server, "/staff", "Vault");
    let event = EventRequest { event: "OPEN_SAFE".to_string(), client_id: Some("tab".to_string()), ..Default::default() };
    let answered = finish(&server, event);
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(vault_state(&server).as_deref(), Some("open"), "{answered:?}");
}

#[test]
fn control_a_viewer_with_the_role_who_opened_the_page_steps_it() {
    // EXEC-ENDPOINT-6: `access` on a route gates the viewer; `authenticated` admits a signed-in one.
    let server = vault_served();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    open_route(&server, "/staff", "Vault");
    let answered = open_safe(&server);
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(vault_state(&server).as_deref(), Some("open"), "{answered:?}");
}

#[test]
fn control_a_viewer_with_the_role_who_has_not_opened_the_page() {
    // no spec rule states this yet
    // Today an ordinary targeted event needs no mount of its trait: it steps.
    let server = vault_served();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    open_route(&server, "/open", "Lobby");
    let answered = open_safe(&server);
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(vault_state(&server).as_deref(), Some("open"), "{answered:?}");
}

// The `/inputs` door (`ClientInput`): `Vault` (on the `authenticated` page) and `Lobby` (public) each declare the
// external input `KNOCK`.
fn knock_served() -> EmbeddedServer {
    let knocking = |name: &str| {
        json!({ "name": name, "linkedEntity": "Rec",
            "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "knocked" }],
                "events": [{ "key": "KNOCK", "name": "Knock", "input": true }],
                "transitions": [
                    { "from": "closed", "to": "closed", "event": "INIT", "effects": [
                        ["render-ui", "main", { "type": "button", "label": "Knock", "action": "KNOCK" }]] },
                    { "from": "closed", "to": "knocked", "event": "KNOCK", "effects": [["set", "@entity.went", "knocked"]] }] } })
    };
    let schema = from_json_value(&json!({
        "name": "Door", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [knocking("Lobby"), knocking("Vault")],
            "pages": [
                { "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] },
                { "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Vault" }] }
            ]
        }]
    }))
    .expect("the fixture parses");
    let server = EmbeddedServer::new(schema).unwrap();
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    server
}

fn knock_input(server: &EmbeddedServer, trait_name: &str) -> EventResponse {
    let event = EventRequest { event: "KNOCK".to_string(), target_trait: Some(trait_name.to_string()), client_id: Some("tab".to_string()), ..Default::default() };
    let caller = RequestCaller { wire: true, input: true, client: Some(true) };
    match server.start_as("Shop", event, caller).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    }
}

#[test]
fn a_visitors_input_cannot_step_a_trait_only_a_restricted_page_mounts() {
    // EXEC-ENDPOINT-6: the input door is no way round the page's access line.
    let server = knock_served();
    let answered = knock_input(&server, "Vault");
    assert_eq!(code(&answered).as_deref(), Some("not-client-sendable"), "{answered:?}");
    assert_ne!(went(&answered, "Vault"), json!("knocked"), "nothing ran");
    assert_ne!(vault_state(&server).as_deref(), Some("knocked"), "Vault did not move");
}

#[test]
fn control_a_signed_in_viewers_input_steps_it() {
    // EXEC-ENDPOINT-6
    let server = knock_served();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    open_route(&server, "/staff", "Vault");
    let answered = knock_input(&server, "Vault");
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(vault_state(&server).as_deref(), Some("knocked"), "{answered:?}");
}

#[test]
fn control_a_visitors_input_to_a_public_pages_trait_steps_it() {
    // EXEC-ENDPOINT-6
    let server = knock_served();
    let answered = knock_input(&server, "Lobby");
    assert_eq!(code(&answered), None, "{answered:?}");
    let lobby = server.kernel().host_turn(Some("tab")).get_state("Lobby", None).map(|state| state.current_state);
    assert_eq!(lobby.as_deref(), Some("knocked"), "{answered:?}");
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
