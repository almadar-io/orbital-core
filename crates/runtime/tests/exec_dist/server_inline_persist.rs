// A `persist update` run by one trait leaves the page's other traits where they were (EXEC-STEP-5, EXEC-DIST-7): no sibling
// on the written entity re-runs INIT or leaves its state, and a write on another entity touches nothing here (G-CROSS-905).

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use orbital_core_base::schema::types::OrbitalSchema;
use serde_json::{json, Value as Json};

const CLIENT: &str = "tab-1";

fn loader(name: &str, entity: &str) -> Json {
    json!({ "name": name, "linkedEntity": entity,
        "stateMachine": { "states": [{ "name": "loading", "isInitial": true }, { "name": "loaded" }],
            "transitions": [{ "from": "loading", "to": "loaded", "event": "INIT" }] } })
}

fn writer(name: &str, entity: &str) -> Json {
    json!({ "name": name, "linkedEntity": entity,
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE",
                "effects": [["persist", "update", entity, { "id": "r1", "title": "edited" }]] }] } })
}

fn entity(name: &str) -> Json {
    let waiver = "test fixture: access is not under test";
    json!({ "name": name, "persistence": "persistent", "collection": name.to_lowercase(),
        "access_waivers": { "read": waiver, "create": waiver, "update": waiver, "delete": waiver },
        "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] })
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "TaskPage", "entity": entity("Task"),
              "traits": [loader("Detail", "Task"), loader("Comments", "Task"), writer("Writer", "Task")] },
            { "name": "NotePage", "entity": entity("Note"), "traits": [writer("NoteWriter", "Note")] }
        ]
    }))
    .unwrap()
}

fn drive(server: &EmbeddedServer, orbital: &str, request: EventRequest) -> EventResponse {
    let mut progress = server.start(orbital, request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| IoReply {
                        id: pending.id,
                        answer: match pending.request {
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(from_json_value(&json!({ "id": "r1", "title": "stored" })).unwrap())),
                            IoRequest::WriteRow { data, .. } => IoAnswer::Row(Ok(data)),
                            other => panic!("the fixture asks for {other:?}"),
                        },
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

/// The state the tab's session holds: a mount runs in its session (EXEC-DIST-7).
fn tab_state(server: &EmbeddedServer, trait_name: &str) -> String {
    server.kernel().host_turn(Some(CLIENT)).held_states(&[trait_name.to_string()], None).remove(trait_name).unwrap_or_default()
}

fn mounted() -> EmbeddedServer {
    let server = EmbeddedServer::new(schema()).unwrap();
    crate::support::mount_session(&server, "TaskPage", CLIENT);
    let mount = EventRequest {
        event: "INIT".to_string(),
        client_id: Some(CLIENT.to_string()),
        mount: Some(
            ["Detail", "Comments"]
                .into_iter()
                .map(|name| MountSeed { r#trait: name.to_string(), event: LifecycleEvent::Init })
                .collect(),
        ),
        ..Default::default()
    };
    drive(&server, "TaskPage", mount);
    assert_eq!(tab_state(&server, "Detail"), "loaded", "the mount loads Detail");
    assert_eq!(tab_state(&server, "Comments"), "loaded", "the mount loads Comments");
    server
}

fn save(server: &EmbeddedServer, orbital: &str, trait_name: &str) -> EventResponse {
    let request = EventRequest {
        event: "SAVE".to_string(),
        client_id: Some(CLIENT.to_string()),
        target_trait: Some(trait_name.to_string()),
        ..Default::default()
    };
    drive(server, orbital, request)
}

fn init_hops(response: &EventResponse) -> Vec<String> {
    response
        .transitions
        .iter()
        .flatten()
        .filter(|hop| hop.event.as_deref() == Some("INIT"))
        .map(|hop| hop.trait_name.clone())
        .collect()
}

#[test]
fn a_persist_update_leaves_the_sibling_traits_loaded() {
    let server = mounted();
    let response = save(&server, "TaskPage", "Writer");
    assert!(response.success, "{:?}", response.error);
    assert_eq!(response.states.get("Detail").map(String::as_str), Some("loaded"));
    assert_eq!(response.states.get("Comments").map(String::as_str), Some("loaded"));
    assert_eq!(tab_state(&server, "Detail"), "loaded");
    assert_eq!(tab_state(&server, "Comments"), "loaded");
}

#[test]
fn a_persist_update_runs_no_init_on_the_siblings() {
    let server = mounted();
    let response = save(&server, "TaskPage", "Writer");
    assert_eq!(init_hops(&response), Vec::<String>::new(), "{:?}", response.transitions);
    let hops: Vec<&str> = response.transitions.iter().flatten().map(|hop| hop.trait_name.as_str()).collect();
    assert_eq!(hops, ["Writer"], "only the writer stepped");
}

#[test]
fn control_a_write_on_another_entity_touches_neither_sibling() {
    let server = mounted();
    let response = save(&server, "NotePage", "NoteWriter");
    assert!(response.success, "{:?}", response.error);
    assert!(init_hops(&response).is_empty(), "{:?}", response.transitions);
    assert_eq!(tab_state(&server, "Detail"), "loaded");
    assert_eq!(tab_state(&server, "Comments"), "loaded");
}

#[test]
fn a_persist_update_reaches_the_siblings_through_the_frame_delta() {
    let server = mounted();
    let response = save(&server, "TaskPage", "Writer");
    let delta = serde_json::to_string(&response.frames).unwrap();
    assert!(delta.contains("\"edited\""), "the frame delta carries the written title: {delta}");
    assert_eq!(tab_state(&server, "Detail"), "loaded");
}
