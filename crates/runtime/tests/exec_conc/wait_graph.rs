//! EXEC-CONC-14: one wait-for graph. A wait that could never be woken is refused; a message nobody awaits only queues.
//! Both sides of every cycle are real parks reached through the public door.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::{json, Value as Json};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REFUSAL: &str = "EXEC-CONC-14";
const INNER: Duration = Duration::from_secs(3);

fn bounded<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    let body = std::thread::spawn(move || {
        let _ = tx.send(run());
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(done) => done,
        Err(RecvTimeoutError::Timeout) => panic!("a wait was never woken"),
        Err(RecvTimeoutError::Disconnected) => std::panic::resume_unwind(body.join().expect_err("the body panicked")),
    }
}

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

/// A kernel whose host runs its owners; every keyed, routed `os/*` ask is recorded and deferred.
fn serve(program: Json) -> Served {
    let schema: OrbitalSchema = from_json_value(&program).expect("the program reads");
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(schema).expect("the program registers");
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
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        answer,
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, asked, _handles: handles }
}

fn payload(value: Json) -> Value {
    from_json_value(&value).unwrap()
}

type Reply = Receiver<Result<DispatchOutcomes, DispatchError>>;

/// `event` to `trait_name`'s `row` from a host thread of its own.
fn post(served: &Served, trait_name: &'static str, row: Option<&'static str>, event: &'static str, body: Json) -> Reply {
    let (tx, rx) = std::sync::mpsc::channel();
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || {
        let _ = tx.send(crate::support::door::run(&kernel.program_turn(), trait_name, row, event, payload(body)));
    });
    rx
}

fn answered(reply: &Reply, what: &str) -> DispatchOutcomes {
    reply.recv_timeout(INNER).unwrap_or_else(|_| panic!("{what} was never answered")).unwrap_or_else(|e| panic!("{what} failed: {e}"))
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + INNER;
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn asks(served: &Served, count: usize) {
    until("the driver asked", || served.asked.lock().unwrap().len() >= count);
}

/// Time for a posted message to reach the mailbox it waits in; nothing public names that instant.
fn settle() {
    std::thread::sleep(Duration::from_millis(200));
}

fn complete(served: &Served, at: usize) {
    let (key, site) = served.asked.lock().unwrap()[at].clone();
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
}

fn field(served: &Served, trait_name: &str, row: Option<&str>, name: &str) -> Json {
    serde_json::to_value(&served.kernel.program_turn().snapshot_trait(trait_name, row).entity).unwrap()[name].clone()
}

fn note(served: &Served, trait_name: &str, row: Option<&str>) -> String {
    field(served, trait_name, row, "note").as_str().unwrap_or_default().to_string()
}

fn key_schema() -> Json {
    json!([{ "name": "key", "type": "string" }])
}

fn job() -> Json {
    json!({ "name": "Job", "persistence": "runtime", "fields": [
        { "name": "id", "type": "string" },
        { "name": "peer", "type": "string", "default": "" },
        { "name": "note", "type": "string", "default": "" }] })
}

fn routes() -> Json {
    json!({ "emit": { "success": "OK", "failure": "NO" } })
}

fn answered_routes(states: &str) -> [Json; 2] {
    [
        json!({ "from": states, "to": states, "event": "OK", "effects": [["set", "@entity.note", "ok"]] }),
        json!({ "from": states, "to": states, "event": "NO", "effects": [["set", "@entity.note", "@payload.error"]] }),
    ]
}

/// A trait whose only use is to give `triggers` of its listener a row key.
fn feeder() -> Json {
    json!({ "name": "Feeder", "linkedEntity": "Job",
        "emits": [{ "event": "FEED", "scope": "external", "payloadSchema": key_schema() }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } })
}

fn keyed_listen(trigger: &str) -> Json {
    json!([{ "event": "FEED", "triggers": trigger, "key": "@payload.key", "source": { "kind": "trait", "trait": "Feeder" } }])
}

/// The keyed `boot` trait `Node`: `GO`/`GO2` read a stored row and hold `Node`'s row meanwhile; `GOT` runs `on_got`;
/// `PING` is a declared input that runs `on_ping`.
fn node(on_got: Json, on_ping: Json) -> Json {
    let fetch = |entity: &str| json!(["fetch", entity, { "id": "@payload.id", "emit": { "success": "GOT", "failure": "MISSED" } }]);
    let remember = json!(["set", "@entity.peer", "@payload.peer"]);
    let fresh = json!(["set", "@entity.note", ""]);
    let [ok, no] = answered_routes("idle");
    let ping = if on_ping.as_array().is_some_and(|effects| effects.iter().any(|e| e[0] == "fetch")) { "reading" } else { "idle" };
    json!({ "name": "Node", "linkedEntity": "Job", "listens": keyed_listen("PING"),
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "reading" }],
            "events": [{ "key": "PING", "name": "PING", "input": true, "payloadSchema": key_schema() }],
            "transitions": [
                { "from": "idle", "to": "reading", "event": "GO", "effects": [fresh.clone(), remember.clone(), fetch("Ticket")] },
                { "from": "idle", "to": "reading", "event": "GO2", "effects": [fresh, remember, fetch("Note")] },
                { "from": "reading", "to": "idle", "event": "GOT", "effects": on_got },
                { "from": "reading", "to": "idle", "event": "MISSED", "effects": [["set", "@entity.note", "@payload.error"]] },
                { "from": "idle", "to": ping, "event": "PING", "effects": on_ping },
                ok, no] } })
}

