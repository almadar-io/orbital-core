//! EXEC-STORE-4 / EXEC-CONC-10 (P-058, the program-lane bottleneck): a store call is an owner of its own. Its
//! mailbox steps on the row kernel its key hashes to, so independent store asks run in parallel and none waits on the
//! program's kernel; two asks whose frames hash to one row kernel are two processes there and run at the same time too
//! (S9, owner 2026-12-02: a kernel is no unit of exclusion). Order is decided by a controlled schedule; a bounded wait only says that something which must end did end.
use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchName, DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// The instant the last round of `Handshake`'s login is answered at.
const PROOF_AT: &str = "1970-01-01T00:00:09.000Z";

type Looked = Result<Option<String>, String>;

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

/// `Desk`'s `LOOK` fetches the `Rows`-stored `Ticket` t1, whose driver answers only once its keyed `os/wait` completes;
/// `QUICK` fetches the `Quick`-stored `Note` q1, whose driver answers in its own pass.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "store-frames", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Cards",
          "entity": { "name": "Card", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Slows",
          "entity": { "name": "Slowpoke", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Slow",
              "fields": [{ "name": "id", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Sents",
          "entity": { "name": "Sent", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Sendy",
              "fields": [{ "name": "id", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Sendy",
          "entity": { "name": "SendyMirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "SendyDriver", "linkedEntity": "SendyMirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "SEND_FAILED", "name": "SEND_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAITED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "x1" } }],
                                    ["os/wait", 7, { "key": "send", "emit": { "failure": "SEND_FAILED" } }]] },
                      { "from": "ready", "to": "ready", "event": "SEND_FAILED" }] } }],
          "pages": [{ "name": "Sendy", "path": "", "protocol": "boot", "traits": [{ "ref": "SendyDriver" }] }] },
        { "name": "Notes",
          "entity": { "name": "Note", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Quick",
              "fields": [{ "name": "id", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "LOOKED", "scope": "external", "payloadSchema": [{ "name": "outcome", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "PEEK", "effects": [["fetch", "Card", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["emit", "LOOKED", { "outcome": "seen" }]] },
                  { "from": "idle", "to": "idle", "event": "TWO_READS", "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "FIRST_READ", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "FIRST_READ", "effects": [["fetch", "Dated", { "id": "d1", "emit": { "success": "SEEN", "failure": "DATED" } }]] },
                  { "from": "idle", "to": "idle", "event": "DATED", "effects": [["emit", "LOOKED", { "outcome": ["str/concat", "asked at ", "@now", ", ", "@payload.error"] }]] },
                  { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["emit", "LOOKED", { "outcome": ["str/concat", "unseen: ", "@payload.error"] }]] },
                  { "from": "idle", "to": "idle", "event": "QUICK", "effects": [["fetch", "Note", { "id": "q1", "emit": { "success": "QSEEN", "failure": "QUNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SLOW", "effects": [["fetch", "Slowpoke", { "id": "s1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SLOW_LIST", "effects": [["fetch", "Slowpoke", { "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SEND_READ", "effects": [["fetch", "Sent", { "id": "x1", "emit": { "success": "QSEEN", "failure": "QSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SIGN_IN", "effects": [["fetch", "Login", { "id": "l1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "QSEEN" },
                  { "from": "idle", "to": "idle", "event": "QUNSEEN" }] } },
            { "name": "Poller", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "POLLED", "name": "POLLED" }],
                  "transitions": [{ "from": "idle", "to": "idle", "event": "POLLED" }] },
              "ticks": [{ "name": "poll", "interval": 15000, "runsInBackground": true, "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "POLLED", "failure": "POLLED" } }]] }] },
            { "name": "Beat", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] },
              "ticks": [{ "name": "beat", "interval": 1000, "effects": [["log", "tick"]] }] }],
          "pages": [] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] },
        { "name": "Slow",
          "entity": { "name": "SlowMirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "SlowDriver", "linkedEntity": "SlowMirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "CLOSED", "name": "CLOSED" }, { "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "LISTED_WAIT", "name": "LISTED_WAIT" }, { "key": "POOLED", "name": "POOLED" }, { "key": "COUNTED", "name": "COUNTED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAITED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "s1" } }],
                                    ["os/wait", 7, { "key": "close", "emit": { "success": "CLOSED", "failure": "CLOSED" } }]] },
                      { "from": "ready", "to": "ready", "event": "CLOSED" },
                      { "from": "ready", "to": "ready", "event": "ROW_LIST",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "LISTED_WAIT", "failure": "LISTED_WAIT" } }]] },
                      { "from": "ready", "to": "ready", "event": "LISTED_WAIT",
                        "effects": [["emit", "ROWS_LISTED", { "key": "@payload.key", "rows": [] }],
                                    ["kv/scan", "slow-pool", "", 4, { "emit": { "success": "COUNTED", "failure": "COUNTED" } }]] },
                      { "from": "ready", "to": "ready", "event": "COUNTED",
                        "effects": [["kv/put", "slow-pool", "s1", { "sock": 3 }, { "emit": { "success": "POOLED", "failure": "POOLED" } }]] },
                      { "from": "ready", "to": "ready", "event": "POOLED" }] } }],
          "pages": [{ "name": "Slow", "path": "", "protocol": "boot", "traits": [{ "ref": "SlowDriver" }] }] },
        { "name": "Logins",
          "entity": { "name": "Login", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Handshake",
              "fields": [{ "name": "id", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "LoginAudits",
          "entity": { "name": "LoginAudit", "persistence": "persistent", "read_policy": true, "create_policy": ["=", "@user.program", true], "update_policy": true, "delete_policy": true,
              "fields": [{ "name": "id", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Handshake",
          "entity": { "name": "HandshakeMirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "asked", "type": "string" }] },
          "traits": [{ "name": "HandshakeDriver", "linkedEntity": "HandshakeMirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "DRAWN", "name": "DRAWN" },
                             { "key": "PROVED", "name": "PROVED" }, { "key": "KEPT", "name": "KEPT" }, { "key": "REFUSED", "name": "REFUSED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["set", "@entity.asked", "@payload.key"],
                                    ["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAITED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["kv/scan", "handshake", "", 4, { "emit": { "success": "DRAWN", "failure": "DRAWN" } }]] },
                      { "from": "ready", "to": "ready", "event": "DRAWN",
                        "effects": [["os/wait", 7, { "key": "proof", "emit": { "success": "PROVED", "failure": "PROVED" } }]] },
                      { "from": "ready", "to": "ready", "event": "PROVED", "guard": ["=", "@now", PROOF_AT],
                        "effects": [["persist", "create", "LoginAudit", { "id": "a1" }, { "emit": { "success": "KEPT", "failure": "REFUSED" } }]] },
                      { "from": "ready", "to": "ready", "event": "PROVED", "guard": ["!=", "@now", PROOF_AT],
                        "effects": [["emit", "STORE_FAILED", { "key": "@entity.asked", "message": ["str/concat", "the step read the clock at ", "@now"] }]] },
                      { "from": "ready", "to": "ready", "event": "REFUSED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@entity.asked", "message": "@payload.error" }]] },
                      { "from": "ready", "to": "ready", "event": "KEPT",
                        "effects": [["emit", "ROW_FOUND", { "key": "@entity.asked", "row": { "id": "l1" } }]] }] } }],
          "pages": [{ "name": "Handshake", "path": "", "protocol": "boot", "traits": [{ "ref": "HandshakeDriver" }] }] },
        { "name": "Dates",
          "entity": { "name": "Dated", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "store": "Clocked",
              "fields": [{ "name": "id", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Clocked",
          "entity": { "name": "ClockedMirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "ClockedDriver", "linkedEntity": "ClockedMirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": ["str/concat", "read at ", "@now"] }]] }] } }],
          "pages": [{ "name": "Clocked", "path": "", "protocol": "boot", "traits": [{ "ref": "ClockedDriver" }] }] },
        { "name": "Quick",
          "entity": { "name": "QuickMirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "QuickDriver", "linkedEntity": "QuickMirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "q1" } }]] }] } }],
          "pages": [{ "name": "Quick", "path": "", "protocol": "boot", "traits": [{ "ref": "QuickDriver" }] }] }
    ] }))
    .unwrap()
}

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

