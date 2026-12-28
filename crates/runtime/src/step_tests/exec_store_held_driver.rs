// Chat's shape: `@held.ChannelMember.channel` judges store-bound rows, and the answer carries the success row.
use crate::support::identity;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, RequestPlace};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest, PendingRequest};
use serde_json::{json, Value as Json};
use std::collections::HashMap;

fn program() -> OrbitalSchema {
    program_with(|_| {})
}

fn program_with(change: impl FnOnce(&mut Json)) -> OrbitalSchema {
    let fields = |names: &[&str]| names.iter().map(|n| json!({ "name": n, "type": "string" })).collect::<Vec<_>>();
    let held = |field: &str| json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", field]]);
    let signed_in = json!(["!=", "@user.id", "anonymous"]);
    let entity = |name: &str, collection: &str, read: Json, create: Json, fields: Vec<Json>| {
        json!({ "name": name, "persistence": "persistent", "store": "Rows", "collection": collection,
            "read_policy": read, "create_policy": create, "update_policy": false, "delete_policy": false, "fields": fields })
    };
    // std-realtime-chat, simplified: ChatMessage and Channel are read through membership, a member row by its member.
    let message = entity("ChatMessage", "chatmessages", held("channel"),
        json!(["and", ["=", ["object/get", "@entity", "sender"], "@user.id"], held("channel")]),
        fields(&["id", "channel", "sender", "content"]));
    let channel = entity("Channel", "channels", held("id"), signed_in.clone(), fields(&["id", "name"]));
    let mut member_fields = fields(&["id", "channel"]);
    member_fields.push(json!({ "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }));
    let member = entity("ChannelMember", "channelmembers",
        json!(["=", ["object/get", "@entity", "member"], "@user.id"]),
        json!(["=", ["object/get", "@entity", "member"], "@user.id"]),
        member_fields);

    let arm = |event: &str, effects: Json| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let routes = json!({ "emit": { "success": "DONE", "failure": "REFUSED" } });
    let chat = json!({ "name": "Chat", "linkedEntity": "ChatMessage",
        "emits": [{ "event": "DONE", "scope": "external", "payloadSchema": [{ "name": "row", "type": "object", "entity": "ChatMessage" }] }, { "event": "REFUSED" }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            arm("SEND", json!([["persist", "create", "ChatMessage",
                { "id": "@payload.id", "channel": "@payload.channel", "sender": "@user.id", "content": "hi" }, routes]])),
            arm("START", json!([
                ["persist", "create", "Channel", { "id": "@payload.channel", "name": "dm" }, routes],
                ["persist", "create", "ChannelMember", { "id": "@payload.id", "channel": "@payload.channel", "member": "@user.id" }, routes]])),
            arm("OPEN", json!([["fetch", "ChatMessage", { "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
            arm("PING", json!([]))
        ] } });

    let watcher = json!({ "name": "Watcher", "linkedEntity": "ChatMessage", "dispatch": "client",
        "listens": [{ "event": "DONE", "triggers": "DONE", "source": { "kind": "trait", "trait": "Chat" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "DONE", "effects": [] }] } });

    // A program-wide part that waits on a slow host ask, holding the program's process.
    let slow = json!({ "name": "Slow", "linkedEntity": "ChatMessage",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "WAIT", "effects": [["call-service", "svc", "slow", {}, { "emit": { "success": "WAITED" } }]] }, { "from": "idle", "to": "idle", "event": "WAITED", "effects": [] }] } });

    let on = |from: &str, to: &str, event: &str, effects: Json| json!({ "from": from, "to": to, "event": event, "effects": effects });
    let call = |method: &str, args: Json, then: &str| json!(["call-service", "svc", method, args, { "emit": { "success": then } }]);
    let keep = json!(["set", "@entity.key", "@payload.key"]);
    let events: Vec<Json> = ["ROW_LIST", "ROW_READ", "ROWS_WRITE", "LISTED", "FOUND", "WROTE"].iter().map(|e| json!({ "key": e, "name": e })).collect();
    let driver = json!({ "name": "RowsDriver", "linkedEntity": "Flight",
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
            "events": events,
            "transitions": [
                on("ready", "ready", "ROW_LIST", json!([keep, call("list", json!({ "collection": "@payload.collection" }), "LISTED")])),
                on("ready", "ready", "LISTED", json!([["emit", "ROWS_LISTED", { "key": "@entity.key", "rows": "@payload.value.rows" }]])),
                on("ready", "ready", "ROW_READ", json!([keep, call("read", json!({ "collection": "@payload.collection", "id": "@payload.id" }), "FOUND")])),
                on("ready", "ready", "FOUND", json!([["emit", "ROW_FOUND", { "key": "@entity.key", "row": "@payload.value.row" }]])),
                on("ready", "ready", "ROWS_WRITE", json!([keep, call("write", json!({ "batch": "@payload.batch", "collections": "@payload.collections" }), "WROTE")])),
                on("ready", "ready", "WROTE", json!([["emit", "ROWS_WRITTEN", { "key": "@entity.key", "outcomes": "@payload.value.outcomes" }]]))
            ] } });

    // A shared row of a route page, read through membership; `Mirror` is a session trait beside it.
    let note = json!({ "name": "Note", "persistence": "runtime", "read_policy": held("channel"),
        "access_waivers": { "create_anyone": true, "update_anyone": true }, "update_policy": true, "delete_policy": true, "fields": fields(&["id", "channel", "title"]) });
    let desk = json!({ "name": "Desk", "linkedEntity": "Note",
        "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [arm("GO", json!([["emit", "WORK", { "key": "@payload.key" }]]))] } });
    let line = json!({ "name": "Line", "linkedEntity": "Note",
        "emits": [{ "event": "SAID", "scope": "external", "payloadSchema": [] }],
        "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            arm("WORK", json!([])),
            arm("SHOW", json!([["render-ui", "main", { "type": "typography", "content": "@entity.title" }]])),
            arm("WRITE", json!([["set", "@entity.channel", "c1"], ["set", "@entity.title", "news"], ["emit", "SAID", {}]])),
            arm("NAME", json!([["set", "@entity.channel", "c1"], ["set", "@entity.title", "@payload.title"]])),
            arm("SAVE", json!([["set", "@entity.channel", "c1"], ["set", "@entity.title", "news"], ["persist", "update", "Note", "@entity"]]))
        ] } });
    let mirror = json!({ "name": "Mirror", "linkedEntity": "Note",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [arm("LOOK", json!([])), arm("SHOW", json!([["render-ui", "main", { "type": "typography", "content": "@entity.title" }]]))] } });

    let mut app = json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
        { "name": "Main", "entity": message, "auxiliaryEntities": [channel, member, note], "traits": [chat, watcher, slow, desk, line, mirror],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Slow" }] }, { "name": "Home", "path": "/", "traits": [{ "ref": "Watcher" }, { "ref": "Desk" }, { "ref": "Line" }, { "ref": "Mirror" }] }] },

        { "name": "Rows",
          "entity": { "name": "Flight", "persistence": "runtime", "read_policy": true,
              "access_waivers": { "create_anyone": true }, "update_policy": true, "delete_policy": true, "fields": fields(&["id", "key"]) },
          "traits": [driver],
          "pages": [{ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] });
    change(&mut app);
    from_json_value(&app).unwrap()
}

struct Chat {
    server: EmbeddedServer,
    tables: HashMap<String, Vec<Json>>,
}

impl Chat {
    /// `ann` belongs to `c1`; `bob` belongs to nothing.
    fn new() -> Chat {
        Chat::over(program())
    }

    fn over(app: OrbitalSchema) -> Chat {
        let server = EmbeddedServer::new(app, crate::support::SCHEDULER).unwrap();
        identity::enable(server.kernel(), &[]);
        for who in ["ann", "bob"] {
            crate::support::mount_session(&server, "Main", who);
            identity::sign_in_server(&server, who, who, json!({}));
        }
        let mut tables = HashMap::new();
        tables.insert("channelmembers".to_string(), vec![json!({ "id": "m1", "channel": "c1", "member": "ann" })]);
        tables.insert("chatmessages".to_string(), vec![json!({ "id": "x0", "channel": "c1", "sender": "ann", "content": "earlier" })]);
        Chat { server, tables }
    }

    fn host(&mut self, request: &IoRequest) -> IoAnswer {
        let IoRequest::CallService { method, args, .. } = request else { panic!("an unexpected ask: {request:?}") };
        let args = serde_json::to_value(args).unwrap();
        let rows = |tables: &HashMap<String, Vec<Json>>| tables.get(args["collection"].as_str().unwrap()).cloned().unwrap_or_default();
        let out = match method.as_str() {
            "list" => json!({ "rows": rows(&self.tables) }),
            "read" => json!({ "row": rows(&self.tables).into_iter().find(|r| r["id"] == args["id"]) }),
            "write" => {
                let mut outcomes = Vec::new();
                for op in args["batch"]["ops"].as_array().unwrap() {
                    let table = args["collections"][op["entityType"].as_str().unwrap()].as_str().unwrap().to_string();
                    let stored = self.tables.entry(table).or_default();
                    if op["kind"] == "update" {
                        let id = op.get("id").unwrap_or(&op["data"]["id"]).clone();
                        let row = stored.iter_mut().find(|row| row["id"] == id).expect("the updated row is stored");
                        let before = row.clone();
                        for (field, value) in op["data"].as_object().unwrap() {
                            row[field.as_str()] = value.clone();
                        }
                        outcomes.push(json!({ "kind": "updated", "row": row, "before": before }));
                        continue;
                    }
                    stored.push(op["data"].clone());
                    outcomes.push(json!({ "kind": "created", "row": op["data"] }));
                }
                json!({ "outcomes": outcomes })
            }
            other => panic!("an unexpected call: {other}"),
        };
        IoAnswer::Service(Ok(from_json_value::<Value>(&out).unwrap()))
    }

    /// Answers every ask left until nothing is owed.
    fn run_all(&mut self) {
        while let Some((_, progress)) = self.server.next() {
            let mut at = progress;
            while let Ok(ServerProgress::Await { flight, requests }) = at {
                let replies = requests.iter().map(|p| IoReply { id: p.id, answer: self.host(&p.request) }).collect();
                at = self.server.resume(flight, replies);
            }
        }
    }

    /// The whole answer `who` is told, as text; `Err` is the refusal the host would turn into a 500.
    fn post(&mut self, who: &str, event: &str, payload: Json) -> Result<String, String> {
        self.post_to("Chat", who, event, payload)
    }

    fn post_to(&mut self, target: &str, who: &str, event: &str, payload: Json) -> Result<String, String> {
        let request = EventRequest {
            event: event.to_string(),
            target_trait: Some(target.to_string()),
            client_id: Some(who.to_string()),
            payload: Some(from_json_value::<Value>(&payload).unwrap()),
            ..Default::default()
        };
        self.ask(request)
    }

    fn ask(&mut self, request: EventRequest) -> Result<String, String> {
        // The request's own answer is told apart from the driver's work by its ticket (`None`: still in hand).
        let mut own = None;
        let mut work = vec![(true, self.server.start("Main", request).map_err(|e| format!("{e:?}")))];
        loop {
            while let Some((mine, progress)) = work.pop() {
                match progress {
                    Err(refused) if mine => return Err(refused),
                    Err(refused) => panic!("the driver's work was refused: {refused}"),
                    Ok(ServerProgress::Done(response)) if mine => {
                        let view = response.client_view.expect("a request's answer carries what its caller is told");
                        return Ok(serde_json::to_string(&view).unwrap());
                    }
                    Ok(ServerProgress::Done(_)) => {}
                    Ok(ServerProgress::Queued { ticket }) => {
                        if mine {
                            own = Some(ticket);
                        }
                    }
                    Ok(ServerProgress::Await { flight, requests }) => {
                        let replies = requests.iter().map(|p| IoReply { id: p.id, answer: self.host(&p.request) }).collect();
                        work.push((mine, self.server.resume(flight, replies).map_err(|e| format!("{e:?}"))));
                    }
                }
            }
            let (ticket, progress) = self.server.next().expect("the request still owes its answer");
            work.push((own == Some(ticket), progress.map_err(|e| format!("{e:?}"))));
        }
    }
}

#[test]
fn a_member_sends_a_message_and_is_answered_with_its_row() {
    let mut chat = Chat::new();
    let told = chat.post("ann", "SEND", json!({ "id": "x1", "channel": "c1" })).expect("the answer is judged");
    assert!(told.contains("x1"), "{told}");
}

#[test]
fn a_member_opens_the_conversation_and_is_answered_with_its_rows() {
    let mut chat = Chat::new();
    let told = chat.post("ann", "OPEN", json!({})).expect("the answer is judged");
    assert!(told.contains("earlier"), "{told}");
}

#[test]
fn a_channel_and_its_member_row_made_in_one_step_are_answered() {
    let mut chat = Chat::new();
    let told = chat.post("bob", "START", json!({ "id": "m2", "channel": "c2" })).expect("the answer is judged");
    assert!(told.contains("\"dm\"") && told.contains("m2"), "{told}");
}

#[test]
fn control_a_non_member_is_refused_and_gets_no_row() {
    let mut chat = Chat::new();
    let sent = chat.post("bob", "SEND", json!({ "id": "x2", "channel": "c1" })).expect("a refusal is an answer");
    assert!(!sent.contains("\"x2\""), "{sent}");
    assert_eq!(chat.tables["chatmessages"].len(), 1, "a non-member wrote a message");
    let opened = chat.post("bob", "OPEN", json!({})).expect("an empty read is an answer");
    assert!(!opened.contains("earlier"), "{opened}");
}

/// Everything `stream` has to read now, as text.
fn read_out(server: &EmbeddedServer, stream: u64) -> String {
    let mut read = String::new();
    loop {
        match server.live_stream_next(stream).expect("the stream does not fail").as_str() {
            "null" => return read,
            frame => read.push_str(frame),
        }
    }
}

/// `ann` sends a message, its saved row is pushed to everyone, and every ask left is answered.
fn send_and_push(chat: &mut Chat) {
    use orbital_core_base::bus_event::BusEventSource;
    let mount = EventRequest {
        event: "INIT".to_string(),
        client_id: Some("bob".to_string()),
        mount: Some(vec![orbital_core_runtime::effects::MountSeed { r#trait: "Watcher".to_string(), event: orbital_core_runtime::effects::LifecycleEvent::Init }]),
        ..Default::default()
    };
    chat.server.start("Main", mount).expect("bob's page opens");
    chat.post("ann", "SEND", json!({ "id": "x1", "channel": "c1" })).expect("the answer is judged");
    let item = json!({ "event": "DONE", "source": BusEventSource { orbital: Some("Main".into()), r#trait: Some("Chat".into()), ..Default::default() },
        "payload": { "row": { "id": "x1", "channel": "c1", "sender": "ann", "content": "hi", "$rowOf": "ChatMessage" } }, "target": "peers", "originClientId": "ann" });
    chat.server.live_release(&item.to_string()).expect("the item is released");
    // Pushed after it: it must not overtake the message being judged.
    let next = json!({ "event": "DONE", "source": item["source"], "payload": { "note": "LATER" }, "target": "peers", "originClientId": "ann" });
    chat.server.live_release(&next.to_string()).expect("the item is released");
    chat.run_all();
}

#[test]
fn another_member_reads_the_message_on_its_open_stream() {
    let mut chat = Chat::new();
    chat.tables.get_mut("channelmembers").unwrap().push(json!({ "id": "m2", "channel": "c1", "member": "bob" }));
    let stream = chat.server.open_live_stream("bob", None).unwrap();
    send_and_push(&mut chat);
    let read = read_out(&chat.server, stream);
    let (first, later) = (read.find("\"x1\""), read.find("LATER"));
    assert!(first.is_some() && first < later, "{read}");
}

#[test]
fn control_a_non_member_reads_no_row_on_its_open_stream() {
    let mut chat = Chat::new();
    let stream = chat.server.open_live_stream("bob", None).unwrap();
    send_and_push(&mut chat);
    let read = read_out(&chat.server, stream);
    assert!(!read.contains("\"x1\"") && read.contains("LATER"), "{read}");
}

/// What `who` is answered for `Feed`, its page's other part over the message `Chat` edits, and what `Feed` then holds.
fn edited_beside(who: &str) -> (String, String) {
    let mut chat = Chat::over(program_with(|app| {
        let main = &mut app["orbitals"][0];
        main["entity"]["update_policy"] = json!(true);
        main["entity"]["access_waivers"] = json!({ "update_anyone": true });
        main["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!({ "from": "idle", "to": "idle", "event": "EDIT",
            "effects": [["persist", "update", "ChatMessage", { "id": "x0", "channel": "c1", "sender": "ann", "content": "edited" }]] }));
        main["traits"].as_array_mut().unwrap().push(json!({ "name": "Feed", "linkedEntity": "ChatMessage",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "SHOW", "effects": [["set", "@entity.id", "x0"]] }] } }));
        main["pages"][1]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Feed" }));
    }));
    chat.post_to("Feed", who, "SHOW", json!({})).unwrap();
    let told = chat.post(who, "EDIT", json!({})).unwrap();
    assert_eq!(chat.tables["chatmessages"][0]["content"], "edited", "control: the row was saved");
    let held = format!("{:?}", chat.server.kernel().host_turn(Some(who)).snapshot_trait("Feed", None).entity);
    (told, held)
}

/// EXEC-DIST-21, EXEC-STORE-4: whether a page's other part may copy the saved row is asked in the step that saved it. Asked
/// at the seal, a store that answers later could not be read: the part lost its row (a chat page on Postgres, 2026-12-28).
#[test]
fn a_members_other_part_keeps_the_row_a_step_saved_when_the_read_waits_for_the_store() {
    let (told, held) = edited_beside("ann");
    assert!(held.contains("edited"), "{held} / {told}");
}

#[test]
fn control_a_non_members_other_part_keeps_nothing_of_the_saved_row() {
    let (told, held) = edited_beside("bob");
    assert!(!held.contains("edited"), "{held} / {told}");
}

/// What `who`, with row `k1` of `Line` open, reads on its stream after a program step writes the row.
fn watched(who: &str) -> String {
    let mut chat = Chat::new();
    let stream = chat.server.open_live_stream(who, None).unwrap();
    chat.server.kernel().mount_client(who, "Main", ["Line"]);
    chat.server.kernel().note_open_for_test(who, "Line", "k1");
    let outcomes = chat.server.kernel().detached_turn().dispatch("Line", Some("k1"), "WRITE", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(_, result)| result.executed), "{outcomes:?}");
    pushed_to(&mut chat, stream)
}

/// What the host reads on `stream` once it has released to the streams what a watcher's turn published.
fn pushed_to(chat: &mut Chat, stream: u64) -> String {
    chat.run_all();
    for item in chat.server.wake(0).relayed {
        chat.server.live_release(&serde_json::to_string(&item).unwrap()).expect("the item is released");
    }
    chat.run_all();
    read_out(&chat.server, stream)
}

#[test]
fn a_watching_member_is_pushed_a_row_whose_read_waits_for_the_store() {
    let read = watched("ann");
    assert!(read.contains("news"), "{read}");
}

#[test]
fn control_a_watching_non_member_is_pushed_nothing_of_the_row() {
    let read = watched("bob");
    assert!(!read.contains("news"), "{read}");
}

/// [`watched`] where `who` also holds `Mirror`, its own session's trait over the row, and the step saves the row.
fn mirrored(who: &str) -> String {
    let mut chat = Chat::new();
    let stream = chat.server.open_live_stream(who, None).unwrap();
    chat.server.kernel().mount_client(who, "Main", ["Line", "Mirror"]);
    chat.server.kernel().note_open_for_test(who, "Line", "k1");
    let row = from_json_value(&json!({ "id": "k1", "channel": "c1", "title": "open" })).unwrap();
    chat.server.kernel().entity_source().write("Note", "k1", &row).unwrap();
    chat.server.kernel().host_turn(Some(who)).dispatch("Mirror", Some("k1"), "LOOK", Value::Null).unwrap();
    chat.run_all();
    read_out(&chat.server, stream);
    let outcomes = chat.server.kernel().detached_turn().dispatch("Line", Some("k1"), "SAVE", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(_, result)| result.executed && result.effect_results.iter().all(|effect| !effect.is_failed())), "{outcomes:?}");
    pushed_to(&mut chat, stream)
}