/// A store driver orbital: `on_read` runs for `ROW_READ`; `WAITED`, `TOLD` and `UNTOLD` run as given.
fn driver(name: &str, entity: &str, on_read: Json, on_waited: Json) -> Json {
    let found = json!(["emit", "ROW_FOUND", { "key": "@entity.ask", "row": { "id": "t1", "title": "from the driver" } }]);
    let failed = json!(["emit", "STORE_FAILED", { "key": "@entity.ask", "message": "@payload.error" }]);
    json!({ "name": name,
        "entity": { "name": entity, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "ask", "type": "string", "default": "" }] },
        "traits": [{ "name": format!("{name}Driver"), "linkedEntity": entity,
            "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }, { "key": "TOLD", "name": "TOLD" }, { "key": "UNTOLD", "name": "UNTOLD" }],
                "transitions": [
                    { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": on_read },
                    { "from": "ready", "to": "ready", "event": "WAITED", "effects": on_waited },
                    { "from": "ready", "to": "ready", "event": "WAIT_FAILED", "effects": [failed.clone()] },
                    { "from": "ready", "to": "ready", "event": "TOLD", "effects": [found] },
                    { "from": "ready", "to": "ready", "event": "UNTOLD", "effects": [failed] }] } }],
        "pages": [{ "name": name, "path": "", "protocol": "boot", "traits": [{ "ref": format!("{name}Driver") }] }] })
}

fn ask_key() -> Json {
    json!(["set", "@entity.ask", "@payload.key"])
}

fn found() -> Json {
    json!(["emit", "ROW_FOUND", { "key": "@entity.ask", "row": { "id": "t1", "title": "from the driver" } }])
}

fn os_wait() -> Json {
    json!(["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }])
}

/// Read once the test completes its `os/wait`.
fn waiting(name: &str, entity: &str) -> Json {
    driver(name, entity, json!([ask_key(), os_wait()]), json!([found()]))
}

/// Dispatches `PING` to the row `peer` before it answers.
fn tells(peer: &str) -> Json {
    json!(["program/dispatch", "Work.Node.PING", { "key": peer }, { "emit": { "success": "TOLD", "failure": "UNTOLD" } }])
}

fn stored(entity: &str, store: &str) -> Json {
    json!({ "name": format!("{entity}s"),
        "entity": { "name": entity, "persistence": "persistent", "store": store, "read_policy": true, "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
        "traits": [], "pages": [] })
}

fn work(traits: Vec<Json>) -> Json {
    let refs: Vec<Json> = traits.iter().map(|t| json!({ "ref": t["name"] })).collect();
    json!({ "name": "Work", "entity": job(), "traits": traits, "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": refs }] })
}

fn program(orbitals: Vec<Json>) -> Json {
    json!({ "name": "wait-graph", "typeContractVersion": 1, "orbitals": orbitals })
}

fn store_program_with(traits: Vec<Json>, rows: Json, notes: Json) -> Served {
    serve(program(vec![stored("Ticket", "Rows"), stored("Note", "Notes"), work(traits), rows, notes]))
}

fn store_program(node: Json, rows: Json, notes: Json) -> Served {
    store_program_with(vec![node, feeder()], rows, notes)
}

/// [`node`] whose landed read asks `program/dispatch` of `PING` at the row `peer`: the row is asking (`Proc.asking`)
/// until that dispatch ends.
fn crossing() -> Served {
    let ask = json!([["program/dispatch", "Work.Node.PING", { "key": "@entity.peer" }, routes()]]);
    store_program(node(ask, json!([])), waiting("Rows", "Mirror"), waiting("Notes", "Echo"))
}

// Control: the same queueing at a held row with no way back is answered.
#[test]
fn control_one_row_dispatching_to_a_free_peer_is_answered() {
    bounded(|| {
        let served = crossing();
        run_crossed(&served, "k2", "k3");
        assert_eq!(note(&served, "Node", Some("k1")), "ok");
        assert_eq!(note(&served, "Node", Some("k2")), "ok");
    });
}

fn got() -> Json {
    json!([["set", "@entity.note", "got"]])
}

/// Each driver dispatches `PING` at a row once its `os/wait` completes.
fn crossed_drivers(rows_peer: &str) -> Served {
    let telling = |name: &str, entity: &str, peer: &str| driver(name, entity, json!([ask_key(), os_wait()]), json!([tells(peer)]));
    store_program(node(got(), json!([])), telling("Rows", "Mirror", rows_peer), telling("Notes", "Echo", "k1"))
}

/// k1 and k2 each hold their row on a read of their own, landed k1's first.
fn run_crossed(served: &Served, first_peer: &str, second_peer: &str) {
    let first = post(served, "Node", Some("k1"), "GO", json!({ "id": "a", "peer": first_peer }));
    asks(served, 1);
    let second = post(served, "Node", Some("k2"), "GO2", json!({ "id": "b", "peer": second_peer }));
    asks(served, 2);
    complete(served, 0);
    settle();
    complete(served, 1);
    answered(&first, "k1's read");
    answered(&second, "k2's read");
}

// A call is admitted to a row held on its own store read (EXEC-CONC-13), so a driver's dispatch into one is answered.
#[test]
fn control_a_driver_dispatch_into_an_unrelated_row_is_answered() {
    bounded(|| {
        let served = crossed_drivers("k3");
        run_crossed(&served, "", "");
        assert_eq!(note(&served, "Node", Some("k1")), "got");
        assert_eq!(note(&served, "Node", Some("k2")), "got");
    });
}

/// `Desk.GO` calls `Node`'s `GO`, so the row is a called unit whose read holds its instance (`Proc.instances`) and the
/// program waits on that call (`Proc.waits`). The `Rows` driver reads a `Note` before it answers; `Notes` runs `inner`.
fn nested(inner: Json) -> Served {
    let outer = driver(
        "Rows",
        "Mirror",
        json!([ask_key(), ["fetch", "Note", { "id": "inner", "emit": { "success": "TOLD", "failure": "UNTOLD" } }]]),
        json!([]),
    );
    called(outer, driver("Notes", "Echo", inner, json!([])))
}

/// `Desk.GO` calls `Node` k1's `GO` under the two store drivers; `Desk.PING` is a declared input of the caller.
fn called(rows: Json, notes: Json) -> Served {
    let fields = json!([{ "name": "key", "type": "string" }, { "name": "id", "type": "string" }, { "name": "peer", "type": "string" }]);
    let desk = json!({ "name": "Desk", "linkedEntity": "Job",
        "emits": [{ "event": "READ", "scope": "external", "payloadSchema": fields }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "GO", "name": "GO", "input": true }, { "key": "PING", "name": "PING", "input": true, "payloadSchema": key_schema() }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "READ", { "key": "k1", "id": "a", "peer": "" }]] },
                { "from": "idle", "to": "idle", "event": "PING", "effects": [] }] } });
    let mut row = node(got(), json!([]));
    row["listens"].as_array_mut().expect("Node listens").push(json!({ "event": "READ", "triggers": "GO", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }));
    store_program_with(vec![row, feeder(), desk], rows, notes)
}

