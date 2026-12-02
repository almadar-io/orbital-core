// G-CROSS-959: a client may send a server trait only the events the client side can produce (EXEC-DIST-8's
// browser-runnable steps: lifecycle events, events a pattern prop names, every event of a client-run trait and what
// their emits reach through `listens`) or a declared external input. Any other event, an internal server step such as
// a signer's, is refused before admission by `RuntimeKernel::refusal` on every server-role host. The native host's
// twin is `orbital-shell-rust` runtime `a_native_host_refuses_an_event_no_client_can_send`.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use serde_json::json;
use std::collections::BTreeMap;

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Reach", "typeContractVersion": 1,
        "inbound": ["pusher"],
        "orbitals": [{
            "name": "Bucket",
            "entity": { "name": "Obj", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "signed", "type": "string" },
                { "name": "refreshed", "type": "string" }, { "name": "uploaded", "type": "string" },
                { "name": "went", "type": "string" }, { "name": "pushed", "type": "string" }] },
            "traits": [
                { "name": "Form", "linkedEntity": "Obj", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["emit", "PICKED", {}]] }] } },
                { "name": "Uploader", "linkedEntity": "Obj",
                  "listens": [{ "event": "PICKED", "triggers": "UPLOAD", "source": { "kind": "trait", "trait": "Form" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                              ["render-ui", "main", { "type": "button", "label": "Refresh", "action": "REFRESH" }]] },
                          { "from": "idle", "to": "idle", "event": "REFRESH", "effects": [["set", "@entity.refreshed", "yes"]] },
                          { "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [["set", "@entity.uploaded", "yes"], ["emit", "SIGN_ASK", {}]] }] } },
                { "name": "Signer", "linkedEntity": "Obj",
                  "listens": [{ "event": "SIGN_ASK", "triggers": "SIGN", "source": { "kind": "trait", "trait": "Uploader" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN", "effects": [["set", "@entity.signed", "yes"]] }] } },
                { "name": "Agent", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "GO", "name": "Go", "input": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.went", "yes"]] }] } },
                { "name": "Hook", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "PUSH", "inbound": { "name": "pusher", "answers": "PUSH_ANSWERED" } }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "PUSH", "effects": [["set", "@entity.pushed", "yes"]] }] } }
            ]
        }]
    }))
    .expect("the fixture parses")
}

fn request(target: Option<&str>, event: &str) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: target.map(str::to_string),
        client_id: Some("tab-a".to_string()),
        ..Default::default()
    }
}

fn finish(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    match server.start_client("Bucket", request).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    }
}

fn code(response: &EventResponse) -> Option<String> {
    response.rejections.as_ref().and_then(|r| r.first()).map(|r| serde_json::to_value(r.code).unwrap().as_str().unwrap_or_default().to_string())
}

fn field(response: &EventResponse, trait_name: &str, name: &str) -> serde_json::Value {
    let mut frames = BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()[trait_name][name].clone()
}

#[test]
fn attack_an_internal_server_step_is_refused_before_admission() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let refused = finish(&server, request(Some("Signer"), "SIGN"));
    assert_eq!(refused.success, false, "{refused:?}");
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
    assert_ne!(field(&refused, "Signer", "signed"), json!("yes"), "nothing ran");
}

#[test]
fn control_the_programs_own_dispatch_of_an_internal_step_still_runs() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let ran = match server.start("Bucket", request(Some("Signer"), "SIGN")).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    };
    assert_eq!(code(&ran), None, "{ran:?}");
    assert_eq!(field(&ran, "Signer", "signed"), json!("yes"), "an in-program dispatch is the program's own step");
}

#[test]
fn attack_a_discovery_request_for_an_internal_step_is_refused() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let refused = finish(&server, request(None, "SIGN"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

#[test]
fn attack_an_inbound_only_event_is_refused_on_the_events_channel() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let refused = finish(&server, request(Some("Hook"), "PUSH"));
    assert_eq!(code(&refused).as_deref(), Some("inbound-only-event"), "EXEC-INBOUND-1 on every host: {refused:?}");
}

#[test]
fn control_an_event_a_rendered_control_names_is_admitted() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let admitted = finish(&server, request(Some("Uploader"), "REFRESH"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Uploader", "refreshed"), json!("yes"));
}

#[test]
fn control_an_event_a_client_trait_delivers_through_a_listen_is_admitted() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let admitted = finish(&server, request(Some("Uploader"), "UPLOAD"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Signer", "signed"), json!("yes"), "the internal step still runs in the host's own cascade");
}

#[test]
fn control_a_declared_external_input_is_admitted() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let admitted = finish(&server, request(Some("Agent"), "GO"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Agent", "went"), json!("yes"));
}

#[test]
fn control_a_mount_is_admitted() {
    let server = EmbeddedServer::new(schema()).unwrap();
    let mut mount = request(None, "INIT");
    mount.mount = Some(vec![from_json_value::<MountSeed>(&json!({ "trait": "Uploader", "event": "INIT" })).unwrap()]);
    let admitted = finish(&server, mount);
    assert_eq!(code(&admitted), None, "{admitted:?}");
}
