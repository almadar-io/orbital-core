//! A trait's single-row frame field holding a row its viewer may not read: the row is withheld, and the client still
//! folds the answer (EXEC-FETCH-4a, EXEC-DIST-7). A drawing over such a row is made without it (EXEC-DIST-21).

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
    send_with(server, request, &empty_store)
}

fn send_with(server: &EmbeddedServer, request: EventRequest, host: &dyn Fn(IoRequest) -> IoAnswer) -> EventResponse {
    let mut progress = server.start("Main", request).unwrap();
    // Its answer once it was queued is the one under its ticket; every other answer is work it left.
    let (mut own, mut mine) = (None, true);
    loop {
        match progress {
            ServerProgress::Done(response) if mine => return response,
            ServerProgress::Done(_) => {}
            ServerProgress::Await { flight, requests } => {
                let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: host(pending.request) }).collect();
                progress = server.resume(flight, replies).unwrap();
                continue;
            }
            ServerProgress::Queued { ticket } => own = Some(ticket).filter(|_| mine).or(own),
        }
        let (ticket, next) = server.next().expect("the request still owes its answer");
        mine = own == Some(ticket);
        progress = next.unwrap();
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
    pair_over(|| current_row_schema(first.clone(), second.clone(), shared))
}

fn pair_over(schema: impl Fn() -> OrbitalSchema) -> (EmbeddedServer, EmbeddedKernel) {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.set_stateful(true);
    identity::enable(server.kernel(), &[]);
    let client = EmbeddedKernel::new(schema(), "tab", crate::support::SCHEDULER).unwrap();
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
fn a_refused_row_in_a_required_single_row_field_leaves_the_page_and_the_rest_arrives() {
    let (server, client) = pair_over(|| {
        let schema = current_row_schema(readable_entry("mine", "shown before"), refused_entry(), false);
        let mut program = serde_json::to_value(schema).unwrap();
        program["orbitals"][0]["entity"]["fields"][3]["required"] = json!(true);
        from_json_value(&program).unwrap()
    });
    fold(&client, &mount_holder(&server));
    assert_eq!(client_holder(&client)["currentRow"]["title"], json!("shown before"), "control: a readable row arrives");
    fold(&client, &switch_holder(&server));
    let held = client_holder(&client);
    assert_eq!(held["title"], json!("second"), "{held}");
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
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    server.set_stateful(true);
    let signed_in = identity::sign_in_server(&server, "tab", "u1", json!({ "note": OWN_ROW_TEXT }));
    let told = signed_in.client_view.as_deref().unwrap_or(&signed_in);
    serde_json::to_string(&told.frames).unwrap()
}

#[test]
fn g_orbital_core_658_an_identity_row_its_read_refuses_is_not_sent() {
    let frames = identity_frames_under(false);
    assert!(!frames.contains(OWN_ROW_TEXT), "{frames}");
    assert!(frames.contains(r#""id":"u1""#), "{frames}");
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
    watching(server, viewer);
    let item = json!({ "event": "SENT", "payload": payload, "source": { "orbital": "Main", "trait": "Feed" } });
    server.live_item_for_client(&item.to_string(), Some("tab"))
}

/// `tab`, signed in as `viewer`, with `Watcher` mounted.
fn watching(server: &EmbeddedServer, viewer: &str) {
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
    let server = match EmbeddedServer::new(live_schema((row, Vec::new()), payload), crate::support::SCHEDULER) {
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
    let server = EmbeddedServer::new(held_schema(), crate::support::SCHEDULER).unwrap();
    watching(&server, "ann");
    let stream = server.open_live_stream("tab", None).unwrap();
    let item = json!({ "event": "SENT", "payload": two_channels(), "source": { "orbital": "Main", "trait": "Feed" } });
    let overtaking = json!({ "event": "SENT", "payload": { "rows": [] }, "source": { "orbital": "Main", "trait": "Feed" } });
    server.live_publish(&item.to_string()).unwrap();
    let (_, asked) = server.next().expect("the membership read reaches the host");
    let Ok(ServerProgress::Await { flight, requests }) = asked else { panic!("the judgement asks the host: {asked:?}") };
    server.live_publish(&overtaking.to_string()).unwrap();
    assert_eq!(server.live_stream_next(stream).unwrap(), "null", "no later frame overtakes a judgement");
    let member = |request: IoRequest| match request {
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(vec![Arc::new(from_json_value(&json!({ "id": "m1", "channel": "c1", "member": "ann" })).unwrap())])),
        other => panic!("the judgement asks for {other:?}"),
    };
    let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: member(pending.request) }).collect();
    let progress = server.resume(flight, replies).unwrap();
    assert!(matches!(progress, ServerProgress::Done(_)), "one read judges the push: {progress:?}");
    let told = server.live_stream_next(stream).expect("a member's push is judged, not failed");
    assert!(told.contains("MY-CHANNEL") && !told.contains(WITHHELD_TEXT), "{told}");
}

#[test]
fn control_g_orbital_core_545_a_member_gets_the_live_push_from_an_in_place_store() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let server = EmbeddedServer::with_source(held_schema(), cache.clone() as Arc<dyn EntitySource>, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    let member = from_json_value(&json!({ "id": "m1", "channel": "c1", "member": "ann" })).unwrap();
    cache.write("ChannelMember", "m1", &member).unwrap();
    let told = pushed_to(&server, "ann", two_channels()).unwrap().expect("the item is pushed");
    assert!(told.contains("MY-CHANNEL") && !told.contains(WITHHELD_TEXT), "{told}");
}

// G-ORBITAL-CORE-544: a row read inside a drawing is judged by its entity's `@read`, for the viewer who
// receives it, before the expression runs. Every assertion is on the paint in the answer.

fn owner_read() -> serde_json::Value {
    json!(["=", ["object/get", "@entity", "ownerId"], "@user.id"])
}

/// `Entry`, readable by its owner, with a single-row and a row-list field.
fn drawn_entity(persistence: &str) -> serde_json::Value {
    let mut entity = json!({ "name": "Entry", "persistence": persistence, "read_policy": owner_read(),
        "fields": [
            { "name": "id", "type": "string" },
            { "name": "ownerId", "type": "string" },
            { "name": "title", "type": "string" },
            { "name": "currentRow", "type": "relation", "relation": { "entity": "Entry" }, "intrinsic": true },
            { "name": "rows", "type": "relation", "relation": { "entity": "Entry", "cardinality": "many" }, "intrinsic": true }
        ] });
    if persistence == "persistent" {
        entity["collection"] = json!("entries");
        for policy in ["create_policy", "update_policy", "delete_policy"] {
            entity[policy] = owner_read();
        }
    }
    entity
}

fn arm(from: &str, event: &str, effects: serde_json::Value) -> serde_json::Value {
    json!({ "from": from, "to": from, "event": event, "effects": effects })
}

fn holder(transitions: Vec<serde_json::Value>) -> serde_json::Value {
    json!({ "name": "Holder", "linkedEntity": "Entry",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions } })
}

