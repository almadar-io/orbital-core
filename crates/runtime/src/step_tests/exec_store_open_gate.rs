// EXEC-STORE-4: a store driver states how many asks it answers at the same time (`maxOpen`), and the kernel holds the rest,
// oldest first, across every ask of the program, whichever process each one runs in.
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::{json, Value as Json};
use std::collections::HashMap;

const LIMIT: usize = 2;

/// A driver that answers a read after one `connect`, and states `maxOpen: most_open` (0: no bound).
/// With `ensures` it also declares `schema`, so each entity's table is ensured before its first row ask.
fn driver_schema(most_open: usize, ensures: bool) -> OrbitalSchema {
    let fields = |names: &[(&str, &str)]| names.iter().map(|(name, ty)| json!({ "name": name, "type": ty })).collect::<Vec<_>>();
    let arm = |event: &str, effects: Json| json!({ "from": "ready", "to": "ready", "event": event, "effects": effects });
    let ready = json!([{ "name": "ready", "isInitial": true }]);
    let mut config = json!({ "maxOpen": { "type": "number", "default": most_open } });
    if ensures {
        config["queryCapabilities"] = json!({ "type": "object", "default": { "leaves": ["compare"], "combinators": ["all"], "compareOps": ["=="], "orderableFields": { "kind": "every-field" }, "window": true, "exactTotal": true, "indexes": "runtime", "schema": true } });
    }
    let driver = json!({ "name": "RowsDriver", "linkedEntity": "Flight",
        "emits": [{ "event": "ROW_FOUND" }, { "event": "ROWS_INDEXES_ENSURED" }],
        "config": config,
        "stateMachine": { "states": ready, "transitions": [
            arm("ROW_READ", json!([["set", "@entity.key", "@payload.key"], ["set", "@entity.asked", "@payload.id"], ["call-service", "svc", "connect", { "id": "@entity.asked" }, { "emit": { "success": "CONNECTED" } }]])),
            arm("ROWS_ENSURE_INDEXES", json!([["set", "@entity.key", "@payload.key"], ["call-service", "svc", "ensure", { "id": "@payload.entityType" }, { "emit": { "success": "ENSURED" } }]])),
            arm("ENSURED", json!([["emit", "ROWS_INDEXES_ENSURED", { "key": "@entity.key" }]])),
            arm("CONNECTED", json!([["emit", "ROW_FOUND", { "key": "@entity.key", "row": { "id": "@entity.asked" } }]]))
        ] } });
    let finder = json!({ "name": "Finder", "linkedEntity": "Member", "emits": [{ "event": "HIT" }, { "event": "MISS" }],
        "stateMachine": { "states": ready, "transitions": [arm("FIND", json!([["fetch", "Member", { "id": "@payload.id", "emit": { "success": "HIT", "failure": "MISS" } }]]))] } });
    let open = json!({ "create_anyone": true });
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
        { "name": "Main",
          "entity": { "name": "Member", "persistence": "persistent", "store": "Rows", "read_policy": true, "access_waivers": open, "update_policy": true, "delete_policy": true, "fields": fields(&[("id", "string")]) },
          "traits": [finder] },
        { "name": "Rows",
          "entity": { "name": "Flight", "persistence": "runtime", "read_policy": true, "access_waivers": open, "update_policy": true, "delete_policy": true, "fields": fields(&[("id", "string"), ("key", "string"), ("asked", "string")]) },
          "traits": [driver],
          "pages": [{ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

/// Requests driven by hand; the test is the driver's host and holds every `connect` until told to answer.
struct Asks {
    server: EmbeddedServer,
    connecting: Vec<(String, ServerProgress)>,
    queued: HashMap<u64, String>,
    heard: Vec<(String, String)>,
    most_open: usize,
    ensured: usize,
}

impl Asks {
    fn start(&mut self, session: &str) {
        let request = EventRequest {
            event: "FIND".to_string(),
            target_trait: Some("Finder".to_string()),
            client_id: Some(session.to_string()),
            payload: Some(from_json_value::<Value>(&json!({ "id": format!("row-{session}") })).unwrap()),
            ..Default::default()
        };
        let progress = self.server.start("Main", request).unwrap();
        self.run(session.to_string(), progress);
        self.pump();
    }

    fn run(&mut self, name: String, progress: ServerProgress) {
        match progress {
            ServerProgress::Done(response) => {
                let told = response.emitted_events.iter().map(|e| e.event.to_string()).filter(|e| ["HIT", "MISS"].contains(&e.as_str()));
                self.heard.extend(told.map(|e| (name.clone(), e)));
            }
            ServerProgress::Queued { ticket } => {
                self.queued.insert(ticket, name);
            }
            awaiting => {
                self.connecting.push((name, awaiting));
                self.most_open = self.most_open.max(self.connecting.len());
            }
        }
    }

    fn pump(&mut self) {
        while let Some((ticket, progress)) = self.server.next() {
            let name = self.queued.get(&ticket).cloned().unwrap_or_else(|| "other".to_string());
            match progress {
                Ok(progress) => self.run(name, progress),
                Err(error) => self.heard.push((name, format!("ENDED {error}"))),
            }
        }
    }

    /// Answer the oldest open `connect`, and run what that lets go on.
    fn answer_one(&mut self) {
        let (name, progress) = self.connecting.remove(0);
        let ServerProgress::Await { flight, requests } = progress else { unreachable!() };
        let replies = requests
            .into_iter()
            .map(|p| {
                let IoRequest::CallService { method, .. } = &p.request else { panic!("an unexpected ask: {:?}", p.request) };
                self.ensured += usize::from(method == "ensure");
                IoReply { id: p.id, answer: IoAnswer::Service(Ok(from_json_value::<Value>(&json!({})).unwrap())) }
            })
            .collect();
        let next = self.server.resume(flight, replies).unwrap();
        self.run(name, next);
        self.pump();
    }
}

fn asks(count: usize, most_open: usize) -> Asks {
    asks_of(driver_schema(most_open, false), count)
}

fn asks_of(schema: OrbitalSchema, count: usize) -> Asks {
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let sessions: Vec<String> = (0..count).map(|n| format!("tab-{n}")).collect();
    for session in &sessions {
        crate::support::mount_session(&server, "Main", session);
    }
    let mut asks = Asks { server, connecting: Vec::new(), queued: HashMap::new(), heard: Vec::new(), most_open: 0, ensured: 0 };
    for session in &sessions {
        asks.start(session);
    }
    asks
}

#[test]
fn a_drivers_max_open_holds_across_every_ask() {
    let mut asks = asks(5, LIMIT);
    assert_eq!(asks.connecting.len(), LIMIT, "asks past the limit connected");
    while !asks.connecting.is_empty() {
        asks.answer_one();
    }
    assert_eq!(asks.most_open, LIMIT);
    let mut hit: Vec<_> = asks.heard.clone();
    hit.sort();
    assert_eq!(hit, (0..5).map(|n| (format!("tab-{n}"), "HIT".to_string())).collect::<Vec<_>>(), "an ask that waited for a slot was never answered");
}

#[test]
fn control_asks_within_the_limit_connect_at_once() {
    assert_eq!(asks(LIMIT, LIMIT).connecting.len(), LIMIT);
}

#[test]
fn control_a_driver_that_states_no_limit_is_not_held() {
    assert_eq!(asks(5, 0).connecting.len(), 5);
}

#[test]
fn runs_that_start_while_a_table_is_being_ensured_share_that_ensure() {
    let mut asks = asks_of(driver_schema(0, true), 5);
    assert_eq!(asks.connecting.len(), 1, "each run ensured the same table for itself");
    while !asks.connecting.is_empty() {
        asks.answer_one();
    }
    assert_eq!(asks.ensured, 1);
    assert_eq!(asks.heard.iter().filter(|(_, event)| event == "HIT").count(), 5, "a run that shared the ensure went on with its own read: {:?}", asks.heard);
}
