// G-ORBITAL-CORE-351 / 350: a client starts a trait (a mount seed or a lifecycle event) only when a route page the
// viewer may open binds it, itself or through `@trait.X`. A signed-out client that names a trait of an authenticated
// page, or a `boot` trait, is refused before anything runs, so no read on that trait's chain (its first fetch or a
// continuation's) ever answers it.

use crate::support::client::Client;
use crate::support::identity;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::client::bridge::{HostTopology, ServerBridge};
use orbital_core_runtime::client::BridgeError;
use std::sync::{Arc, Mutex};
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed};
use orbital_core_runtime::effects::{RunTick, TraitFrom};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::kernel::request::RequestCaller;
use orbital_core_runtime::{LazyProgram, LazySource};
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
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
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
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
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
    // The page decided it, not that no client may send the event at all.
    assert!(answered.error.as_deref().is_some_and(|e| e.contains("no page this viewer may open mounts Vault")), "{answered:?}");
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
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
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

// G-ORBITAL-CORE-689: a visitor's `runTick` must not fire the tick of a trait only a restricted page mounts.
fn ticking_vault() -> EmbeddedServer {
    let schema = from_json_value(&json!({
        "name": "Safe", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [
                init("Lobby", "lobby"),
                { "name": "Vault", "linkedEntity": "Rec",
                  "ticks": [{ "name": "beat", "interval": 1000, "effects": [
                      ["set", "@entity.went", "ticked"],
                      ["render-ui", "main", { "type": "typography", "content": "STAFF-ONLY" }]] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }
            ],
            "pages": [
                { "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] },
                { "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Vault" }] }
            ]
        }]
    }))
    .expect("the fixture parses");
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    identity::enable(server.kernel(), &[]);
    // A staff member holds the page open, so the tick is one this server runs (EXEC-TICK-6).
    crate::support::mount_session(&server, "Shop", "staff");
    identity::sign_in_server(&server, "staff", "boss", json!({}));
    let opened = finish(&server, EventRequest { client_id: Some("staff".to_string()), route: Some("/staff".to_string()), ..mount("Vault") });
    assert_eq!(code(&opened), None, "{opened:?}");
    crate::support::mount_session(&server, "Shop", "tab");
    server
}

fn lobby_init_firing_the_vault_tick(server: &EmbeddedServer) -> (String, serde_json::Value) {
    let request = EventRequest {
        run_tick: Some(RunTick { trait_name: "Vault".to_string(), tick: "beat".to_string() }),
        ..lifecycle("Lobby")
    };
    let answered = finish(server, request);
    let wire = serde_json::to_string(&answered).unwrap();
    let row = serde_json::to_value(&server.kernel().host_turn(Some("tab")).snapshot_trait("Vault", None).entity).unwrap();
    (wire, row["went"].clone())
}

#[test]
fn a_visitors_run_tick_cannot_fire_the_tick_of_a_trait_only_a_restricted_page_mounts() {
    let server = ticking_vault();
    let (wire, went) = lobby_init_firing_the_vault_tick(&server);
    assert!(!wire.contains("STAFF-ONLY"), "the visitor was sent the staff page's drawing: {wire}");
    assert_ne!(went, json!("ticked"), "the staff tick ran for the visitor: {wire}");
}

#[test]
fn control_a_signed_in_viewers_run_tick_fires_it() {
    let server = ticking_vault();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    let (wire, went) = lobby_init_firing_the_vault_tick(&server);
    assert_eq!(went, json!("ticked"), "{wire}");
}

// G-ORBITAL-CORE-690: a visitor's carried `traits` state must not move a trait only a restricted page mounts.
fn armed_vault() -> EmbeddedServer {
    let schema = from_json_value(&json!({
        "name": "Safe", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [
                { "name": "Lobby", "linkedEntity": "Rec",
                  "emits": [{ "event": "PING", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                          ["render-ui", "main", { "type": "button", "label": "Knock", "action": "KNOCK" }]] },
                      { "from": "idle", "to": "idle", "event": "KNOCK", "effects": [["emit", "PING", {}]] }] } },
                { "name": "Vault", "linkedEntity": "Rec",
                  "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Lobby" } }],
                  "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "armed" }, { "name": "fired" }], "transitions": [
                      { "from": "closed", "to": "closed", "event": "INIT", "effects": [
                          ["render-ui", "main", { "type": "button", "label": "Arm", "action": "ARM" }]] },
                      { "from": "closed", "to": "armed", "event": "ARM" },
                      { "from": "armed", "to": "fired", "event": "HEARD", "effects": [["set", "@entity.went", "fired"]] }] } }
            ],
            "pages": [
                { "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] },
                { "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Vault" }] }
            ]
        }]
    }))
    .expect("the fixture parses");
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    server.set_stateful(true);
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    server
}

