// EXEC-TICK-9: a deadline tick (`NAME at <instant>`) is due per row at the instant its `at` reads after the row's last
// step, and never on a clock; a bounded state's tick (EXEC-TICK-8) is due at its row's entry plus the bound.

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::tick_clock::{Calendar, TickClock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::json;

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "dueAt", "type": "string" },
                { "name": "fired", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "Timer", "linkedEntity": "Item",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }, { "name": "asking", "timeBoundMs": 1000 }],
                    "transitions": [
                        { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", "@payload.ms", "ms"]]] },
                        { "from": "armed", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", "@payload.ms", "ms"]]] },
                        { "from": "armed", "to": "idle", "event": "DISARM", "effects": [["set", "@entity.dueAt", null]] },
                        { "from": "idle", "to": "asking", "event": "ASK" }
                    ]
                },
                "ticks": [
                    { "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"],
                      "effects": [["set", "@entity.fired", ["+", "@entity.fired", 1]], ["set", "@entity.dueAt", null]] },
                    { "name": "askingStateTimeout", "interval": 100, "runsInBackground": true, "appliesTo": ["asking"],
                      "afterEntryMs": 1000, "effects": [] },
                    { "name": "beat", "interval": 100, "runsInBackground": true, "effects": [] }
                ]
            }]
        }]
    }))
    .unwrap()
}

fn kernel(clock: Arc<AtomicU64>) -> RuntimeKernel {
    let now = Arc::clone(&clock);
    crate::support::TestKernel::server()
        .config(KernelConfig {
            clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)),
            ..KernelConfig::default()
        })
        .register(schema())
}

fn arm(kernel: &RuntimeKernel, ms: u64) {
    kernel.dispatch("Timer", None, "ARM", from_json_value(&json!({ "ms": ms })).unwrap()).unwrap();
}

fn due(kernel: &RuntimeKernel) -> Vec<(String, String)> {
    kernel.due_deadline_ticks()
}

/// A host's tick pass for `tick`: dispatched as a tick, its row reads answered from the kernel's own store.
fn run_tick(kernel: &RuntimeKernel, tick: &str) {
    let progress = kernel.start_dispatch_tick("Timer", None, tick).unwrap();
    let rows = kernel.entity_source();
    orbital_core_runtime::resumable::drive_blocking(kernel, progress, &|request| {
        orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)
    })
    .unwrap();
}

fn fire(kernel: &RuntimeKernel) -> bool {
    kernel.process_tick("Timer", None, "fire").unwrap().executed
}

#[test]
fn a_deadline_tick_is_due_at_the_instant_its_row_names_and_not_before() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, 500);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
    clock.store(1_800_000_000_499, Ordering::SeqCst);
    assert!(due(&kernel).is_empty(), "499 ms in: not due");
    assert!(!fire(&kernel), "a row whose instant has not come does not run");
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![("Timer".to_string(), "fire".to_string())]);
    assert!(fire(&kernel), "at its instant the row runs");
}

#[test]
fn a_step_that_clears_the_instant_disarms_the_row() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, 500);
    kernel.dispatch("Timer", None, "DISARM", Value::Null).unwrap();
    clock.store(1_800_000_009_000, Ordering::SeqCst);
    assert!(due(&kernel).is_empty());
    assert_eq!(kernel.next_deadline_ms(), None);
}

#[test]
fn edge_a_step_that_moves_the_instant_moves_the_deadline() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, 500);
    arm(&kernel, 2_000);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_002_000.0));
    clock.store(1_800_000_000_600, Ordering::SeqCst);
    assert!(due(&kernel).is_empty(), "the earlier instant was replaced");
}

#[test]
fn a_tick_that_ran_on_its_row_rearms_from_what_the_row_reads_after_it() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, 500);
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    run_tick(&kernel, "fire");
    assert_eq!(kernel.next_deadline_ms(), None, "the tick cleared its instant");
    assert!(due(&kernel).is_empty());
}

#[test]
fn a_row_fires_once_at_its_instant_even_when_its_tick_leaves_the_instant_unchanged() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    kernel.dispatch("Timer", None, "ASK", Value::Null).unwrap();
    clock.store(1_800_000_001_000, Ordering::SeqCst);
    run_tick(&kernel, "askingStateTimeout");
    clock.store(1_800_000_001_016, Ordering::SeqCst);
    assert!(due(&kernel).is_empty(), "the bounded tick ran and its row is still asking: it does not fire again");
    kernel.dispatch("Timer", None, "ASK", Value::Null).unwrap();
    assert!(due(&kernel).is_empty(), "control: the step stays in asking, so its entry and instant are unchanged");
}

