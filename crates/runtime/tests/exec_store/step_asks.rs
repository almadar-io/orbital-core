//! P-086 E3 measuring stick: one server request whose step reads five entities. Counts the host rounds (each a
//! suspension the step replays from) and the asks in each round.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::json;
use std::sync::Arc;

const ENTITIES: [&str; 5] = ["Alpha", "Beta", "Gamma", "Delta", "Omega"];

fn schema() -> OrbitalSchema {
    schema_with(ENTITIES.iter().map(|e| json!(["fetch", e, {}])).collect())
}

fn schema_with(fetches: Vec<serde_json::Value>) -> OrbitalSchema {
    schema_of(json!([{ "from": "idle", "to": "idle", "event": "OPEN", "effects": fetches }]))
}

fn schema_of(transitions: serde_json::Value) -> OrbitalSchema {
    let orbital = |name: &str, traits: serde_json::Value| {
        json!({
            "name": format!("{name}Orbital"),
            "entity": { "name": name, "persistence": "persistent", "collection": name.to_lowercase(),
                "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "label", "type": "string", "default": "r1" }] },
            "traits": traits
        })
    };
    let main = json!([{
        "name": "Page", "linkedEntity": "Alpha",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": transitions }
    }]);
    let mut orbitals = vec![orbital("Alpha", main)];
    orbitals.extend(ENTITIES[1..].iter().map(|e| orbital(e, json!([]))));
    from_json_value(&json!({ "name": "Asks", "typeContractVersion": 1, "orbitals": orbitals })).unwrap()
}

/// The asks of each host round, in order, for one `OPEN`.
fn rounds() -> Vec<Vec<String>> {
    rounds_of(schema())
}

fn rounds_of(schema: OrbitalSchema) -> Vec<Vec<String>> {
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "AlphaOrbital", "tab-a");
    let request = EventRequest {
        event: "OPEN".to_string(),
        target_trait: Some("Page".to_string()),
        client_id: Some("tab-a".to_string()),
        payload: Some(Value::Null),
        ..Default::default()
    };
    let mut rounds = Vec::new();
    let mut progress = server.start("AlphaOrbital", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(_) => return rounds,
            ServerProgress::Await { flight, requests } => {
                assert!(rounds.len() < 20, "the request does not settle: {rounds:?}");
                rounds.push(requests.iter().map(|p| kind(&p.request)).collect());
                let replies = requests
                    .into_iter()
                    .map(|p| {
                        let answer = match &p.request {
                            IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(vec![Arc::new(from_json_value(&json!({ "id": "r1", "label": "x" })).unwrap())])),
                            IoRequest::QueryRows { .. } => IoAnswer::QueryUnsupported("listed".into()),
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
                            other => panic!("an unexpected ask: {other:?}"),
                        };
                        IoReply { id: p.id, answer }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn kind(request: &IoRequest) -> String {
    match request {
        IoRequest::ListRows { entity_type, .. } => format!("list {entity_type}"),
        IoRequest::QueryRows { .. } => "query".to_string(),
        IoRequest::ReadRow { entity_type, .. } => format!("read {entity_type}"),
        _ => "other".to_string(),
    }
}

#[test]
#[ignore = "tool: P-086 E3 measuring stick: prints the host rounds of one five-entity step"]
fn p_086_a_step_reading_five_entities_counts_its_host_rounds() {
    let rounds = rounds();
    println!("P086 rounds={} asks={} {rounds:?}", rounds.len(), rounds.iter().map(Vec::len).sum::<usize>());
}

#[test]
fn exec_queue_8a_the_independent_fetches_of_one_step_are_asked_in_one_round() {
    let rounds = rounds();
    let lists: Vec<String> = ENTITIES.iter().map(|e| format!("list {e}")).collect();
    assert_eq!(rounds.last(), Some(&lists), "every fetch of the group in one round: {rounds:?}");
    assert_eq!(rounds.len(), 2, "the entity read, then the group: {rounds:?}");
}

#[test]
fn control_exec_queue_8a_a_fetch_reading_what_an_earlier_fetch_set_waits_for_its_answer() {
    let rounds = rounds_of(schema_with(vec![json!(["fetch", "Beta", {}]), json!(["fetch", "Gamma", { "id": "@entity.label" }])]));
    assert_eq!(&rounds[rounds.len() - 2..], &[vec!["list Beta".to_string()], vec!["read Gamma".to_string()]], "{rounds:?}");
}

#[test]
fn control_exec_queue_8a_an_effect_between_two_fetches_ends_the_group() {
    let rounds = rounds_of(schema_with(vec![json!(["fetch", "Beta", {}]), json!(["set", "@entity.label", "x"]), json!(["fetch", "Gamma", {}])]));
    assert_eq!(&rounds[rounds.len() - 2..], &[vec!["list Beta".to_string()], vec!["list Gamma".to_string()]], "{rounds:?}");
}
