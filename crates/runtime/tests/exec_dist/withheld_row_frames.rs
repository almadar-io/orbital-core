//! A trait's single-row frame field holding a row its viewer may not read: the row is withheld, and the client still
//! folds the answer (EXEC-FETCH-4a, EXEC-DIST-7).

use crate::support::identity;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::FrameOp;
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;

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

// G-ORBITAL-CORE-658: the mirrored identity row obeys its own `@read`.
const OWN_ROW_TEXT: &str = "WITHHELD-OWN-ROW";

/// What the sign-in of `u1` puts in the client's frames, the identity entity's `@read` being `read`.
fn identity_frames_under(read: bool) -> String {
    let mut program = serde_json::to_value(identity::program(&["note"])).unwrap();
    program["orbitals"][0]["entity"]["read_policy"] = json!(read);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap()).unwrap();
    server.set_stateful(true);
    let signed_in = identity::sign_in_server(&server, "tab", "u1", json!({ "note": OWN_ROW_TEXT }));
    let told = signed_in.client_view.as_deref().unwrap_or(&signed_in);
    serde_json::to_string(&told.frames).unwrap()
}

#[test]
fn g_orbital_core_658_an_identity_row_its_read_refuses_is_not_sent() {
    let frames = identity_frames_under(false);
    assert!(!frames.contains(OWN_ROW_TEXT), "{frames}");
}

#[test]
fn control_g_orbital_core_658_a_readable_identity_row_is_sent() {
    let frames = identity_frames_under(true);
    assert!(frames.contains(OWN_ROW_TEXT), "{frames}");
}

// G-ORBITAL-CORE-579 and 545 share this live door.
/// `Feed` emits `SENT` to other clients; the client trait `Watcher` on `/` hears it.
fn live_schema(entities: (serde_json::Value, Vec<serde_json::Value>), payload: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main", "entity": entities.0, "auxiliaryEntities": entities.1,
            "traits": [
                { "name": "Feed", "linkedEntity": "Row", "emits": [{ "event": "SENT", "scope": "external", "payloadSchema": payload }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                { "name": "Watcher", "linkedEntity": "Row", "dispatch": "client",
                  "listens": [{ "event": "SENT", "triggers": "SENT", "source": { "kind": "trait", "trait": "Feed" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SENT", "effects": [] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Watcher" }] }]
        }]
    }))
    .unwrap()
}

/// What `tab`, signed in as `viewer`, receives of a peer's `SENT` carrying `payload`.
fn pushed_to(server: &EmbeddedServer, viewer: &str, payload: serde_json::Value) -> Result<Option<String>, String> {
    identity::enable(server.kernel(), &[]);
    identity::sign_in_server(server, "tab", viewer, json!({}));
    let mount = EventRequest {
        event: "INIT".to_string(),
        client_id: Some("tab".to_string()),
        mount: Some(vec![orbital_core_runtime::effects::MountSeed {
            r#trait: "Watcher".to_string(),
            event: orbital_core_runtime::effects::LifecycleEvent::Init,
        }]),
        ..Default::default()
    };
    send(server, mount);
    let item = json!({ "event": "SENT", "payload": payload, "source": { "orbital": "Main", "trait": "Feed" } });
    server.live_item_for_client(&item.to_string(), Some("tab"))
}

// G-ORBITAL-CORE-579: a row under a recursive union payload (`values: ["Tree"]` yields no row site) is judged.
/// `u1` receives a tree holding `u1`'s row and another user's, each at the top level or one level down.
fn pushed_tree(nested: bool) -> String {
    let row = json!({ "name": "Row", "persistence": "runtime",
        "read_policy": ["=", ["object/get", "@entity", "ownerId"], "@user.id"],
        "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }, { "name": "title", "type": "string" }] });
    let mut variants = vec![json!({ "name": "leaf", "type": "object", "properties": [{ "name": "row", "type": "object", "entity": "Row" }] })];
    if nested {
        variants.push(json!({ "name": "node", "type": "object", "properties": [
            { "name": "kids", "type": "array", "items": { "name": "", "type": "union", "values": ["Tree"] } }] }));
    }
    let payload = json!([{ "name": "tree", "type": "union", "properties": variants }]);
    let server = match EmbeddedServer::new(live_schema((row, Vec::new()), payload)) {
        Ok(server) => server,
        // A server that refuses the recursive contract at load also closes the gap.
        Err(_) if nested => return "refused at load".to_string(),
        Err(refusal) => panic!("the kernel loads a union with no recursive variant: {refusal:?}"),
    };
    let theirs = json!({ "row": { "id": "b", "ownerId": "bo", "title": WITHHELD_TEXT } });
    let mine = json!({ "row": { "id": "a", "ownerId": "u1", "title": "MY-ROW" } });
    let tree = |leaf: serde_json::Value| if nested { json!({ "kids": [leaf] }) } else { leaf };
    let mut told = String::new();
    for leaf in [mine, theirs] {
        told += &pushed_to(&server, "u1", json!({ "tree": tree(leaf) })).unwrap().expect("the item is pushed");
    }
    told
}

#[test]
fn g_orbital_core_579_a_row_under_a_recursive_union_payload_is_judged() {
    let told = pushed_tree(true);
    assert!(!told.contains(WITHHELD_TEXT), "{told}");
}

#[test]
fn control_g_orbital_core_579_a_row_at_the_unions_top_level_is_judged() {
    let told = pushed_tree(false);
    assert!(told.contains("MY-ROW") && !told.contains(WITHHELD_TEXT), "{told}");
}

// G-ORBITAL-CORE-545: a `@held` read policy judges a live push when the host holds the rows.
fn held_schema() -> OrbitalSchema {
    let row = json!({ "name": "Row", "persistence": "persistent", "collection": "rows",
        "read_policy": ["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]],
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" }, { "name": "title", "type": "string" }] });
    let member = json!({ "name": "ChannelMember", "persistence": "persistent", "collection": "channelmembers",
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                   { "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }],
        "access_waivers": { "read": "fixture", "create": "fixture", "update": "fixture", "delete": "fixture" } });
    live_schema((row, vec![member]), json!([{ "name": "rows", "type": "[object]", "entity": "Row" }]))
}

fn two_channels() -> serde_json::Value {
    json!({ "rows": [{ "id": "a", "channel": "c1", "title": "MY-CHANNEL" }, { "id": "b", "channel": "c2", "title": WITHHELD_TEXT }] })
}

#[test]
fn g_orbital_core_545_a_member_gets_the_live_push_when_the_host_holds_the_rows() {
    let server = EmbeddedServer::new(held_schema()).unwrap();
    let told = pushed_to(&server, "ann", two_channels())
        .expect("a member's push is judged, not failed")
        .expect("the item is pushed");
    assert!(told.contains("MY-CHANNEL") && !told.contains(WITHHELD_TEXT), "{told}");
}

#[test]
fn control_g_orbital_core_545_a_member_gets_the_live_push_from_an_in_place_store() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let server = EmbeddedServer::with_source(held_schema(), cache.clone() as Arc<dyn EntitySource>).unwrap();
    let member = from_json_value(&json!({ "id": "m1", "channel": "c1", "member": "ann" })).unwrap();
    cache.write("ChannelMember", "m1", &member).unwrap();
    let told = pushed_to(&server, "ann", two_channels()).unwrap().expect("the item is pushed");
    assert!(told.contains("MY-CHANNEL") && !told.contains(WITHHELD_TEXT), "{told}");
}
