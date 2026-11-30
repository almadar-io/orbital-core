//! EXEC-CONC-9 (P-057 Phase 5): fairness between owners comes from the OS scheduler, not from a reduction budget. Each
//! kernel runs on whatever thread holds its lane, and threads are preempted by the OS, so one kernel's long dispatch
//! never holds another kernel's request. Inside one kernel the lane still runs one dispatch at a time.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "fair", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
        "traits": [{ "name": "Desk", "linkedEntity": "Job",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "HEAVY", "effects": [["set", "@entity.sum",
                    ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]]] },
                { "from": "idle", "to": "idle", "event": "LIGHT", "effects": [["set", "@entity.sum", 1]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }] }] }))
    .unwrap()
}

fn kernel() -> Arc<RuntimeKernel> {
    Arc::new(crate::support::TestKernel::server().register(program()))
}

fn heavy(kernel: &RuntimeKernel, n: u64) {
    kernel.dispatch("Desk", None, "HEAVY", from_json_value(&json!({ "n": n })).unwrap()).unwrap();
}

fn light(kernel: &RuntimeKernel) {
    kernel.dispatch("Desk", None, "LIGHT", Value::Null).unwrap();
}

/// Wait for `ready`: a state another thread is about to reach, never a duration that is asserted on.
fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_held_dispatch_in_one_kernel_does_not_hold_a_request_to_another() {
    let (busy, other) = (kernel(), kernel());
    let schedule = Schedule::new();
    busy.follow_schedule(schedule.clone(), "busy");
    other.follow_schedule(schedule.clone(), "other");
    schedule.let_pass("other");
    let worker = {
        let busy = Arc::clone(&busy);
        std::thread::spawn(move || heavy(&busy, 1_000))
    };
    schedule.await_at("busy:unit-begin");
    light(&other);
    let passed = schedule.passed();
    assert!(passed.contains(&"other:unit-end".to_string()), "the light request ran its unit: {passed:?}");
    assert!(!passed.contains(&"busy:unit-begin".to_string()), "a light request to another kernel waited behind the held dispatch: {passed:?}");
    schedule.run_free();
    worker.join().unwrap();
}

/// Control: inside one kernel the lane runs one dispatch at a time, so a light request waits for the held one.
#[test]
fn control_inside_one_kernel_a_light_request_waits_for_the_held_dispatch() {
    let busy = kernel();
    let schedule = Schedule::new();
    busy.follow_schedule(schedule.clone(), "k");
    let worker = {
        let busy = Arc::clone(&busy);
        std::thread::spawn(move || heavy(&busy, 1_000))
    };
    schedule.await_at("k:unit-begin");
    let waiter = {
        let busy = Arc::clone(&busy);
        std::thread::spawn(move || light(&busy))
    };
    until("the light request waits for the lane", || busy.dispatches_waiting() == 1);
    assert!(!waiter.is_finished(), "a light request in the same kernel ran while the held dispatch was inside its unit");
    schedule.run_free();
    worker.join().unwrap();
    waiter.join().unwrap();
    let passed = schedule.passed();
    assert!(!passed.windows(2).any(|pair| pair[0] == "k:unit-begin" && pair[1] == "k:unit-begin"), "one kernel ran two units at once: {passed:?}");
}
