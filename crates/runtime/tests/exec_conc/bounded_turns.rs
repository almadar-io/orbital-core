//! P-058 P5-1b, bounded turns (owner 2026-11-30 night): a cascade a scheduler thread runs yields at a unit boundary
//! once its turn has run `UNITS_PER_TURN` units; the rest is its owner's next turn, ahead of the owner's other mail, so
//! other owners run in between while the dispatch stays one dispatch. Order is decided by a controlled schedule.

use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::owners::UNITS_PER_TURN;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink, OsSessionPending};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// `Desk`, the program's singleton, sends `GO`, `ASK` or `POKE` to the row `key` of `Line`, a keyed row a row kernel
/// owns. `GO` starts a chain of `n + 1` steps of `STEP` on the row, each its own unit; `ASK` does the same after a keyed
/// `os/wait` whose completion is `DONE`; `POKE` steps an idle row once.
fn chain_program() -> OrbitalSchema {
    let keyed = json!([{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }]);
    let listen = |event: &str| json!({ "event": event, "triggers": event, "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } });
    let send = |event: &str, emitted: &str| json!({ "from": "idle", "to": "idle", "event": event, "effects": [["emit", emitted, { "key": "@payload.key", "n": "@payload.n" }]] });
    from_json_value(&json!({ "name": "chains", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "GO", "scope": "external", "payloadSchema": keyed }, { "event": "ASK", "scope": "external", "payloadSchema": keyed },
                        { "event": "POKE", "scope": "external", "payloadSchema": keyed }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  send("SEND_GO", "GO"), send("SEND_ASK", "ASK"), send("SEND_POKE", "POKE")] } },
            { "name": "Line", "linkedEntity": "Job",
              "emits": [{ "event": "STEP", "payloadSchema": [{ "name": "n", "type": "number" }] }],
              "listens": [listen("GO"), listen("ASK"), listen("POKE")],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }, { "name": "finished" }, { "name": "poked" }, { "name": "answered" }, { "name": "early" }],
                  "transitions": [
                      { "from": "idle", "to": "running", "event": "GO", "effects": [["emit", "STEP", { "n": "@payload.n" }]] },
                      { "from": "idle", "to": "running", "event": "ASK", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }], ["emit", "STEP", { "n": "@payload.n" }]] },
                      { "from": "running", "to": "running", "event": "STEP", "guard": [">", "@payload.n", 0], "effects": [["emit", "STEP", { "n": ["-", "@payload.n", 1] }]] },
                      { "from": "running", "to": "finished", "event": "STEP", "guard": ["=", "@payload.n", 0] },
                      { "from": "idle", "to": "poked", "event": "POKE" },
                      { "from": "finished", "to": "answered", "event": "DONE" },
                      { "from": "running", "to": "early", "event": "DONE" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// One stepped trait as the dispatch reported it: name, from, to, executed and the payload it was delivered.
type Step = (String, String, String, bool, String);

fn steps_of(outcomes: &DispatchOutcomes) -> Vec<Step> {
    outcomes
        .iter()
        .filter(|(name, _)| name == "Line")
        .map(|(name, step)| (name.clone(), step.previous_state.clone(), step.new_state.clone(), step.executed, value_to_json(&step.payload).to_string()))
        .collect()
}

/// A program kernel served by a completion sink this test holds: every keyed, routed `os/*` ask defers and is recorded,
/// and every dispatch the sink reports is recorded as its event and Line's steps (`None` for one that failed).
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    reported: Arc<Mutex<Vec<(String, Option<Vec<Step>>)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    served_program(chain_program())
}

fn served_program(program: OrbitalSchema) -> Served {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(program).unwrap();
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
    let reported: Arc<Mutex<Vec<(String, Option<Vec<Step>>)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let reported = Arc::clone(&reported);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            reported.lock().unwrap().push((event.to_string(), result.ok().map(|outcomes| steps_of(&outcomes))));
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    kernel.set_session_pending(Arc::new(OsSessionPending::new(Arc::clone(&handles.completions), Arc::clone(&sink))));
    Served { kernel, sink, asked, reported, _handles: handles }
}