#[test]
fn a_bounded_state_is_due_at_its_entry_plus_the_bound() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    kernel.dispatch("Timer", None, "ASK", Value::Null).unwrap();
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_001_000.0));
    clock.store(1_800_000_000_999, Ordering::SeqCst);
    assert!(due(&kernel).is_empty());
    clock.store(1_800_000_001_000, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![("Timer".to_string(), "askingStateTimeout".to_string())]);
}

#[test]
fn control_outside_its_states_a_deadline_tick_is_not_armed() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    kernel.dispatch("Timer", None, "ASK", Value::Null).unwrap();
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert!(!due(&kernel).iter().any(|(_, tick)| tick == "fire"), "the row is asking, not armed");
}

#[test]
fn the_interval_clock_never_fires_a_deadline_tick() {
    let mut clock = TickClock::from_schema(&schema());
    let mut fired = Vec::new();
    for now in [0, 100, 200, 5_000, 10_000] {
        fired.extend(clock.due(now, Calendar::local_now));
    }
    assert!(fired.iter().all(|(_, tick)| tick == "beat"), "only the interval tick: {fired:?}");
    assert!(fired.iter().any(|(_, tick)| tick == "beat"), "control: the interval tick fires");
}

/// A host's tick pass for `tick` over every row, answering the rows the kernel holds: what each row's step answered.
fn run_tick_outcomes(kernel: &RuntimeKernel, tick: &str) -> Vec<(String, bool)> {
    let progress = kernel.start_dispatch_tick("Timer", None, tick).unwrap();
    let rows = kernel.entity_source();
    let outcomes = orbital_core_runtime::resumable::drive_blocking(kernel, progress, &|request| {
        orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)
    })
    .unwrap();
    outcomes.iter().filter(|(t, _)| t == "Timer").map(|(_, r)| (r.entity_id.clone(), r.executed)).collect()
}

/// P-057: a deadline tick over many rows steps only the rows whose instant has come. Stepping every row and skipping
/// the ones not due cost 18 ms per pass at 320 open connections on the central orb (one row each).
#[test]
fn a_deadline_tick_steps_only_its_due_rows_not_every_row() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    for (row, ms) in [("a", 500u64), ("b", 5_000), ("c", 9_000)] {
        kernel.dispatch("Timer", Some(row), "ARM", from_json_value(&json!({ "ms": ms })).unwrap()).unwrap();
    }
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(run_tick_outcomes(&kernel, "fire"), vec![("a".to_string(), true)], "only the due row is stepped");
    clock.store(1_800_000_005_000, Ordering::SeqCst);
    assert_eq!(run_tick_outcomes(&kernel, "fire"), vec![("b".to_string(), true)]);
}

/// Control: with no row due, the tick steps nothing.
#[test]
fn control_a_deadline_tick_with_no_row_due_steps_nothing() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    kernel.dispatch("Timer", Some("a"), "ARM", from_json_value(&json!({ "ms": 500 })).unwrap()).unwrap();
    assert!(run_tick_outcomes(&kernel, "fire").is_empty());
}

fn arm_in(kernel: &RuntimeKernel, session: &str, ms: u64) {
    let _viewer = kernel.enter_session(session);
    arm(kernel, ms);
}

fn state_in(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let _viewer = kernel.enter_session(session);
    kernel.get_state("Timer", None).map(|state| state.current_state)
}

// G-ORBITAL-CORE-249: a deadline belongs to the row that armed it, in the session that holds that row (the launchpad's
// std-delay in a viewer's session never fired, so a Logs search never polled).
#[test]
fn a_deadline_armed_in_a_viewers_session_is_held_and_fires_in_that_session() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm_in(&kernel, "ana", 500);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "the row ana's session armed holds its deadline");
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![("Timer".to_string(), "fire".to_string())]);
    // The tick applies only to `armed`, so a step that ran proves it ran on ana's armed instance.
    assert_eq!(run_tick_outcomes(&kernel, "fire").iter().map(|(_, ran)| *ran).collect::<Vec<_>>(), vec![true]);
    assert_eq!(kernel.next_deadline_ms(), None, "the tick cleared ana's instant, read again in ana's session");
    assert_ne!(state_in(&kernel, "ben").as_deref(), Some("armed"), "ben never armed");
}

/// Control: the same deadline armed in the program session is held and fires there.
#[test]
fn control_a_deadline_armed_in_the_program_session_fires_there() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, 500);
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(run_tick_outcomes(&kernel, "fire").iter().map(|(_, ran)| *ran).collect::<Vec<_>>(), vec![true]);
    assert_eq!(kernel.next_deadline_ms(), None);
}

