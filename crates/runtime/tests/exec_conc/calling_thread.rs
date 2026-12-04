//! EXEC-CONC-2: a kernel whose owners no scheduler thread serves runs the same mailboxes on the calling thread, in the
//! canonical order, and gives the outcomes a served kernel gives. A crossing is a call or a send, never a step in place.

use super::owner_kernels::{served_here_with, served_with};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::kernel::owners::UNITS_PER_TURN;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "crossings", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "sent" }], "transitions": [
                  { "from": "idle", "to": "sent", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }], "transitions": [
                  { "from": "idle", "to": "done", "event": "WORK" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn state(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, row: Option<&str>) -> String {
    kernel.host_turn(session).get_state(trait_name, row).map(|state| state.current_state).unwrap_or_default()
}

/// A viewer's dispatch whose unit reaches a keyed row: a message to the row's process, then the dispatch ends. The
/// viewer's own `Desk` is its session process's state, read in that session.
fn viewer_reaches_a_row(kernel: &Arc<RuntimeKernel>) -> (String, String) {
    {
        let turn = kernel.host_turn(Some("viewer"));
        turn.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap()).unwrap();
    }
    until("the row stepped", || state(kernel, None, "Line", Some("k1")) == "done" && !kernel.owner_work_in_flight());
    let desk = {
        let _viewer = kernel.enter_session("viewer");
        state(kernel, Some("viewer"), "Desk", None)
    };
    (desk, state(kernel, None, "Line", Some("k1")))
}

// A served kernel and one that runs its mailboxes on the calling thread give the same outcomes for the same dispatch.
#[test]
fn a_calling_thread_kernel_and_a_served_one_give_the_same_outcomes() {
    let served = viewer_reaches_a_row(&served_with(program()));
    let here = viewer_reaches_a_row(&served_here_with(program()));
    assert_eq!(here, served);
    assert_eq!(here, ("sent".to_string(), "done".to_string()));
}

// On the calling thread no scheduler thread runs kernel code: the row's process ran inside the sender's call.
#[test]
fn the_calling_thread_kernel_runs_its_row_processes_on_the_calling_thread() {
    let kernel = served_here_with(program());
    let before = kernel.recent_parks().len();
    let _ = viewer_reaches_a_row(&kernel);
    assert_eq!(kernel.parked_call_count(), 0, "a call on the calling thread left a parked dispatch");
    assert!(kernel.recent_parks().len() >= before);
}

/// A thread that waits on a reply of its own drains what is runnable on a kernel no scheduler thread serves, so the
/// messages sent before it (a detached delivery) have run when it returns: a send only enqueues.
fn settle(kernel: &RuntimeKernel) {
    kernel.program_turn().dispatch("Line", Some("settle"), "WORK", from_json_value(&json!({ "key": "settle" })).unwrap()).unwrap();
}

// A detached delivery is a message to the row's process, the same on both: the row steps once the sender's turn has ended
// and a thread waits (a send only enqueues; on a calling-thread kernel the next waiter runs it).
#[test]
fn a_detached_delivery_is_a_message_on_both() {
    for kernel in [served_with(program()), served_here_with(program())] {
        {
            let _detached = kernel.enter_detached();
            kernel.program_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k2" })).unwrap()).unwrap();
        }
        settle(&kernel);
        until("the row stepped", || state(&kernel, None, "Line", Some("k2")) == "done" && !kernel.owner_work_in_flight());
        assert_eq!(state(&kernel, None, "Desk", None), "sent");
    }
}

// EXEC-CONC-2: two host threads on one calling-thread kernel share one run queue and one drain token, so every dispatch
// reaches its row and no turn is lost or doubled.
#[test]
fn two_host_threads_on_a_calling_thread_kernel_run_every_row_once() {
    let kernel = served_here_with(program());
    let threads: Vec<_> = (0..2)
        .map(|thread| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                for at in 0..25 {
                    let turn = kernel.host_turn(Some(&format!("viewer-{thread}-{at}")));
                    turn.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": format!("k{thread}-{at}") })).unwrap()).unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    until("every row stepped", || !kernel.owner_work_in_flight());
    for thread in 0..2 {
        for at in 0..25 {
            assert_eq!(state(&kernel, None, "Line", Some(&format!("k{thread}-{at}"))), "done");
        }
    }
}

// Control: one thread alone reaches its rows in the order it sent them: a send only enqueues, and the wait for the next
// send's reply runs the earlier ones first.
#[test]
fn one_host_thread_on_a_calling_thread_kernel_reaches_its_rows_in_order() {
    let kernel = served_here_with(program());
    for at in 0..6 {
        {
            let turn = kernel.host_turn(Some(&format!("viewer-{at}")));
            turn.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": format!("k{at}") })).unwrap()).unwrap();
        }
        // The row is the program's: read outside the viewer's session, as the viewer's own reads would not find it.
        if at > 0 {
            assert_eq!(state(&kernel, None, "Line", Some(&format!("k{}", at - 1))), "done", "row {} was not reached by the time the next send was answered", at - 1);
        }
    }
}

fn chains() -> OrbitalSchema {
    from_json_value(&json!({ "name": "host-chains", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Chain", "linkedEntity": "Note",
            "emits": [{ "event": "STEP", "payloadSchema": [{ "name": "n", "type": "number" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }, { "name": "finished" }], "transitions": [
                { "from": "idle", "to": "idle", "event": "POKE" },
                { "from": "idle", "to": "running", "event": "GO", "effects": [["emit", "STEP", { "n": "@payload.n" }]] },
                { "from": "running", "to": "running", "event": "STEP", "guard": [">", "@payload.n", 0], "effects": [["emit", "STEP", { "n": ["-", "@payload.n", 1] }]] },
                { "from": "running", "to": "finished", "event": "STEP", "guard": ["=", "@payload.n", 0] },
                { "from": "idle", "to": "running", "event": "STEP", "guard": [">", "@payload.n", 0], "effects": [["emit", "STEP", { "n": ["-", "@payload.n", 1] }]] },
                { "from": "idle", "to": "finished", "event": "STEP", "guard": ["=", "@payload.n", 0] }] },
            "ticks": [
                { "name": "long", "interval": 0, "effects": [["emit", "STEP", { "n": 200 }]] },
                { "name": "short", "interval": 0, "effects": [["emit", "STEP", { "n": 16 }]] }] }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Chain" }] }] }] }))
    .unwrap()
}

fn chain_state(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("Chain", None).map(|state| state.current_state)
}

/// A session other than `of` that runs on another session kernel. A kernel no host serves has none, so every session is
/// apart and the first is taken.
fn apart_from(kernel: &RuntimeKernel, of: &str) -> String {
    let own = kernel.viewer_owner(of);
    (0..512)
        .map(|i| format!("b{i}"))
        .find(|other| match (&own, kernel.viewer_owner(other)) {
            (Some(own), Some(other)) => !Arc::ptr_eq(own, &other),
            _ => true,
        })
        .expect("a session on another session kernel")
}

type Entry = fn(&RuntimeKernel, &str) -> Result<(), String>;

fn go(n: usize, session: &'static str) -> impl FnOnce(&RuntimeKernel) -> Result<(), String> + Send + 'static {
    move |kernel| kernel.host_turn(Some(session)).dispatch("Chain", None, "GO", from_json_value(&json!({ "n": n })).unwrap()).map(|_| ()).map_err(|e| e.to_string())
}

fn tick(name: &'static str, session: &'static str) -> impl FnOnce(&RuntimeKernel) -> Result<(), String> + Send + 'static {
    move |kernel| kernel.host_turn(Some(session)).dispatch_tick("Ui", "Chain", None, name, None).map(|_| ()).map_err(|e| e.to_string())
}

fn poke_by_dispatch(kernel: &RuntimeKernel, session: &str) -> Result<(), String> {
    kernel.host_turn(Some(session)).dispatch("Chain", None, "POKE", orbital_core_base::value::Value::Null).map(|_| ()).map_err(|e| e.to_string())
}

fn poke_by_process_event(kernel: &RuntimeKernel, session: &str) -> Result<(), String> {
    kernel.host_turn(Some(session)).process_event("Chain", None, "POKE", orbital_core_base::value::Value::Null).map(|_| ()).map_err(|e| e.to_string())
}

/// The state of tab-a's chain when `other`'s `poke`, sent while tab-a's chain `start` is held inside its first unit, has
/// been answered. Only the poke's arrival waits on a short sleep; no outcome depends on a duration.
fn chain_state_when_a_poke_returns(kernel: &Arc<RuntimeKernel>, start: impl FnOnce(&RuntimeKernel) -> Result<(), String> + Send + 'static, poke: Entry) -> Option<String> {
    let other = apart_from(kernel, "tab-a");
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let chain = {
        let kernel = Arc::clone(kernel);
        std::thread::spawn(move || {
            let _viewer = kernel.enter_session("tab-a");
            start(&kernel)
        })
    };
    let held = schedule.await_parked(1);
    assert!(held[0].ends_with(":unit-begin"), "the chain is held inside its first unit: {held:?}");
    let sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let poke = {
        let (kernel, sent) = (Arc::clone(kernel), Arc::clone(&sent));
        std::thread::spawn(move || {
            let _viewer = kernel.enter_session(&other);
            sent.store(true, std::sync::atomic::Ordering::SeqCst);
            poke(&kernel, &other)
        })
    };
    until("the poke is sent", || sent.load(std::sync::atomic::Ordering::SeqCst));
    std::thread::sleep(Duration::from_millis(100));
    schedule.run_free();
    assert_eq!(poke.join().unwrap(), Ok(()));
    let seen = chain_state(kernel, "tab-a");
    assert_eq!(chain.join().unwrap(), Ok(()));
    assert_eq!(chain_state(kernel, "tab-a").as_deref(), Some("finished"), "the chain did not end whole");
    seen
}

// One scheduler, one budget (S7): a host's dispatch on a kernel with no owner pool is a message of its session's process
// and runs as a turn bounded at `UNITS_PER_TURN` units, so a 200-unit cascade yields at 64 and another session's message
// runs between. Red while a host entry runs the cascade unbounded in place.
#[test]
fn a_200_unit_cascade_on_a_no_pool_kernel_yields_at_the_turn_budget() {
    let kernel = crate::support::TestKernel::server().register(chains()).shared();
    let seen = chain_state_when_a_poke_returns(&kernel, go(200, "tab-a"), poke_by_dispatch);
    assert_eq!(seen.as_deref(), Some("running"), "the other session's poke waited for the whole cascade");
}

// Control: a cascade inside one turn's budget is over before the other session's message runs.
#[test]
fn control_a_cascade_within_the_turn_budget_ends_in_one_turn_on_a_no_pool_kernel() {
    let kernel = crate::support::TestKernel::server().register(chains()).shared();
    let seen = chain_state_when_a_poke_returns(&kernel, go(UNITS_PER_TURN / 4, "tab-a"), poke_by_dispatch);
    assert_eq!(seen.as_deref(), Some("finished"), "a short cascade yielded");
}

// Every host entry is one path: a tick's cascade is bounded like a dispatch's. Red while a tick runs its cascade in
// place.
#[test]
fn a_tick_with_a_200_unit_cascade_on_a_no_pool_kernel_yields_at_the_turn_budget() {
    let kernel = crate::support::TestKernel::server().register(chains()).shared();
    let seen = chain_state_when_a_poke_returns(&kernel, tick("long", "tab-a"), poke_by_dispatch);
    assert_eq!(seen.as_deref(), Some("running"), "the other session's poke waited for the whole tick cascade");
}

// Control: a tick whose cascade is inside one turn's budget ends in one turn.
#[test]
fn control_a_tick_within_the_turn_budget_ends_in_one_turn_on_a_no_pool_kernel() {
    let kernel = crate::support::TestKernel::server().register(chains()).shared();
    let seen = chain_state_when_a_poke_returns(&kernel, tick("short", "tab-a"), poke_by_dispatch);
    assert_eq!(seen.as_deref(), Some("finished"), "a short tick cascade yielded");
}

// A `process_event` is a message too: sent while another session's cascade is held, it runs between its turns instead of
// waiting for the whole cascade.
#[test]
fn a_process_event_on_a_no_pool_kernel_runs_between_the_turns_of_a_200_unit_cascade() {
    let kernel = crate::support::TestKernel::server().register(chains()).shared();
    let seen = chain_state_when_a_poke_returns(&kernel, go(200, "tab-a"), poke_by_process_event);
    assert_eq!(seen.as_deref(), Some("running"), "the process event waited for the whole cascade");
}

// Control: with a short cascade the process event comes after it.
#[test]
fn control_a_process_event_after_a_short_cascade_runs_after_its_turn() {
    let kernel = crate::support::TestKernel::server().register(chains()).shared();
    let seen = chain_state_when_a_poke_returns(&kernel, go(UNITS_PER_TURN / 4, "tab-a"), poke_by_process_event);
    assert_eq!(seen.as_deref(), Some("finished"), "a short cascade yielded");
}

fn dispatches_under_a_schedule(kernel: &Arc<RuntimeKernel>) -> Vec<String> {
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    kernel.program_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "k9" })).unwrap()).unwrap();
    schedule.passed().into_iter().filter(|point| point.contains(":message:dispatch")).collect()
}

// Every host entry is a send: on a kernel a host's own threads serve, a program-level entry is a message of the Program
// mailbox, its caller waiting on the reply, never a run in place on the host's thread.
#[test]
fn a_host_entry_on_a_threaded_kernel_is_a_program_mailbox_message() {
    let sent = dispatches_under_a_schedule(&served_with(program()));
    assert!(sent.iter().any(|point| point.starts_with("program:")), "the host's entry was not a Program-mailbox message: {sent:?}");
}

// Control: a kernel with no mailbox to send to (no `shared` Arc, no host) runs its entry in place: no message.
#[test]
fn control_an_entry_on_a_kernel_with_no_mailbox_runs_in_place() {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default()));
    kernel.register_schema(program()).unwrap();
    assert!(dispatches_under_a_schedule(&kernel).is_empty(), "an entry with no mailbox was sent");
}

