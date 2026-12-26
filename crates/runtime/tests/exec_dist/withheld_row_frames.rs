//! A trait's single-row frame field holding a row its viewer may not read: the row is withheld, and the client still
//! folds the answer (EXEC-FETCH-4a, EXEC-DIST-7).

use crate::support::identity;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::FrameOp;
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_base::value::Value;
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::json;
use std::collections::HashSet;

fn send(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: empty_store(pending.request) }).collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn empty_store(request: IoRequest) -> IoAnswer {
    match request {
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(Vec::new())),
        other => panic!("the fixture asks for {other:?}"),
    }
}

const WITHHELD_TEXT: &str = "REFUSED-ROW-TEXT";

/// `Holder` sets `@entity.currentRow` to `first` on INIT and to `second` on SWITCH. The field lives in the trait's own
/// frame, or, `shared`, in the entity's shared one (an `@intrinsic` field of a shared entity stays the trait's).
fn current_row_schema(first: serde_json::Value, second: serde_json::Value, shared: bool) -> OrbitalSchema {
    let owner = json!(["=", ["object/get", "@entity", "ownerId"], "@user.id"]);
    let show = json!(["render-ui", "main", { "type": "data-grid", "entity": "@entity.currentRow" }]);
    let title = json!(["render-ui", "main", { "type": "typography", "content": "@entity.title" }]);
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Entry", "persistence": "persistent", "collection": "entries", "shared": shared,
                "read_policy": owner.clone(), "create_policy": owner.clone(), "update_policy": owner.clone(), "delete_policy": owner,
                "fields": [
                    { "name": "id", "type": "string" },
                    { "name": "ownerId", "type": "string" },
                    { "name": "title", "type": "string", "required": true },
                    { "name": "currentRow", "type": "relation", "relation": { "entity": "Entry" }, "intrinsic": !shared }
                ] },
            "traits": [{ "name": "Holder", "linkedEntity": "Entry",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                        ["set", "@entity.title", "first"], ["set", "@entity.currentRow", first], show.clone(), title.clone()] },
                    { "from": "idle", "to": "idle", "event": "SWITCH", "effects": [
                        ["set", "@entity.title", "second"], ["set", "@entity.currentRow", second], show, title] }
                ] } }]
        }]
    }))
    .unwrap()
}

fn readable_entry(id: &str, title: &str) -> serde_json::Value {
    json!({ "id": id, "ownerId": "u1", "title": title })
}

fn refused_entry() -> serde_json::Value {
    json!({ "id": "theirs", "ownerId": "bo", "title": WITHHELD_TEXT })
}

/// A server and a client of `current_row_schema`, both signed in as `u1`, the sign-in's answer folded.
fn current_row_pair(first: serde_json::Value, second: serde_json::Value) -> (EmbeddedServer, EmbeddedKernel) {
    pair_of(first, second, false)
}

fn pair_of(first: serde_json::Value, second: serde_json::Value, shared: bool) -> (EmbeddedServer, EmbeddedKernel) {
    let server = EmbeddedServer::new(current_row_schema(first.clone(), second.clone(), shared)).unwrap();
    server.set_stateful(true);
    identity::enable(server.kernel(), &[]);
    let client = EmbeddedKernel::new(current_row_schema(first, second, shared), "tab").unwrap();
    identity::enable(client.kernel(), &[]);
    let signed_in = identity::sign_in_server(&server, "tab", "u1", json!({}));
    client.apply_server_response(&signed_in, &HashSet::new()).unwrap();
    (server, client)
}

/// What the host sends the client for its mount of `Holder`.
fn mount_holder(server: &EmbeddedServer) -> EventResponse {
    let request = EventRequest {
        event: "INIT".to_string(),
        client_id: Some("tab".to_string()),
        mount: Some(vec![orbital_core_runtime::effects::MountSeed {
            r#trait: "Holder".to_string(),
            event: orbital_core_runtime::effects::LifecycleEvent::Init,
        }]),
        ..Default::default()
    };
    *send(server, request).client_view.expect("an answer carries what its caller is told")
}

fn switch_holder(server: &EmbeddedServer) -> EventResponse {
    let request = EventRequest {
        event: "SWITCH".to_string(),
        target_trait: Some("Holder".to_string()),
        client_id: Some("tab".to_string()),
        ..Default::default()
    };
    *send(server, request).client_view.expect("an answer carries what its caller is told")
}

fn client_holder(client: &EmbeddedKernel) -> serde_json::Value {
    orbital_core_base::json_value::value_to_json(&client.kernel().program_turn().snapshot_trait("Holder", None).entity)
}