/// The `Rows` driver waits (so `Node` k1 is parked on its read), then dispatches `Desk.PING` keyed (the program's message) and answers the read on
/// that dispatch's completion.
fn keyed_back() -> Served {
    let tell = json!(["program/dispatch", "Work.Desk.PING", { "key": "k1" }, { "key": "tell", "emit": { "success": "TOLD", "failure": "UNTOLD" } }]);
    called(driver("Rows", "Mirror", json!([ask_key(), os_wait()]), json!([tell])), waiting("Notes", "Echo"))
}

// The send carries only the driver's store call; `Desk` waits on its call to k1, which waits on that store call.
#[test]
fn a_drivers_keyed_dispatch_into_the_session_that_waits_on_its_asker_is_refused_as_a_self_wait() {
    bounded(|| {
        let served = keyed_back();
        let desk = post(&served, "Desk", None, "GO", json!({}));
        asks(&served, 1);
        settle();
        complete(&served, 0);
        answered(&desk, "Desk.GO");
        assert!(note(&served, "Node", Some("k1")).contains(REFUSAL), "{}", note(&served, "Node", Some("k1")));
    });
}

// The same dispatch, with k1 reading for a host thread: the program waits on nothing.
#[test]
fn control_a_drivers_keyed_dispatch_into_an_idle_session_runs() {
    bounded(|| {
        let served = keyed_back();
        let row = post(&served, "Node", Some("k1"), "GO", json!({ "id": "a", "peer": "" }));
        asks(&served, 1);
        settle();
        complete(&served, 0);
        answered(&row, "k1's read");
        assert_eq!(note(&served, "Node", Some("k1")), "got");
    });
}

// Cycle: the program waits on its call to k1; k1 waits on the outer frame, that on the inner one; the inner driver's
// dispatch to k1 is for the held program and carries that call.
#[test]
fn a_nested_drivers_read_dispatching_back_to_the_outer_asker_is_refused() {
    bounded(|| {
        let served = nested(json!([ask_key(), tells("k1")]));
        answered(&post(&served, "Desk", None, "GO", json!({})), "Desk.GO");
        assert!(note(&served, "Node", Some("k1")).contains(REFUSAL), "{}", note(&served, "Node", Some("k1")));
    });
}

// Control for the nested read.
#[test]
fn control_a_nested_read_with_no_dispatch_back_is_answered() {
    bounded(|| {
        let served = nested(json!([ask_key(), found()]));
        answered(&post(&served, "Desk", None, "GO", json!({})), "Desk.GO");
        assert_eq!(note(&served, "Node", Some("k1")), "got");
    });
}

fn same_read() -> Json {
    json!([["fetch", "Ticket", { "id": "same", "emit": { "success": "GOT", "failure": "MISSED" } }]])
}

