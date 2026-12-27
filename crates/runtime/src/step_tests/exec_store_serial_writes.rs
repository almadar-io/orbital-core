// EXEC-STORE-4 (owner 2026-12-25, "the driver declares it, the kernel orders"): a store driver that declares its writes to
// one collection run one at a time has them run in arrival order, each after the one before has landed; reads are not
// held; a driver that declares nothing is untouched.
//
// The driver below is std-row-store-file in miniature: a write reads the whole "file", then writes back what it read plus
// its row. The file is the test host's, and a write-back lands when the test answers it.
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest, PendingRequest};
use serde_json::{json, Value as Json};
use std::collections::HashMap;

/// The `writeCapabilities` key that declares serial writes.
const DECLARED_SERIAL_WRITES: &str = "serialWrites";

fn file_driver_schema(declares: bool) -> OrbitalSchema {
    let mut write_capabilities = json!({
        "guards": { "leaves": [], "combinators": [], "compareOps": [] },
        "conditional": true, "returnsRow": true, "stopRuns": true, "atomicBatch": true });
    if declares {
        write_capabilities[DECLARED_SERIAL_WRITES] = json!(true);
    }
    let fields = |names: &[&str]| names.iter().map(|name| json!({ "name": name, "type": "string" })).collect::<Vec<_>>();
    let arm = |event: &str, effects: Json| json!({ "from": "ready", "to": "ready", "event": event, "effects": effects });
    let guarded = |event: &str, guard: Json, effects: Json| json!({ "from": "ready", "to": "ready", "event": event, "guard": guard, "effects": effects });
    let read_all = |then: &str| json!(["call-service", "svc", "readAll", {}, { "emit": { "success": then } }]);
    // A call-service answer reaches its success route as `{ value }` (EXEC-QUEUE-13).
    let there = json!(["array/includes", "@payload.value.rows", "@entity.asked"]);
    let absent = json!(["not", ["array/includes", "@payload.value.rows", "@entity.asked"]]);
    let written_id = json!(["object/get", ["object/get", ["array/nth", "@payload.batch.ops", 0], "data"], "id"]);
    let events: Vec<Json> = ["ROW_READ", "ROWS_WRITE", "READ_LOADED", "WRITE_LOADED", "WROTE", "NOT_WROTE", "NESTED"].iter().map(|e| json!({ "key": e, "name": e })).collect();
    // A write of the row `outer` first writes the row `inner` into the same collection, from the driver's own pass.
    let outer = json!(["=", written_id.clone(), "outer"]);
    let not_outer = json!(["not", outer.clone()]);
    let driver = json!({ "name": "RowsDriver", "linkedEntity": "Flight",
        "config": { "writeCapabilities": { "type": "object", "default": write_capabilities } },
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "events": events, "transitions": [
            arm("ROW_READ", json!([["set", "@entity.key", "@payload.key"], ["set", "@entity.asked", "@payload.id"], read_all("READ_LOADED")])),
            guarded("READ_LOADED", there.clone(), json!([["emit", "ROW_FOUND", { "key": "@entity.key", "row": { "id": "@entity.asked" } }]])),
            guarded("READ_LOADED", absent.clone(), json!([["emit", "ROW_FOUND", { "key": "@entity.key" }]])),
            guarded("ROWS_WRITE", not_outer, json!([["set", "@entity.key", "@payload.key"], ["set", "@entity.asked", written_id.clone()], read_all("WRITE_LOADED")])),
            guarded("ROWS_WRITE", outer, json!([["set", "@entity.key", "@payload.key"], ["set", "@entity.asked", written_id], ["persist", "create", "Member", { "id": "inner" }, { "emit": { "success": "NESTED" } }]])),
            arm("NESTED", json!([read_all("WRITE_LOADED")])),
            guarded("WRITE_LOADED", there, json!([["emit", "ROWS_WRITTEN", { "key": "@entity.key", "outcomes": [{ "kind": "duplicate-id" }] }]])),
            guarded("WRITE_LOADED", absent, json!([["call-service", "svc", "writeAll", { "rows": ["array/append", "@payload.value.rows", "@entity.asked"] }, { "emit": { "success": "WROTE", "failure": "NOT_WROTE" } }]])),
            arm("NOT_WROTE", json!([["emit", "STORE_FAILED", { "key": "@entity.key", "message": "@payload.error" }]])),
            arm("WROTE", json!([["emit", "ROWS_WRITTEN", { "key": "@entity.key", "outcomes": [{ "kind": "created", "row": { "id": "@entity.asked" } }] }]]))
        ] } });
    let gate_arm = |event: &str, effects: Json| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let gate = json!({ "name": "Gate", "linkedEntity": "Member",
        "emits": [{ "event": "MADE" }, { "event": "REFUSED" }, { "event": "HIT" }, { "event": "MISS" }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            gate_arm("ADD", json!([["persist", "create", "Member", { "id": "@payload.id" }, { "emit": { "success": "MADE", "failure": "REFUSED" } }]])),
            gate_arm("FIND", json!([["fetch", "Member", { "id": "@payload.id", "emit": { "success": "HIT", "failure": "MISS" } }]]))
        ] } });
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
        { "name": "Main",
          "entity": { "name": "Member", "persistence": "persistent", "store": "Rows", "read_policy": true,
              "access_waivers": { "create_anyone": true }, "update_policy": true, "delete_policy": true, "fields": fields(&["id"]) },
          "traits": [gate] },
        { "name": "Rows",
          "entity": { "name": "Flight", "persistence": "runtime", "read_policy": true,
              "access_waivers": { "create_anyone": true }, "update_policy": true, "delete_policy": true, "fields": fields(&["id", "key", "asked"]) },
          "traits": [driver],
          "pages": [{ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

fn is_write_back(pending: &PendingRequest) -> bool {
    matches!(&pending.request, IoRequest::CallService { method, .. } if method == "writeAll")
}

/// Requests driven by hand, with the test as the driver's host.
struct Files {
    server: EmbeddedServer,
    file: Vec<Json>,
    held: Vec<(&'static str, ServerProgress)>,
    queued: HashMap<u64, &'static str>,
    heard: HashMap<&'static str, Vec<String>>,
    /// How many of the next write-backs the host fails.
    failing: usize,
}

impl Files {
    fn new(declares: bool, sessions: &[&str]) -> Files {
        let server = EmbeddedServer::new(file_driver_schema(declares), crate::support::SCHEDULER).unwrap();
        for session in sessions {
            crate::support::mount_session(&server, "Main", session);
        }
        Files { server, file: Vec::new(), held: Vec::new(), queued: Default::default(), heard: Default::default(), failing: 0 }
    }

    /// Send `name`'s request and run it and the work the server hands out; `hold` leaves every write-back unanswered.
    fn start(&mut self, name: &'static str, session: &str, event: &str, id: &str, hold: bool) {
        let request = EventRequest {
            event: event.to_string(),
            target_trait: Some("Gate".to_string()),
            client_id: Some(session.to_string()),
            payload: Some(from_json_value::<Value>(&json!({ "id": id })).unwrap()),
            ..Default::default()
        };
        let progress = self.server.start("Main", request).unwrap();
        self.run(name, progress, hold);
    }

    fn run(&mut self, name: &'static str, mut progress: ServerProgress, hold: bool) {
        loop {
            progress = match progress {
                ServerProgress::Done(response) => {
                    let told = response.emitted_events.iter().map(|e| e.event.to_string()).filter(|e| ["MADE", "REFUSED", "HIT", "MISS"].contains(&e.as_str()));
                    self.heard.entry(name).or_default().extend(told);
                    return;
                }
                ServerProgress::Queued { ticket } => {
                    self.queued.insert(ticket, name);
                    self.pump(hold);
                    return;
                }
                ServerProgress::Await { flight, requests } => {
                    if hold && requests.iter().any(is_write_back) {
                        self.held.push((name, ServerProgress::Await { flight, requests }));
                        return;
                    }
                    let replies = requests.into_iter().map(|p| IoReply { id: p.id, answer: self.answer(&p.request) }).collect();
                    match self.server.resume(flight, replies) {
                        Ok(next) => next,
                        Err(_) => {
                            self.heard.entry(name).or_default().push("ENDED".to_string());
                            return;
                        }
                    }
                }
            };
        }
    }

    fn answer(&mut self, request: &IoRequest) -> IoAnswer {
        let IoRequest::CallService { method, args, .. } = request else { panic!("an unexpected ask: {request:?}") };
        let out = match method.as_str() {
            "readAll" => json!({ "rows": self.file }),
            "writeAll" if self.failing > 0 => {
                self.failing -= 1;
                return IoAnswer::Service(Err("disk full".to_string()));
            }
            "writeAll" => {
                self.file = serde_json::to_value(args).unwrap()["rows"].as_array().expect("the rows written back").clone();
                json!({})
            }
            other => panic!("an unexpected call: {other}"),
        };
        IoAnswer::Service(Ok(from_json_value::<Value>(&out).unwrap()))
    }

    fn pump(&mut self, hold: bool) {
        while let Some((ticket, progress)) = self.server.next() {
            let name = self.queued.get(&ticket).copied().unwrap_or("other");
            match progress {
                Ok(progress) => self.run(name, progress, hold),
                Err(_) => self.heard.entry(name).or_default().push("ENDED".to_string()),
            }
        }
    }

    /// Answer the held write-backs in the order they were asked, and run everything behind them.
    fn release(&mut self) {
        loop {
            self.pump(false);
            if self.held.is_empty() {
                return;
            }
            let (name, progress) = self.held.remove(0);
            self.run(name, progress, false);
        }
    }

    fn heard(&self, name: &str) -> Vec<String> {
        self.heard.get(name).cloned().unwrap_or_default()
    }
}

/// `a` creates `first` and `b` creates `second`; `a`'s write-back is still out when `b` arrives.
fn two_creates(declares: bool, first: &str, second: &str) -> Files {
    let mut files = Files::new(declares, &["tab-a", "tab-b"]);
    files.start("a", "tab-a", "ADD", first, true);
    assert_eq!(files.held.len(), 1, "control: the first write is waiting on its write-back");
    files.start("b", "tab-b", "ADD", second, true);
    files.release();
    files
}

#[test]
fn two_creates_of_different_ids_both_stay_in_a_serial_drivers_file() {
    let files = two_creates(true, "a", "b");
    assert_eq!((files.heard("a"), files.heard("b")), (vec!["MADE".to_string()], vec!["MADE".to_string()]), "control: both are reported created");
    assert_eq!(files.file, vec![json!("a"), json!("b")], "the second write-back erased the first row");
}

#[test]
fn two_creates_of_one_id_on_a_serial_driver_report_one_created_and_one_duplicate() {
    let files = two_creates(true, "x", "x");
    assert_eq!(files.heard("a"), vec!["MADE".to_string()]);
    assert_eq!(files.heard("b"), vec!["REFUSED".to_string()], "the second create read the file before the first landed");
    assert_eq!(files.file, vec![json!("x")]);
}

#[test]
fn control_a_driver_that_declares_nothing_runs_its_writes_together() {
    let files = two_creates(false, "a", "b");
    assert_eq!((files.heard("a"), files.heard("b")), (vec!["MADE".to_string()], vec!["MADE".to_string()]));
    assert_eq!(files.file, vec![json!("b")], "both read the empty file, and the later write-back stands");
}

#[test]
fn control_a_read_is_not_held_behind_a_serial_drivers_open_write() {
    let mut files = Files::new(true, &["tab-a", "tab-b"]);
    files.start("a", "tab-a", "ADD", "a", true);
    assert_eq!(files.held.len(), 1, "control: the write is waiting on its write-back");
    files.start("f", "tab-b", "FIND", "a", true);
    assert_eq!(files.heard("f"), vec!["MISS".to_string()], "the read answered while the write was open");
    files.release();
    assert_eq!(files.file, vec![json!("a")]);
}

#[test]
fn a_failed_first_write_releases_the_write_behind_it() {
    let mut files = Files::new(true, &["tab-a", "tab-b"]);
    files.start("a", "tab-a", "ADD", "a", true);
    assert_eq!(files.held.len(), 1, "control: the first write is waiting on its write-back");
    files.start("b", "tab-b", "ADD", "b", true);
    assert_eq!(files.held.len(), 1, "the second write asked for its write-back before the first left");
    files.failing = 1;
    files.release();
    assert_eq!((files.heard("a"), files.heard("b")), (vec!["REFUSED".to_string()], vec!["MADE".to_string()]));
    assert_eq!(files.file, vec![json!("b")]);
}

#[test]
fn registering_the_program_again_drops_a_held_write() {
    let mut files = Files::new(true, &["tab-a", "tab-b"]);
    files.start("a", "tab-a", "ADD", "a", true);
    assert_eq!(files.held.len(), 1, "control: the first write is waiting on its write-back");
    files.start("b", "tab-b", "ADD", "b", true);
    files.server.kernel().reregister_schema(file_driver_schema(true)).unwrap();
    files.release();
    for name in ["a", "b"] {
        assert!(files.heard.contains_key(name), "`{name}` is left unanswered: {:?}", files.heard);
        assert!(!files.heard(name).contains(&"MADE".to_string()), "`{name}`: {:?}", files.heard);
    }
    assert!(!files.file.contains(&json!("b")), "the held write reached the host: {:?}", files.file);
}

#[test]
fn a_serial_drivers_own_write_into_its_collection_does_not_hang() {
    let mut files = Files::new(true, &["tab-a"]);
    files.start("a", "tab-a", "ADD", "outer", false);
    files.pump(false);
    assert_eq!(files.heard("a"), vec!["MADE".to_string()]);
    assert_eq!(files.file, vec![json!("inner"), json!("outer")]);
}

// G-ORBITAL-CORE-702: registering a driver again drops its old serial mark.
fn file_driver_schema_without_capabilities() -> OrbitalSchema {
    let mut program = serde_json::to_value(file_driver_schema(false)).unwrap();
    program["orbitals"][1]["traits"][0].as_object_mut().unwrap().remove("config");
    from_json_value(&program).unwrap()
}

fn creates_after_reregistering(next: OrbitalSchema) -> Files {
    let mut files = Files::new(true, &["tab-a", "tab-b"]);
    files.server.kernel().reregister_schema(next).unwrap();
    for session in ["tab-a", "tab-b"] {
        crate::support::mount_session(&files.server, "Main", session);
    }
    files.start("a", "tab-a", "ADD", "a", true);
    files.start("b", "tab-b", "ADD", "b", true);
    files.release();
    files
}

#[test]
fn control_a_driver_first_registered_with_no_write_capabilities_is_not_serial() {
    let server = EmbeddedServer::new(file_driver_schema_without_capabilities(), crate::support::SCHEDULER).unwrap();
    for session in ["tab-a", "tab-b"] {
        crate::support::mount_session(&server, "Main", session);
    }
    let mut files = Files { server, file: Vec::new(), held: Vec::new(), queued: Default::default(), heard: Default::default(), failing: 0 };
    files.start("a", "tab-a", "ADD", "a", true);
    files.start("b", "tab-b", "ADD", "b", true);
    files.release();
    assert_eq!(files.file, vec![json!("b")]);
}

#[test]
fn control_a_driver_registered_again_with_serial_writes_becomes_serial() {
    let mut files = Files::new(false, &["tab-a", "tab-b"]);
    files.server.kernel().reregister_schema(file_driver_schema(true)).unwrap();
    for session in ["tab-a", "tab-b"] {
        crate::support::mount_session(&files.server, "Main", session);
    }
    files.start("a", "tab-a", "ADD", "a", true);
    files.start("b", "tab-b", "ADD", "b", true);
    files.release();
    assert_eq!(files.file, vec![json!("a"), json!("b")]);
}

#[test]
fn a_driver_registered_again_with_no_write_capabilities_is_no_longer_serial() {
    assert_eq!(creates_after_reregistering(file_driver_schema_without_capabilities()).file, vec![json!("b")]);
}

#[test]
fn control_a_driver_registered_again_without_serial_writes_is_no_longer_serial() {
    assert_eq!(creates_after_reregistering(file_driver_schema(false)).file, vec![json!("b")]);
}
