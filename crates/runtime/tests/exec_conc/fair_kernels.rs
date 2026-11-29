//! EXEC-CONC-9 (P-057 Phase 5): fairness between owners comes from the OS scheduler, not from a reduction budget. Each
//! kernel runs on whatever thread holds its lane, and threads are preempted by the OS, so one kernel's long dispatch
//! never holds another kernel's request. Inside one kernel the lane still runs one dispatch at a time.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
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

fn heavy(kernel: &RuntimeKernel, n: u64) -> Duration {
    let started = Instant::now();
    kernel.dispatch("Desk", None, "HEAVY", from_json_value(&json!({ "n": n })).unwrap()).unwrap();
    started.elapsed()
}

fn light(kernel: &RuntimeKernel) -> Duration {
    let started = Instant::now();
    kernel.dispatch("Desk", None, "LIGHT", Value::Null).unwrap();
    started.elapsed()
}

/// A size of HEAVY that takes at least `at_least` on this machine, so the test holds on a fast and a slow host alike.
fn heavy_size(kernel: &RuntimeKernel, at_least: Duration) -> u64 {
    let mut n = 20_000;
    while heavy(kernel, n) < at_least && n < 50_000_000 {
        n *= 2;
    }
    n
}

#[test]
fn a_long_dispatch_in_one_kernel_does_not_hold_a_request_to_another() {
    let (busy, other) = (kernel(), kernel());
    let n = heavy_size(&busy, Duration::from_millis(300));
    let worker = {
        let busy = Arc::clone(&busy);
        std::thread::spawn(move || heavy(&busy, n))
    };
    std::thread::sleep(Duration::from_millis(30));
    let waited = light(&other);
    let took = worker.join().unwrap();
    assert!(took >= Duration::from_millis(200), "the long dispatch ran long ({took:?})");
    assert!(waited < took / 4, "a light request to another kernel waited {waited:?} behind a {took:?} dispatch");
}

/// Control: inside one kernel the lane runs one dispatch at a time, so a light request waits for the long one.
#[test]
fn control_inside_one_kernel_a_light_request_waits_for_the_long_dispatch() {
    let busy = kernel();
    let n = heavy_size(&busy, Duration::from_millis(300));
    let worker = {
        let busy = Arc::clone(&busy);
        std::thread::spawn(move || heavy(&busy, n))
    };
    std::thread::sleep(Duration::from_millis(30));
    let waited = light(&busy);
    let took = worker.join().unwrap();
    assert!(waited >= took / 2, "a light request in the same kernel waited {waited:?}, the long dispatch took {took:?}");
}