/// The program on a kernel whose host runs its owners: every keyed, routed `os/*` ask defers and is recorded with its
/// call site, and every completion's dispatch is reported by its event.
fn served() -> Served {
    served_as(crate::support::threads_config())
}

fn served_as(config: orbital_core_runtime::config::KernelConfig) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let asked = Arc::clone(&asked);
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            other => native.answer(ask, other),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, _handles: handles }
}

fn looked(outcomes: &DispatchOutcomes) -> Option<String> {
    outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).find_map(|er| match &er.effect {
        Effect::Emit { event, payload } if event == "LOOKED" => {
            let value = serde_json::to_value(payload).ok()?;
            value.get("outcome")?.as_str().map(str::to_string)
        }
        _ => None,
    })
}

fn within_bound(ready: impl Fn() -> bool) -> bool {
    within(BOUND, ready)
}

fn within(bound: Duration, ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + bound;
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn until(what: &str, ready: impl Fn() -> bool) {
    assert!(within_bound(ready), "never reached: {what}");
}

fn passes(schedule: &Schedule, point: &str) -> usize {
    schedule.passed().iter().filter(|p| p.as_str() == point).count()
}

fn label(point: &str) -> &str {
    point.split(':').next().unwrap_or_default()
}

/// The labels of the kernels whose mailboxes started a pass of one of `frames`.
fn frame_labels(schedule: &Schedule, frames: &[String]) -> Vec<String> {
    let passed = schedule.passed();
    let mut labels: Vec<String> = passed
        .iter()
        .filter(|p| frames.iter().any(|frame| p.ends_with(&format!(":store-call:{frame}:pass"))))
        .map(|p| label(p).to_string())
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

/// The points stopped now on a kernel that started a pass of one of `frames`.
fn held_on_frames(schedule: &Schedule, frames: &[String]) -> Vec<String> {
    let labels = frame_labels(schedule, frames);
    schedule.await_parked(0).into_iter().filter(|p| labels.iter().any(|l| l == label(p))).collect()
}

/// Let every stopped point not on a kernel running one of `frames` pass, one at a time, until `done`.
fn step_others_until(schedule: &Schedule, frames: &[String], done: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !done() {
        assert!(Instant::now() < deadline, "never reached; stopped at {:?}, frames on {:?}", schedule.await_parked(0), frame_labels(schedule, frames));
        let labels = frame_labels(schedule, frames);
        match schedule.await_parked(0).into_iter().find(|p| !labels.iter().any(|l| l == label(p))) {
            Some(next) => {
                let before = passes(schedule, &next);
                schedule.allow(&next);
                until(&format!("{next} passed"), || passes(schedule, &next) > before);
            }
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

/// `Desk`'s `event` driven to its end on this thread in `session` (`None`: the program session).
fn dispatch_desk(served: &Served, session: Option<&str>, event: &str) -> Result<DispatchOutcomes, String> {
    let turn = served.kernel.host_turn(session);
    if session.is_some() {
        let event = event.to_string();
        let start: DispatchStart = DispatchStart::new(DispatchName::Event { trait_name: "Desk".into(), event: event.clone() }, move |t| t.start_dispatch("Desk", None, &event, Value::Null, None, None));
        return turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().map_err(|e| e.to_string());
    }
    let scope = served.sink.begin_dispatch();
    let answer = Arc::clone(&served.answer);
    let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
    turn
        .start_dispatch("Desk", None, event, Value::Null, None, None)
        .and_then(|progress| drive_blocking(&served.kernel, progress, &ask))
        .map_err(|e| e.to_string())
}

/// `Desk`'s `LOOK` in `session`, driven on a thread of its own as a host drives a request.
fn look_on_a_thread(served: &Served, session: &'static str) -> Receiver<Looked> {
    desk_on_a_thread(served, session, "LOOK")
}

/// `Desk`'s `event` (`LOOK`, or `PEEK`: the same read of another entity, which never follows a parked `LOOK`'s call,
/// EXEC-STORE-7) in `session`, driven on a thread of its own.
fn desk_on_a_thread(served: &Served, session: &'static str, event: &'static str) -> Receiver<Looked> {
    let (tx, rx) = std::sync::mpsc::channel();
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(session));
        let start: DispatchStart = event_start("Desk".into(), None, event.into(), Value::Null, None, None, None);
        let result = turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait();
        let _ = tx.send(result.map(|outcomes| looked(&outcomes)).map_err(|e| e.to_string()));
    });
    rx
}

/// The store key the `n`th store ask of a fresh program is answered under.
fn frame(n: usize) -> String {
    format!("store-{n}")
}

/// Advance the program's store keys by `n` asks its `Quick` driver answers in its own pass.
fn burn(served: &Served, n: usize) {
    for _ in 0..n {
        dispatch_desk(served, None, "QUICK").expect("QUICK ran to its end");
    }
}

/// The first `n` with frames `n` and `n + 1` on the same row kernel (`same`), or on two (`!same`).
fn pair(served: &Served, same: bool) -> Option<usize> {
    let owner = |n: usize| served.kernel.place_of_store_call(&frame(n));
    (0..4096).find(|n| (owner(*n) == owner(n + 1)) == same)
}

fn deferred_for(served: &Served, frame: &str) -> (String, CallSite) {
    until(&format!("the driver of {frame} deferred its keyed ask"), || served.asked.lock().unwrap().iter().any(|(_, site)| site.entity_id == frame));
    served.asked.lock().unwrap().iter().find(|(_, site)| site.entity_id == frame).cloned().expect("the deferred ask")
}

fn complete_on_a_thread(served: &Served, (key, site): (String, CallSite)) -> std::thread::JoinHandle<()> {
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 })))))
}