fn program_of(entity: serde_json::Value, auxiliary: Vec<serde_json::Value>, traits: Vec<serde_json::Value>) -> serde_json::Value {
    json!({ "name": "App", "typeContractVersion": 1,
        "orbitals": [{ "name": "Main", "entity": entity, "auxiliaryEntities": auxiliary, "traits": traits }] })
}

fn parsed(program: &serde_json::Value) -> OrbitalSchema {
    from_json_value(program).unwrap()
}

/// A server of `program` with `viewer` signed in as `tab`.
fn served_to(program: &serde_json::Value, viewer: &str) -> EmbeddedServer {
    let server = EmbeddedServer::new(parsed(program), crate::support::SCHEDULER).unwrap();
    server.set_stateful(true);
    identity::enable(server.kernel(), &[]);
    identity::sign_in_server(&server, "tab", viewer, json!({}));
    server
}

fn mount_request(trait_name: &str) -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        client_id: Some("tab".to_string()),
        mount: Some(vec![orbital_core_runtime::effects::MountSeed {
            r#trait: trait_name.to_string(),
            event: orbital_core_runtime::effects::LifecycleEvent::Init,
        }]),
        ..Default::default()
    }
}

fn event_request(trait_name: &str, event: &str) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some(trait_name.to_string()),
        client_id: Some("tab".to_string()),
        ..Default::default()
    }
}

