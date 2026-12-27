// The server role stamps each emitted event with its emitter's identity (orbital, the ids the schema
// carries, the emit contract's id), so a client matches `listens` sources the way the JS host's stamp lets it.
// JS twin: `stampEmitSource` (`almadar-runtime/src/events/emit-stamp.ts`).

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use {orbital_core_runtime::effects::response::{EventRequest, EventResponse}, orbital_core_base::schema::types::OrbitalSchema};
use serde_json::json;

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "id": "orb_A", "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "id": "trt_A", "name": "Emitter", "linkedEntity": "Item",
                "emits": [{ "event": "PING", "eventId": "evt_PING" }, { "event": "PONG" }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO",
                        "effects": [["emit", "PING", {}], ["emit", "PONG", {}]] }]
                }
            }]
        }]
    }))
    .unwrap()
}

fn go() -> EventResponse {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let request = EventRequest {
        event: "GO".to_string(),
        target_trait: Some("Emitter".to_string()),
        ..Default::default()
    };
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| orbital_core_runtime::resumable::IoReply {
                        id: p.id,
                        answer: orbital_core_runtime::resumable::IoAnswer::Row(Err(
                            "no row".into()
                        )),
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

#[test]
fn an_emit_carries_its_emitters_orbital_and_ids() {
    let response = go();
    let source = response.emitted_events[0].source.as_ref().unwrap();
    assert_eq!(source.r#trait.as_deref(), Some("Emitter"));
    assert_eq!(source.orbital.as_deref(), Some("Main"));
    assert_eq!(source.orbital_id.as_deref(), Some("orb_A"));
    assert_eq!(source.trait_id.as_deref(), Some("trt_A"));
}

#[test]
fn an_emit_carries_the_id_of_its_contract_only_when_it_declares_one() {
    let response = go();
    assert_eq!(
        response.emitted_events[0]
            .source
            .as_ref()
            .unwrap()
            .event_id
            .as_deref(),
        Some("evt_PING")
    );
    assert_eq!(
        response.emitted_events[1].source.as_ref().unwrap().event_id,
        None
    );
}


/// A host reads its caller's view and the dispatch's stream after every answer: a page's word (EXEC-DIST-9) has its own, never
/// those of the dispatch before it, which may be another client's.
#[test]
fn a_pages_word_is_answered_with_its_callers_view_and_an_empty_stream() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let mut progress: serde_json::Value = from_json_str(&server.start_json("Main", &json!({ "event": "GO", "targetTrait": "Emitter" }).to_string()).unwrap()).unwrap();
    while progress["status"] == "await" {
        let replies: Vec<serde_json::Value> = progress["requests"].as_array().unwrap().iter().map(|request| json!({
            "id": request["id"], "answer": { "kind": "row", "result": { "error": "no row" } }
        })).collect();
        progress = from_json_str(&server.resume_json(progress["flight"].as_u64().unwrap(), &serde_json::to_string(&replies).unwrap()).unwrap()).unwrap();
    }
    assert_ne!(server.dispatch_stream_json().unwrap(), "[]", "the dispatch before it left a stream");
    let heard: serde_json::Value = from_json_str(&server.start_client_json("Main", &json!({ "event": "", "clientId": "tab-a", "sight": "hidden" }).to_string()).unwrap()).unwrap();
    assert_eq!(heard["status"], "done", "{heard}");
    assert_eq!(heard["response"]["clientView"]["success"], true, "{heard}");
    assert_eq!(server.dispatch_stream_json().unwrap(), "[]");
}

#[test]
fn the_embedded_stream_preserves_effect_order_and_does_not_replay_the_previous_dispatch() {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] = json!([
        ["emit", "PING", {}], ["navigate", "/next"], ["emit", "PONG", {}]
    ]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    let mut progress: serde_json::Value = from_json_str(&server.start_json("Main", &json!({ "event": "GO", "targetTrait": "Emitter" }).to_string()).unwrap()).unwrap();
    while progress["status"] == "await" {
        let replies: Vec<serde_json::Value> = progress["requests"].as_array().unwrap().iter().map(|request| json!({
            "id": request["id"], "answer": { "kind": "row", "result": { "error": "no row" } }
        })).collect();
        progress = from_json_str(&server.resume_json(progress["flight"].as_u64().unwrap(), &serde_json::to_string(&replies).unwrap()).unwrap()).unwrap();
    }
    let items: serde_json::Value = from_json_str(&server.dispatch_stream_json().unwrap()).unwrap();
    let types: Vec<&str> = items.as_array().unwrap().iter().map(|item| item["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["event", "effect", "event"], "the response crosses once, in the dispatch's own answer: the stream carries no complete");
    assert_eq!(items[0]["data"]["event"], "PING");
    assert_eq!(items[1]["data"], json!(["navigate", "/next"]));
    assert_eq!(items[2]["data"]["event"], "PONG");
    server.start_json("Main", &json!({ "event": "MISSING", "traits": [] }).to_string()).unwrap();
    let control: serde_json::Value = from_json_str(&server.dispatch_stream_json().unwrap()).unwrap();
    assert!(control.as_array().unwrap().is_empty(), "control: a dispatch with no emit or client effect leaves no stream item and clones no response: {control}");
}

#[test]
fn substrate_completion_export_uses_the_native_result_and_failure_envelopes() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let fired = |site: &serde_json::Value, op: &str, args: serde_json::Value, outcome: serde_json::Value| -> serde_json::Value {
        let completion = json!({ "kind": "substrate", "site": site, "key": "job", "op": op, "args": args, "outcome": outcome });
        let made: serde_json::Value = from_json_str(&server.completion_request_json(&completion.to_string()).unwrap()).unwrap();
        if made.is_null() { made } else { json!({ "event": made["request"]["event"], "payload": made["request"]["payload"] }) }
    };
    let site = json!({ "orbital": "O", "trait": "Worker", "followOn": true, "emit": { "success": "DONE", "failure": "FAILED" } });
    let response = json!({ "success": true, "transitioned": true, "states": {}, "emittedEvents": [{ "event": "SAID", "payload": { "n": 1 } }] });
    let request = json!(["O.Worker.GO", {}, { "orbital": "O", "event": "GO", "viewer": null }]);
    let success = fired(&site, "program/dispatch", request.clone(), json!({ "ok": response }));
    assert_eq!(success["payload"]["value"], json!({ "ok": true, "emitted": [{ "event": "SAID", "payload": { "n": 1 } }] }), "a deferred event request answers the dispatch outcome, as in place: {success}");
    let wire = json!(["O.Worker.GO", {}, { "orbital": "O", "event": "GO", "wire": true }]);
    let raw = fired(&site, "program/dispatch", wire, json!({ "ok": response }));
    assert_eq!(raw["payload"]["value"]["transitioned"], json!(true), "control: a wire request answers the whole response: {raw}");
    let failure = fired(&site, "program/dispatch", request, json!({ "error": { "message": "missing", "errors": [{ "code": "NOT_FOUND", "status": 404 }] } }));
    assert_eq!((&failure["event"], &failure["payload"]["error"], &failure["payload"]["key"]), (&json!("FAILED"), &json!("missing"), &json!("job")), "{failure}");
    assert_eq!((failure["payload"]["errors"][0]["code"].as_str(), failure["payload"]["errors"][0]["status"].as_f64()), (Some("NOT_FOUND"), Some(404.0)), "{failure}");
    let read = fired(&site, "program/read", json!(["x"]), json!({ "ok": { "answer": 42 } }));
    assert_eq!((&read["event"], read["payload"]["value"]["answer"].as_f64(), &read["payload"]["key"]), (&json!("DONE"), Some(42.0), &json!("job")), "control: another op answers what the host answered: {read}");
    let inert_site = json!({ "orbital": "O", "trait": "Worker", "followOn": true, "emit": {} });
    assert!(fired(&inert_site, "program/read", json!([]), json!({ "ok": 1 })).is_null());
}

#[test]
fn every_emit_of_a_client_dispatch_carries_its_emitters_orbital() {
    use orbital_core_runtime::embed::EmbeddedKernel;
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["dispatch"] = json!("client");
    let kernel = EmbeddedKernel::new(from_json_value(&program).unwrap(), "c", crate::support::SCHEDULER).unwrap();
    let wire = kernel
        .dispatch("Emitter", None, "GO", orbital_core_base::value::Value::Null)
        .unwrap();
    assert_eq!(wire.response.emitted_events.len(), 2);
    for emitted in &wire.response.emitted_events {
        let source = emitted.source.as_ref().unwrap();
        assert_eq!(source.r#trait.as_deref(), Some("Emitter"), "{emitted:?}");
        assert_eq!(source.orbital.as_deref(), Some("Main"), "{emitted:?}");
        assert_eq!(source.orbital_id.as_deref(), Some("orb_A"), "{emitted:?}");
    }
}

#[test]
fn control_a_browser_dispatch_of_a_server_emitter_emits_nothing_itself_and_posts_the_step() {
    use orbital_core_runtime::embed::EmbeddedKernel;
    let kernel = EmbeddedKernel::new(schema(), "c", crate::support::SCHEDULER).unwrap();
    let wire = kernel
        .dispatch("Emitter", None, "GO", orbital_core_base::value::Value::Null)
        .unwrap();
    assert!(wire.response.emitted_events.is_empty(), "{:?}", wire.response.emitted_events);
    assert_eq!(wire.server_legs.len(), 1);
}

#[test]
fn every_stream_item_emit_of_a_server_dispatch_carries_its_emitters_orbital() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server
        .start_json("Main", &json!({ "event": "GO", "targetTrait": "Emitter" }).to_string())
        .unwrap();
    let items: serde_json::Value = from_json_str(&server.dispatch_stream_json().unwrap()).unwrap();
    let events: Vec<&serde_json::Value> = items
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "event")
        .collect();
    assert_eq!(events.len(), 2, "{items}");
    for item in events {
        assert_eq!(item["data"]["source"]["orbital"], "Main", "{item}");
        assert_eq!(item["data"]["source"]["trait"], "Emitter", "{item}");
    }
}

#[test]
fn exec_eval_11_a_response_bound_for_javascript_refuses_an_int_beyond_2_53() {
    let respond = |digits: &str| {
        let mut schema = serde_json::to_value(schema()).unwrap();
        schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] =
            json!([["emit", "PING", { "n": ["str/to-int", digits] }]]);
        let schema: OrbitalSchema = from_json_value(&schema).unwrap();
        let request = json!({ "event": "GO", "targetTrait": "Emitter" }).to_string();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap().start_json("Main", &request)
    };
    let refused = respond("9007199254740993").unwrap_err();
    assert!(refused.message.contains("n is the int 9007199254740993, beyond 2^53"), "{refused}");
    assert!(respond("9007199254740992").unwrap().contains("9007199254740992"), "control: 2^53 crosses");
}

#[test]
fn a_program_with_a_renamed_orbital_stamps_the_new_name() {
    let mut renamed = serde_json::to_value(schema()).unwrap();
    renamed["orbitals"][0]["name"] = json!("Renamed");
    let server = EmbeddedServer::new(from_json_value(&renamed).unwrap(), crate::support::SCHEDULER).unwrap();
    let request = EventRequest { event: "GO".to_string(), target_trait: Some("Emitter".to_string()), ..Default::default() };
    let ServerProgress::Done(response) = server.start("Renamed", request).unwrap() else { panic!("expected a finished run") };
    let source = response.emitted_events[0].source.as_ref().unwrap();
    assert_eq!(source.orbital.as_deref(), Some("Renamed"));
    assert_eq!(go().emitted_events[0].source.as_ref().unwrap().orbital.as_deref(), Some("Main"));
}