fn table(served: &Served, name: &str) -> u64 {
    let tables = value_to_json(&served.kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

// The program-lane bottleneck (box, 2026-11-30): two store asks from two sessions whose frames hash to two row kernels
// are both inside a unit of their drivers at once; neither waits on the program's kernel or on the other.
#[test]
fn two_store_asks_whose_frames_hash_to_two_row_kernels_are_inside_their_drivers_units_at_once() {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 3 {
        return;
    }
    let served = served();
    let first = pair(&served, false).expect("two consecutive frames on two row kernels");
    burn(&served, first);
    let frames = [frame(first), frame(first + 1)];
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let a = look_on_a_thread(&served, "tab-a");
    let b = look_on_a_thread(&served, "tab-b");
    step_others_until(&schedule, &frames, || {
        let held = held_on_frames(&schedule, &frames);
        held.len() == 2 && label(&held[0]) != label(&held[1])
    });
    let held = held_on_frames(&schedule, &frames);
    assert!(held.iter().all(|p| p.starts_with("scheduler-")), "a driver's pass stepped on the program's kernel: {held:?}");
    schedule.run_free();
    for frame in &frames {
        complete_on_a_thread(&served, deferred_for(&served, frame)).join().unwrap();
    }
    for asker in [a, b] {
        assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    }
}

// S9 (owner 2026-12-02): two asks whose frames hash to one row kernel are two processes on it: both passes are inside
// their drivers' units of that kernel at once.
#[test]
fn two_store_asks_whose_frames_share_a_row_kernel_are_inside_their_drivers_units_at_once() {
    let served = served();
    let first = pair(&served, true).expect("two consecutive frames on one row kernel");
    burn(&served, first);
    let frames = [frame(first), frame(first + 1)];
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let a = look_on_a_thread(&served, "tab-a");
    let b = look_on_a_thread(&served, "tab-b");
    step_others_until(&schedule, &frames, || {
        let held = held_on_frames(&schedule, &frames);
        held.len() == 2 && label(&held[0]) == label(&held[1])
    });
    let held = held_on_frames(&schedule, &frames);
    assert_eq!(held.len(), 2, "the two passes did not both stand inside units of the row kernel: {held:?}");
    schedule.run_free();
    for frame in &frames {
        complete_on_a_thread(&served, deferred_for(&served, frame)).join().unwrap();
    }
    for asker in [a, b] {
        assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    }
}

// EXEC-CONC-13 (Erlang: one message at a time per process), replacing `store_calls::a_deferred_driver_completion_waits_in_
// its_owners_mailbox_while_that_owner_is_inside_another_unit`, which pinned the program's kernel as the frame's owner: a
// store driver's deferred completion is a message to its frame, run on the frame's row kernel; the host's call hands
// it over and returns, and it starts at once, beside the unit that kernel has in hand for another frame's pass (S9,
// owner 2026-12-02: the other frame is another process).
#[test]
fn a_deferred_driver_completion_starts_while_its_frames_kernel_is_inside_another_frames_unit() {
    let served = served();
    let first = pair(&served, true).expect("two consecutive frames on one row kernel");
    burn(&served, first);
    let frames = [frame(first), frame(first + 1)];
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let a = look_on_a_thread(&served, "tab-a");
    step_others_until(&schedule, &[], || served.asked.lock().unwrap().iter().any(|(_, site)| site.entity_id == frames[0]) && table(&served, "storeFrameMailboxes") == 0);
    let asked = deferred_for(&served, &frames[0]);
    let b = desk_on_a_thread(&served, "tab-b", "PEEK");
    step_others_until(&schedule, &frames[1..], || !held_on_frames(&schedule, &frames[1..]).is_empty());
    let held_from = schedule.passed().len();
    let completer = complete_on_a_thread(&served, asked);
    let completion_point = format!(":store-call:{}:completion:complete:", frames[0]);
    until("the completion started on its frame's kernel beside the held unit", || schedule.passed()[held_from..].iter().any(|p| p.contains(&completion_point)));
    let still_held = !held_on_frames(&schedule, &frames[1..]).is_empty();
    schedule.run_free();
    assert!(still_held, "the other frame's unit had ended when the completion started");
    completer.join().unwrap();
    complete_on_a_thread(&served, deferred_for(&served, &frames[1])).join().unwrap();
    for asker in [a, b] {
        assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    }
    let completion = schedule.passed()[held_from..].iter().position(|p| p.contains(&format!(":store-call:{}:completion:complete:", frames[0])));
    assert!(completion.is_some(), "the completion never started on its frame's kernel: {:?}", &schedule.passed()[held_from..]);
}

// Frame exit (EXEC-STORE-4, one process): the frame of a store ask is a process with its own record, which holds the
// driver's instance while the driver waits and is dropped, with the instance, by the exit, from whatever session's
// thread the answer is read on: the table of instances is not searched and no session is switched.
#[test]
fn control_a_store_asks_frame_is_open_and_holds_its_drivers_instance_while_the_driver_waits() {
    let served = served();
    let asker = look_on_a_thread(&served, "tab-a");
    let asked = deferred_for(&served, &frame(0));
    assert_eq!(table(&served, "storeAskFrames"), 1);
    assert!(served.kernel.program_turn().get_state("RowsDriver", Some(&frame(0))).is_some(), "the driver's instance is not held under the frame");
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
}

#[test]
fn a_store_call_with_a_live_asker_following_it_is_not_ended_until_the_asker_settles() {
    let served = served();
    let asker = look_on_a_thread(&served, "tab-a");
    let asked = deferred_for(&served, &frame(0));
    assert_eq!(table(&served, "storeAskFrames"), 1, "the store call ended while its asker waited");
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    until("the store call ended once its asker settled", || table(&served, "storeAskFrames") == 0);
}

#[test]
fn a_frame_exit_drops_its_record_and_its_deferred_asks_with_no_scan() {
    let served = served();
    // One picking thread runs every mailbox, so the order of the turns below no longer depends on the load of the machine.
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let asker = look_on_a_thread(&served, "tab-a");
    let asked = deferred_for(&served, &frame(0));
    until("control: the driver's keyed ask is open", || served.kernel.pending_asks().len() == 1);
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    until("the frame's record, its asks and its driver's instance are gone", || {
        table(&served, "storeAskFrames") == 0
            && table(&served, "retiredStoreAsks") == 0
            && served.kernel.pending_asks().is_empty()
            && served.kernel.program_turn().get_state("RowsDriver", Some(&frame(0))).is_none()
    });
}

// A driver that answers and then still waits on the host (Postgres sends Terminate and closes, EXEC-QUEUE-10) is held by
// the retired frame; when that last wait settles and the driver is back at rest, its instance and the frame go.
#[test]
fn a_driver_still_closing_after_its_answer_is_dropped_when_the_close_settles() {
    let served = served();
    let asker = desk_on_a_thread(&served, "tab-a", "SLOW");
    let asked = deferred_for(&served, &frame(0));
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    until("control: the driver's close is open", || served.asked.lock().unwrap().iter().filter(|(_, site)| site.entity_id == frame(0)).count() == 2);
    let close = served.asked.lock().unwrap().iter().filter(|(_, site)| site.entity_id == frame(0)).nth(1).cloned().unwrap();
    complete_on_a_thread(&served, close).join().unwrap();
    until("the closed driver's instance and its frame are gone", || {
        table(&served, "storeAskFrames") == 0
            && table(&served, "retiredStoreAsks") == 0
            && served.kernel.program_turn().get_state("SlowDriver", Some(&frame(0))).is_none()
    });
}

// The pooled end: a driver that answers and puts its session in a pool (Postgres poolMax > 0) is dropped once that put
// lands and it is back at rest.
#[test]
fn a_driver_pooling_its_session_after_its_answer_is_dropped_when_the_put_lands() {
    let served = served();
    let asker = desk_on_a_thread(&served, "tab-a", "SLOW_LIST");
    let asked = deferred_for(&served, &frame(0));
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    until("control: the driver put its session in the pool", || served.kernel.program_turn().get_state("SlowDriver", Some(&frame(0))).is_none() || table(&served, "storeAskFrames") == 0);
    std::thread::sleep(std::time::Duration::from_millis(200));
    until("the pooled driver's instance and its frame are gone", || {
        table(&served, "storeAskFrames") == 0
            && table(&served, "retiredStoreAsks") == 0
            && served.kernel.program_turn().get_state("SlowDriver", Some(&frame(0))).is_none()
    });
}

// A background tick's store ask (std-job-runner's poll every 15 s on the box) ends its frame like a viewer's: once the
// tick's step has read the answer, the frame and the driver's instance go.
#[test]
fn a_store_ask_a_background_tick_makes_drops_its_frame_and_driver_once_answered() {
    let served = served();
    crate::support::door::run(&served.kernel.detached_turn(), "Poller", None, "POLLED", Value::Null).expect("the poller is at rest in the program session");
    let kernel = Arc::clone(&served.kernel);
    let ticked = std::thread::spawn(move || match kernel.fire_due_tick("Poller", "poll", None).1 {
        Some(reply) => reply.map(|_| ()).map_err(|e| e.to_string()),
        None => Err("the tick was not sent".to_string()),
    });
    let asked = deferred_for(&served, &frame(0));
    complete_on_a_thread(&served, asked).join().unwrap();
    ticked.join().unwrap().expect("the tick ran");
    until("the tick's frame and its driver's instance are gone", || {
        table(&served, "storeAskFrames") == 0
            && table(&served, "retiredStoreAsks") == 0
            && served.kernel.program_turn().get_state("RowsDriver", Some(&frame(0))).is_none()
    });
}

// A keyed ask that succeeds with only a failure route declared (std-row-store-postgres sends `{ key: "send" emit:
// { failure: PG_IO_FAILED } }`) is over: no event comes, so the kernel ends it, and a retired frame's driver goes.
#[test]
fn a_keyed_ask_whose_success_has_no_route_ends_and_frees_the_retired_driver() {
    let served = served();
    let asked = std::thread::spawn({
        let kernel = Arc::clone(&served.kernel);
        move || {
            let turn = kernel.host_turn(Some("tab-a"));
            let start: DispatchStart = event_start("Desk".into(), None, "SEND_READ".into(), Value::Null, None, None, None);
            turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().map(|_| ()).map_err(|e| e.to_string())
        }
    });
    let first = deferred_for(&served, &frame(0));
    complete_on_a_thread(&served, first).join().unwrap();
    asked.join().unwrap().expect("the asker ended");
    until("control: the driver's send is open", || served.asked.lock().unwrap().iter().filter(|(_, site)| site.entity_id == frame(0)).count() == 2);
    let send = served.asked.lock().unwrap().iter().filter(|(_, site)| site.entity_id == frame(0)).nth(1).cloned().unwrap();
    complete_on_a_thread(&served, send).join().unwrap();
    until("the driver whose send succeeded unrouted and its frame are gone", || {
        table(&served, "storeAskFrames") == 0
            && table(&served, "retiredStoreAsks") == 0
            && served.kernel.program_turn().get_state("SendyDriver", Some(&frame(0))).is_none()
    });
}

// One process owns its state: an instance a tick creates under an open frame's key is held by the frame's record and
// dropped by the exit; one created under another key is not the frame's.
#[test]
fn a_frame_exit_drops_an_instance_a_tick_created_under_its_key() {
    let served = served();
    let asker = look_on_a_thread(&served, "tab-a");
    let asked = deferred_for(&served, &frame(0));
    served.kernel.program_turn().process_tick("Beat", Some(&frame(0)), "beat").expect("the tick ran");
    served.kernel.program_turn().process_tick("Beat", Some("other"), "beat").expect("the control tick ran");
    assert!(served.kernel.program_turn().get_state("Beat", Some(&frame(0))).is_some(), "control: the tick created its instance under the frame key");
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some("seen".to_string())));
    until("the frame's record is gone", || table(&served, "storeAskFrames") == 0 && table(&served, "retiredStoreAsks") == 0);
    assert!(served.kernel.program_turn().get_state("Beat", Some(&frame(0))).is_none(), "the tick's instance outlived the frame");
    assert!(served.kernel.program_turn().get_state("Beat", Some("other")).is_some(), "an instance under another key went with the frame");
}

