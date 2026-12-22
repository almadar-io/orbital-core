// `appliesTo` lists the trait states a tick runs in (G-ORB-181); an absent or empty list runs it in every state.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::kernel::RuntimeKernel;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};

fn kernel(applies_to: Json) -> std::sync::Arc<RuntimeKernel> {
    let mut tick =
        json!({ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["set", "@entity.beats", 1], ["emit", "BEAT", {}]] });
    if !applies_to.is_null() {
        tick["appliesTo"] = applies_to;
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [
                { "name": "id", "type": "string" },
                { "name": "beats", "type": "number" }
            ] },
            "traits": [{
                "name": "Clock", "linkedEntity": "Item",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }],
                    "transitions": [{ "from": "idle", "to": "running", "event": "START" }]
                },
                "ticks": [tick]
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn start(kernel: &RuntimeKernel) {
    kernel.program_turn()
        .dispatch("Clock", None, "START", Value::Null)
        .unwrap();
}

fn beats(kernel: &RuntimeKernel) -> Option<f64> {
    kernel.program_turn()
        .process_tick("Clock", None, "beat")
        .unwrap()
        .entity_data
        .to_value()
        .get_path("beats").as_deref()
        .and_then(Value::as_number)
}

#[test]
fn a_tick_runs_while_its_trait_is_in_a_listed_state() {
    let kernel = kernel(json!(["running"]));
    start(&kernel);
    let result = kernel.program_turn().process_tick("Clock", None, "beat").unwrap();
    assert!(result.executed);
    assert_eq!(beats(&kernel), Some(1.0));
}

// EXEC-TICK-1
#[test]
fn a_tick_is_skipped_while_its_trait_is_in_another_state() {
    let kernel = kernel(json!(["running"]));
    let result = kernel.program_turn().process_tick("Clock", None, "beat").unwrap();
    assert!(!result.executed);
    assert_eq!(result.previous_state, "idle");
    assert_eq!(result.new_state, "idle");
    assert!(result.effect_results.is_empty());
}

#[test]
fn the_tick_resumes_when_the_trait_enters_a_listed_state() {
    let kernel = kernel(json!(["running"]));
    assert!(!kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
    start(&kernel);
    assert!(kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
}

#[test]
fn several_listed_states_each_admit_the_tick() {
    let kernel = kernel(json!(["idle", "running"]));
    assert!(kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
    start(&kernel);
    assert!(kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
}

#[test]
fn control_an_absent_list_runs_in_every_state() {
    let kernel = kernel(Json::Null);
    assert!(kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
    start(&kernel);
    assert!(kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
}

#[test]
fn control_an_empty_list_runs_in_every_state() {
    let kernel = kernel(json!([]));
    assert!(kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
    start(&kernel);
    assert!(kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
}

#[test]
fn an_entity_id_in_the_list_no_longer_admits_the_tick() {
    let kernel = kernel(json!(["singleton"]));
    assert!(!kernel.program_turn().process_tick("Clock", None, "beat").unwrap().executed);
}

#[test]
fn a_skipped_tick_dispatches_no_emits() {
    let kernel = kernel(json!(["running"]));
    let dispatched = kernel.program_turn()
        .dispatch_tick("Main", "Clock", None, "beat", None)
        .unwrap();
    assert!(!dispatched.outcome.executed);
    assert!(dispatched.emits.is_empty());
    start(&kernel);
    let admitted = kernel.program_turn().dispatch_tick("Main", "Clock", None, "beat", None).unwrap();
    assert_eq!(admitted.emits.len(), 1, "control: the admitted tick dispatches its emit");
}

// EXEC-INBOUND awaited answer: a `[background]` tick waiting in a state it names is a pending timer (G-STD-249).
#[test]
fn g_std_249_a_background_tick_is_pending_while_its_trait_is_in_a_state_it_names() {
    let kernel = kernel(json!(["running"]));
    assert!(kernel.program_turn().pending_background_ticks().is_empty(), "control: the trait has not entered the named state");
    start(&kernel);
    assert_eq!(kernel.program_turn().pending_background_ticks(), [("Clock".to_string(), "beat".to_string())]);
}

#[test]
fn g_std_249_a_tick_naming_no_state_is_never_pending() {
    let kernel = kernel(Json::Null);
    start(&kernel);
    assert!(kernel.program_turn().pending_background_ticks().is_empty(), "a tick that runs in every state is not a scheduled wait");
}

// G-ORBITAL-CORE-173: a registration waiting to write the trait table must not wedge a dispatch and the idle check
// (`pending_background_ticks`), which took the trait table and the state table in opposite orders.
#[test]
fn g_orbital_core_173_registering_while_a_dispatch_and_the_idle_check_run_never_deadlocks() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let kernel = Arc::new(kernel(json!(["running"])));
    let stop = Arc::new(AtomicBool::new(false));
    let (checks, dispatches) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let idle = {
        let (kernel, stop, checks) = (kernel.clone(), stop.clone(), checks.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                kernel.program_turn().pending_background_ticks();
                checks.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    let dispatching = {
        let (kernel, stop, dispatches) = (kernel.clone(), stop.clone(), dispatches.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = kernel.program_turn().process_event("Clock", Some("singleton"), "START", Value::Null);
                dispatches.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    let started = std::time::Instant::now();
    while checks.load(Ordering::Relaxed) == 0 || dispatches.load(Ordering::Relaxed) == 0 {
        assert!(started.elapsed() < Duration::from_secs(5), "control: the dispatch and the idle check run");
        std::thread::yield_now();
    }
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let registering = {
        let kernel = kernel.clone();
        std::thread::spawn(move || {
            for index in 0..400 {
                let name = format!("Extra{index}");
                let schema: OrbitalSchema = from_json_value(&json!({
                    "name": name, "typeContractVersion": 1, "orbitals": [{
                        "name": name,
                        "entity": { "name": name, "fields": [{ "name": "id", "type": "string" }] },
                        "traits": [{
                            "name": name, "linkedEntity": name,
                            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }
                        }]
                    }]
                }))
                .unwrap();
                kernel.register_schema(schema).unwrap();
            }
            done_tx.send(()).unwrap();
        })
    };
    let finished = done_rx.recv_timeout(Duration::from_secs(30)).is_ok();
    stop.store(true, Ordering::Relaxed);
    assert!(finished, "registering schemas deadlocked against a dispatch and the idle check");
    let stopped = std::time::Instant::now();
    while !(registering.is_finished() && idle.is_finished() && dispatching.is_finished()) {
        assert!(stopped.elapsed() < Duration::from_secs(5), "the dispatch or the idle check never returned");
        std::thread::yield_now();
    }
    registering.join().unwrap();
    idle.join().unwrap();
    dispatching.join().unwrap();
}