fn fold(client: &EmbeddedKernel, answer: &EventResponse) {
    let applied = client.apply_server_response(answer, &HashSet::new()).expect("the client folds the answer");
    assert!(applied.resync.is_none(), "the delta applied, not held behind a gap: {:?}", answer.frames);
}

#[test]
fn a_refused_row_in_a_single_row_frame_field_leaves_the_page_and_reads_as_absent() {
    let (server, client) = current_row_pair(refused_entry(), refused_entry());
    let answer = mount_holder(&server);
    let frames = serde_json::to_string(&answer.frames).unwrap();
    assert!(!frames.contains(WITHHELD_TEXT), "{frames}");
    fold(&client, &answer);
    let held = client_holder(&client);
    assert_eq!(held["title"], json!("first"), "the rest of the frame arrived: {held}");
    assert_eq!(held.get("currentRow"), None, "{held}");
}

#[test]
fn a_set_of_a_refused_row_folds_and_the_client_drops_the_row_it_showed() {
    let (server, client) = current_row_pair(readable_entry("mine", "shown before"), refused_entry());
    fold(&client, &mount_holder(&server));
    assert_eq!(client_holder(&client)["currentRow"]["title"], json!("shown before"));
    let answer = switch_holder(&server);
    let frames = serde_json::to_string(&answer.frames).unwrap();
    assert!(!frames.contains(WITHHELD_TEXT), "{frames}");
    fold(&client, &answer);
    let held = client_holder(&client);
    assert_eq!(held["title"], json!("second"), "the rest of the frame arrived: {held}");
    assert_eq!(held.get("currentRow"), None, "the earlier row is still held: {held}");
}

#[test]
fn a_refused_row_in_a_shared_entitys_frame_is_withheld() {
    let (server, client) = pair_of(readable_entry("mine", "shown before"), refused_entry(), true);
    let mounted = mount_holder(&server);
    let frames = serde_json::to_string(&mounted.frames).unwrap();
    assert!(frames.contains("$shared::Entry") && frames.contains("shown before"), "control: the shared frame carries a readable row: {frames}");
    fold(&client, &mounted);
    let answer = switch_holder(&server);
    let frames = serde_json::to_string(&answer.frames).unwrap();
    assert!(frames.contains("$shared::Entry") && !frames.contains(WITHHELD_TEXT), "{frames}");
    fold(&client, &answer);
    let held = client_holder(&client);
    assert_eq!(held["title"], json!("second"), "the rest of the frame arrived: {held}");
    assert_eq!(held.get("currentRow"), None, "{held}");
}

#[test]
fn control_a_readable_row_in_a_single_row_frame_field_arrives_whole() {
    let (first, second) = (readable_entry("mine", "one"), readable_entry("also-mine", "two"));
    let (server, client) = current_row_pair(first.clone(), second.clone());
    fold(&client, &mount_holder(&server));
    assert_eq!(client_holder(&client)["currentRow"], first);
    fold(&client, &switch_holder(&server));
    assert_eq!(client_holder(&client)["currentRow"], second);
}

#[test]
fn control_a_null_in_a_required_frame_field_that_was_not_withheld_is_still_refused() {
    let row = readable_entry("mine", "one");
    let (server, client) = current_row_pair(row.clone(), row);
    let mounted = mount_holder(&server);
    assert_title_null_is_refused(&client, mounted.clone());
    fold(&client, &mounted);
    assert_title_null_is_refused(&client, switch_holder(&server));
}

fn assert_title_null_is_refused(client: &EmbeddedKernel, mut answer: EventResponse) {
    let mut nulled = 0;
    for op in &mut answer.frames.as_mut().expect("the mount writes a frame").ops {
        let fields: Vec<&mut orbital_core_base::value::ValueMap> = match op {
            FrameOp::Put { frame, fields } if frame == "Holder" => vec![fields],
            FrameOp::Set { frames } => frames.iter_mut().filter(|(frame, _)| frame.as_str() == "Holder").map(|(_, fields)| fields).collect(),
            _ => Vec::new(),
        };
        for fields in fields {
            if fields.contains_key("title") {
                fields.insert("title".into(), orbital_core_base::value::Value::Null);
                nulled += 1;
            }
        }
    }
    assert_eq!(nulled, 1, "control: the frame carried the required field: {:?}", answer.frames);
    let refusal = client.apply_server_response(&answer, &HashSet::new()).err().expect("the client refuses the answer");
    assert!(refusal.contains("server response refused"), "{refusal}");
    assert!(refusal.contains("does not fit its declaration: Entry.title is null"), "{refusal}");
}