fn knock_lobby(server: &EmbeddedServer, traits: Option<Vec<TraitFrom>>) -> EventResponse {
    let event = EventRequest { event: "KNOCK".to_string(), target_trait: Some("Lobby".to_string()), client_id: Some("tab".to_string()), traits, ..Default::default() };
    finish(server, event)
}

#[test]
fn a_visitor_cannot_carry_the_state_of_a_trait_only_a_restricted_page_mounts() {
    let server = armed_vault();
    let forged = TraitFrom { r#trait: "Vault".to_string(), from: "armed".to_string(), event: None };
    let answered = knock_lobby(&server, Some(vec![forged]));
    assert_ne!(vault_state(&server).as_deref(), Some("fired"), "the visitor armed and fired the staff trait: {answered:?}");
}

#[test]
fn control_without_the_carried_state_the_visitors_knock_leaves_the_vault_shut() {
    let server = armed_vault();
    let answered = knock_lobby(&server, None);
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_ne!(vault_state(&server).as_deref(), Some("fired"), "{answered:?}");
}

// Second control: the listen does fire when a signed-in viewer armed it, so the red test is not failing for a dead wire.
#[test]
fn control_a_signed_in_viewer_arms_and_knocks_and_the_vault_fires() {
    let server = armed_vault();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    open_route(&server, "/staff", "Vault");
    finish(&server, EventRequest { event: "ARM".to_string(), target_trait: Some("Vault".to_string()), client_id: Some("tab".to_string()), ..Default::default() });
    let answered = knock_lobby(&server, None);
    assert_eq!(vault_state(&server).as_deref(), Some("fired"), "{answered:?}");
}

// EXEC-ENDPOINT-6: the door judges every trait a client request names, before anything it carries is seeded.
fn assert_refused_naming_vault(answered: &EventResponse) {
    assert_eq!(code(answered).as_deref(), Some("not-client-sendable"), "{answered:?}");
    let named = answered.rejections.as_ref().and_then(|r| r.first()).and_then(|r| r.trait_name.as_deref());
    assert_eq!(named, Some("Vault"), "{answered:?}");
}

fn vault_row(server: &EmbeddedServer) -> serde_json::Value {
    serde_json::to_value(&server.kernel().host_turn(Some("tab")).snapshot_trait("Vault", None).entity).unwrap()
}

fn carried(trait_name: &str, from: &str) -> Option<Vec<TraitFrom>> {
    Some(vec![TraitFrom { r#trait: trait_name.to_string(), from: from.to_string(), event: None }])
}

fn forged_vault_row() -> Option<orbital_core_base::value::ValueMap> {
    Some(from_json_value(&json!({ "Vault": { "went": "forged" } })).expect("a row map"))
}

fn vault_tick() -> RunTick {
    RunTick { trait_name: "Vault".to_string(), tick: "beat".to_string() }
}

/// The request the program's clock builds for one due tick, and the browser's own tick leg: every name is the ticked trait.
fn vault_tick_request(client: Option<&str>) -> EventRequest {
    EventRequest {
        event: orbital_core_base::bus_event::tick_event_key("beat"),
        run_tick: Some(vault_tick()),
        target_trait: Some("Vault".to_string()),
        source_trait: Some("Vault".to_string()),
        tick: Some("beat".to_string()),
        client_id: client.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn a_refused_carried_state_leaves_no_state_behind() {
    let server = armed_vault();
    let answered = knock_lobby(&server, carried("Vault", "armed"));
    assert_refused_naming_vault(&answered);
    assert_eq!(vault_state(&server), None, "{answered:?}");
}

#[test]
fn a_visitors_forged_row_for_a_restricted_trait_is_refused_and_not_stored() {
    let server = armed_vault();
    let before = vault_row(&server);
    let event = EventRequest { event: "KNOCK".to_string(), entity_by_trait: forged_vault_row(), ..lifecycle("Lobby") };
    let answered = finish(&server, event);
    assert_refused_naming_vault(&answered);
    assert_eq!(vault_row(&server), before, "{answered:?}");
}

#[test]
fn a_visitors_public_mount_carrying_a_restricted_trait_is_refused_and_seeds_nothing() {
    for (traits, rows) in [(carried("Vault", "armed"), None), (None, forged_vault_row())] {
        let server = armed_vault();
        let before = vault_row(&server);
        let answered = finish(&server, EventRequest { traits, entity_by_trait: rows, ..mount("Lobby") });
        assert_refused_naming_vault(&answered);
        assert_eq!(vault_state(&server), None, "{answered:?}");
        assert_eq!(vault_row(&server), before, "{answered:?}");
    }
}

#[test]
fn a_visitors_run_tick_riding_a_mount_is_refused() {
    let server = ticking_vault();
    let answered = finish(&server, EventRequest { run_tick: Some(vault_tick()), ..mount("Lobby") });
    assert_refused_naming_vault(&answered);
    assert_ne!(vault_row(&server)["went"], json!("ticked"), "{answered:?}");
}

#[test]
fn a_visitors_tick_leg_of_a_restricted_trait_is_refused() {
    let server = ticking_vault();
    let answered = finish(&server, vault_tick_request(Some("tab")));
    assert_refused_naming_vault(&answered);
    assert_ne!(vault_row(&server)["went"], json!("ticked"), "{answered:?}");
}

#[test]
fn control_the_programs_own_tick_of_a_restricted_trait_still_fires() {
    let server = ticking_vault();
    let answered = match server.start("Shop", vault_tick_request(None)).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    };
    assert_eq!(code(&answered), None, "{answered:?}");
    let wire = serde_json::to_string(&answered).unwrap();
    assert!(wire.contains("STAFF-ONLY"), "the tick ran and drew: {wire}");
}

#[test]
fn control_a_visitor_may_carry_the_state_of_a_public_trait() {
    let server = armed_vault();
    let answered = knock_lobby(&server, carried("Lobby", "idle"));
    assert_eq!(code(&answered), None, "{answered:?}");
}

/// The server behind the client kernel: every request goes through the client door, and each is kept with its answer.
struct ClientDoor {
    server: EmbeddedServer,
    topology: HostTopology,
    posts: Mutex<Vec<(EventRequest, EventResponse)>>,
}

impl ServerBridge for ClientDoor {
    fn register(&self, _schema: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
        Ok(self.topology)
    }

    fn send_event_with_options(&self, _: &str, event: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
        panic!("the Rust client posts whole requests; it sent {event} without one")
    }

    fn send_request(&self, orbital: &str, request: &EventRequest) -> Result<EventResponse, BridgeError> {
        let mut sent = request.clone();
        if sent.client_id.is_some() {
            sent.client_id = Some("tab".to_string());
        }
        match self.server.start_client(orbital, sent.clone()) {
            Ok(ServerProgress::Done(response)) => {
                self.posts.lock().unwrap().push((sent, response.clone()));
                Ok(response)
            }
            Ok(_) => panic!("nothing here asks the host"),
            Err(refusal) => {
                let refusal = format!("{refusal:?}");
                assert!(refusal.contains("SESSION_ENDED"), "the host refused {}: {refusal}", sent.event);
                Err(BridgeError::SessionEnded(refusal))
            }
        }
    }
}

// A public page whose mount seed emits to a trait only a signed-in page binds is a real app: the visitor's page must
// still open, and the staff trait must not move.
#[test]
fn control_a_visitor_opens_a_public_page_whose_seed_emits_to_a_restricted_listener() {
    let program = || -> OrbitalSchema {
        from_json_value(&json!({
            "name": "Safe", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Shop",
                "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
                "traits": [
                    { "name": "Lobby", "linkedEntity": "Rec",
                      "emits": [{ "event": "PING", "scope": "external" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                              ["set", "@entity.went", "lobby"],
                              ["render-ui", "main", { "type": "typography", "content": "WELCOME" }],
                              ["emit", "PING", {}]] }] } },
                    { "name": "Vault", "linkedEntity": "Rec",
                      "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Lobby" } }],
                      "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "fired" }], "transitions": [
                          { "from": "closed", "to": "closed", "event": "INIT" },
                          { "from": "closed", "to": "fired", "event": "HEARD", "effects": [["set", "@entity.went", "fired"]] }] } }
                ],
                "pages": [
                    { "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] },
                    { "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Vault" }] }
                ]
            }]
        }))
        .expect("the fixture parses")
    };
    for topology in [HostTopology::CarriesCircuitState, HostTopology::HoldsCircuitState] {
        let server = EmbeddedServer::new(program(), crate::support::SCHEDULER).unwrap();
        server.set_stateful(matches!(topology, HostTopology::HoldsCircuitState));
        identity::enable(server.kernel(), &[]);
        let door = Arc::new(ClientDoor { server, topology, posts: Mutex::new(Vec::new()) });
        let client = Client::new(program(), Some(Arc::clone(&door) as Arc<dyn ServerBridge>)).unwrap();
        client.embedded().mount(vec!["Lobby".to_string()]).unwrap();
        let seeds = [MountSeed { r#trait: "Lobby".to_string(), event: LifecycleEvent::Init }];
        client.mount(Some("/open"), &seeds, Value::Null).expect("the visitor's page opens");
        let posts = door.posts.lock().unwrap();
        let mounts: Vec<_> = posts.iter().filter(|(request, _)| request.mount.as_ref().is_some_and(|seeds| !seeds.is_empty())).collect();
        assert!(!mounts.is_empty(), "the mount reached the server: {posts:?}");
        for (request, answer) in mounts {
            assert_eq!(code(answer), None, "{request:?}: {answer:?}");
        }
    }
}

// G-ORBITAL-CORE-691: a trait whose restricted page sits in an unloaded lazy orbital must still be refused.
struct LateStaffPage;

impl LazySource for LateStaffPage {
    fn read(&self, _file: &str) -> Result<LazyProgram, String> {
        let schema = from_json_value(&json!({
            "name": "Late", "typeContractVersion": 1,
            "orbitals": [{ "name": "Late",
                "entity": { "name": "Memo", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
                "traits": [{ "name": "Clerk", "linkedEntity": "Memo", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
                "pages": [{ "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Clerk" }, { "ref": "Vault" }] }]
            }]
        }))
        .expect("the lazy part parses");
        Ok(LazyProgram { schema })
    }
}

fn lazy_staff() -> EmbeddedServer {
    let schema = from_json_value(&json!({
        "name": "Safe", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [
                init("Lobby", "lobby"),
                { "name": "Vault", "linkedEntity": "Rec",
                  "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }], "events": [{ "key": "OPEN_SAFE", "name": "Open the safe", "input": true }],
                      "transitions": [{ "from": "closed", "to": "open", "event": "OPEN_SAFE", "effects": [["set", "@entity.went", "opened"]] }] } }
            ],
            "pages": [{ "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] }]
        }],
        "lazyPages": [{ "path": "/staff", "name": "Staff", "access": "authenticated", "orbital": "Late", "orbRef": "lazy/Late.orb", "places": ["Clerk", "Vault"], "traits": [{ "name": "Clerk", "dispatchMode": "persistedAwaited", "embeds": [] }] }]
    }))
    .expect("the fixture parses");
    let server = EmbeddedServer::with_halves(schema, orbital_core_runtime::config::ProgramHalves::Whole, orbital_core_runtime::config::HostScheduler::CallingThread, Some(std::sync::Arc::new(LateStaffPage))).unwrap();
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    server
}

#[test]
fn a_visitor_cannot_step_a_trait_whose_restricted_page_has_not_loaded_yet() {
    let server = lazy_staff();
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
    assert_eq!(server.kernel().lazy_pending(), ["Late"], "judged from the stub: nothing loaded");
}

#[test]
fn control_once_the_lazy_page_is_loaded_the_visitor_is_refused() {
    let server = lazy_staff();
    crate::support::mount_session(&server, "Late", "tab");
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
}

/// The lazy `/staff` page lists only `Clerk`, which embeds the eager `Vault`.
struct LateStaffEmbed;

impl LazySource for LateStaffEmbed {
    fn read(&self, _file: &str) -> Result<LazyProgram, String> {
        let schema = from_json_value(&json!({
            "name": "Late", "typeContractVersion": 1,
            "orbitals": [{ "name": "Late",
                "entity": { "name": "Memo", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
                "traits": [{ "name": "Clerk", "linkedEntity": "Memo", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Vault"] }]] }] } }],
                "pages": [{ "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Clerk" }] }]
            }]
        }))
        .expect("the lazy part parses");
        Ok(LazyProgram { schema })
    }
}

#[test]
fn a_visitor_cannot_step_a_trait_a_restricted_page_not_loaded_yet_only_embeds() {
    let schema = from_json_value(&json!({
        "name": "Safe", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [
                init("Lobby", "lobby"),
                { "name": "Vault", "linkedEntity": "Rec",
                  "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }], "events": [{ "key": "OPEN_SAFE", "name": "Open the safe", "input": true }],
                      "transitions": [{ "from": "closed", "to": "open", "event": "OPEN_SAFE", "effects": [["set", "@entity.went", "opened"]] }] } }
            ],
            "pages": [{ "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] }]
        }],
        "lazyPages": [{ "path": "/staff", "name": "Staff", "access": "authenticated", "orbital": "Late", "orbRef": "lazy/Late.orb", "places": ["Clerk"], "traits": [{ "name": "Clerk", "dispatchMode": "persistedAwaited", "embeds": ["Vault"] }] }]
    }))
    .expect("the fixture parses");
    let server = EmbeddedServer::with_halves(schema, orbital_core_runtime::config::ProgramHalves::Whole, orbital_core_runtime::config::HostScheduler::CallingThread, Some(std::sync::Arc::new(LateStaffEmbed))).unwrap();
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
    assert_eq!(server.kernel().lazy_pending(), ["Late"], "judged from the stub: nothing loaded");
}

/// A stub an older compiler wrote has no page name or no embeds: it is refused, never read as a public page.
#[test]
fn a_lazy_stub_without_a_page_name_or_embeds_is_refused_and_a_complete_one_is_read() {
    let program = |page: serde_json::Value| from_json_value::<OrbitalSchema>(&json!({ "name": "Safe", "typeContractVersion": 1, "orbitals": [], "lazyPages": [page] }));
    let complete = json!({ "path": "/staff", "name": "Staff", "orbital": "Late", "orbRef": "lazy/Late.orb",
        "traits": [{ "name": "Clerk", "dispatchMode": "persistedAwaited", "embeds": [] }] });
    let read = program(complete.clone()).expect("a complete stub is read");
    assert_eq!(read.lazy_pages.expect("lazy pages")[0].name.as_str(), "Staff");
    let mut nameless = complete.clone();
    nameless.as_object_mut().expect("a page object").remove("name");
    let refused = program(nameless).expect_err("no name").to_string();
    assert!(refused.contains("name"), "{refused}");
    let mut no_embeds = complete;
    no_embeds["traits"][0].as_object_mut().expect("a trait object").remove("embeds");
    let refused = program(no_embeds).expect_err("no embeds").to_string();
    assert!(refused.contains("embeds"), "{refused}");
}

/// A judgement reads no lazy file, so these programs have none to read.
struct Unread;

impl LazySource for Unread {
    fn read(&self, file: &str) -> Result<LazyProgram, String> {
        Err(format!("{file}: nothing loads it here"))
    }
}

/// `Vault` is eager and reached only through `Middle` of the lazy orbital `Mid`; `pages` and `lazy_pages` say who embeds
/// `Middle`.
fn chained(traits: Vec<serde_json::Value>, pages: Vec<serde_json::Value>, lazy_pages: Vec<serde_json::Value>) -> EmbeddedServer {
    let mut all = vec![
        init("Lobby", "lobby"),
        json!({ "name": "Vault", "linkedEntity": "Rec",
          "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }], "events": [{ "key": "OPEN_SAFE", "name": "Open the safe", "input": true }],
              "transitions": [{ "from": "closed", "to": "open", "event": "OPEN_SAFE", "effects": [["set", "@entity.went", "opened"]] }] } }),
    ];
    all.extend(traits);
    let mut eager = vec![json!({ "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] })];
    eager.extend(pages);
    let mut lazy = vec![json!({ "path": "/mid", "name": "MidPage", "access": "authenticated", "orbital": "Mid", "orbRef": "lazy/Mid.orb",
        "traits": [{ "name": "Middle", "dispatchMode": "persistedAwaited", "embeds": ["Vault"] }] })];
    lazy.extend(lazy_pages);
    let schema = from_json_value(&json!({
        "name": "Safe", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": all,
            "pages": eager
        }],
        "lazyPages": lazy
    }))
    .expect("the fixture parses");
    let server = EmbeddedServer::with_halves(schema, orbital_core_runtime::config::ProgramHalves::Whole, orbital_core_runtime::config::HostScheduler::CallingThread, Some(std::sync::Arc::new(Unread))).unwrap();
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    server
}

/// The restricted lazy page of `Late` lists `Clerk`, which embeds `Middle`.
fn lazy_over_lazy(pages: Vec<serde_json::Value>) -> EmbeddedServer {
    let late = json!({ "path": "/staff", "name": "Staff", "access": "authenticated", "orbital": "Late", "orbRef": "lazy/Late.orb",
        "places": ["Clerk"], "traits": [{ "name": "Clerk", "dispatchMode": "persistedAwaited", "embeds": ["Middle"] }] });
    chained(Vec::new(), pages, vec![late])
}

#[test]
fn a_visitor_cannot_step_a_trait_reached_through_two_lazy_orbitals_from_a_restricted_page() {
    let server = lazy_over_lazy(Vec::new());
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
    assert_eq!(server.kernel().lazy_pending(), ["Mid", "Late"], "nothing loaded");
}

#[test]
fn a_visitor_cannot_step_a_trait_an_eager_restricted_page_embeds_through_a_lazy_orbital() {
    let frame = json!({ "name": "Frame", "linkedEntity": "Rec", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Middle"] }]] }] } });
    let staff = json!({ "name": "Staff", "path": "/staff", "access": "authenticated", "traits": [{ "ref": "Frame" }] });
    let server = chained(vec![frame], vec![staff], Vec::new());
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
    assert_eq!(server.kernel().lazy_pending(), ["Mid"], "nothing loaded");
}

#[test]
fn control_a_signed_in_viewer_steps_a_trait_only_restricted_pages_bind() {
    let server = lazy_over_lazy(Vec::new());
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    let answered = open_safe(&server);
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(vault_state(&server).as_deref(), Some("open"));
}

#[test]
fn control_a_visitor_steps_a_trait_a_public_page_binds_too() {
    let public = json!({ "name": "Front", "path": "/front", "access": "public", "traits": [{ "ref": "Vault" }] });
    let server = lazy_over_lazy(vec![public]);
    let answered = open_safe(&server);
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(server.kernel().lazy_pending(), ["Mid", "Late"], "nothing loaded");
}

// G-ORBITAL-CORE-691: carried state is judged by the page too, before that page's orbital has loaded.
#[test]
fn a_visitor_cannot_carry_the_state_of_a_trait_whose_restricted_page_has_not_loaded_yet() {
    let server = lazy_staff();
    let answered = finish(&server, EventRequest { traits: carried("Vault", "closed"), ..lifecycle("Lobby") });
    assert_refused_naming_vault(&answered);
    assert_eq!(vault_state(&server), None, "{answered:?}");
}

#[test]
fn control_carrying_a_public_traits_state_loads_no_lazy_page() {
    let server = lazy_staff();
    let answered = finish(&server, EventRequest { traits: carried("Lobby", "idle"), ..lifecycle("Lobby") });
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(server.kernel().lazy_pending(), ["Late"]);
}

/// The `/staff` page opened with no seed: only its route names it.
fn open_staff_unseeded(server: &EmbeddedServer) {
    finish(server, EventRequest { event: "INIT".to_string(), client_id: Some("tab".to_string()), route: Some("/staff".to_string()), mount: Some(Vec::new()), ..Default::default() });
}

#[test]
fn a_visitors_route_to_a_restricted_page_mounts_none_of_its_traits() {
    let server = armed_vault();
    open_staff_unseeded(&server);
    assert!(!server.kernel().trait_mounted("Vault"), "a denied page mounts nothing");
}

#[test]
fn control_a_signed_in_viewers_route_to_the_page_mounts_its_traits() {
    let server = armed_vault();
    identity::sign_in_server(&server, "tab", "u1", json!({}));
    open_staff_unseeded(&server);
    assert!(server.kernel().trait_mounted("Vault"));
}

#[test]
fn a_visitors_refused_start_of_a_restricted_trait_leaves_no_mount_behind() {
    let server = armed_vault();
    let answered = finish(&server, EventRequest { event: "INIT".to_string(), target_trait: Some("Vault".to_string()), client_id: Some("tab".to_string()), ..Default::default() });
    assert_eq!(code(&answered).as_deref(), Some("not-client-sendable"), "{answered:?}");
    assert!(!server.kernel().trait_mounted("Vault"));
}

/// The `Safe` program with a public `Lobby` and these lazy stubs, as a kernel registers it.
fn safe_with(lazy_pages: Vec<serde_json::Value>) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Safe", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Rec", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "went", "type": "string", "default": "" }] },
            "traits": [
                init("Lobby", "lobby"),
                { "name": "Vault", "linkedEntity": "Rec",
                  "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }], "events": [{ "key": "OPEN_SAFE", "name": "Open the safe", "input": true }],
                      "transitions": [{ "from": "closed", "to": "open", "event": "OPEN_SAFE", "effects": [["set", "@entity.went", "opened"]] }] } }
            ],
            "pages": [{ "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "Lobby" }] }]
        }],
        "lazyPages": lazy_pages
    }))
    .expect("the fixture parses")
}

