// A tab reloads while its session's store asks are in flight: the old page's stream and requests are dropped, the new one
// has the same session name and a client kernel of its own. The test is the store's host and answers when it chooses, so
// "answered" is a number of answers, not a wait: a request left open with no ask out is a hang.
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, RequestPlace};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest, PendingRequest};
use serde_json::{json, Value as Json};
use std::collections::{BTreeSet, HashMap};

const LOADS: u64 = 50;
const REQUESTS: u64 = 6;
/// Far past what one load needs: more answers than this and the requests are not converging.
const ANSWERS: usize = 20_000;

fn schema(most_open: usize, ensures: bool) -> OrbitalSchema {
    let fields = |names: &[&str]| names.iter().map(|name| json!({ "name": name, "type": "string" })).collect::<Vec<_>>();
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
    let read = |entity: &str, id: Json| json!(["fetch", entity, { "id": id, "emit": { "success": "HIT", "failure": "MISS" } }]);
    let finder = json!({ "name": "Finder", "linkedEntity": "Member", "emits": [{ "event": "HIT" }, { "event": "MISS" }],
        "stateMachine": { "states": ready, "events": [{ "key": "INIT" }, { "key": "FIND", "input": true }], "transitions": [
            arm("INIT", json!([read("Member", json!("m")), read("Note", json!("n")), read("Room", json!("r"))])),
            arm("FIND", json!([read("Member", json!("@payload.id"))]))
        ] } });
    let open = json!({ "create_anyone": true });
    let row = |name: &str| json!({ "name": name, "persistence": "persistent", "store": "Rows", "read_policy": true, "access_waivers": open, "update_policy": true, "delete_policy": true, "fields": fields(&["id"]) });
    let orbital = |name: &str, entity: Json, traits: Json, page: Json| json!({ "name": name, "entity": entity, "traits": traits, "pages": [page] });
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
        orbital("Main", row("Member"), json!([finder]), json!({ "name": "Chat", "path": "/chat", "traits": [{ "ref": "Finder" }] })),
        { "name": "Notes", "entity": row("Note"), "traits": [] },
        { "name": "Spaces", "entity": row("Room"), "traits": [] },
        orbital("Rows",
            json!({ "name": "Flight", "persistence": "runtime", "read_policy": true, "access_waivers": open, "update_policy": true, "delete_policy": true, "fields": fields(&["id", "key", "asked"]) }),
            json!([driver]),
            json!({ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }))
    ] }))
    .unwrap()
}

/// (load, number) of a request the browser sent; `None` for work the kernel queued of its own.
type Who = Option<(u64, u64)>;

struct Browser {
    server: EmbeddedServer,
    asks: Vec<(Who, u64, Vec<PendingRequest>)>,
    queued: HashMap<u64, Who>,
    unanswered: BTreeSet<(u64, u64)>,
    refused: Vec<((u64, u64), String)>,
    random: u64,
}

impl Browser {
    fn new(seed: u64, most_open: usize, ensures: bool) -> Self {
        let server = EmbeddedServer::new(schema(most_open, ensures), crate::support::SCHEDULER).unwrap();
        Self { server, asks: Vec::new(), queued: HashMap::new(), unanswered: BTreeSet::new(), refused: Vec::new(), random: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1 }
    }

