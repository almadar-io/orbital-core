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

    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
        { "name": "Main", "entity": message, "auxiliaryEntities": [channel, member], "traits": [chat, watcher, slow],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Slow" }] }, { "name": "Home", "path": "/", "traits": [{ "ref": "Watcher" }] }] },
        { "name": "Rows",
          "entity": { "name": "Flight", "persistence": "runtime", "read_policy": true,
              "access_waivers": { "create_anyone": true }, "update_policy": true, "delete_policy": true, "fields": fields(&["id", "key"]) },
          "traits": [driver],
          "pages": [{ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

struct Chat {
    server: EmbeddedServer,
    tables: HashMap<String, Vec<Json>>,
}

impl Chat {
    /// `ann` belongs to `c1`; `bob` belongs to nothing.
    fn new() -> Chat {
        let server = EmbeddedServer::new(program()).unwrap();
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
                    self.tables.entry(table).or_default().push(op["data"].clone());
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
        let request = EventRequest {
            event: event.to_string(),
            target_trait: Some("Chat".to_string()),
            client_id: Some(who.to_string()),
            payload: Some(from_json_value::<Value>(&payload).unwrap()),
            ..Default::default()
        };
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

#[test]
fn control_a_request_whose_judgement_is_answered_at_once_is_answered_with_its_row() {
    let mut chat = Chat::new();
    let first = chat.server.start("Main", numbered("SEND", json!({ "id": "x1", "channel": "c1" }), 1)).expect("request 1 starts");
    let (answered, _) = chat.drive(first, false);
    assert_eq!(answered.len(), 1, "{answered:?}");
}
