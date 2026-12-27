//! EXEC-STORE-4/6/7/8: what a program sees of a store driver's open asks, kept reads and held writes, through the public
//! doors only, so the same tests hold whoever inside the kernel owns those calls.

use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, PendingRequest};
use serde_json::{json, Value as Json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(60);

/// Run `test` on a thread of its own: a hang fails instead of stopping the suite.
fn limited(test: impl FnOnce() + Send + 'static) {
    let (tx, rx) = channel();
    let thread = std::thread::spawn(move || {
        test();
        let _ = tx.send(());
    });
    match rx.recv_timeout(BOUND) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the test did not end within {BOUND:?}"),
        Err(RecvTimeoutError::Disconnected) => {
            if let Err(panic) = thread.join() {
                std::panic::resume_unwind(panic);
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Declared {
    serial: bool,
    max_open: usize,
    max_age_ms: Option<u64>,
}

/// `Gate` adds and finds `Member` rows of the `Rows` store. Its driver reads the host's "file" for a read, and reads then
/// writes it back for a write. A read the host answers with `nest` first reads the same row from the same store.
fn program(declared: Declared) -> OrbitalSchema {
    let mut write_capabilities = json!({
        "guards": { "leaves": [], "combinators": [], "compareOps": [] },
        "conditional": true, "returnsRow": true, "stopRuns": true, "atomicBatch": true });
    if declared.serial {
        write_capabilities["serialWrites"] = json!(true);
    }
    let fields = |names: &[&str]| names.iter().map(|name| json!({ "name": name, "type": "string" })).collect::<Vec<_>>();
    let arm = |event: &str, effects: Json| json!({ "from": "ready", "to": "ready", "event": event, "effects": effects });
    let guarded = |event: &str, guard: Json, effects: Json| json!({ "from": "ready", "to": "ready", "event": event, "guard": guard, "effects": effects });
    let read_file = || json!(["call-service", "svc", "readAll", { "id": "@entity.asked" }, { "emit": { "success": "READ_LOADED", "failure": "READ_FAILED" } }]);
    let load = |then: &str| json!(["call-service", "svc", "loadForWrite", {}, { "emit": { "success": then } }]);
    let found = |row: bool| {
        let mut reply = json!({ "key": "@entity.key" });
        if row {
            reply["row"] = json!({ "id": "@entity.asked" });
        }
        if let Some(ms) = declared.max_age_ms {
            reply["maxAgeMs"] = json!(ms);
        }
        json!([["emit", "ROW_FOUND", reply]])
    };
    let nest = json!(["=", "@payload.value.nest", true]);
    let plain = json!(["not", nest.clone()]);
    let there = json!(["array/includes", "@payload.value.rows", "@entity.asked"]);
    let absent = json!(["not", there.clone()]);
    let written_id = json!(["object/get", ["object/get", ["array/nth", "@payload.batch.ops", 0], "data"], "id"]);
    let outer = json!(["=", written_id.clone(), "outer"]);
    let not_outer = json!(["not", outer.clone()]);
    let events: Vec<Json> = ["ROW_READ", "ROWS_WRITE", "READ_LOADED", "READ_FAILED", "WRITE_LOADED", "WROTE", "NOT_WROTE", "NESTED"]
        .iter()
        .map(|e| json!({ "key": e, "name": e }))
        .collect();
    let driver = json!({ "name": "RowsDriver", "linkedEntity": "Flight",
        "config": {
            "writeCapabilities": { "type": "object", "default": write_capabilities },
            "maxOpen": { "type": "number", "default": declared.max_open } },
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "events": events, "transitions": [
            arm("ROW_READ", json!([["set", "@entity.key", "@payload.key"], ["set", "@entity.asked", "@payload.id"], read_file()])),
            guarded("READ_LOADED", nest, json!([["fetch", "Member", { "id": "@entity.asked", "emit": { "success": "NESTED", "failure": "NESTED" } }]])),
            guarded("READ_LOADED", json!(["and", plain.clone(), there.clone()]), found(true)),
            guarded("READ_LOADED", json!(["and", plain, absent.clone()]), found(false)),
            arm("READ_FAILED", json!([["emit", "STORE_FAILED", { "key": "@entity.key", "message": "@payload.error" }]])),
            guarded("ROWS_WRITE", not_outer, json!([["set", "@entity.key", "@payload.key"], ["set", "@entity.asked", written_id.clone()], load("WRITE_LOADED")])),
            guarded("ROWS_WRITE", outer, json!([["set", "@entity.key", "@payload.key"], ["set", "@entity.asked", written_id], ["persist", "create", "Member", { "id": "inner" }, { "emit": { "success": "NESTED" } }]])),
            arm("NESTED", json!([["if", ["=", "@entity.asked", "outer"], load("WRITE_LOADED"), read_file()]])),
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

#[derive(Clone, Copy, PartialEq)]
enum Reply {
    Ok,
    Nest,
    Fail,
}

/// A driver ask the host holds, with the file as it was when the ask was made.
struct Out {
    name: &'static str,
    flight: u64,
    requests: Vec<PendingRequest>,
    file: Vec<Json>,
}

/// The test is the driver's host: nothing is answered until the test says so.
struct Host {
    server: EmbeddedServer,
    /// The server told that it has something to run or take.
    told: Arc<AtomicBool>,
    file: Vec<Json>,
    out: Vec<Out>,
    queued: HashMap<u64, &'static str>,
    heard: Vec<(&'static str, String, String)>,
}

impl Host {
    fn new(declared: Declared, rows: &[&str]) -> Host {
        let server = EmbeddedServer::new(program(declared), crate::support::SCHEDULER).unwrap();
        for session in ["a", "b", "c", "d"] {
            crate::support::mount_session(&server, "Main", session);
        }
        let told = Arc::new(AtomicBool::new(false));
        let tells = Arc::clone(&told);
        server.on_ready(Arc::new(move || tells.store(true, Ordering::SeqCst)));
        Host { server, told, file: rows.iter().map(|r| json!(r)).collect(), out: Vec::new(), queued: HashMap::new(), heard: Vec::new() }
    }

    /// The session is named as its requests are reported.
    fn send(&mut self, session: &'static str, event: &str, id: &str) {
        let request = EventRequest {
            event: event.to_string(),
            target_trait: Some("Gate".to_string()),
            client_id: Some(session.to_string()),
            payload: Some(from_json_value::<Value>(&json!({ "id": id })).unwrap()),
            ..Default::default()
        };
        let progress = self.server.start("Main", request).unwrap();
        self.progress(session, progress);
        self.pump();
    }

    fn done(&mut self, name: &'static str, response: EventResponse) {
        for emitted in &response.emitted_events {
            let event = emitted.event.to_string();
            if ["HIT", "MISS", "MADE", "REFUSED"].contains(&event.as_str()) {
                self.heard.push((name, event, format!("{:?}", emitted.payload)));
            }
        }
    }

    fn progress(&mut self, name: &'static str, progress: ServerProgress) {
        match progress {
            ServerProgress::Done(response) => self.done(name, response),
            ServerProgress::Queued { ticket } => {
                self.queued.insert(ticket, name);
            }
            ServerProgress::Await { flight, requests } => self.out.push(Out { name, flight, requests, file: self.file.clone() }),
        }
    }

    /// Take what the server has, and again as long as it tells there is more.
    fn pump(&mut self) {
        loop {
            self.told.store(false, Ordering::SeqCst);
            while let Some((ticket, progress)) = self.server.next() {
                let name = self.queued.get(&ticket).copied().unwrap_or("other");
                match progress {
                    Ok(progress) => self.progress(name, progress),
                    Err(error) => self.heard.push((name, "ENDED".to_string(), error.to_string())),
                }
            }
            if !self.told.load(Ordering::SeqCst) {
                return;
            }
        }
    }

    fn method(&self, at: usize) -> &str {
        match &self.out[at].requests[0].request {
            IoRequest::CallService { method, .. } => method,
            other => panic!("an unexpected ask: {other:?}"),
        }
    }

    fn methods(&self) -> Vec<&str> {
        (0..self.out.len()).map(|at| self.method(at)).collect()
    }

    fn answer(&mut self, at: usize, reply: Reply) {
        let out = self.out.remove(at);
        let mut replies = Vec::new();
        for pending in &out.requests {
            let IoRequest::CallService { method, args, .. } = &pending.request else { panic!("an unexpected ask: {:?}", pending.request) };
            let answer = if reply == Reply::Fail {
                IoAnswer::Service(Err("disk full".to_string()))
            } else {
                let value = match method.as_str() {
                    "readAll" => json!({ "rows": out.file, "nest": reply == Reply::Nest }),
                    "loadForWrite" => json!({ "rows": out.file }),
                    "writeAll" => {
                        self.file = serde_json::to_value(args).unwrap()["rows"].as_array().expect("the rows written back").clone();
                        json!({})
                    }
                    other => panic!("an unexpected call: {other}"),
                };
                IoAnswer::Service(Ok(from_json_value::<Value>(&value).unwrap()))
            };
            replies.push(IoReply { id: pending.id, answer });
        }
        match self.server.resume(out.flight, replies) {
            Ok(next) => self.progress(out.name, next),
            Err(error) => self.heard.push((out.name, "ENDED".to_string(), error.to_string())),
        }
        self.pump();
    }

    fn drain(&mut self) {
        for _ in 0..100 {
            self.pump();
            if self.out.is_empty() {
                return;
            }
            self.answer(0, Reply::Ok);
        }
        panic!("the asks do not settle: {:?}", self.heard);
    }

    fn heard(&self, name: &str) -> Vec<&str> {
        self.heard.iter().filter(|(of, _, _)| *of == name).map(|(_, event, _)| event.as_str()).collect()
    }

    fn told(&self, name: &str) -> String {
        self.heard.iter().filter(|(of, _, _)| *of == name).map(|(_, event, detail)| format!("{event} {detail}")).collect()
    }
}

fn one_of_two_sharers_ends(ends: &'static str, other: &'static str) {
    limited(move || {
        let mut host = Host::new(Declared::default(), &["x"]);
        host.send("a", "FIND", "x");
        host.send("b", "FIND", "x");
        host.server.kernel().free_session(ends);
        host.pump();
        host.drain();
        assert_eq!(host.heard(other), vec!["HIT"], "{:?}", host.heard);
    });
}

#[test]
fn the_session_that_opened_a_shared_read_ends_and_the_other_is_answered() {
    one_of_two_sharers_ends("a", "b");
}

#[test]
fn a_session_that_joined_a_shared_read_ends_and_the_opener_is_answered() {
    one_of_two_sharers_ends("b", "a");
}

#[test]
fn max_open_one_holds_the_third_ask_and_answers_it() {
    limited(|| {
        let mut host = Host::new(Declared { max_open: 1, ..Default::default() }, &["x", "y", "z"]);
        host.send("a", "FIND", "x");
        host.send("b", "FIND", "y");
        host.send("c", "FIND", "z");
        while !host.out.is_empty() {
            assert_eq!(host.methods(), ["readAll"], "more than one ask at the driver: {:?}", host.heard);
            host.answer(0, Reply::Ok);
        }
        for session in ["a", "b", "c"] {
            assert_eq!(host.heard(session), vec!["HIT"], "{:?}", host.heard);
        }
    });
}

fn drivers_own_write_does_not_deadlock(serial: bool) {
    limited(move || {
        let mut host = Host::new(Declared { serial, max_open: 1, ..Default::default() }, &[]);
        host.send("a", "ADD", "outer");
        host.drain();
        assert_eq!(host.heard("a"), vec!["MADE"], "{:?}", host.heard);
        assert_eq!(host.file, vec![json!("inner"), json!("outer")]);
    });
}

#[test]
fn max_open_one_does_not_deadlock_on_a_write_the_drivers_own_work_makes() {
    drivers_own_write_does_not_deadlock(false);
}

#[test]
fn max_open_one_with_serial_writes_does_not_deadlock_on_the_drivers_own_write() {
    drivers_own_write_does_not_deadlock(true);
}

#[test]
fn a_kept_read_answers_the_next_identical_read_and_a_write_drops_it() {
    limited(|| {
        let mut host = Host::new(Declared { max_age_ms: Some(600_000), ..Default::default() }, &[]);
        host.send("a", "FIND", "x");
        host.drain();
        host.send("b", "FIND", "x");
        assert!(host.out.is_empty(), "the kept read did not answer: {:?}", host.methods());
        assert_eq!(host.heard("b"), vec!["MISS"], "{:?}", host.heard);
        host.send("c", "ADD", "x");
        host.drain();
        host.send("d", "FIND", "x");
        assert_eq!(host.methods(), ["readAll"], "the write left the kept read");
        host.drain();
        assert_eq!(host.heard("d"), vec!["HIT"], "{:?}", host.heard);
    });
}

#[test]
fn registering_the_program_again_ends_each_asker_by_name_and_the_next_ask_works() {
    limited(|| {
        let mut host = Host::new(Declared::default(), &["x"]);
        host.send("a", "FIND", "x");
        host.send("b", "FIND", "x");
        host.send("c", "ADD", "y");
        host.server.kernel().reregister_schema(program(Declared::default())).unwrap();
        host.pump();
        host.drain();
        for session in ["a", "b", "c"] {
            let told = host.told(session);
            assert!(!host.heard(session).iter().any(|e| ["HIT", "MADE"].contains(e)), "`{session}`: {told}");
            assert!(told.contains("Rows") || told.contains("registered again"), "`{session}` ended with no named failure: {told:?}");
        }
        crate::support::mount_session(&host.server, "Main", "d");
        host.send("d", "FIND", "x");
        host.drain();
        assert_eq!(host.heard("d"), vec!["HIT"], "{:?}", host.heard);
    });
}

#[test]
fn a_drivers_failed_pass_ends_only_its_own_ask() {
    limited(|| {
        let mut host = Host::new(Declared::default(), &["x", "y"]);
        host.send("a", "FIND", "x");
        host.send("b", "FIND", "y");
        assert_eq!(host.methods(), ["readAll", "readAll"]);
        host.answer(0, Reply::Fail);
        host.drain();
        assert_eq!(host.heard("a").len(), 1, "the asker whose pass failed was answered once: {:?}", host.heard);
        assert_eq!(host.heard("b"), vec!["HIT"], "{:?}", host.heard);
        host.send("c", "FIND", "x");
        host.drain();
        assert_eq!(host.heard("c"), vec!["HIT"], "{:?}", host.heard);
    });
}

fn drivers_work_reads_the_row_it_answers(max_open: usize) {
    limited(move || {
        let mut host = Host::new(Declared { max_open, ..Default::default() }, &["x"]);
        host.send("a", "FIND", "x");
        host.answer(0, Reply::Nest);
        host.drain();
        assert_eq!(host.heard("a"), vec!["HIT"], "{:?}", host.heard);
    });
}

#[test]
fn a_drivers_work_reading_the_row_it_is_answering_does_not_wait_on_itself() {
    drivers_work_reads_the_row_it_answers(0);
}

#[test]
fn a_drivers_work_reading_the_row_it_is_answering_under_max_open_one_does_not_hang() {
    drivers_work_reads_the_row_it_answers(1);
}

/// `Desk` fetches a `Ticket` of the `Rows` store; the driver answers once its keyed `os/wait` is completed.
fn waiting_program(max_age_ms: Option<u64>) -> OrbitalSchema {
    let mut reply = json!({ "key": "@payload.key", "row": { "id": "@entity.asked", "title": "from the driver" } });
    if let Some(ms) = max_age_ms {
        reply["maxAgeMs"] = json!(ms);
    }
    from_json_value(&json!({ "name": "waiting-driver", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "LOOKED", "scope": "external", "payloadSchema": [{ "name": "outcome", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Ticket", { "id": "@payload.id", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "LOOKED", { "outcome": "seen" }]] },
                  { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "LOOKED", { "outcome": "unseen" }]] }] } }],
          "pages": [] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "asked", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["set", "@entity.asked", "@payload.id"], ["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED", "effects": [["emit", "ROW_FOUND", reply]] },
                      { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

struct Waiting {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    crash: Arc<AtomicBool>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

impl Waiting {
    /// `calling_thread`: no scheduler thread serves the kernel's owners (EXEC-CONC-2).
    fn new(calling_thread: bool, max_age_ms: Option<u64>) -> Waiting {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
        kernel.register_schema(waiting_program(max_age_ms)).unwrap();
        let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
        let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
        let crash = Arc::new(AtomicBool::new(false));
        let answer: Arc<dyn CompletionAnswerer> = {
            let (asked, crash) = (Arc::clone(&asked), Arc::clone(&crash));
            crate::support::answers(move |ask: &_, request: &IoRequest| match request {
                IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                    if crash.load(Ordering::SeqCst) {
                        panic!("an injected store driver crash");
                    }
                    asked.lock().unwrap().push((key.clone(), site.clone()));
                    IoAnswer::ServiceDeferred
                }
                other => native.answer(ask, other),
            })
        };
        let done = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
        let sink = KernelCompletionSink::new(kernel.clone(), answer, done);
        let sink = Arc::new(if calling_thread { sink.on_calling_thread() } else { sink });
        handles.completions.set_sink(sink.clone());
        Waiting { kernel, sink, asked, crash, _handles: handles }
    }

    fn look(&self, session: &'static str, id: &str) -> Receiver<Result<Option<String>, String>> {
        let (tx, rx) = channel();
        let kernel = Arc::clone(&self.kernel);
        let id = id.to_string();
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some(session));
            let payload: Value = from_json_value(&json!({ "id": id })).unwrap();
            let ran = crate::support::door::run_as(&turn, Some(session), "Desk", None, "LOOK", payload);
            let _ = tx.send(ran.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
        });
        rx
    }

    /// Drain what a kernel with no scheduler threads holds until `ready`.
    fn until(&self, what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + BOUND / 2;
        loop {
            self.kernel.settle_host_work();
            if ready() {
                return;
            }
            assert!(Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// The entries of a kernel table; 0 for one the kernel no longer has.
    fn table(&self, name: &str) -> u64 {
        let tables = value_to_json(&self.kernel.tables_fact());
        tables.as_array().unwrap().iter().find(|t| t["table"] == name).and_then(|t| t["entries"].as_f64()).unwrap_or(0.0) as u64
    }

    /// The one driver ask is out, its asker is parked and the driver's pass has ended.
    fn first_ask_is_out(&self) {
        self.until("the driver deferred its ask", || self.asked.lock().unwrap().len() == 1 && self.table("parkedCalls") == 1 && self.table("storeFrameMailboxes") == 0);
    }

    fn complete(&self, at: usize) {
        let (key, site) = self.asked.lock().unwrap()[at].clone();
        let sink = Arc::clone(&self.sink);
        let payload: Value = from_json_value(&json!({ "code": 0 })).unwrap();
        std::thread::spawn(move || sink.complete(&site, &key, Ok(payload))).join().unwrap();
    }

    fn ended(&self, looked: &Receiver<Result<Option<String>, String>>) -> Result<Option<String>, String> {
        let got = std::cell::RefCell::new(None);
        self.until("the dispatch ended", || {
            if let Ok(ran) = looked.try_recv() {
                *got.borrow_mut() = Some(ran);
            }
            got.borrow().is_some()
        });
        got.into_inner().expect("received")
    }
}

fn looked(outcomes: &DispatchOutcomes) -> Option<String> {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
        Effect::Emit { event, payload } if event == "LOOKED" => serde_json::to_value(payload).ok()?.get("outcome")?.as_str().map(str::to_string),
        _ => None,
    })
}

fn shares_one_ask(calling_thread: bool) {
    limited(move || {
        let waiting = Waiting::new(calling_thread, None);
        let a = waiting.look("a", "t1");
        waiting.first_ask_is_out();
        let b = waiting.look("b", "t1");
        waiting.until("both askers are parked", || waiting.table("parkedCalls") == 2);
        assert_eq!(waiting.asked.lock().unwrap().len(), 1, "the second read ran the driver");
        waiting.complete(0);
        assert_eq!(waiting.ended(&a), Ok(Some("seen".to_string())));
        assert_eq!(waiting.ended(&b), Ok(Some("seen".to_string())));
    });
}

#[test]
fn control_a_served_kernel_shares_one_driver_ask() {
    shares_one_ask(false);
}

#[test]
fn a_kernel_with_no_scheduler_threads_shares_one_driver_ask() {
    shares_one_ask(true);
}

fn keeps_a_read(calling_thread: bool) {
    limited(move || {
        let waiting = Waiting::new(calling_thread, Some(600_000));
        let a = waiting.look("a", "t1");
        waiting.first_ask_is_out();
        waiting.complete(0);
        assert_eq!(waiting.ended(&a), Ok(Some("seen".to_string())));
        let b = waiting.look("b", "t1");
        assert_eq!(waiting.ended(&b), Ok(Some("seen".to_string())));
        assert_eq!(waiting.asked.lock().unwrap().len(), 1, "the kept read did not answer");
    });
}

#[test]
fn control_a_served_kernel_answers_from_a_kept_read() {
    keeps_a_read(false);
}

#[test]
fn a_kernel_with_no_scheduler_threads_answers_from_a_kept_read() {
    keeps_a_read(true);
}

#[test]
fn a_drivers_panicking_pass_ends_only_its_own_ask() {
    limited(|| {
        let waiting = Waiting::new(false, None);
        let a = waiting.look("a", "t1");
        waiting.first_ask_is_out();
        waiting.crash.store(true, Ordering::SeqCst);
        let b = waiting.look("b", "t2");
        let error = waiting.ended(&b).expect_err("the look ended with its driver's crash");
        assert!(error.contains("crashed"), "{error}");
        waiting.crash.store(false, Ordering::SeqCst);
        waiting.complete(0);
        assert_eq!(waiting.ended(&a), Ok(Some("seen".to_string())));
        let c = waiting.look("c", "t2");
        waiting.until("the next ask reached the driver", || waiting.asked.lock().unwrap().len() == 2);
        waiting.complete(1);
        assert_eq!(waiting.ended(&c), Ok(Some("seen".to_string())));
    });
}
