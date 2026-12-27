// EXEC-DIST-9: a session trait's tick is that session's own process stepping as its viewer, never the program.

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use serde_json::json;
use std::sync::Arc;

/// What one beat of `Writer`, on `page`, created: the row anyone may create, and the row only the program may create.
fn written_by_a_beat(page: serde_json::Value, client: Option<&str>) -> (bool, bool) {
    let program = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [
            { "name": "Main",
              "entity": { "name": "Clock", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{
                  "name": "Writer", "linkedEntity": "Clock",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "INIT", "name": "INIT" }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                  },
                  "ticks": [{ "name": "beat", "interval": 10, "effects": [
                      ["persist", "create", "Mark", { "id": "m1" }],
                      ["persist", "create", "Note", { "id": "n1" }]
                  ] }]
              }],
              "pages": [page] },
            { "name": "Open",
              "entity": { "name": "Mark", "persistence": "persistent", "collection": "marks",
                  "create_policy": true, "fields": [{ "name": "id", "type": "string" }] },
              "traits": [] },
            { "name": "Store",
              "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                  "create_policy": ["=", "@user.program", true], "fields": [{ "name": "id", "type": "string" }] },
              "traits": [] }
        ]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let server = EmbeddedServer::with_source(program, cache.clone() as Arc<dyn EntitySource>, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    if let Some(client) = client {
        server.mount_client(client, "Main", vec!["Writer".to_string()]);
    }
    server.drive_due(0);
    let request = server.drive_due(10).requests.remove("Main").and_then(|mut ticks| ticks.pop()).expect("the kernel mints the due beat");
    let mut progress = server.start("Main", request).unwrap();
    loop {
        progress = match progress {
            ServerProgress::Done(_) => break,
            ServerProgress::Queued { .. } => server.next().expect("the queued beat runs").1.unwrap(),
            ServerProgress::Await { requests, .. } => panic!("the fixture asks the host for nothing: {} asks", requests.len()),
        };
    }
    while server.next().is_some() {}
    (cache.find("Mark", "m1").unwrap().is_some(), cache.find("Note", "n1").unwrap().is_some())
}

#[test]
fn a_session_traits_tick_cannot_create_a_program_only_row() {
    let written = written_by_a_beat(json!({ "name": "Home", "path": "/", "traits": [{ "ref": "Writer" }] }), Some("tab"));
    assert_eq!(written, (true, false), "(open row, program-only row)");
}

#[test]
fn control_a_program_wide_traits_tick_creates_a_program_only_row() {
    let written = written_by_a_beat(json!({ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }), None);
    assert_eq!(written, (true, true), "(open row, program-only row)");
}