#[test]
fn a_watching_members_sibling_keeps_a_saved_row_whose_read_waits_for_the_store() {
    let read = mirrored("ann");
    assert!(read.contains("news") && read.contains("Mirror"), "{read}");
    assert!(!read.contains(r#"del\",\"Mirror"#), "{read}");
}

#[test]
fn control_a_watching_non_members_sibling_is_pushed_nothing_of_the_saved_row() {
    let read = mirrored("bob");
    assert!(!read.contains("news"), "{read}");
}

/// [`program`] with `Note` kept by the store driver and `Mirror` a row process of its own.
fn stored_sibling_row_program() -> OrbitalSchema {
    program_with(|app| {
        let note = &mut app["orbitals"][0]["auxiliaryEntities"][2];
        note["persistence"] = json!("persistent");
        note["store"] = json!("Rows");
        note["collection"] = json!("notes");
        let mirror = &mut app["orbitals"][0]["traits"][5];
        mirror["listens"] = json!([{ "event": "WORK", "triggers": "LOOK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }]);
    })
}

/// What `who`, with only `Mirror`'s row open, reads on its stream after a step saves the row the driver keeps.
fn stored_sibling_pushed(who: &str) -> String {
    let mut chat = Chat::over(stored_sibling_row_program());
    chat.tables.insert("notes".to_string(), vec![json!({ "id": "k1", "channel": "c1", "title": "open" })]);
    let stream = chat.server.open_live_stream(who, None).unwrap();
    chat.server.kernel().mount_client(who, "Main", ["Mirror"]);
    chat.server.kernel().note_open_for_test(who, "Mirror", "k1");
    for (trait_name, event) in [("Mirror", "LOOK"), ("Line", "SAVE")] {
        read_out(&chat.server, stream);
        let request = EventRequest { event: event.to_string(), target_trait: Some(trait_name.to_string()), entity_id: Some("k1".to_string()), ..Default::default() };
        let started = chat.server.start("Main", request).expect("the step starts");
        chat.drive(started, false);
    }
    assert_eq!(chat.tables["notes"][0]["title"], "news", "control: the driver saved the row");
    pushed_to(&mut chat, stream)
}

#[test]
fn a_sibling_row_whose_store_answers_later_pushes_its_watcher_the_saved_row() {
    let read = stored_sibling_pushed("ann");
    assert!(read.contains("news") && read.contains("Mirror"), "{read}");
}

#[test]
fn control_a_sibling_row_pushes_a_watcher_its_read_refuses_no_saved_field() {
    let read = stored_sibling_pushed("bob");
    assert!(!read.contains("news"), "{read}");
}

/// What `who` is answered for its own step of row `k1` of `Line`, a row process over an entity the driver keeps.
fn row_step_answer(who: &str) -> String {
    let mut chat = Chat::over(stored_sibling_row_program());
    chat.tables.insert("notes".to_string(), vec![json!({ "id": "k1", "channel": "c1", "title": "open" })]);
    let request = EventRequest { event: "WRITE".to_string(), target_trait: Some("Line".to_string()), entity_id: Some("k1".to_string()), client_id: Some(who.to_string()), ..Default::default() };
    chat.ask(request).expect("the step is answered")
}

#[test]
fn a_members_row_step_is_answered_with_the_row_it_left() {
    let told = row_step_answer("ann");
    assert!(told.contains("SAID") && told.contains("news"), "{told}");
}

#[test]
fn control_a_non_members_row_step_is_answered_with_none_of_the_row() {
    let told = row_step_answer("bob");
    // His own step's effect list names the emit; the event itself and the row are withheld.
    assert!(told.contains(r#""emittedEvents":[]"#) && !told.contains("news"), "{told}");
}

#[test]
fn a_program_part_waiting_on_its_host_holds_up_no_answer() {

    let mut chat = Chat::new();
    let wait = EventRequest { event: "WAIT".to_string(), target_trait: Some("Slow".to_string()), ..Default::default() };
    // Asked in the program's process, so its ask comes under a ticket of its own; it is left unanswered.
    let first = chat.server.start("Main", wait).expect("the program's part starts");
    let asked = std::iter::once(first).chain(std::iter::from_fn(|| chat.server.next().map(|(_, progress)| progress.unwrap()))).any(|progress| matches!(progress, ServerProgress::Await { .. }));
    assert!(asked, "the program's part waits on its host");
    let told = chat.post("ann", "SEND", json!({ "id": "x1", "channel": "c1" })).expect("the answer is judged");
    assert!(told.contains("x1"), "{told}");
}

/// Request `number` of `ann`'s client kernel.
fn numbered(event: &str, payload: Json, number: u64) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some("Chat".to_string()),
        client_id: Some("ann".to_string()),
        payload: Some(from_json_value::<Value>(&payload).unwrap()),
        order: Some(RequestPlace { by: "k".to_string(), number, floor: 1 }),
        ..Default::default()
    }
}

/// An ask left unanswered: its flight and requests.
type Unanswered = (u64, Vec<PendingRequest>);

/// Whether `requests` read the rows that say who belongs to a channel.
fn reads_members(requests: &[PendingRequest]) -> bool {
    requests.iter().any(|p| matches!(&p.request, IoRequest::CallService { args, .. } if serde_json::to_value(args).unwrap()["collection"] == "channelmembers"))
}

impl Chat {
    fn replies(&mut self, requests: &[PendingRequest]) -> Vec<IoReply> {
        requests.iter().map(|p| IoReply { id: p.id, answer: self.host(&p.request) }).collect()
    }

    /// Runs `at` and everything it leaves, returning the answers that carry the saved row `x1`. With `hold`, the
    /// first membership read after the store was written, the judgement's, is left unanswered.
    fn drive(&mut self, at: ServerProgress, hold: bool) -> (Vec<String>, Option<Unanswered>) {
        let (mut saved, mut held, mut wrote) = (Vec::new(), None, false);
        let mut work = vec![at];
        loop {
            while let Some(progress) = work.pop() {
                match progress {
                    ServerProgress::Await { flight, requests } if hold && wrote && held.is_none() && reads_members(&requests) => held = Some((flight, requests)),
                    ServerProgress::Await { flight, requests } => {
                        wrote |= requests.iter().any(|p| matches!(&p.request, IoRequest::CallService { method, .. } if method.as_str() == "write"));
                        let replies = self.replies(&requests);
                        work.push(self.server.resume(flight, replies).expect("the ask is answered"));
                    }
                    ServerProgress::Done(response) => {
                        let view = response.client_view.map(|view| serde_json::to_string(&view).unwrap());
                        saved.extend(view.filter(|view| view.contains("DONE") && view.contains("\"x1\"")));
                    }
                    ServerProgress::Queued { .. } => {}
                }
            }
            match self.server.next() {
                Some((_, progress)) => work.push(progress.expect("nothing is refused")),
                None => return (saved, held),
            }
        }
    }
}

// The server orders openings, not answers (EXEC-CONC-8): the client kernel folds answers in the order the requests were made.
#[test]
fn a_later_requests_answer_lands_while_an_earlier_ones_rows_are_still_being_judged() {
    let mut chat = Chat::new();
    let first = chat.server.start("Main", numbered("SEND", json!({ "id": "x1", "channel": "c1" }), 1)).expect("request 1 starts");
    let (early, held) = chat.drive(first, true);
    let (flight, requests) = held.expect("request 1's judgement asks the store");
    assert!(early.is_empty(), "request 1 was answered before its membership read: {early:?}");
    let mut at = Some(chat.server.start("Main", numbered("PING", json!({}), 2)).expect("request 2 starts"));
    let mut answered = false;
    while let Some(progress) = at.take() {
        at = match progress {
            ServerProgress::Await { flight, requests } => {
                let replies = chat.replies(&requests);
                Some(chat.server.resume(flight, replies).expect("request 2's own ask is answered"))
            }
            ServerProgress::Done(_) => {
                answered = true;
                None
            }
            ServerProgress::Queued { .. } => chat.server.next().map(|(_, progress)| progress.expect("nothing is refused")),
        };
    }
    assert!(answered, "request 2 waits for request 1's answer");
    let replies = chat.replies(&requests);
    let resumed = chat.server.resume(flight, replies).expect("the read is answered");
    let (late, _) = chat.drive(resumed, false);
    assert_eq!(late.len(), 1, "request 1's answer lands after request 2's: {late:?}");
}

impl Chat {
    /// Runs the mail and answers every ask; with `hold`, the first membership read is left unanswered and returned.
    fn run_holding(&mut self, hold: bool) -> Option<Unanswered> {
        let mut held = None;
        while let Some((_, progress)) = self.server.next() {
            let mut at = progress.expect("nothing is refused");
            while let ServerProgress::Await { flight, requests } = at {
                if hold && held.is_none() && reads_members(&requests) {
                    held = Some((flight, requests));
                    break;
                }
                let replies = self.replies(&requests);
                at = self.server.resume(flight, replies).expect("the ask is answered");
            }
        }
        held
    }

    /// The titles of the steps the host is now relayed, in order.
    fn relayed_titles(&self) -> Vec<&'static str> {
        let relayed = self.server.wake(0).relayed;
        relayed
            .iter()
            .filter(|item| item.dispatch.is_some())
            .filter_map(|item| {
                let item = serde_json::to_string(item).unwrap();
                ["earlier-step", "later-step"].into_iter().find(|title| item.contains(title))
            })
            .collect()
    }
}

/// What `ann`, with rows `k1` and `k2` of `Line` open, is relayed for a program step on `k1` and then one on `second`,
/// before and after the first step's membership read is answered; the second's is answered at once.
fn pushed_while_the_first_waits(second: &str) -> (Vec<&'static str>, Vec<&'static str>) {
    let mut chat = Chat::new();
    chat.server.kernel().mount_client("ann", "Main", ["Line"]);
    chat.server.kernel().note_open_for_test("ann", "Line", "k1");
    chat.server.kernel().note_open_for_test("ann", "Line", "k2");
    for (row, title) in [("k1", "earlier-step"), (second, "later-step")] {
        let payload = from_json_value(&json!({ "title": title })).unwrap();
        chat.server.kernel().detached_turn().dispatch("Line", Some(row), "NAME", payload).unwrap();
    }
    let (flight, requests) = chat.run_holding(true).expect("the first judgement asks the store");
    let before = chat.relayed_titles();
    let replies = chat.replies(&requests);
    chat.server.resume(flight, replies).expect("the read is answered");
    chat.run_holding(false);
    (before, chat.relayed_titles())
}

#[test]
fn a_rows_later_step_is_not_pushed_ahead_of_one_still_being_judged() {
    let (before, after) = pushed_while_the_first_waits("k1");
    assert!(before.is_empty(), "{before:?}");
    assert_eq!(after, ["earlier-step", "later-step"]);
}

#[test]
fn control_another_rows_step_does_not_wait_for_that_judgement() {
    let (before, after) = pushed_while_the_first_waits("k2");
    assert_eq!(before, ["later-step"]);
    assert_eq!(after, ["earlier-step"]);
}

#[test]
fn control_a_request_whose_judgement_is_answered_at_once_is_answered_with_its_row() {
    let mut chat = Chat::new();
    let first = chat.server.start("Main", numbered("SEND", json!({ "id": "x1", "channel": "c1" }), 1)).expect("request 1 starts");
    let (answered, _) = chat.drive(first, false);
    assert_eq!(answered.len(), 1, "{answered:?}");
}

/// A press a browser part passes on, posted to a server-run part that hears it through `listen` and answers by setting a
/// field of its `[runtime]` record and reading another entity's row from a store that answers later.
fn passed_on_to_a_reading_part(guard: Option<Json>) -> (Result<String, String>, String) {
    let mut chat = Chat::over(program_with(|app| {
        let main = &mut app["orbitals"][0];
        let field = |name: &str| json!({ "name": name, "type": "string" });
        main["auxiliaryEntities"].as_array_mut().unwrap().extend([
            json!({ "name": "Account", "persistence": "persistent", "store": "Rows", "collection": "accounts",
                "read_policy": true, "create_policy": false, "update_policy": false, "delete_policy": false,
                "fields": [field("id"), field("name")] }),
            json!({ "name": "Form", "persistence": "runtime", "read_policy": true,
                "access_waivers": { "create_anyone": true, "update_anyone": true }, "update_policy": true, "delete_policy": true,
                "fields": [field("id"), field("clientId"), field("clientName")] }),
        ]);
        let mut listen = json!({ "event": "PRESSED", "triggers": "CLIENT", "source": { "kind": "any" } });
        if let Some(guard) = guard {
            listen["guard"] = guard;
        }
        let arm = |from: &str, to: &str, event: &str, effects: Json| json!({ "from": from, "to": to, "event": event, "effects": effects });
        main["traits"].as_array_mut().unwrap().push(json!({ "name": "FormSave", "linkedEntity": "Form", "listens": [listen],
            "emits": [{ "event": "READ", "payloadSchema": [{ "name": "data", "type": "object", "entity": "Account" }] }, { "event": "FAILED" }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "reading" }, { "name": "ready" }],
                "transitions": [
                    arm("idle", "reading", "CLIENT", json!([["set", "@entity.clientId", "@payload.id"],
                        ["fetch", "Account", { "id": "@payload.id", "emit": { "success": "READ", "failure": "FAILED" } }]])),
                    arm("reading", "ready", "READ", json!([["set", "@entity.clientName", "@payload.data.name"]])),
                    arm("reading", "idle", "FAILED", json!([]))
                ] } }));
        main["traits"].as_array_mut().unwrap().push(json!({ "name": "Press", "linkedEntity": "Form", "dispatch": "client",
            "emits": [{ "event": "PRESSED", "payloadSchema": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [arm("idle", "idle", "NEW", json!([["emit", "PRESSED", { "id": "a1", "kind": "new" }]]))] } }));
        main["pages"][1]["traits"].as_array_mut().unwrap().extend([json!({ "ref": "FormSave" }), json!({ "ref": "Press" })]);
    }));
    chat.tables.insert("accounts".to_string(), vec![json!({ "id": "a1", "name": "Acme" })]);
    let sent = json!({ "id": "a1", "kind": "new" });
    let told = chat.ask(EventRequest {
        event: "CLIENT".to_string(),
        target_trait: Some("FormSave".to_string()),
        client_id: Some("ann".to_string()),
        payload: Some(from_json_value::<Value>(&sent).unwrap()),
        delivery: Some(from_json_value(&json!({ "event": "PRESSED", "payload": sent, "source": { "trait": "Press" } })).unwrap()),
        ..Default::default()
    });
    chat.run_all();
    let held = chat.server.kernel().host_turn(Some("ann")).snapshot_trait("FormSave", None);
    (told, format!("{} {:?}", held.state, held.entity))
}

/// The listen's `when` reads the record once for the run, so a replay of the step asks what its first run asked.
#[test]
fn a_posted_delivery_judged_by_a_when_is_answered_when_its_step_waits_for_the_store() {
    let (told, held) = passed_on_to_a_reading_part(Some(json!(["=", "@payload.kind", "new"])));
    told.expect("the press is answered");
    assert!(held.starts_with("ready") && held.contains("Acme"), "{held}");
}

#[test]
fn control_a_posted_delivery_with_no_when_is_answered_when_its_step_waits_for_the_store() {
    let (told, held) = passed_on_to_a_reading_part(None);
    told.expect("the press is answered");
    assert!(held.starts_with("ready") && held.contains("Acme"), "{held}");
}

#[test]
fn control_a_posted_delivery_its_when_refuses_steps_nothing() {
    let (_, held) = passed_on_to_a_reading_part(Some(json!(["=", "@payload.kind", "other"])));
    assert!(!held.starts_with("rea") && !held.contains("a1"), "{held}");
}


/// A press posted by a browser part to a program-wide part (boot page) kept by the store driver, from `ann`'s session:
/// the part's owner, not the caller, judges the `when` over its stored row. Answers what `ann` is told and the steps made.
fn posted_to_another_owners_part(when: Json) -> (Result<String, String>, Vec<Json>) {
    let mut chat = Chat::over(program_with(|app| {
        let main = &mut app["orbitals"][0];
        let field = |name: &str| json!({ "name": name, "type": "string" });
        let stored = |name: &str, collection: &str, fields: Vec<Json>| {
            json!({ "name": name, "persistence": "persistent", "store": "Rows", "collection": collection,
                "read_policy": true, "create_policy": true, "update_policy": false, "delete_policy": false,
                "access_waivers": { "create_anyone": true }, "fields": fields })
        };
        main["auxiliaryEntities"].as_array_mut().unwrap().extend([
            stored("Desked", "desks", vec![field("id"), field("open")]),
            stored("Taken", "taken", vec![field("id"), field("kind")]),
        ]);
        main["traits"].as_array_mut().unwrap().push(json!({ "name": "Taker", "linkedEntity": "Desked",
            "listens": [{ "event": "PRESSED", "triggers": "CLIENT", "source": { "kind": "any" }, "guard": when }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "CLIENT",
                    "effects": [["persist", "create", "Taken", { "id": "@payload.id", "kind": "@payload.kind" }]] }] } }));
        main["traits"].as_array_mut().unwrap().push(json!({ "name": "Press", "linkedEntity": "Note", "dispatch": "client",
            "emits": [{ "event": "PRESSED", "payloadSchema": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "NEW", "effects": [["emit", "PRESSED", { "id": "a1", "kind": "new" }]] }] } }));
        main["pages"][0]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Taker" }));
        main["pages"][1]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Press" }));
    }));
    chat.tables.insert("desks".to_string(), vec![json!({ "id": "singleton", "open": "yes" })]);
    let sent = json!({ "id": "a1", "kind": "new" });
    let told = chat.ask(EventRequest {
        event: "CLIENT".to_string(),
        target_trait: Some("Taker".to_string()),
        client_id: Some("ann".to_string()),
        payload: Some(from_json_value::<Value>(&sent).unwrap()),
        delivery: Some(from_json_value(&json!({ "event": "PRESSED", "payload": sent, "source": { "trait": "Press" } })).unwrap()),
        ..Default::default()
    });
    chat.run_all();
    (told, chat.tables.get("taken").cloned().unwrap_or_default())
}

#[test]
fn a_delivery_posted_to_another_owners_part_is_judged_over_its_stored_row() {
    let (told, taken) = posted_to_another_owners_part(json!(["=", "@entity.open", "yes"]));
    told.expect("the press is answered");
    assert_eq!(taken.len(), 1, "{taken:?}");
    assert!(taken[0]["id"] == "a1" && taken[0]["kind"] == "new", "{taken:?}");
}

#[test]
fn control_a_delivery_another_owners_when_refuses_over_its_stored_row_steps_nothing() {
    let (told, taken) = posted_to_another_owners_part(json!(["=", "@entity.open", "no"]));
    told.expect("a refusal is an answer");
    assert!(taken.is_empty(), "{taken:?}");
}
