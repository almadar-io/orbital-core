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
        "messages": { "en": { "App:hello": "Hello" }, "sl": { "App:hello": "Zdravo" } },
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
                            { "from": "idle", "to": "idle", "event": "RESTORE", "effects": [
                                ["locale/set", "@payload.code", { "emit": { "success": "SET_OK", "failure": "SET_FAIL" }, "ifUnbound": true }]] },
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [["set", "@entity.seen", "@locale"]] }
                        ] } },
                { "name": "Shower", "linkedEntity": "Pick",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                                ["render-ui", "main", { "type": "typography", "content": ["str/concat", ["i18n/t", "App:hello"], " ", ["time/format-locale", "2026-12-03", "date"]] }]] }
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
        Rig { server: EmbeddedServer::new(schema()).unwrap() }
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

#[test]
fn a_restore_binds_only_a_session_that_has_no_locale_yet() {
    let rig = Rig::new();
    rig.respond("RESTORE", "tab-a", json!({ "code": "sl" }));
    assert_eq!(rig.locale("tab-a"), json!("sl"), "an unbound session takes the restored locale");
    rig.respond("SET", "tab-b", json!({ "code": "sl" }));
    rig.respond("RESTORE", "tab-b", json!({ "code": "en" }));
    assert_eq!(rig.locale("tab-b"), json!("sl"), "a restore never undoes a session's own pick");
}

#[test]
fn a_client_dispatch_after_the_mirror_reads_the_bound_locale() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(schema(), "tab-a").unwrap();
    let before = client.dispatch("Picker", None, "READ", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&before).unwrap().contains(r#""seen":"en""#), "control: an unbound client reads the first declared locale");
    client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "sl" })), &HashSet::new()).unwrap();
    let after = client.dispatch("Picker", None, "READ", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&after).unwrap().contains(r#""seen":"sl""#), "a client-side step paints in the mirrored locale");
}

#[test]
fn a_locale_bound_after_a_trait_painted_repaints_it_in_that_locale() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(schema(), "tab-a").unwrap();
    let painted = client.dispatch("Shower", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&painted).unwrap().contains("Hello"), "control: painted before any binding, in the first declared locale");
    let read = client.apply_server_response(&rig.respond("READ", "tab-a", json!({})), &HashSet::new()).unwrap();
    assert!(!serde_json::to_string(&read).unwrap().contains("Zdravo"), "control: an answer that binds nothing repaints nothing in another locale");
    let bound = client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "sl" })), &HashSet::new()).unwrap();
    assert!(serde_json::to_string(&bound).unwrap().contains("Zdravo 3. 12. 2026"), "the answer that binds `sl` repaints the open trait in it, text and dates alike");
}

#[test]
fn a_kept_locale_seeded_before_the_first_paint_paints_it_and_the_server_frame_replaces_it() {
    let rig = Rig::new();
    let client = EmbeddedKernel::new(schema(), "tab-a").unwrap();
    assert!(!client.seed_cached_locale("de"), "control: an undeclared kept locale is refused");
    assert!(client.seed_cached_locale("sl"));
    let painted = client.dispatch("Shower", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    assert!(serde_json::to_string(&painted).unwrap().contains("Zdravo 3. 12. 2026"), "the first paint is in the kept locale");
    client.apply_server_response(&rig.respond("SET", "tab-a", json!({ "code": "en" })), &HashSet::new()).unwrap();
    assert_eq!(client.kernel().session_locale().as_deref(), Some("en"), "the server's bound locale replaces the kept one");
    assert!(!client.seed_cached_locale("sl"), "control: once a server frame set the locale, a kept one is not taken");
}
