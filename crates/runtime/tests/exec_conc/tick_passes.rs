//! P-058 Phase 5 (P5-2): a host's tick timer only sends; its pass is the program's message, run by a scheduler thread,
//! and a pass still queued or running when the timer fires again is not queued a second time.

use super::owner_kernels::served_with;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::kernel::owners::{TickPassFn, TickPassSent};
use orbital_core_runtime::kernel::schedule::Schedule;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "ticking", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Desk", "linkedEntity": "Job",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }] }] }] }))
    .unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn recording() -> (TickPassFn, Arc<Mutex<Vec<String>>>) {
    let ran: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&ran);
    let pass: TickPassFn = Arc::new(move || seen.lock().unwrap().push(std::thread::current().name().unwrap_or("unnamed").to_string()));
    (pass, ran)
}

// P5-2: the timer's thread runs no kernel code; the pass runs on a scheduler thread.
#[test]
fn a_tick_pass_runs_on_a_scheduler_thread_not_the_timers() {
    let kernel = served_with(program());
    let (pass, ran) = recording();
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::Sent);
    until("the pass ran", || !ran.lock().unwrap().is_empty());
    let thread = ran.lock().unwrap()[0].clone();
    assert!(thread.starts_with("orb-sched-"), "the tick pass ran on `{thread}`");
}

// Control: a kernel with no owners served runs the pass on the timer's own thread, as before.
#[test]
fn control_with_no_owners_served_the_pass_runs_on_the_timers_thread() {
    let kernel = crate::support::TestKernel::server().register(program());
    let (pass, ran) = recording();
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::RanHere);
    let here = std::thread::current().name().unwrap_or("unnamed").to_string();
    assert_eq!(*ran.lock().unwrap(), [here]);
}

// The pass is the program's own message: a schedule records it on the program's mailbox.
#[test]
fn a_tick_pass_is_recorded_as_the_programs_message() {
    let kernel = served_with(program());
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    let (pass, ran) = recording();
    kernel.send_tick_pass(&pass);
    until("the pass ran", || !ran.lock().unwrap().is_empty() && !kernel.owner_work_in_flight());
    assert!(schedule.passed().iter().any(|point| point == "program:message:tick-pass"), "{:?}", schedule.passed());
}

// A slow pass does not pile passes up: firings while one is queued or running are coalesced, and the next firing after
// it ends is sent again.
#[test]
fn a_slow_tick_pass_does_not_pile_up_passes() {
    let kernel = served_with(program());
    let runs = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let pass: TickPassFn = {
        let (runs, gate) = (Arc::clone(&runs), Arc::clone(&gate));
        Arc::new(move || {
            runs.fetch_add(1, Ordering::SeqCst);
            let (open, opened) = &*gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = opened.wait(open).unwrap();
            }
        })
    };
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::Sent);
    until("the first pass is running", || runs.load(Ordering::SeqCst) == 1);
    let firings: Vec<TickPassSent> = (0..10).map(|_| kernel.send_tick_pass(&pass)).collect();
    assert!(firings.iter().all(|sent| *sent == TickPassSent::Coalesced), "{firings:?}");
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    until("the pass ended", || !kernel.owner_work_in_flight());
    assert_eq!(runs.load(Ordering::SeqCst), 1, "coalesced firings ran");
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::Sent, "control: a firing after the pass ended is sent");
    until("the next pass ran", || runs.load(Ordering::SeqCst) == 2);
}