// Owner 2026-12-02: a program's calling-thread queue and drain token are its own. Program B's chain is held inside its
// first unit with B's token taken; a dispatch of program A still runs and returns (A's own work), and B's chain is not
// run by A's caller. Red while one process-global queue and token serve every program.
#[test]
fn a_caller_of_one_program_never_waits_on_or_runs_another_programs_work() {
    let (a, b) = (crate::support::TestKernel::server().register(chains()).shared(), crate::support::TestKernel::server().register(chains()).shared());
    let schedule = Schedule::new();
    b.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let held = {
        let b = Arc::clone(&b);
        std::thread::spawn(move || {
            let _viewer = b.enter_session("tab-b");
            go(200, "tab-b")(&b)
        })
    };
    let parked = schedule.await_parked(1);
    assert!(parked[0].ends_with(":unit-begin"), "program B's chain is held inside its first unit: {parked:?}");
    let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let caller = {
        let (a, answered) = (Arc::clone(&a), Arc::clone(&answered));
        std::thread::spawn(move || {
            let _viewer = a.enter_session("tab-a");
            let result = poke_by_dispatch(&a, "tab-a");
            answered.store(true, std::sync::atomic::Ordering::SeqCst);
            result
        })
    };
    until("program A's own dispatch is answered while program B is held", || answered.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!held.is_finished(), "program B's chain ended: program A's caller ran it");
    schedule.run_free();
    assert_eq!(caller.join().unwrap(), Ok(()));
    assert_eq!(held.join().unwrap(), Ok(()));
    assert_eq!(chain_state(&b, "tab-b").as_deref(), Some("finished"));
}