/// `Desk` reads through the driver whose answer takes two rounds of host work, a step after each, and a write only the
/// program may make, while `awaiting` have not started in the program session. The clock moves between the rounds.
fn handshake_while_awaiting(awaiting: &[&str]) -> Looked {
    let now = Arc::new(std::sync::atomic::AtomicU32::new(1_000));
    let read = Arc::clone(&now);
    let clock: orbital_core_runtime::config::DispatchClock = Arc::new(move || f64::from(read.load(std::sync::atomic::Ordering::SeqCst)));
    let served = served_as(orbital_core_runtime::config::KernelConfig { clock: Some(clock), ..crate::support::threads_config() });
    let boot = payload(json!({ "_awaitingInit": awaiting }));
    crate::support::door::run(&served.kernel.host_turn(None), "Desk", None, "QSEEN", boot).expect("the program's mount was posted");
    let asker = desk_on_a_thread(&served, "tab-a", "SIGN_IN");
    let first = deferred_for(&served, &frame(0));
    complete_on_a_thread(&served, first).join().unwrap();
    let round = |n: usize| served.asked.lock().unwrap().iter().filter(|(_, site)| site.entity_id == frame(0)).nth(n).cloned();
    if within(Duration::from_secs(2), || round(1).is_some()) {
        now.store(9_000, std::sync::atomic::Ordering::SeqCst);
        complete_on_a_thread(&served, round(1).unwrap()).join().unwrap();
    }
    asker.recv_timeout(BOUND).expect("the asker ended")
}