    fn below(&mut self, below: u64) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        self.random % below
    }

    fn answered(&mut self, who: Who, refused: Option<String>) {
        let Some(who) = who else { return };
        self.unanswered.remove(&who);
        self.refused.extend(refused.map(|why| (who, why)));
    }

    fn progress(&mut self, who: Who, progress: ServerProgress) {
        match progress {
            ServerProgress::Done(response) => {
                let refused = (!response.success).then(|| format!("{response:?}"));
                self.answered(who, refused);
            }
            ServerProgress::Queued { ticket } => {
                self.queued.insert(ticket, who);
            }
            ServerProgress::Await { flight, requests } => self.asks.push((who, flight, requests)),
        }
    }

    fn pump(&mut self) {
        while let Some((ticket, progress)) = self.server.next() {
            let who = self.queued.remove(&ticket).flatten();
            match progress {
                Ok(progress) => self.progress(who, progress),
                Err(error) => self.answered(who, Some(error.to_string())),
            }
        }
    }

    /// The store answers one of the asks that are out, any of them.
    fn answer_one(&mut self) {
        let at = self.below(self.asks.len() as u64) as usize;
        let (who, flight, requests) = self.asks.remove(at);
        let replies = requests
            .into_iter()
            .map(|pending| {
                let IoRequest::CallService { .. } = &pending.request else { panic!("an unexpected ask: {:?}", pending.request) };
                IoReply { id: pending.id, answer: IoAnswer::Service(Ok(from_json_value::<Value>(&json!({})).unwrap())) }
            })
            .collect();
        match self.server.resume(flight, replies) {
            Ok(progress) => self.progress(who, progress),
            Err(error) => self.answered(who, Some(error.to_string())),
        }
        self.pump();
    }

    /// The page's requests: its mount and five clicks, numbered by a client kernel of its own, sent without waiting and
    /// arriving in any order. `lost` never arrives.
    fn load(&mut self, load: u64, lost: Option<u64>) {
        let mut order: Vec<u64> = (1..=REQUESTS).collect();
        if self.below(3) == 0 {
            for at in (1..order.len()).rev() {
                let other = self.below(at as u64 + 1) as usize;
                order.swap(at, other);
            }
        }
        for number in order {
            if Some(number) == lost {
                continue;
            }
            let place = Some(RequestPlace { by: format!("kernel-{load}"), number, floor: 1 });
            let client_id = Some("ana".to_string());
            let request = if number == 1 {
                let mount = from_json_value(&json!([{ "trait": "Finder", "event": "INIT" }])).unwrap();
                EventRequest { event: "INIT".to_string(), mount: Some(mount), route: Some("/chat".to_string()), client_id, order: place, ..Default::default() }
            } else {
                let payload = from_json_value(&json!({ "id": format!("row-{}", number % 3) })).unwrap();
                EventRequest { event: "FIND".to_string(), target_trait: Some("Finder".to_string()), payload: Some(payload), client_id, order: place, ..Default::default() }
            };
            self.unanswered.insert((load, number));
            match self.server.start("Main", request) {
                Ok(progress) => self.progress(Some((load, number)), progress),
                Err(error) => self.answered(Some((load, number)), Some(error.to_string())),
            }
            self.pump();
        }
    }

    /// Answer the store until every request of `load` is answered.
    fn settle(&mut self, load: u64) {
        let mut answers = 0;
        while self.unanswered.iter().any(|(of, _)| *of == load) {
            assert!(
                !self.asks.is_empty(),
                "load {load} hangs with no store ask out: unanswered {:?}, queued {:?}, refused {:?}",
                self.unanswered, self.queued, self.refused
            );
            answers += 1;
            assert!(answers < ANSWERS, "load {load} never converges: unanswered {:?}", self.unanswered);
            self.answer_one();
        }
    }
}

fn reloads(most_open: usize, ensures: bool, reload: bool) {
    for seed in 1..=8u64 {
        let mut browser = Browser::new(seed, most_open, ensures);
        let mut stream = browser.server.open_session_stream("ana");
        let mut lossy = BTreeSet::new();
        for load in 1..=LOADS {
            let lost = (reload && load < LOADS && browser.below(4) == 0).then(|| 1 + browser.below(REQUESTS));
            if lost.is_some() {
                lossy.insert(load);
            }
            browser.load(load, lost);
            if (!reload || load % 10 == 0) && lost.is_none() {
                browser.settle(load);
            }
            if load == LOADS {
                break;
            }
            // Some of the store's answers land, then the tab goes: its stream drops and it reads no answer.
            let landing = browser.below(2 * REQUESTS);
            for _ in 0..landing {
                if browser.asks.is_empty() {
                    break;
                }
                browser.answer_one();
            }
            if !reload {
                continue;
            }
            // The new page's stream opens before the old one is seen to drop, or after it with answers in between.
            if browser.below(2) == 0 {
                let next = browser.server.open_session_stream("ana");
                browser.server.close_session_stream(stream);
                stream = next;
            } else {
                browser.server.close_session_stream(stream);
                browser.pump();
                for _ in 0..browser.below(2 * REQUESTS) {
                    if browser.asks.is_empty() {
                        break;
                    }
                    browser.answer_one();
                }
                stream = browser.server.open_session_stream("ana");
            }
            browser.pump();
        }
        browser.settle(LOADS);
        // Every request that arrived, of every load whose numbers have no gap, is answered too.
        while !browser.asks.is_empty() {
            browser.answer_one();
        }
        let left: Vec<_> = browser.unanswered.iter().filter(|(load, _)| !lossy.contains(load)).collect();
        assert!(left.is_empty(), "seed {seed}: never answered {left:?}, queued {:?}", browser.queued);
    }
}

#[test]
fn a_page_reloaded_over_store_asks_in_flight_is_answered() {
    reloads(0, false, true);
}

#[test]
fn a_page_reloaded_over_a_bounded_driver_is_answered() {
    for most_open in [1, 2, 8] {
        reloads(most_open, false, true);
    }
}

#[test]
fn a_page_reloaded_over_shared_table_set_ups_is_answered() {
    for most_open in [0, 1, 8] {
        reloads(most_open, true, true);
    }
}

#[test]
fn control_a_page_that_is_not_reloaded_is_answered() {
    reloads(1, true, false);
}