fn told(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    *send(server, request).client_view.expect("an answer carries what its caller is told")
}

/// The effects `Holder` hands the client in `answer`, as text.
fn paint(answer: &EventResponse) -> String {
    let effects: Vec<_> = answer.client_effects_by_trait.iter().flatten().filter(|e| e.trait_name == "Holder").collect();
    serde_json::to_string(&effects).unwrap()
}

/// What `u1` is painted when `Holder` mounts and runs `effects`.
fn painted_on_mount(effects: serde_json::Value) -> String {
    let program = program_of(drawn_entity("persistent"), Vec::new(), vec![holder(vec![arm("idle", "INIT", effects)])]);
    paint(&told(&served_to(&program, "u1"), mount_request("Holder")))
}

fn draw(content: serde_json::Value) -> serde_json::Value {
    json!(["render-ui", "main", { "type": "typography", "content": content }])
}

/// What `u1` is painted when `currentRow` holds `row` and the mount draws `drawing`.
fn drawn_from_row(row: serde_json::Value, drawing: serde_json::Value) -> String {
    painted_on_mount(json!([["set", "@entity.currentRow", row], drawing]))
}

/// What `u1` is painted when `rows` holds `rows` and the mount runs `drawing`.
fn drawn_from_rows(rows: Vec<serde_json::Value>, drawing: serde_json::Value) -> String {
    painted_on_mount(json!([["set", "@entity.rows", rows], drawing]))
}

fn mine() -> serde_json::Value {
    readable_entry("mine", "MY-ROW")
}

fn whole_row_drawing() -> serde_json::Value {
    json!(["render-ui", "main", { "type": "data-grid", "entity": "@entity.currentRow" }])
}

#[test]
fn a_refused_whole_row_is_not_painted() {
    let painted = drawn_from_row(refused_entry(), whole_row_drawing());
    assert!(painted.contains("data-grid") && !painted.contains(WITHHELD_TEXT), "{painted}");
}

#[test]
fn control_a_readable_whole_row_is_painted() {
    let painted = drawn_from_row(mine(), whole_row_drawing());
    assert!(painted.contains("MY-ROW") && painted.contains("u1"), "{painted}");
}

#[test]
fn a_refused_rows_field_is_not_painted() {
    let painted = drawn_from_row(refused_entry(), draw(json!("@entity.currentRow.title")));
    assert!(painted.contains("typography") && !painted.contains(WITHHELD_TEXT), "{painted}");
}

#[test]
fn control_a_readable_rows_field_is_painted() {
    let painted = drawn_from_row(mine(), draw(json!("@entity.currentRow.title")));
    assert!(painted.contains("MY-ROW"), "{painted}");
}

fn sentence() -> serde_json::Value {
    draw(json!(["str/concat", "Now: ", "@entity.currentRow.title"]))
}

#[test]
fn a_sentence_built_from_a_refused_row_does_not_carry_its_field() {
    let painted = drawn_from_row(refused_entry(), sentence());
    assert!(painted.contains("render-ui") && !painted.contains(WITHHELD_TEXT), "{painted}");
}

#[test]
fn control_a_sentence_built_from_a_readable_row_carries_its_field() {
    let painted = drawn_from_row(mine(), sentence());
    assert!(painted.contains("Now: MY-ROW"), "{painted}");
}

fn count() -> serde_json::Value {
    draw(json!(["str/concat", "count=", ["array/len", "@entity.rows"]]))
}

fn also_mine() -> serde_json::Value {
    readable_entry("also-mine", "ALSO-MINE")
}

#[test]
fn a_count_of_rows_leaves_out_the_refused_one() {
    let painted = drawn_from_rows(vec![mine(), refused_entry()], count());
    assert!(painted.contains("count=1"), "{painted}");
}

