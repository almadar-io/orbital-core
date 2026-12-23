// G-ORBITAL-CORE-261 (EXEC-DIST-7, EXEC-STEP-1b): a session's view record holds the frames of keyed rows that exist. A
// row's removal is taken by whichever seal of its session comes first; when another dispatch's seal takes it before the
// dropping dispatch seals its own step, that late seal must still not leave the row's frame in the record.

use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::FrameOp;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use serde_json::json;

const ROWS: usize = 8;

fn schema() -> OrbitalSchema {
    let source = json!({ "kind": "orbital", "orbital": "CallerOrbital", "trait": "Caller" });
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [
            {
                "name": "CallerOrbital",
                "entity": { "name": "Call", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Caller", "linkedEntity": "Call",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "SEND", { "key": "@payload.key", "n": "@payload.n" }]] },
                        { "from": "idle", "to": "idle", "event": "BACK", "effects": [["emit", "REPLY", { "key": "@payload.key" }]] }
                    ] }
                }]
            },
            {
                "name": "SlotOrbital",
                "entity": { "name": "Slot", "persistence": "runtime",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "val", "type": "number", "default": 0 }] },
                "traits": [{
                    "name": "PerKey", "linkedEntity": "Slot",
                    "listens": [
                        { "event": "SEND", "triggers": "SEND", "source": source.clone(), "key": "@payload.key" },
                        { "event": "REPLY", "triggers": "REPLY", "source": source, "key": "@payload.key" }
                    ],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }], "transitions": [
                        { "from": "idle", "to": "busy", "event": "SEND", "effects": [["set", "@entity.val", "@payload.n"]] },
                        { "from": "busy", "to": "idle", "event": "REPLY", "effects": [["set", "@entity.val", 0]] }
                    ] }
                }]
            }
        ]
    }))
    .unwrap()
}

fn request(event: &str, key: &str, client: Option<&str>) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some("Caller".to_string()),
        payload: Some(from_json_value(&json!({ "key": key, "n": 1 })).unwrap()),
        client_id: client.map(str::to_string),
        ..Default::default()
    }
}

fn send(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    match server.start("CallerOrbital", request).unwrap() {
        ServerProgress::Done(response) => response,
        _ => panic!("the dispatch needs no host ask"),
    }
}

/// The program's own step, sealed into its record: an unnamed host request is a visitor's, whose rows end with it.
fn program_send(server: &EmbeddedServer, event: &str, key: &str) {
    let payload: Value = from_json_value(&json!({ "key": key, "n": 1 })).unwrap();
    let outcomes = crate::support::door::run(&server.kernel().program_turn(), "Caller", None, event, payload).unwrap();
    let _ = server.kernel().program_turn().response_for(&outcomes, "Caller", event);
}

fn record_frames(server: &EmbeddedServer) -> u64 {
    let tables = value_to_json(&server.kernel().tables_fact());
    tables
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "viewRecordFrames")
        .unwrap_or_else(|| panic!("no viewRecordFrames table: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

fn held_row_frames(server: &EmbeddedServer) -> Vec<String> {
    let snapshot = server.kernel().program_turn().frames_since(0).expect("the program session keeps a record");
    snapshot
        .ops
        .iter()
        .filter_map(|op| match op {
            FrameOp::Put { frame, .. } if frame.starts_with("PerKey\u{1e}") => Some(frame.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_row_dropped_before_its_dispatch_seals_leaves_no_frame_in_the_program_record() {
    let server = EmbeddedServer::new(schema()).unwrap();
    for n in 0..ROWS {
        let key = format!("conn-{n}");
        program_send(&server, "GO", &key);
        let payload: Value = from_json_value(&json!({ "key": key.as_str() })).unwrap();
        let outcomes = crate::support::door::run(&server.kernel().program_turn(), "Caller", None, "BACK", payload).unwrap();
        assert!(server.kernel().program_turn().get_state("PerKey", Some(key.as_str())).is_none(), "control: the quiet row was dropped");
        // Another program-session dispatch seals first and takes the drop's removal.
        let _ = server.kernel().program_turn().response_for(&[], "", "");
        let _ = server.kernel().program_turn().response_for(&outcomes, "Caller", "BACK");
    }
    assert_eq!(held_row_frames(&server), Vec::<String>::new(), "the program record holds frames of dropped rows");
    assert!(record_frames(&server) < ROWS as u64, "viewRecordFrames grew with every ended row: {}", record_frames(&server));
}

#[test]
fn control_rows_sealed_by_their_own_dispatch_leave_no_frame_in_the_program_record() {
    let server = EmbeddedServer::new(schema()).unwrap();
    for n in 0..ROWS {
        let key = format!("conn-{n}");
        program_send(&server, "GO", &key);
        program_send(&server, "BACK", &key);
    }
    assert_eq!(held_row_frames(&server), Vec::<String>::new());
    assert!(record_frames(&server) < ROWS as u64, "{}", record_frames(&server));
}

#[test]
fn control_a_client_sent_a_keyed_rows_frame_receives_its_del_when_the_row_ends() {
    let server = EmbeddedServer::new(schema()).unwrap();
    crate::support::mount_session(&server, "CallerOrbital", "tab");
    let sent = send(&server, request("GO", "A", Some("tab")));
    let put = sent.frames.expect("the row's frame is sent").ops;
    assert!(
        put.iter().any(|op| match op {
            FrameOp::Put { frame, .. } => frame == "PerKey\u{1e}A",
            FrameOp::Set { frames } => frames.iter().any(|(frame, _)| frame == "PerKey\u{1e}A"),
            _ => false,
        }),
        "{put:?}"
    );
    let ended = send(&server, request("BACK", "A", Some("tab")));
    let delta = ended.frames.expect("the drop is reported");
    assert_eq!(delta.session.as_deref(), Some("tab"));
    assert!(
        delta.ops.iter().any(|op| matches!(op, FrameOp::Del { frame } if frame == "PerKey\u{1e}A")),
        "{:?}",
        delta.ops
    );
}