#[test]
fn two_sessions_arm_their_own_instants_and_only_the_due_one_fires() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm_in(&kernel, "ana", 500);
    arm_in(&kernel, "ben", 2_000);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(run_tick_outcomes(&kernel, "fire").iter().map(|(_, ran)| *ran).collect::<Vec<_>>(), vec![true], "only ana's row is due");
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_002_000.0), "ben's row is still armed");
    assert_eq!(state_in(&kernel, "ben").as_deref(), Some("armed"));
}

/// Edge: a freed session's armed row is dropped, never fired into a session that ended (EXEC-DIST-9).
#[test]
fn a_freed_sessions_deadline_is_dropped() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm_in(&kernel, "ana", 500);
    kernel.free_session("ana");
    assert_eq!(kernel.next_deadline_ms(), None);
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert!(due(&kernel).is_empty());
}

/// A viewer's page (`Desk`, per session) kicks a boot timer (`Pinger`, one program-wide row); the timer's tick answers
/// the page. `Desk` also answers an arming no viewer asked for, from the program session, to make the control.
fn boot_timer_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "dueAt", "type": "string" }
            ] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Item",
                  "emits": [{ "event": "KICK", "scope": "external" }],
                  "listens": [{ "event": "PINGED", "triggers": "PINGED", "source": { "kind": "trait", "trait": "Pinger" } }],
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "done" }],
                      "transitions": [
                          { "from": "idle", "to": "waiting", "event": "GO", "effects": [["emit", "KICK"]] },
                          { "from": "waiting", "to": "done", "event": "PINGED" }
                      ]
                  } },
                { "name": "Pinger", "linkedEntity": "Item",
                  "emits": [{ "event": "PINGED", "scope": "external" }],
                  "listens": [{ "event": "KICK", "triggers": "ARM", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                      "events": [{ "key": "ARM", "name": "ARM", "input": true }],
                      "transitions": [
                          { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] },
                          { "from": "armed", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] },
                          { "from": "armed", "to": "idle", "event": "DUE", "effects": [["emit", "PINGED"]] }
                      ]
                  },
                  "ticks": [
                      { "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"],
                        "effects": [["emit", "DUE"]] }
                  ] }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] },
                      { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Pinger" }] }]
        }]
    }))
    .unwrap()
}

fn boot_timer_kernel(clock: Arc<AtomicU64>) -> RuntimeKernel {
    let now = Arc::clone(&clock);
    crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::default() })
        .register(boot_timer_schema())
}

fn fire_pinger(kernel: &RuntimeKernel) {
    let progress = kernel.start_dispatch_tick("Pinger", None, "fire").unwrap();
    let rows = kernel.entity_source();
    orbital_core_runtime::resumable::drive_blocking(kernel, progress, &|request| {
        orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)
    })
    .unwrap();
}

fn desk_in(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let _viewer = kernel.enter_session(session);
    kernel.get_state("Desk", None).map(|state| state.current_state)
}

// EXEC-DIST-9 with EXEC-FIELD-3: a boot trait's deadline armed by a step that worked for a viewer fires working for
// that viewer, as a completion does. Orb Coder's embed retry wait (std-delay, boot) fired as no one, so the agent's
// answer stepped a chat no one has and the person's chat waited forever.
#[test]
fn a_boot_deadline_a_viewers_step_armed_fires_working_for_that_viewer() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = boot_timer_kernel(Arc::clone(&clock));
    {
        let _viewer = kernel.enter_session("ana");
        kernel.dispatch("Desk", None, "GO", Value::Null).unwrap();
    }
    assert_eq!(desk_in(&kernel, "ana").as_deref(), Some("waiting"));
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "the boot timer is armed in the program session");
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    fire_pinger(&kernel);
    assert_eq!(desk_in(&kernel, "ana").as_deref(), Some("done"), "the tick's PINGED reaches the page of the viewer who armed it");
}

/// Control: the same timer re-armed by a step no viewer asked for fires as no one, and no viewer's page hears it.
#[test]
fn control_a_boot_deadline_rearmed_by_a_step_no_viewer_asked_for_fires_as_no_one() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = boot_timer_kernel(Arc::clone(&clock));
    {
        let _viewer = kernel.enter_session("ana");
        kernel.dispatch("Desk", None, "GO", Value::Null).unwrap();
    }
    kernel.dispatch("Pinger", None, "ARM", Value::Null).unwrap();
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    fire_pinger(&kernel);
    assert_eq!(desk_in(&kernel, "ana").as_deref(), Some("waiting"), "ana's page hears nothing from a tick no one armed for her");
}