#[test]
fn control_a_count_of_readable_rows_counts_them_all() {
    let painted = drawn_from_rows(vec![mine(), also_mine()], count());
    assert!(painted.contains("count=2"), "{painted}");
}

fn mapped_children() -> serde_json::Value {
    json!(["render-ui", "main", { "type": "stack",
        "children": ["array/map", "@entity.rows", ["fn", "row", { "type": "typography", "content": "@row.title" }]] }])
}

#[test]
fn a_list_mapped_into_children_has_no_child_for_a_refused_row() {
    let painted = drawn_from_rows(vec![mine(), refused_entry()], mapped_children());
    assert!(painted.contains("MY-ROW") && !painted.contains(WITHHELD_TEXT), "{painted}");
    assert_eq!(painted.matches("typography").count(), 1, "{painted}");
}

#[test]
fn control_a_list_of_readable_rows_is_mapped_whole() {
    let painted = drawn_from_rows(vec![mine(), also_mine()], mapped_children());
    assert!(painted.contains("MY-ROW") && painted.contains("ALSO-MINE"), "{painted}");
    assert_eq!(painted.matches("typography").count(), 2, "{painted}");
}

fn let_count() -> serde_json::Value {
    json!(["let", [["n", ["array/len", "@entity.rows"]]], draw(json!(["str/concat", "count=", "@n"]))])
}

#[test]
fn a_let_computed_from_rows_leaves_out_the_refused_one() {
    let painted = drawn_from_rows(vec![mine(), refused_entry()], let_count());
    assert!(painted.contains("count=1"), "{painted}");
}

#[test]
fn control_a_let_computed_from_readable_rows_counts_them_all() {
    let painted = drawn_from_rows(vec![mine(), also_mine()], let_count());
    assert!(painted.contains("count=2"), "{painted}");
}

fn drawn_under_when() -> serde_json::Value {
    json!(["when", true, draw(json!("@entity.currentRow.title"))])
}

#[test]
fn a_drawing_under_a_when_is_judged() {
    let painted = drawn_from_row(refused_entry(), drawn_under_when());
    assert!(painted.contains("typography") && !painted.contains(WITHHELD_TEXT), "{painted}");
}

#[test]
fn control_a_drawing_under_a_when_paints_a_readable_row() {
    let painted = drawn_from_row(mine(), drawn_under_when());
    assert!(painted.contains("MY-ROW"), "{painted}");
}

/// What `u1` is painted when `Feeder` emits `SHOWN` carrying `row` and `Holder`, which listens, draws it.
fn painted_from_a_listened_payload(row: serde_json::Value) -> String {
    let feeder = json!({ "name": "Feeder", "linkedEntity": "Entry",
        "emits": [{ "event": "SHOWN", "scope": "external",
            "payloadSchema": [{ "name": "row", "type": "object", "entity": "Entry" }] }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [arm("idle", "SWITCH", json!([["emit", "SHOWN", { "row": row }]]))] } });
    let mut drawer = holder(vec![arm("idle", "SHOWN", json!([draw(json!(["str/concat", "Shown: ", "@payload.row.title"]))]))]);
    drawer["listens"] = json!([{ "event": "SHOWN", "triggers": "SHOWN", "source": { "kind": "trait", "trait": "Feeder" } }]);
    let server = served_to(&program_of(drawn_entity("persistent"), Vec::new(), vec![feeder, drawer]), "u1");
    told(&server, mount_request("Holder"));
    paint(&told(&server, event_request("Feeder", "SWITCH")))
}

#[test]
fn a_refused_row_in_a_listened_payload_is_not_painted() {
    let painted = painted_from_a_listened_payload(refused_entry());
    assert!(painted.contains("render-ui") && !painted.contains(WITHHELD_TEXT), "{painted}");
}

#[test]
fn control_a_readable_row_in_a_listened_payload_is_painted() {
    let painted = painted_from_a_listened_payload(mine());
    assert!(painted.contains("Shown: MY-ROW"), "{painted}");
}

