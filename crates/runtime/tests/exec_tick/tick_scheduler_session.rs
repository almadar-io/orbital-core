// G-CROSS-1142 (owner 2026-12-11): a tick no client asked for carries the sessions that mounted its trait, so what it emits
// reaches the listeners those sessions hold, as any step's emit does.

use orbital_core_base::bus_event::tick_event_key;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::effects::RunTick;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use serde_json::json;

fn entity(name: &str) -> serde_json::Value {
    json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] })
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [
            { "name": "Source", "entity": entity("Clock"),
              "traits": [{
                  "name": "Ticker", "linkedEntity": "Clock",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "PULSED", "name": "PULSED" }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "PULSED",
                          "effects": [["emit", "ACTED", {}]] }]
                  },
                  "ticks": [{ "name": "beat", "interval": 10, "effects": [["emit", "PULSED", {}]] }],
                  "emits": [{ "event": "PULSED" }, { "event": "ACTED", "scope": "external" }]
              }],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Ticker" }] }] },
            { "name": "View", "entity": entity("Frame"),
              "traits": [{
                  "name": "Stage", "linkedEntity": "Frame",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
                      "events": [{ "key": "ACTED", "name": "ACTED" }],
                      "transitions": [{ "from": "idle", "to": "seen", "event": "ACTED" }]
                  },
                  "listens": [{ "event": "ACTED", "triggers": "ACTED", "source": { "kind": "orbital", "orbital": "Source", "trait": "Ticker" } }]
              }],
              "pages": [{ "name": "Show", "path": "/show", "traits": [{ "ref": "Stage" }] }] }
        ]
    }))
    .unwrap()
}

fn fire(server: &EmbeddedServer) {
    let request = EventRequest {
        event: tick_event_key("beat"),
        run_tick: Some(RunTick { trait_name: "Ticker".to_string(), tick: "beat".to_string() }),
        target_trait: Some("Ticker".to_string()),
        ..Default::default()
    };
    match server.start("Source", request).unwrap() {
        ServerProgress::Done(_) => {}
        _ => panic!("the fixture asks the host for nothing"),
    }
}

fn stage_in(server: &EmbeddedServer, session: Option<&str>) -> String {
    server.kernel().host_turn(session).snapshot_trait("Stage", None).state
}

#[test]
fn a_self_emit_chained_from_a_tick_no_client_asked_for_reaches_the_listener_of_the_session_that_mounted_the_trait() {
    let server = EmbeddedServer::new(schema()).unwrap();
    server.mount_client("tab", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(stage_in(&server, Some("tab")), "seen", "the mounting session's Stage heard ACTED");
}

#[test]
fn control_the_program_sessions_instance_is_not_the_one_that_hears_it() {
    let server = EmbeddedServer::new(schema()).unwrap();
    server.mount_client("tab", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(stage_in(&server, None), "", "the program session holds no instance of a page trait, so none heard it (EXEC-ENDPOINT-3)");
}

#[test]
fn control_a_session_that_never_mounted_the_trait_hears_nothing() {
    let server = EmbeddedServer::new(schema()).unwrap();
    server.mount_client("tab", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(stage_in(&server, Some("other")), "", "a session that never mounted the trait holds no instance, so none heard it (EXEC-ENDPOINT-3)");
}
