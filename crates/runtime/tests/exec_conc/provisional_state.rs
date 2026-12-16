//! EXEC-QUEUE-11 / G-ORBITAL-CORE-256: a step that asks the host commits its transition provisionally, and a reader on
//! another thread must never see that state rewound to the one the step left while the step is replayed (Erlang: a
//! process's state is seen only after it handled a message). Order is decided by a controlled schedule, never by time.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{drive_blocking, BlockingHost, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ROW: &str = "row";

/// Wait for a state another thread is about to reach; nothing is asserted on how long it took.
fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::yield_now();
    }
}

/// `ASK` moves the row to `asked` and reads a file through the host in the same dispatch; `PLAIN` moves it with no ask.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "provisional", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Line", "linkedEntity": "Job",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }, { "name": "read" }, { "name": "failed" }, { "name": "done" }], "transitions": [
                { "from": "idle", "to": "asked", "event": "ASK", "effects": [["os/read-file", "/data/a.txt", { "emit": { "success": "READ", "failure": "FAILED" } }]] },
                { "from": "asked", "to": "read", "event": "READ" },
                { "from": "asked", "to": "failed", "event": "FAILED" },
                { "from": "idle", "to": "done", "event": "PLAIN" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }] }] }))
    .unwrap()
}

fn line_state(kernel: &RuntimeKernel) -> Option<String> {
    kernel.program_turn().get_state("Line", Some(ROW)).map(|s| s.current_state)
}

/// Run `event` on the row through a host that answers the file read later in the same dispatch, holding the dispatch at
/// every schedule point and reading the row's state from this thread at each one: `(point, state)` in order, then
/// `("end", state)`.
fn states_seen_by_another_thread(event: &'static str) -> Vec<(String, Option<String>)> {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(program()).unwrap();
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "k");
    let ran = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let answer = |request: &IoRequest| match request {
                IoRequest::Os { .. } => IoAnswer::Os(Ok(from_json_value::<Value>(&json!({ "data": "aGk=" })).unwrap().into())),
                other => BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
            };
            let started = kernel.program_turn().start_dispatch("Line", Some(ROW), event, Value::Null, None, None).map_err(|e| e.to_string())?;
            drive_blocking(&kernel, started, &answer).map(|_| ()).map_err(|e| e.to_string())
        })
    };
    let mut seen = Vec::new();
    loop {
        until("the dispatch stopped at a point or ended", || !schedule.await_parked(0).is_empty() || ran.is_finished());
        let Some(point) = schedule.await_parked(0).first().cloned() else { break };
        seen.push((point.clone(), line_state(&kernel)));
        let passed = schedule.passed().iter().filter(|p| **p == point).count();
        schedule.allow(&point);
        until(&format!("{point} passed"), || schedule.passed().iter().filter(|p| **p == point).count() > passed);
    }
    ran.join().unwrap().expect("the dispatch ran to its end");
    seen.push(("end".to_string(), line_state(&kernel)));
    seen
}

/// The first state the reader saw again after having seen another one since: a step's state went back.
fn went_back(seen: &[(String, Option<String>)]) -> Option<String> {
    let mut left: Vec<&Option<String>> = Vec::new();
    for (_, state) in seen {
        if left.last() == Some(&state) {
            continue;
        }
        if left.contains(&state) {
            return Some(format!("{state:?}"));
        }
        left.push(state);
    }
    None
}

fn distinct(seen: &[(String, Option<String>)]) -> Vec<String> {
    let mut states: Vec<String> = Vec::new();
    for state in seen.iter().filter_map(|(_, state)| state.clone()) {
        if states.last() != Some(&state) {
            states.push(state);
        }
    }
    states
}

// G-ORBITAL-CORE-256 (EXEC-QUEUE-11): while the asking step is replayed with its answer, a reader still sees the state
// it entered, never the state it left.
#[test]
fn a_reader_never_sees_an_asking_steps_state_go_back_while_the_step_is_replayed() {
    let seen = states_seen_by_another_thread("ASK");
    let asks_out = seen
        .iter()
        .position(|(point, state)| point == "k:asks-out" && state.as_deref() == Some("asked"))
        .unwrap_or_else(|| panic!("the step's effect never asked the host with the entered state shown: {seen:?}"));
    let replay = seen[asks_out..].iter().find(|(point, _)| point == "k:unit-begin").unwrap_or_else(|| panic!("no replay unit: {seen:?}"));
    assert_eq!(replay.1.as_deref(), Some("asked"), "the replay rewound the row the reader sees: {seen:?}");
    assert_eq!(went_back(&seen), None, "a reader saw the row go back to a state it had left: {seen:?}");
    assert!(matches!(distinct(&seen).as_slice(), [a, b] | [a, b, _] if a == "idle" && b == "asked"), "{seen:?}");
}

// Control: a step with no host ask shows the state before it, then the state after it.
#[test]
fn control_a_step_with_no_ask_shows_only_before_then_after() {
    let seen = states_seen_by_another_thread("PLAIN");
    assert!(
        !seen.iter().any(|(point, state)| point == "k:asks-out" && state.is_some()),
        "the plain step asked the host after it had a state (only its entity read may ask first): {seen:?}"
    );
    assert_eq!(went_back(&seen), None, "{seen:?}");
    assert_eq!(distinct(&seen), ["idle", "done"], "{seen:?}");
}