// EXEC-STORE-4, EXEC-FIELD-3: a driver's host work resumes as the driver's run that asked for it, on the store seam: a step
// it takes next waits for no `INIT`, may do what the program may, and reads the clock as it is then. Held there, a login
// ended its call with no reply and left its connection open.
#[test]
fn a_driver_goes_on_after_its_host_work_while_the_programs_mount_is_pending() {
    assert_eq!(handshake_while_awaiting(&["HandshakeDriver"]), Ok(Some("seen".to_string())));
}

#[test]
fn control_a_driver_goes_on_after_its_host_work_once_the_mount_is_done() {
    assert_eq!(handshake_while_awaiting(&[]), Ok(Some("seen".to_string())));
}

/// EXEC-STORE-4, EXEC-SEED-1: a driver's work for an ask is a run of the store's own process, so it reads the clock when it
/// starts. The asker's one instant is the asker's: a driver that timed its waits by it would give up on a store it had
/// only just asked, once the request before it had waited long enough.
#[test]
fn a_driver_reads_the_clock_as_it_is_when_it_is_asked() {
    let at = Arc::new(std::sync::atomic::AtomicU32::new(1_000));
    let read = Arc::clone(&at);
    let clock: orbital_core_runtime::config::DispatchClock = Arc::new(move || f64::from(read.load(std::sync::atomic::Ordering::SeqCst)));
    let served = served_as(orbital_core_runtime::config::KernelConfig { clock: Some(clock), ..crate::support::threads_config() });
    let asker = desk_on_a_thread(&served, "tab-a", "TWO_READS");
    let first = deferred_for(&served, &frame(0));
    at.store(9_000, std::sync::atomic::Ordering::SeqCst);
    complete_on_a_thread(&served, first).join().unwrap();
    assert_eq!(asker.recv_timeout(BOUND).expect("the asker ended"), Ok(Some(format!("asked at 1970-01-01T00:00:01.000Z, read at {PROOF_AT}"))));
}