fn detached(kernel: &RuntimeKernel, event: &str, key: &str, n: usize) {
    crate::support::door::run(&kernel.detached_turn(), "Desk", None, event, payload(json!({ "key": key, "n": n }))).unwrap();
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.program_turn().get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// A row of `Line` on the same row kernel as `row`, and one on another: `None` when the pool has one row kernel.
fn neighbour_and_stranger(kernel: &Arc<RuntimeKernel>, row: &str) -> Option<(String, String)> {
    let owner = kernel.place_of_site("Line", row);
    let neighbour = (0..512).map(|i| format!("n{i}")).find(|other| kernel.place_of_site("Line", other) == owner)?;
    let stranger = (0..512).map(|i| format!("s{i}")).find(|other| kernel.place_of_site("Line", other) != owner)?;
    Some((neighbour, stranger))
}

/// Every owner's mailbox message under `schedule`, in the order they started, as `(owner, kind:trait:event)`.
fn messages(schedule: &Schedule) -> Vec<(String, String)> {
    schedule
        .passed()
        .iter()
        .filter_map(|point| point.split_once(":message:").map(|(owner, what)| (owner.to_string(), what.to_string())))
        .collect()
}

/// The steps `kernel` reports for the chain `GO` of `n` started on row `row` of a kernel with no owners: the twin.
fn unbounded_twin(row: &str, n: usize) -> Vec<Step> {
    let twin = crate::support::TestKernel::server().register(chain_program());
    let outcomes = crate::support::door::run(&twin.program_turn(), "Desk", None, "SEND_GO", payload(json!({ "key": row, "n": n }))).unwrap();
    assert_eq!(line_state(&twin, row), "finished", "the twin's chain did not finish");
    steps_of(&outcomes)
}

const LONG: usize = 3 * UNITS_PER_TURN;

// P5-1b with S9: a chain of more units than a turn's budget, on one row kernel, yields its turn: a message to another
// owner, queued before its first turn and offered at its pick, runs before the chain ends, and so does a message to another row of the chain's own kernel
// (another process); and the chain's steps are exactly those of the same chain run unbounded on a kernel with no
// owners.
#[test]
fn a_cascade_longer_than_its_turn_lets_another_owner_run_and_stays_one_dispatch() {
    let served = served();
    let Some((neighbour, stranger)) = neighbour_and_stranger(&served.kernel, "a") else {
        eprintln!("skipped: one row kernel cannot hold two rows apart");
        return;
    };
    let owners = table(&served.kernel, "keyedParks");
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&served.kernel, "SEND_GO", "a", LONG);
    let go_pick = schedule.await_parked(1);
    assert!(go_pick[0].starts_with("pick:"), "{go_pick:?}");
    let chain_owner = go_pick[0].strip_prefix("pick:").expect("a pick point").to_string();
    detached(&served.kernel, "SEND_POKE", &stranger, 0);
    detached(&served.kernel, "SEND_POKE", &neighbour, 0);
    let offered = schedule.await_parked(3);
    assert!(offered.iter().all(|point| point.starts_with("pick:")), "{offered:?}");
    schedule.let_pass(&chain_owner);
    schedule.allow(&go_pick[0]);
    until("the chain yielded its first turn", || schedule.passed().iter().any(|point| point == &format!("{chain_owner}:turn-yield")));
    schedule.run_free();
    until("the chain and both pokes ran", || {
        line_state(&served.kernel, "a") == "finished" && line_state(&served.kernel, &stranger) == "poked" && line_state(&served.kernel, &neighbour) == "poked" && !served.kernel.owner_work_in_flight()
    });
    let ran: Vec<(String, String)> = messages(&schedule).into_iter().filter(|(owner, _)| owner != "program").collect();
    let own: Vec<&str> = ran.iter().filter(|(owner, _)| *owner == chain_owner).map(|(_, what)| what.as_str()).collect();
    assert_eq!(own.first().copied(), Some("deliver:Line:GO"), "{ran:?}");
    let continued = own.iter().filter(|what| what.starts_with("continue:")).count();
    assert!(continued >= 2, "a chain of {LONG} units yielded {continued} times: {ran:?}");
    let last_continue = own.iter().rposition(|what| what.starts_with("continue:")).expect("a continue ran");
    let neighbour_poke = own.iter().position(|what| *what == "deliver:Line:POKE").expect("the neighbour's poke ran");
    assert!(neighbour_poke < last_continue, "the neighbour's poke waited for the whole chain: {ran:?}");
    let first_continue = ran.iter().position(|(owner, what)| *owner == chain_owner && what.starts_with("continue:")).expect("a continue ran");
    let stranger_poke = ran.iter().position(|(owner, what)| *owner != chain_owner && what == "deliver:Line:POKE").expect("the stranger's poke ran");
    assert!(stranger_poke < first_continue, "the other owner's message waited for the whole chain: {ran:?}");
    assert!(schedule.passed().iter().any(|point| point == &format!("{chain_owner}:turn-yield")), "no turn yielded");
    let chain = served.reported.lock().unwrap().iter().find(|(event, _)| event == "GO").cloned().expect("the chain's dispatch was reported");
    assert_eq!(chain.1, Some(unbounded_twin("a", LONG)), "the bounded chain's steps differ from the unbounded twin's");
    assert_eq!(served.reported.lock().unwrap().iter().filter(|(event, _)| event == "GO").count(), 1, "the chain was reported as more than one dispatch");
    assert_eq!(table(&served.kernel, "keyedParks"), owners, "a yielded turn left its dispatch open");
}

