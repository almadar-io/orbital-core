// G-CROSS-941: `locale/set` binds one of the program's declared locales to the session, `@locale` reads it ahead of the
// request's locale, the server owns the binding and the client mirrors it from the frame that carries it.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "locales": ["en", "sl"],
        "typeContractVersion": 1, "orbitals": [
            { "name": "Main",
              "entity": { "name": "Pick", "persistence": "runtime",
                  "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
              "traits": [
                { "name": "Picker", "linkedEntity": "Pick",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SET", "effects": [
                                ["locale/set", "@payload.code", { "emit": { "success": "SET_OK", "failure": "SET_FAIL" } }]] },
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [["set", "@entity.seen", "@locale"]] }
                        ] } },
                { "name": "Sink", "linkedEntity": "Pick",
                    "listens": [
                        { "event": "SET_OK", "triggers": "GOT_OK", "source": { "kind": "trait", "trait": "Picker" } },
                        { "event": "SET_FAIL", "triggers": "GOT_FAIL", "source": { "kind": "trait", "trait": "Picker" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GOT_OK", "effects": [["set", "@entity.seen", "@payload.locale"]] },
                            { "from": "idle", "to": "idle", "event": "GOT_FAIL", "effects": [["set", "@entity.seen", "@payload.kind"]] }
                        ] } }] }
        ]
    }))
    .unwrap()
}

fn request(event: &str, client: &str, payload: serde_json::Value, locale: Option<&str>) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some("Picker".to_string()),
        client_id: Some(client.to_string()),
        payload: Some(from_json_value(&payload).unwrap()),
        locale: locale.map(str::to_string),
        ..Default::default()
    }
}

fn finish(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    match server.start("Main", request).unwrap() {
        ServerProgress::Done(response) => response,
        _ => panic!("a locale binding asks the host nothing"),
    }
}

fn frames(response: &EventResponse) -> serde_json::Value {
    let mut frames = BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()
}

struct Rig {
    server: EmbeddedServer,
}

impl Rig {
    fn new() -> Rig {
        let server = EmbeddedServer::new(schema()).unwrap();
        // A session is set up by a mount before any other request (G-CROSS-706).
        for client in ["tab-a", "tab-b"] {
            let mount = EventRequest { event: "$MOUNT".to_string(), client_id: Some(client.to_string()), mount: Some(Vec::new()), ..Default::default() };
            let _ = server.start("Main", mount).unwrap();
        }
        Rig { server }
    }
    fn respond(&self, event: &str, client: &str, payload: serde_json::Value) -> EventResponse {
        finish(&self.server, request(event, client, payload, Some("en")))
    }
    fn outcome(&self, code: &str, client: &str) -> serde_json::Value {
        frames(&self.respond("SET", client, json!({ "code": code })))["Sink"]["seen"].clone()
    }
    fn locale(&self, client: &str) -> serde_json::Value {
        frames(&self.respond("READ", client, json!({})))["Picker"]["seen"].clone()
    }
}

#[test]
fn locale_set_binds_a_declared_locale_ahead_of_the_requests() {
    let rig = Rig::new();
    assert_eq!(rig.locale("tab-a"), json!("en"), "control: an unbound session reads the request's locale");
    assert_eq!(rig.outcome("sl", "tab-a"), json!("sl"));
    assert_eq!(rig.locale("tab-a"), json!("sl"), "the bound locale wins over the request's `en`");
}

#[test]
fn locale_set_refuses_an_undeclared_locale_and_binds_nothing() {
    let rig = Rig::new();
    assert_eq!(rig.outcome("de", "tab-a"), json!("undeclared-locale"));
    assert_eq!(rig.locale("tab-a"), json!("en"));
}

#[test]
fn two_sessions_hold_their_own_locale() {
    let rig = Rig::new();
    rig.outcome("sl", "tab-a");
    assert_eq!(rig.locale("tab-b"), json!("en"), "another session is untouched");
}

#[test]
fn the_frame_delta_carries_a_changed_locale_and_the_client_mirrors_it() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(schema(), "tab-a").unwrap();
    assert_eq!(client.kernel().session_locale(), None);
    let set = rig.respond("SET", "tab-a", json!({ "code": "sl" }));
    let carried = set.frames.as_ref().and_then(|d| d.locale.clone()).expect("the delta that bound the locale carries it");
    assert_eq!(carried.code.as_deref(), Some("sl"));
    let read = rig.respond("READ", "tab-a", json!({}));
    assert!(read.frames.as_ref().is_some_and(|d| d.locale.is_none()), "an unchanged locale is not resent");
    client.apply_server_response(&set, &HashSet::new()).unwrap();
    assert_eq!(client.kernel().session_locale().as_deref(), Some("sl"));
    assert_eq!(client.kernel().effective_locale().as_deref(), Some("sl"), "the client renders in the bound locale");
}