/// What `u1` is told when `Holder`, after `INIT` drew, takes `CHANGE`.
fn told_after(init: serde_json::Value, change: serde_json::Value) -> String {
    let program = program_of(drawn_entity("persistent"), Vec::new(), vec![holder(vec![arm("idle", "INIT", init), arm("idle", "CHANGE", change)])]);
    let server = served_to(&program, "u1");
    told(&server, mount_request("Holder"));
    paint(&told(&server, event_request("Holder", "CHANGE")))
}

fn repainted_after_the_row_becomes(row: serde_json::Value) -> String {
    told_after(
        json!([["set", "@entity.currentRow", readable_entry("mine", "SHOWN-BEFORE")], draw(json!(["str/concat", "Now: ", "@entity.currentRow.title"]))]),
        json!([["set", "@entity.currentRow", row], sentence()]),
    )
}

#[test]
fn a_repaint_after_the_row_changes_to_a_refused_one_does_not_carry_it() {
    let painted = repainted_after_the_row_becomes(refused_entry());
    assert!(!painted.contains(WITHHELD_TEXT) && !painted.contains("SHOWN-BEFORE"), "{painted}");
}

#[test]
fn control_a_repaint_after_the_row_changes_to_a_readable_one_carries_it() {
    let painted = repainted_after_the_row_becomes(readable_entry("also-mine", "SHOWN-AFTER"));
    assert!(painted.contains("Now: SHOWN-AFTER"), "{painted}");
}

/// What `u1` is painted when a trait the program steps draws its own row on the page `u1` looks at.
fn painted_by_a_program_stepped_trait(row: serde_json::Value) -> String {
    let mut drawer = holder(vec![
        arm("idle", "INIT", json!([])),
        arm("idle", "SWITCH", json!([["set", "@entity.currentRow", row], draw(json!(["str/concat", "Now: ", "@entity.currentRow.title"]))])),
    ]);
    drawer["config"] = json!({ "stepOwner": { "type": "string", "default": "program" } });
    let mut program = program_of(drawn_entity("persistent"), Vec::new(), vec![drawer]);
    program["orbitals"][0]["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Holder" }] }]);
    let server = served_to(&program, "u1");
    told(&server, mount_request("Holder"));
    paint(&told(&server, event_request("Holder", "SWITCH")))
}

#[test]
fn a_program_stepped_drawing_is_judged_for_the_viewer_who_receives_it() {
    let painted = painted_by_a_program_stepped_trait(refused_entry());
    assert!(painted.contains("render-ui") && !painted.contains(WITHHELD_TEXT), "{painted}");
}

#[test]
fn control_a_program_stepped_drawing_of_a_row_its_viewer_reads_is_painted() {
    let painted = painted_by_a_program_stepped_trait(mine());
    assert!(painted.contains("Now: MY-ROW"), "{painted}");
}