/// A stub page of `orbital` whose one trait is `trait_name`.
fn stub(orbital: &str, path: &str, trait_name: &str) -> serde_json::Value {
    json!({ "path": path, "name": path, "orbital": orbital, "orbRef": format!("lazy/{orbital}.orb"),
        "traits": [{ "name": trait_name, "dispatchMode": "persistedAwaited", "embeds": [] }] })
}

fn registration(lazy_pages: Vec<serde_json::Value>) -> Result<(), String> {
    EmbeddedServer::with_halves(safe_with(lazy_pages), orbital_core_runtime::config::ProgramHalves::Whole, orbital_core_runtime::config::HostScheduler::CallingThread, Some(std::sync::Arc::new(Unread))).map(|_| ()).map_err(|e| format!("{e:?}"))
}

#[test]
fn a_pending_trait_may_not_take_a_loaded_traits_name() {
    let refused = registration(vec![stub("Mid", "/mid", "Lobby")]).expect_err("`Lobby` is Shop's");
    assert!(refused.contains("already declared"), "{refused}");
    registration(vec![stub("Mid", "/mid", "Middle")]).expect("control: a name of its own");
}

#[test]
fn two_pending_orbitals_may_not_share_a_trait_name() {
    let refused = registration(vec![stub("Mid", "/mid", "Middle"), stub("Late", "/late", "Middle")]).expect_err("`Middle` twice");
    assert!(refused.contains("already declared"), "{refused}");
    registration(vec![stub("Mid", "/mid", "Middle"), stub("Mid", "/mid2", "Middle")]).expect("control: two pages of one orbital");
}

