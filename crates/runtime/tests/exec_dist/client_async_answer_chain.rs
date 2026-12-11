// G-CROSS-1073 (EXEC-ENDPOINT-3a): a `[client]` trait that a server trait drives, on a host with no browser for it (no
// route page places it), is run by the host. Its asynchronous answer must reach it and its next emit must reach the
// server trait that listens, as the same chain does when the trait is server-run.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use serde_json::json;

fn schema(worker_dispatch: &str, placed: bool) -> OrbitalSchema {
    let pages = if placed {
        json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Worker" }] }])
    } else {
        json!([])
    };
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Starter", "linkedEntity": "Job",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "sent" }],
                      "transitions": [{ "from": "idle", "to": "sent", "event": "GO", "effects": [["emit", "BUILD", {}]] }] },
                  "emits": [{ "event": "BUILD", "scope": "external" }] },
                { "name": "Worker", "linkedEntity": "Job", "dispatch": worker_dispatch,
                  "listens": [{ "event": "BUILD", "triggers": "PLAN", "source": { "kind": "trait", "trait": "Starter" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "planning" }, { "name": "planned" }],
                      "transitions": [
                          { "from": "idle", "to": "planning", "event": "PLAN", "effects": [["call-service", "svc", "plan", {}, { "emit": { "success": "PLANNED" } }]] },
                          { "from": "planning", "to": "planned", "event": "PLANNED", "effects": [["emit", "PROGRESS", {}]] }] },
                  "emits": [{ "event": "PROGRESS", "scope": "external" }] },
                { "name": "Listener", "linkedEntity": "Job",
                  "listens": [{ "event": "PROGRESS", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Worker" } }],
                  "stateMachine": { "states": [{ "name": "waiting", "isInitial": true }, { "name": "heard" }],
                      "transitions": [{ "from": "waiting", "to": "heard", "event": "HEARD" }] } }
            ],
            "pages": pages
        }]
    }))
    .unwrap()
}

fn states_after_chain(worker_dispatch: &str, placed: bool) -> std::collections::BTreeMap<String, String> {
    let server = EmbeddedServer::new(schema(worker_dispatch, placed)).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let go = EventRequest {
        event: "GO".to_string(),
        target_trait: Some("Starter".to_string()),
        client_id: Some("tab-a".to_string()),
        ..Default::default()
    };
    let mut progress = server.start("Main", go).unwrap();
    let mut states = std::collections::BTreeMap::new();
    for _ in 0..4 {
        match progress {
            ServerProgress::Done(response) => {
                collect(&mut states, &response);
                return states;
            }
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
    panic!("the chain never settled");
}

fn collect(into: &mut std::collections::BTreeMap<String, String>, response: &EventResponse) {
    into.extend(response.states.iter().map(|(k, v)| (k.clone(), v.clone())));
}

#[test]
fn control_a_server_trait_worker_answers_and_its_next_emit_reaches_the_server_listener() {
    let states = states_after_chain("server", false);
    assert_eq!(states.get("Worker").map(String::as_str), Some("planned"), "{states:?}");
    assert_eq!(states.get("Listener").map(String::as_str), Some("heard"), "{states:?}");
}

#[test]
fn a_client_worker_no_route_places_is_run_by_the_host_and_its_async_answer_and_next_emit_arrive() {
    let states = states_after_chain("client", false);
    assert_eq!(states.get("Worker").map(String::as_str), Some("planned"), "{states:?}");
    assert_eq!(states.get("Listener").map(String::as_str), Some("heard"), "{states:?}");
}