/// What `ann`, a member of `c1`, is painted of a row in `channel`.
fn painted_to_a_member(channel: &str) -> String {
    let mut entity = drawn_entity("persistent");
    entity["fields"].as_array_mut().unwrap().push(json!({ "name": "channel", "type": "string" }));
    let held = json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]]);
    for policy in ["read_policy", "create_policy", "update_policy", "delete_policy"] {
        entity[policy] = held.clone();
    }
    let member = json!({ "name": "ChannelMember", "persistence": "persistent", "collection": "channelmembers",
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                   { "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }],
        "access_waivers": { "read": "fixture", "create": "fixture", "update": "fixture", "delete": "fixture" } });
    let row = json!({ "id": "r1", "channel": channel, "title": "CHANNEL-ROW" });
    let drawing = draw(json!(["str/concat", "Now: ", "@entity.currentRow.title"]));
    let program = program_of(entity, vec![member], vec![holder(vec![arm("idle", "INIT", json!([["set", "@entity.currentRow", row], drawing]))])]);
    let cache = Arc::new(InMemoryEntityCache::new());
    let server = EmbeddedServer::with_source(parsed(&program), cache.clone() as Arc<dyn EntitySource>, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    server.set_stateful(true);
    identity::enable(server.kernel(), &[]);
    identity::sign_in_server(&server, "tab", "ann", json!({}));
    let member = from_json_value(&json!({ "id": "m1", "channel": "c1", "member": "ann" })).unwrap();
    cache.write("ChannelMember", "m1", &member).unwrap();
    // The kernel holds the rows: a judgement that asks this host for one panics.
    paint(&told(&server, mount_request("Holder")))
}

#[test]
fn a_row_outside_the_viewers_channels_is_not_painted() {
    let painted = painted_to_a_member("c2");
    assert!(painted.contains("render-ui") && !painted.contains("CHANNEL-ROW"), "{painted}");
}

#[test]
fn control_a_row_in_the_viewers_channel_is_painted() {
    let painted = painted_to_a_member("c1");
    assert!(painted.contains("Now: CHANNEL-ROW"), "{painted}");
}

/// `Feeder` emits `SHOWN` carrying `row` when it takes `SWITCH`.
fn feeder_of(row: serde_json::Value) -> serde_json::Value {
    json!({ "name": "Feeder", "linkedEntity": "Entry",
        "emits": [{ "event": "SHOWN", "scope": "external",
            "payloadSchema": [{ "name": "row", "type": "object", "entity": "Entry" }] }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [arm("idle", "SWITCH", json!([["emit", "SHOWN", { "row": row }]]))] } })
}

fn shown_listener() -> serde_json::Value {
    json!([{ "event": "SHOWN", "triggers": "SHOWN", "source": { "kind": "trait", "trait": "Feeder" } }])
}

/// The effects `Child`, composed by `Host` over a delivered `row`, hands the client, and the whole answer.
fn composed_child_shows(row: serde_json::Value, config: serde_json::Value, content: &str) -> (String, String) {
    let host = json!({ "name": "Host", "linkedEntity": "Entry", "listens": shown_listener(),
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [arm("idle", "SHOWN", json!([["render-ui", "main", { "type": "stack", "children": ["@trait.Child"] }]]))] } });
    let mut child = json!({ "name": "Child", "linkedEntity": "Entry",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [arm("idle", "INIT", json!([draw(json!(content))]))] } });
    if !config.is_null() {
        child["config"] = config;
    }
    let server = served_to(&program_of(drawn_entity("persistent"), Vec::new(), vec![feeder_of(row), host, child]), "u1");
    told(&server, mount_request("Host"));
    let answer = told(&server, event_request("Feeder", "SWITCH"));
    let effects: Vec<_> = answer.client_effects_by_trait.iter().flatten().filter(|e| e.trait_name == "Child").collect();
    (serde_json::to_string(&effects).unwrap(), serde_json::to_string(&answer).unwrap())
}

#[test]
fn a_composed_child_does_not_show_a_refused_row_from_its_composers_payload() {
    let (effects, answer) = composed_child_shows(refused_entry(), serde_json::Value::Null, "@callsitePayload.row.title");
    assert!(!effects.contains(WITHHELD_TEXT) && !answer.contains(WITHHELD_TEXT), "{effects} {answer}");
}

#[test]
fn control_a_composed_child_shows_a_readable_row_from_its_composers_payload() {
    let (effects, _) = composed_child_shows(mine(), serde_json::Value::Null, "@callsitePayload.row.title");
    assert!(effects.contains("MY-ROW"), "{effects}");
}

fn wired_title() -> serde_json::Value {
    json!({ "title": { "type": "string", "wired": true, "default": "@callsitePayload.row.title" } })
}

#[test]
fn a_composed_childs_wired_config_does_not_show_a_refused_row() {
    let (effects, answer) = composed_child_shows(refused_entry(), wired_title(), "@config.title");
    assert!(!effects.contains(WITHHELD_TEXT) && !answer.contains(WITHHELD_TEXT), "{effects} {answer}");
}

#[test]
fn control_a_composed_childs_wired_config_shows_a_readable_row() {
    let (effects, _) = composed_child_shows(mine(), wired_title(), "@config.title");
    assert!(effects.contains("MY-ROW"), "{effects}");
}