// No join happens (k1's driver has not ended its pass): k1's frame asks a dispatch, the program waits on its call to k2
// (`Proc.waits`), k2's own driver dispatches to k2 through that held program.
#[test]
fn a_dispatch_from_a_read_the_program_waits_on_is_refused() {
    bounded(|| {
        let rows = driver("Rows", "Mirror", json!([ask_key(), tells("k2")]), json!([]));
        let served = store_program(node(got(), same_read()), rows, waiting("Notes", "Echo"));
        answered(&post(&served, "Node", Some("k1"), "GO", json!({ "id": "same", "peer": "" })), "k1's read");
        assert!(note(&served, "Node", Some("k2")).contains(REFUSAL), "{}", note(&served, "Node", Some("k2")));
    });
}

// Control: an identical read from an unrelated row follows the open call.
#[test]
fn control_an_identical_read_from_an_unrelated_row_follows_the_call() {
    bounded(|| {
        let served = store_program(node(got(), json!([])), waiting("Rows", "Mirror"), waiting("Notes", "Echo"));
        let first = post(&served, "Node", Some("k1"), "GO", json!({ "id": "same", "peer": "" }));
        asks(&served, 1);
        let second = post(&served, "Node", Some("k3"), "GO", json!({ "id": "same", "peer": "" }));
        settle();
        assert_eq!(served.asked.lock().unwrap().len(), 1, "the second read did not follow the first");
        complete(&served, 0);
        answered(&first, "k1's read");
        answered(&second, "k3's read");
        assert_eq!(note(&served, "Node", Some("k1")), "got");
        assert_eq!(note(&served, "Node", Some("k3")), "got");
    });
}

fn ask_tick() -> Json {
    json!(["program/tick", { "emit": { "success": "TICKED", "failure": "REFUSED" } }])
}

/// `Line` (its own orbital and entity, so `Pulse`'s ticks cover none of its rows) is a keyed row whose `GO` runs `go`. `Pulse.beat` (due) runs `beat`; `Pulse.touch` (never due on its own)
/// sends `WORK` to `Line` k1, as `Pulse`'s `PING` does.
fn ticked(go: Json, got: Json, beat: Json, rows: Json) -> Served {
    let work_k1 = json!(["emit", "WORK", { "key": "k1" }]);
    let line = json!({ "name": "Line", "linkedEntity": "Beat",
        "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Clock", "trait": "Pulse" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "reading" }], "transitions": [
            { "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]] },
            { "from": "idle", "to": "idle", "event": "GO", "effects": go },
            { "from": "idle", "to": "reading", "event": "READ", "effects": same_read() },
            { "from": "reading", "to": "idle", "event": "GOT", "effects": got },
            { "from": "reading", "to": "idle", "event": "MISSED", "effects": [["set", "@entity.note", "@payload.error"]] },
            { "from": "idle", "to": "idle", "event": "TICKED", "effects": [["set", "@entity.note", "ticked"]] },
            { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.note", "@payload.error"]] }] } });
    let pulse = json!({ "name": "Pulse", "linkedEntity": "Tock",
        "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": key_schema() }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "PING", "effects": [work_k1.clone()] },
            { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["set", "@entity.note", "seen"]] },
            { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["set", "@entity.note", "@payload.error"]] }] },
        "ticks": [
            { "name": "beat", "interval": 1, "runsInBackground": true, "effects": [beat] },
            { "name": "touch", "interval": 3_600_000, "runsInBackground": true, "effects": [work_k1] }] });
    let clock = json!({ "name": "Clock",
        "entity": { "name": "Tock", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" },
            { "name": "count", "type": "number", "default": 0 },
            { "name": "note", "type": "string", "default": "" }] },
        "traits": [pulse],
        "pages": [{ "name": "Clocked", "path": "", "protocol": "boot", "traits": [{ "ref": "Pulse" }] }] });
    let lines = json!({ "name": "Lines",
        "entity": { "name": "Beat", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" },
            { "name": "count", "type": "number", "default": 0 },
            { "name": "note", "type": "string", "default": "" }] },
        "traits": [line],
        "pages": [{ "name": "Lined", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }] });
    let served = serve(program(vec![stored("Ticket", "Rows"), stored("Note", "Notes"), clock, lines, rows, driver("Notes", "Echo", json!([ask_key(), found()]), json!([]))]));
    let noon = || orbital_core_runtime::tick_clock::Calendar::at(43_200_000);
    assert!(served.kernel.due_ticks_at(0, noon).is_empty(), "the first pass only captures the clock");
    past_interval(&served);
    served
}

fn past_interval(served: &Served) {
    let from = served.kernel.monotonic_ms();
    while served.kernel.monotonic_ms() < from + 2 {
        std::thread::yield_now();
    }
}

fn plain_ticked() -> Served {
    ticked(json!([ask_tick()]), json!([]), json!(["set", "@entity.count", ["+", "@entity.count", 1]]), waiting("Rows", "Mirror"))
}