// Control: a chain shorter than a turn's budget runs in one turn, its steps those of the twin.
#[test]
fn control_a_cascade_shorter_than_its_turn_runs_in_one_turn() {
    let served = served();
    let schedule = Schedule::new();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let short = UNITS_PER_TURN / 4;
    detached(&served.kernel, "SEND_GO", "a", short);
    until("the chain ran", || line_state(&served.kernel, "a") == "finished" && !served.kernel.owner_work_in_flight());
    let ran = messages(&schedule);
    assert!(ran.iter().all(|(_, what)| !what.starts_with("continue:")), "a short chain yielded: {ran:?}");
    assert!(!schedule.passed().iter().any(|point| point.ends_with(":turn-yield")), "a short chain yielded");
    let chain = served.reported.lock().unwrap().iter().find(|(event, _)| event == "GO").cloned().expect("the chain's dispatch was reported");
    assert_eq!(chain.1, Some(unbounded_twin("a", short)));
}

// P5-1b with EXEC-CONC-1: the completion of a keyed ask the chain made, arriving while the chain waits between its
// turns, runs only after the whole chain has ended: the chain's dispatch is still open while it is yielded.
#[test]
fn a_completion_for_a_key_the_yielded_cascade_asked_waits_for_the_whole_cascade() {
    let served = served();
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&served.kernel, "SEND_ASK", "a", LONG);
    let first = schedule.await_parked(1);
    let pick = first[0].clone();
    let owner = pick.strip_prefix("pick:").expect("a pick point").to_string();
    schedule.let_pass(&owner);
    schedule.allow(&pick);
    until("the chain's first turn yielded", || schedule.passed().iter().any(|point| *point == format!("{owner}:turn-yield")));
    schedule.await_at(&pick);
    assert_eq!(line_state(&served.kernel, "a"), "running", "the chain ended in its first turn");
    let (key, site) = served.asked.lock().unwrap().first().cloned().expect("the chain asked its keyed ask");
    let sink = Arc::clone(&served.sink);
    let (completed_tx, completed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))));
        let _ = completed_tx.send(());
    });
    completed.recv_timeout(Duration::from_secs(5)).expect("the completion was handed to the kernel");
    schedule.run_free();
    until("the chain and its completion ran", || matches!(line_state(&served.kernel, "a").as_str(), "answered" | "early") && !served.kernel.owner_work_in_flight());
    assert_eq!(line_state(&served.kernel, "a"), "answered", "the completion stepped the row inside the yielded chain");
    let events: Vec<String> = served.reported.lock().unwrap().iter().map(|(event, _)| event.clone()).collect();
    assert_eq!(events, ["ASK", "DONE"], "the completion was reported before the chain ended");
}

/// `Desk` sends `PING` (back to the initial state) or `HOP` (away from it) to the row `key` of `Cell`, a keyed row.
fn resting_program() -> OrbitalSchema {
    from_json_value(&resting_json()).unwrap()
}