/// What `viewer` on `client` is told after `u1` had a program-stepped `Holder` draw a delivered row of `u1`'s.
fn program_drawing_poked_by(client: &str, viewer: &str) -> String {
    let mut drawer = holder(vec![
        arm("idle", "INIT", json!([draw(json!("Nothing yet"))])),
        arm("idle", "SHOWN", json!([draw(json!(["str/concat", "Shown: ", "@payload.row.title"]))])),
        arm("other", "POKE", json!([])),
    ]);
    drawer["stateMachine"]["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "other" }]);
    drawer["config"] = json!({ "stepOwner": { "type": "string", "default": "program" } });
    drawer["listens"] = shown_listener();
    let mut rowless = drawn_entity("persistent");
    rowless["fields"].as_array_mut().unwrap().truncate(3);
    let mut program = program_of(rowless, Vec::new(), vec![feeder_of(mine()), drawer]);
    program["orbitals"][0]["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Holder" }] }]);
    let server = served_to(&program, "u1");
    told(&server, mount_request("Holder"));
    let drawn = paint(&told(&server, event_request("Feeder", "SWITCH")));
    assert!(drawn.contains("Shown: MY-ROW"), "control: u1 was shown its row: {drawn}");
    if client != "tab" {
        identity::sign_in_server(&server, client, viewer, json!({}));
    }
    let poke = EventRequest { client_id: Some(client.to_string()), ..event_request("Holder", "POKE") };
    paint(&told(&server, poke))
}

#[test]
fn a_program_wide_drawing_of_one_viewers_row_is_not_handed_to_another() {
    let shown = program_drawing_poked_by("tab2", "u2");
    assert!(shown.contains("Nothing yet") && !shown.contains("MY-ROW"), "{shown}");
}

#[test]
fn control_a_program_wide_drawing_is_shown_again_to_the_viewer_who_reads_it() {
    let shown = program_drawing_poked_by("tab", "u1");
    assert!(shown.contains("Shown: MY-ROW"), "{shown}");
}

/// The answer to a mount that sets `currentRow` to a refused row and then draws `drawing`.
fn answered_over_a_refused_row(drawing: serde_json::Value) -> EventResponse {
    let effects = json!([["set", "@entity.currentRow", refused_entry()], drawing]);
    let program = program_of(drawn_entity("persistent"), Vec::new(), vec![holder(vec![arm("idle", "INIT", effects)])]);
    told(&served_to(&program, "u1"), mount_request("Holder"))
}

#[test]
fn a_drawing_broken_for_everybody_still_reports_its_failure_beside_a_refused_row() {
    let answer = answered_over_a_refused_row(draw(json!(["array/len", 5])));
    assert!(answer.rejections.as_ref().is_some_and(|r| !r.is_empty()), "{answer:?}");
}

#[test]
fn control_a_sentence_over_a_refused_row_fails_no_step() {
    let answer = answered_over_a_refused_row(sentence());
    assert!(answer.rejections.as_ref().is_none_or(|r| r.is_empty()), "{answer:?}");
}

/// The whole answer to a mount that navigates to the title of `currentRow`, holding `row`.
fn navigated_by(row: serde_json::Value) -> String {
    let effects = json!([["set", "@entity.currentRow", row], ["navigate", "@entity.currentRow.title"]]);
    let program = program_of(drawn_entity("persistent"), Vec::new(), vec![holder(vec![arm("idle", "INIT", effects)])]);
    serde_json::to_string(&told(&served_to(&program, "u1"), mount_request("Holder"))).unwrap()
}

#[test]
fn a_navigate_that_needs_a_refused_rows_field_is_not_sent() {
    let answer = navigated_by(json!({ "id": "theirs", "ownerId": "bo", "title": format!("/{WITHHELD_TEXT}") }));
    assert!(!answer.contains("navigate\",") && !answer.contains(WITHHELD_TEXT), "{answer}");
}

#[test]
fn control_a_navigate_over_a_readable_rows_field_is_sent() {
    let answer = navigated_by(readable_entry("mine", "/MY-ROW"));
    assert!(answer.contains("navigate") && answer.contains("/MY-ROW"), "{answer}");
}