/// The `Rows` driver waits, then books a second wait that is never completed (so its call stays open and takes
/// followers) and asks a tick pass before it answers.
fn ticking_driver(beat: Json) -> Served {
    let again = json!(["os/wait", 7, { "key": "again", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]);
    let tick = json!(["program/tick", { "emit": { "success": "TOLD", "failure": "UNTOLD" } }]);
    let rows = driver("Rows", "Mirror", json!([ask_key(), os_wait()]), json!([again, tick]));
    ticked(json!([]), json!([["set", "@entity.note", "got"]]), beat, rows)
}

fn run_ticking(served: &Served) {
    let row = post(served, "Line", Some("k1"), "READ", json!({}));
    asks(served, 1);
    complete(served, 0);
    answered(&row, "k1's read");
}

// The frame is asking (`Proc.asking`, `Asker.wait` = the tick), so the beat's identical read does not follow the
// frame's own call: it opens its own, whose driver run waits until the test fails its `os/wait` and then answers.
#[test]
fn an_asked_tick_whose_fetch_would_join_its_askers_open_read_reads_on_its_own() {
    bounded(|| {
        let beat = json!(["fetch", "Ticket", { "id": "same", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]);
        let again = json!(["os/wait", 7, { "key": "again", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]);
        let tick = json!(["program/tick", { "emit": { "success": "TOLD", "failure": "UNTOLD" } }]);
        let mut rows = driver("Rows", "Mirror", json!([ask_key(), os_wait()]), json!([again, tick]));
        for transition in rows["traits"][0]["stateMachine"]["transitions"].as_array_mut().expect("the driver's transitions") {
            if transition["event"] == "WAIT_FAILED" {
                transition["effects"] = json!([found()]);
            }
        }
        let served = ticked(json!([]), json!([["set", "@entity.note", "got"]]), beat, rows);
        let row = post(&served, "Line", Some("k1"), "READ", json!({}));
        asks(&served, 1);
        complete(&served, 0);
        asks(&served, 3);
        let (key, site) = served.asked.lock().unwrap()[2].clone();
        let sink = Arc::clone(&served.sink);
        std::thread::spawn(move || sink.complete(&site, &key, Err(OsError::new(OsErrorKind::Io, "the test's own read"))))
            .join()
            .unwrap();
        answered(&row, "k1's read");
        assert_eq!(note(&served, "Line", Some("k1")), "got", "program/tick did not answer success");
        until("the tick's read was answered", || note(&served, "Pulse", None) == "seen");
    });
}

// Control: the pass's tick reading another entity runs.
#[test]
fn control_an_asked_tick_reading_another_row_runs() {
    bounded(|| {
        let beat = json!(["fetch", "Note", { "id": "other", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]);
        let served = ticking_driver(beat);
        run_ticking(&served);
        assert_eq!(note(&served, "Line", Some("k1")), "got");
        let deadline = Instant::now() + INNER;
        while note(&served, "Pulse", None).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(note(&served, "Pulse", None), "seen");
    });
}

// A tick part that calls the row suspended on that tick's ask re-enters its step: refused (EXEC-CONC-13, EXEC-TICK-6).
#[test]
fn an_asked_tick_with_a_part_on_the_askers_own_row_is_refused_as_a_self_wait() {
    bounded(|| {
        let served = ticked(json!([ask_tick()]), json!([]), json!(["emit", "WORK", { "key": "k1" }]), waiting("Rows", "Mirror"));
        answered(&post(&served, "Line", Some("k1"), "GO", json!({})), "k1's GO");
        let refusal = note(&served, "Line", Some("k1"));
        assert!(refusal.contains("EXEC-CONC-14"), "{refusal}");
        assert_eq!(field(&served, "Line", Some("k1"), "count"), Json::Null, "the part never ran on the waiting row");
    });
}

/// Line k1 waiting on an asked pass whose `beat` is handed out.
fn waiting_on_tick() -> (Served, Reply) {
    let served = plain_ticked();
    assert!(served.kernel.hand_tick_out("Pulse", "beat"));
    let row = post(&served, "Line", Some("k1"), "GO", json!({}));
    settle();
    assert!(row.try_recv().is_err(), "the pass went on past an open firing");
    (served, row)
}

// Cycle: k1 asks a tick pass (`Proc.asking`, waits the tick); `PING` parks the program on a call to k1, which queues; the
// tick cannot run behind the held program. The program's wait extends to k1 (`record_wait`, `askers`).
#[test]
fn a_call_from_the_program_to_a_row_waiting_on_an_asked_tick_is_refused() {
    bounded(|| {
        let (served, row) = waiting_on_tick();
        let ping = post(&served, "Pulse", None, "PING", json!({}));
        let told = format!("{:?}", ping.recv_timeout(INNER).expect("the call is refused, not queued"));
        assert!(told.contains(REFUSAL), "{told}");
        served.kernel.tick_handed_back("Pulse", "beat");
        answered(&row, "k1's GO");
        assert_eq!(note(&served, "Line", Some("k1")), "ticked");
    });
}

// Control: a wait extended to a tick asker (the refused call's) is gone once that work lands: after the pass is
// answered, and again after the next firing, a fresh call to the former waiter is answered.
#[test]
fn control_a_message_to_a_former_waiter_after_its_work_landed_is_answered() {
    bounded(|| {
        let (served, row) = waiting_on_tick();
        let refused = post(&served, "Pulse", None, "PING", json!({}));
        let told = format!("{:?}", refused.recv_timeout(INNER).expect("the call is refused, not queued"));
        assert!(told.contains(REFUSAL), "{told}");
        served.kernel.tick_handed_back("Pulse", "beat");
        answered(&row, "k1's GO");

        answered(&post(&served, "Pulse", None, "PING", json!({})), "the PING after the landed pass");
        until("the first fresh PING stepped k1", || field(&served, "Line", Some("k1"), "count") == json!(1));

        past_interval(&served);
        answered(&post(&served, "Line", Some("k1"), "GO", json!({})), "k1's second GO");
        assert_eq!(field(&served, "Pulse", None, "count").as_f64(), Some(2.0), "the beat did not fire again");
        answered(&post(&served, "Pulse", None, "PING", json!({})), "the PING after the next firing");
        until("the second fresh PING stepped k1", || field(&served, "Line", Some("k1"), "count") == json!(2));
    });
}

// Control (1): a program dispatch posted by no work of the wait queues; it is not refused.
#[test]
fn control_a_program_dispatch_to_a_row_waiting_on_an_asked_tick_queues() {
    bounded(|| {
        let (served, row) = waiting_on_tick();
        let (tx, sent) = std::sync::mpsc::channel();
        let kernel = Arc::clone(&served.kernel);
        std::thread::spawn(move || {
            let start = event_start("Line".into(), Some("k1".into()), "WORK".into(), Value::Null, None, None, None);
            let dispatch = ViewerDispatch::new(None, None, start).addressed_to("Line", "k1");
            let ran = match kernel.program_turn().send_program_dispatch(dispatch) {
                Ok(reply) => reply.wait().map_err(|e| e.to_string()),
                Err(_) => Err("answered back to run in place".to_string()),
            };
            let _ = tx.send(ran);
        });
        settle();
        assert!(sent.try_recv().is_err(), "the dispatch did not queue behind the wait");
        served.kernel.tick_handed_back("Pulse", "beat");
        answered(&row, "k1's GO");
        let ran = sent.recv_timeout(INNER).expect("the queued dispatch ran");
        assert!(ran.is_ok(), "{ran:?}");
        until("the dispatch stepped the row", || field(&served, "Line", Some("k1"), "count") == json!(1));
    });
}

// Control (3): the next firing of the same tick is not the finished one.
#[test]
fn control_the_next_firing_of_the_same_tick_is_not_refused() {
    bounded(|| {
        let beat = json!(["set", "@entity.count", ["+", "@entity.count", 1]]);
        let served = ticked(json!([ask_tick()]), json!([]), beat, waiting("Rows", "Mirror"));
        for round in 0..2 {
            answered(&post(&served, "Line", Some("k1"), "GO", json!({})), "k1's GO");
            assert_eq!(note(&served, "Line", Some("k1")), "ticked", "round {round}");
            assert_eq!(field(&served, "Pulse", None, "count").as_f64(), Some(f64::from(round + 1)), "the beat did not fire");
            past_interval(&served);
        }
    });
}

/// A viewer's `Front.GO` is heard by the program-wide `Seeder`, which dispatches `target` of its own program while the
/// viewer's session waits on the call that delivered it; `options` are the dispatch's besides its routes.
fn asked_for_a_viewer(target: &str, key: Option<&str>, held: bool) -> Served {
    let [ok, no] = answered_routes("idle");
    let mut options = routes();
    if let Some(key) = key {
        options["key"] = json!(key);
    }
    let front = json!({ "name": "Front", "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "GO", "name": "GO", "input": true }, { "key": "KICK", "name": "KICK" }, { "key": "PING", "name": "PING", "input": true }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "KICK", {}]] },
                { "from": "idle", "to": "idle", "event": "PING", "effects": [] }] } });
    let mut kick = vec![json!(["program/dispatch", target, {}, options])];
    if held {
        kick.push(json!(["fetch", "Ticket", { "id": "held", "emit": { "success": "GOT", "failure": "MISSED" } }]));
    }
    let seeder = json!({ "name": "Seeder", "linkedEntity": "Job",
        "listens": [{ "event": "KICK", "triggers": "KICK", "source": { "kind": "trait", "trait": "Front" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "KICK", "effects": kick },
            { "from": "idle", "to": "idle", "event": "GOT", "effects": [] },
            { "from": "idle", "to": "idle", "event": "MISSED", "effects": [] },
            ok, no] } });
    let tool = json!({ "name": "Tool", "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }, { "name": "done" }],
            "events": [{ "key": "RUN", "name": "RUN", "input": true }],
            "transitions": [{ "from": "ready", "to": "done", "event": "RUN", "effects": [] }] } });
    let work = json!({ "name": "Work", "entity": job(), "traits": [front, seeder, tool], "pages": [
        { "name": "Desk", "path": "/desk", "traits": [{ "ref": "Front" }] },
        { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Seeder" }, { "ref": "Tool" }] }] });
    serve(program(vec![stored("Ticket", "Rows"), work, waiting("Rows", "Mirror")]))
}

fn viewer_goes(served: &Served) {
    let turn = served.kernel.host_turn(Some("s-alice"));
    crate::support::door::run_as(&turn, Some("s-alice"), "Front", None, "GO", Value::Null).expect("the viewer's GO");
}

// The asker's step holds the viewer's call open on a read until the test completes its driver's `os/wait`.
#[test]
fn a_keyed_dispatch_asked_for_a_viewer_runs_while_the_viewers_session_still_waits() {
    bounded(|| {
        let served = asked_for_a_viewer("Work.Tool.RUN", Some("t1"), true);
        let kernel = Arc::clone(&served.kernel);
        let (tx, went) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some("s-alice"));
            let _ = tx.send(crate::support::door::run_as(&turn, Some("s-alice"), "Front", None, "GO", Value::Null).map(|_| ()).map_err(|e| format!("{e:?}")));
        });
        asks(&served, 1);
        settle();
        assert!(went.try_recv().is_err(), "the viewer's session is not waiting");
        complete(&served, 0);
        assert_eq!(went.recv_timeout(INNER).expect("the viewer's GO"), Ok(()));
        until("the asker was answered", || !note(&served, "Seeder", None).is_empty());
        assert_eq!(note(&served, "Seeder", None), "ok");
        let tool = served.kernel.host_turn(None).get_state("Tool", None).map(|s| s.current_state);
        assert_eq!(tool.as_deref(), Some("done"));
    });
}

// Control: unkeyed, the asking step waits, so a dispatch into the session that waits on it is a cycle.
#[test]
fn control_an_unkeyed_dispatch_into_the_process_that_waits_on_it_is_still_refused() {
    bounded(|| {
        let served = asked_for_a_viewer("Work.Front.PING", None, false);
        viewer_goes(&served);
        until("the asker was answered", || !note(&served, "Seeder", None).is_empty());
        assert!(note(&served, "Seeder", None).contains(REFUSAL), "{}", note(&served, "Seeder", None));
    });
}

/// `Line` k1's `GO` runs a 500 ms `os/wait`, which makes the row ask, then `then`; `PING` calls k1 meanwhile.
fn called_while_asking(then: Vec<Json>) -> (Served, Reply, Reply) {
    let mut go = vec![json!(["os/wait", 500, { "emit": { "success": "SLEPT", "failure": "REFUSED" } }])];
    go.extend(then);
    let served = ticked(Json::Array(go), json!([]), json!(["set", "@entity.count", 1]), waiting("Rows", "Mirror"));
    assert!(served.kernel.hand_tick_out("Pulse", "beat"));
    let row = post(&served, "Line", Some("k1"), "GO", json!({}));
    settle();
    let ping = post(&served, "Pulse", None, "PING", json!({}));
    (served, row, ping)
}

// The call is queued before the tick wait exists: recording the wait must reach it.
#[test]
fn a_call_queued_before_its_target_waits_on_an_asked_tick_is_refused() {
    bounded(|| {
        let (served, row, ping) = called_while_asking(vec![ask_tick()]);
        let told = format!("{:?}", ping.recv_timeout(INNER).expect("the queued call is refused"));
        assert!(told.contains(REFUSAL), "{told}");
        served.kernel.tick_handed_back("Pulse", "beat");
        answered(&row, "k1's GO");
    });
}

#[test]
fn control_a_call_queued_behind_an_asking_row_that_waits_on_no_tick_is_answered() {
    bounded(|| {
        let (served, row, ping) = called_while_asking(Vec::new());
        answered(&row, "k1's GO");
        answered(&ping, "the queued PING");
        until("PING stepped k1", || field(&served, "Line", Some("k1"), "count") == json!(1));
        served.kernel.tick_handed_back("Pulse", "beat");
    });
}

/// Program ticks `Pulse.beat` and `Echo.ring`, each on its own trait. `beat` asks a tick pass; `ring`'s firing is held on
/// a stored read until the test completes its driver's `os/wait`, then runs `then`. Each trait notes its own pass's answer.
fn two_ticks(then: Json) -> Served {
    let ticking = |name: &str, entity: &str, tick: &str, effects: Json| {
        json!({ "name": format!("{name}s"),
            "entity": { "name": entity, "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "note", "type": "string", "default": "" }] },
            "traits": [{ "name": name, "linkedEntity": entity,
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "TICKED", "effects": [["set", "@entity.note", "ticked"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.note", "@payload.error"]] },
                    { "from": "idle", "to": "idle", "event": "GOT" },
                    { "from": "idle", "to": "idle", "event": "MISSED" }] },
                "ticks": [{ "name": tick, "interval": 1, "runsInBackground": true, "effects": effects }] }],
            "pages": [{ "name": format!("{name}Page"), "path": "", "protocol": "boot", "traits": [{ "ref": name }] }] })
    };
    let read = json!(["fetch", "Ticket", { "id": "t1", "emit": { "success": "GOT", "failure": "MISSED" } }]);
    let served = serve(program(vec![
        stored("Ticket", "Rows"),
        ticking("Pulse", "Tock", "beat", json!([ask_tick()])),
        ticking("Echo", "Chime", "ring", json!([read, then])),
        waiting("Rows", "Mirror"),
    ]));
    let noon = || orbital_core_runtime::tick_clock::Calendar::at(43_200_000);
    assert!(served.kernel.due_ticks_at(0, noon).is_empty(), "the first pass only captures the clock");
    past_interval(&served);
    let kernel = Arc::clone(&served.kernel);
    std::thread::spawn(move || kernel.send_due_tick("Pulse", "beat"));
    asks(&served, 1);
    // Both intervals pass before `ring` asks, so its own pass finds `beat` due.
    settle();
    assert!(note(&served, "Pulse", None).is_empty(), "beat's pass did not wait for ring");
    complete(&served, 0);
    until("beat's pass was answered", || !note(&served, "Pulse", None).is_empty());
    served
}

// EXEC-CONC-14: `beat` waits for `ring`, so `ring`'s wait for `beat` would close the cycle and is refused; `beat`'s stands.
#[test]
fn of_two_ticks_that_wait_on_each_other_the_second_wait_is_refused() {
    bounded(|| {
        let served = two_ticks(ask_tick());
        let echo = note(&served, "Echo", None);
        assert!(echo.contains("Pulse.beat: self-wait") && echo.contains(REFUSAL), "{echo}");
        let pulse = note(&served, "Pulse", None);
        assert!(!pulse.contains("Echo.ring"), "the first wait was refused too: {pulse}");
    });
}

#[test]
fn control_a_tick_waiting_on_a_tick_that_waits_on_nothing_is_not_refused_for_it() {
    bounded(|| {
        let served = two_ticks(json!(["set", "@entity.note", "rang"]));
        assert_eq!(note(&served, "Echo", None), "rang");
        let pulse = note(&served, "Pulse", None);
        // `beat` is part of its own firing, so its pass still names itself and only itself.
        assert!(pulse.contains("Pulse.beat: self-wait") && !pulse.contains("Echo.ring"), "{pulse}");
    });
}

/// `Desk` is one process of the program; asked, it dispatches `PING` at the row it is told and answers once that ran.
/// `Node` rows and the session trait `Front` ask it.
fn called_back() -> Served {
    let ask = |key: &str| json!([["emit", "ASK", { "key": key }]]);
    let [ok, no] = answered_routes("idle");
    let heard = |source: &str| json!({ "event": "ASK", "triggers": "ASK", "source": { "kind": "trait", "trait": source } });
    let machine = |events: Json, transitions: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "events": events, "transitions": transitions });
    let input = |name: &str| json!({ "key": name, "name": name, "input": true, "payloadSchema": key_schema() });
    let node = json!({ "name": "Node", "linkedEntity": "Job", "listens": keyed_listen("PING"),
        "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": key_schema() }],
        "stateMachine": machine(json!([input("PING")]), json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.peer", "went"], ["emit", "ASK", { "key": "@entity.id" }]] },
            { "from": "idle", "to": "idle", "event": "PING", "effects": [["set", "@entity.note", "pinged"]] }])) });
    let desk = json!({ "name": "Desk", "linkedEntity": "Log", "listens": [heard("Node"), heard("Front")],
        "stateMachine": machine(json!([]), json!([
            { "from": "idle", "to": "idle", "event": "ASK", "effects": [["program/dispatch", "Work.Node.PING", { "key": "@payload.key" }, routes()]] }, ok, no])) });
    let front = json!({ "name": "Front", "linkedEntity": "Seat", "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": key_schema() }],
        "stateMachine": machine(json!([]), json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": ask("k9") }])) });
    let plain = |name: &str| json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "note", "type": "string", "default": "" }] });
    serve(program(vec![json!({ "name": "Work", "entity": job(), "auxiliaryEntities": [plain("Log"), plain("Seat")], "traits": [node, desk, front],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Node" }, { "ref": "Desk" }] }, { "name": "Home", "path": "/", "traits": [{ "ref": "Front" }] }] })]))
}

/// A row that waits on the program is dispatched back to by it: admitted beside the wait, as a call is (EXEC-CONC-13).
#[test]
fn a_dispatch_back_to_the_row_that_waits_on_its_asker_runs() {
    bounded(|| {
        let served = called_back();
        answered(&post(&served, "Node", Some("k1"), "GO", json!({ "key": "k1" })), "k1's GO");
        assert_eq!((note(&served, "Desk", None), note(&served, "Node", Some("k1"))), ("ok".to_string(), "pinged".to_string()));
    });
}

/// A viewer's session waits on the program, which dispatches to a program row for that viewer: the row's own message, never
/// the waiting session's.
#[test]
fn a_dispatch_to_a_row_for_a_viewer_whose_session_waits_runs_in_the_row() {
    bounded(|| {
        let served = called_back();
        crate::support::door::run_as(&served.kernel.program_turn(), Some("ann"), "Front", None, "GO", payload(json!({}))).expect("ann's GO");
        assert_eq!((note(&served, "Desk", None), note(&served, "Node", Some("k9"))), ("ok".to_string(), "pinged".to_string()));
    });
}