fn resting_json() -> serde_json::Value {
    let keyed = json!([{ "name": "key", "type": "string" }]);
    let listen = |event: &str| json!({ "event": event, "triggers": event, "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } });
    let send = |event: &str, emitted: &str| json!({ "from": "idle", "to": "idle", "event": event, "effects": [["emit", emitted, { "key": "@payload.key" }]] });
    json!({ "name": "resting", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "PING", "scope": "external", "payloadSchema": keyed }, { "event": "HOP", "scope": "external", "payloadSchema": keyed }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [send("SEND_PING", "PING"), send("SEND_HOP", "HOP")] } },
            { "name": "Cell", "linkedEntity": "Job",
              "listens": [listen("PING"), listen("HOP")],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "hopped" }],
                  "transitions": [
                      { "from": "idle", "to": "idle", "event": "PING" },
                      { "from": "idle", "to": "hopped", "event": "HOP" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Cell" }] }] }] })
}

fn cell_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.program_turn().get_state("Cell", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

/// The schedule `kernel` follows from here, running free.
fn recorded(kernel: &RuntimeKernel) -> Arc<Schedule> {
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule
}

/// How many deliveries of `event` to `Cell` ran: a row reads as freed too when its send never ran.
fn delivered(schedule: &Schedule, event: &str) -> usize {
    let what = format!("deliver:Cell:{event}");
    messages(schedule).iter().filter(|(_, ran)| *ran == what).count()
}

fn send_key(kernel: &RuntimeKernel, event: &str, key: &str) {
    crate::support::door::run(&kernel.detached_turn(), "Desk", None, event, payload(json!({ "key": key }))).unwrap();
}

// G-ORBITAL-CORE-367: a keyed program-session instance back in its initial state with no open work is freed; one left in
// another state stays; and a freed key's next use rebuilds it from its initial state like a brand-new key.
#[test]
fn a_keyed_instance_back_in_its_initial_state_is_freed_and_one_left_elsewhere_stays() {
    let served = served_program(resting_program());
    let kernel = &served.kernel;
    let schedule = recorded(kernel);
    send_key(kernel, "SEND_PING", "a");
    until("the pinged row was freed", || delivered(&schedule, "PING") == 1 && !kernel.owner_work_in_flight() && cell_state(kernel, "a").is_empty());
    let base = table(kernel, "states");
    send_key(kernel, "SEND_PING", "c");
    until("the second pinged row was freed", || delivered(&schedule, "PING") == 2 && !kernel.owner_work_in_flight() && cell_state(kernel, "c").is_empty());
    assert_eq!(table(kernel, "states"), base, "the freed instance is still counted");
    send_key(kernel, "SEND_HOP", "b");
    until("the hopped row was stepped", || cell_state(kernel, "b") == "hopped");
    assert_eq!(table(kernel, "states"), base + 1, "the instance left in another state was freed");
}

// A record field's `bytes` member declared with a base64 text default holds bytes: a row that writes those bytes back is
// at its defaults and freed like any quiet row (the erlang box's row-store flights, 7,195 never freed).
#[test]
fn a_keyed_instance_whose_record_field_holds_its_default_bytes_again_is_freed() {
    let mut program = resting_json();
    program["orbitals"][0]["entity"]["fields"].as_array_mut().unwrap().push(json!({
        "name": "seen", "type": "object", "default": { "pos": 0, "tail": "" },
        "properties": { "pos": { "name": "pos", "type": "number" }, "tail": { "name": "tail", "type": "bytes" } } }));
    program["orbitals"][0]["traits"][1]["stateMachine"]["transitions"][0]["effects"] =
        json!([["set", "@entity.seen", { "pos": 0, "tail": ["bytes/from-string", ""] }]]);
    let served = served_program(from_json_value(&program).unwrap());
    let kernel = &served.kernel;
    let schedule = recorded(kernel);
    send_key(kernel, "SEND_PING", "a");
    until("the row back at its default bytes was freed", || delivered(&schedule, "PING") == 1 && !kernel.owner_work_in_flight() && cell_state(kernel, "a").is_empty());
}

#[test]
fn control_a_freed_key_used_again_is_built_afresh_in_its_initial_state() {
    let served = served_program(resting_program());
    let kernel = &served.kernel;
    let schedule = recorded(kernel);
    send_key(kernel, "SEND_PING", "a");
    until("the pinged row was freed", || delivered(&schedule, "PING") == 1 && !kernel.owner_work_in_flight() && cell_state(kernel, "a").is_empty());
    send_key(kernel, "SEND_HOP", "a");
    until("the freed key stepped from its initial state again", || cell_state(kernel, "a") == "hopped");
}