#[test]
fn control_a_pending_orbital_loads_over_its_own_stub() {
    let server = lazy_staff();
    server.kernel().ensure_orbital_loaded("Late").expect("its own names are no conflict");
    assert!(server.kernel().lazy_pending().is_empty());
}

/// `Safe` with the lazy `/staff` page, which lists `Vault`, declared `access`.
fn staffed(access: &str) -> OrbitalSchema {
    let mut page = stub("Late", "/staff", "Clerk");
    page["access"] = json!(access);
    page["places"] = json!(["Clerk", "Vault"]);
    safe_with(vec![page])
}

fn reregistered(access: &str) -> EmbeddedServer {
    let server = EmbeddedServer::with_halves(staffed("public"), orbital_core_runtime::config::ProgramHalves::Whole, orbital_core_runtime::config::HostScheduler::CallingThread, Some(std::sync::Arc::new(Unread))).unwrap();
    identity::enable(server.kernel(), &[]);
    crate::support::mount_session(&server, "Shop", "tab");
    server.kernel().reregister_schema(staffed(access)).expect("the program registers again");
    server
}

#[test]
fn a_reregistered_program_is_judged_by_its_new_lazy_page() {
    let server = reregistered("authenticated");
    let answered = open_safe(&server);
    assert_vault_refused(&server, answered);
    assert_eq!(server.kernel().lazy_pending(), ["Late"], "one stub, nothing loaded");
}

#[test]
fn control_a_program_reregistered_with_the_same_public_page_admits_the_visitor() {
    let server = reregistered("public");
    let answered = open_safe(&server);
    assert_eq!(code(&answered), None, "{answered:?}");
    assert_eq!(server.kernel().lazy_pending(), ["Late"]);
}
