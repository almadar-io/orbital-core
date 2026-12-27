// EXEC-TICK-9: a deadline tick (`NAME at <instant>`) is due per row at the instant its `at` reads after the row's last
// step, and never on a clock; a bounded state's tick (EXEC-TICK-8) is due at its row's entry plus the bound.
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::tick_clock::{Calendar, DueTicks, TickClock, TickRef};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::json;

fn schema() -> OrbitalSchema {
    schema_with_fire_in_background(true)
}

fn schema_with_fire_in_background(background: bool) -> OrbitalSchema {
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
                    { "name": "fire", "at": "@entity.dueAt", "runsInBackground": background, "appliesTo": ["armed"],
                      "effects": [["set", "@entity.fired", ["+", "@entity.fired", 1]], ["set", "@entity.dueAt", null]] },
                    { "name": "askingStateTimeout", "interval": 100, "runsInBackground": true, "appliesTo": ["asking"],
                      "afterEntryMs": 1000, "effects": [["log", "tick"]] },
                    { "name": "beat", "interval": 100, "runsInBackground": true, "effects": [["log", "tick"]] }
                ]
            }]
        }]
    }))
    .unwrap()
}

fn kernel(clock: Arc<AtomicU64>) -> std::sync::Arc<RuntimeKernel> {
    let now = Arc::clone(&clock);
    crate::support::TestKernel::server()
        .config(KernelConfig {
            clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)),
            ..KernelConfig::new(crate::support::SCHEDULER)
        })
        .register(schema())
}

fn arm(kernel: &RuntimeKernel, session: Option<&str>, ms: u64) {
    crate::support::door::run(&kernel.host_turn(session), "Timer", None, "ARM", from_json_value(&json!({ "ms": ms })).unwrap()).unwrap();
}

fn pair(trait_name: &str, tick: &str) -> TickRef {
    TickRef { trait_name: trait_name.into(), tick: tick.into() }
}

fn due(kernel: &RuntimeKernel) -> DueTicks {
    kernel.due_deadline_ticks()
}

/// A host's tick pass for `tick`, waited to its end.
fn run_tick(kernel: &RuntimeKernel, tick: &str) {
    fire_tick(kernel, "Timer", tick);
}

fn fire_tick(kernel: &RuntimeKernel, trait_name: &str, tick: &str) {
    let (sent, result) = kernel.fire_due_tick(trait_name, tick, None);
    assert_eq!(sent, orbital_core_runtime::kernel::owners::DueTickSent::Sent);
    result.expect("a sent tick is answered").expect("the tick ran");
}

fn fire(kernel: &RuntimeKernel) -> bool {
    let start = orbital_core_runtime::kernel::viewer_dispatch::isolated_step_start("Timer".into(), None, "fire".into(), Value::Null, Some("fire".into()), None);
    let outcomes = crate::support::door::run_start(&kernel.program_turn(), None, start).unwrap();
    outcomes.iter().find(|(name, _)| name == "Timer").expect("the tick's step is reported").1.executed
}

#[test]
fn a_deadline_tick_is_due_at_the_instant_its_row_names_and_not_before() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, None, 500);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
    clock.store(1_800_000_000_499, Ordering::SeqCst);
    assert!(due(&kernel).is_empty(), "499 ms in: not due");
    assert!(!fire(&kernel), "a row whose instant has not come does not run");
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![pair("Timer", "fire")]);
    assert!(fire(&kernel), "at its instant the row runs");
}

// P-058 step 11 W10: a row armed for a mount-scoped deadline tick no client holds names no wake, so a host that
// sleeps until the next wake does not wake at once forever on a row the kernel will not run.
#[test]
fn a_due_row_of_a_tick_the_kernel_does_not_run_names_no_wake() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let now = Arc::clone(&clock);
    let kernel = crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(schema_with_fire_in_background(false));
    arm(&kernel, None, 500);
    clock.store(1_800_000_000_900, Ordering::SeqCst);
    assert!(!kernel.tick_runs("Timer", "fire"));
    assert_eq!(kernel.next_deadline_ms(), None);
    kernel.mount_client("tab-1", "Main", vec!["Timer".to_string()]);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: once a client holds the trait, its row names the wake");
}

#[test]
fn a_step_that_clears_the_instant_disarms_the_row() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, None, 500);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: the row was armed");
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "DISARM", Value::Null).unwrap();
    clock.store(1_800_000_009_000, Ordering::SeqCst);
    assert!(due(&kernel).is_empty());
    assert_eq!(kernel.next_deadline_ms(), None);
}

#[test]
fn edge_a_step_that_moves_the_instant_moves_the_deadline() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, None, 500);
    arm(&kernel, None, 2_000);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_002_000.0));
    clock.store(1_800_000_000_600, Ordering::SeqCst);
    assert!(due(&kernel).is_empty(), "the earlier instant was replaced");
}

#[test]
fn a_tick_that_ran_on_its_row_rearms_from_what_the_row_reads_after_it() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, None, 500);
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![pair("Timer", "fire")], "control: the row is due before its tick runs");
    run_tick(&kernel, "fire");
    assert_eq!(kernel.next_deadline_ms(), None, "the tick cleared its instant");
    assert!(due(&kernel).is_empty());
}

#[test]
fn a_row_fires_once_at_its_instant_even_when_its_tick_leaves_the_instant_unchanged() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "ASK", Value::Null).unwrap();
    clock.store(1_800_000_001_000, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![pair("Timer", "askingStateTimeout")], "control: the row is due before its tick runs");
    run_tick(&kernel, "askingStateTimeout");
    clock.store(1_800_000_001_016, Ordering::SeqCst);
    assert!(due(&kernel).is_empty(), "the bounded tick ran and its row is still asking: it does not fire again");
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "ASK", Value::Null).unwrap();
    assert!(due(&kernel).is_empty(), "control: the step stays in asking, so its entry and instant are unchanged");
}

#[test]
fn a_bounded_state_is_due_at_its_entry_plus_the_bound() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "ASK", Value::Null).unwrap();
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_001_000.0));
    clock.store(1_800_000_000_999, Ordering::SeqCst);
    assert!(due(&kernel).is_empty());
    clock.store(1_800_000_001_000, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![pair("Timer", "askingStateTimeout")]);
}

#[test]
fn control_outside_its_states_a_deadline_tick_is_not_armed() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "ASK", Value::Null).unwrap();
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert!(!due(&kernel).iter().any(|TickRef { tick, .. }| tick == "fire"), "the row is asking, not armed");

    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["to"] = json!("idle");
    let now = Arc::clone(&clock);
    let held_instant = crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(from_json_value(&program).unwrap());
    arm(&held_instant, None, 500);
    clock.store(1_800_000_001_500, Ordering::SeqCst);
    assert!(!due(&held_instant).iter().any(|TickRef { tick, .. }| tick == "fire"), "a row holding a passed instant outside `armed` is not due");
    assert!(!fire(&held_instant));
}

#[test]
fn the_interval_clock_never_fires_a_deadline_tick() {
    let mut clock = TickClock::from_schema(&schema());
    let mut fired = Vec::new();
    for now in [0, 100, 200, 5_000, 10_000] {
        fired.extend(clock.due(now, Calendar::local_now).into_iter().map(|TickRef { trait_name, tick }| (trait_name.to_string(), tick.to_string())));
    }
    assert!(fired.iter().all(|(_, tick)| tick == "beat"), "only the interval tick: {fired:?}");
    assert!(fired.iter().any(|(_, tick)| tick == "beat"), "control: the interval tick fires");
}

/// A host's tick pass for `tick` over every row, answering the rows the kernel holds: what each row's step answered.
fn run_tick_outcomes(kernel: &RuntimeKernel, tick: &str) -> Vec<(String, bool)> {
    let progress = kernel.program_turn().start_dispatch_tick("Timer", None, tick).unwrap();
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
        crate::support::door::run(&kernel.program_turn(), "Timer", Some(row), "ARM", from_json_value(&json!({ "ms": ms })).unwrap()).unwrap();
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
    crate::support::door::run(&kernel.program_turn(), "Timer", Some("a"), "ARM", from_json_value(&json!({ "ms": 500 })).unwrap()).unwrap();
    assert!(run_tick_outcomes(&kernel, "fire").is_empty());
}

// G-ORBITAL-CORE-249: a timer belongs to the row that armed it, whichever session holds that row (P-058: a timer is its
// owner's). Today the deadline is read in the program session, where a session's row holds no state.
#[test]
fn a_deadline_armed_in_a_viewers_session_is_held_for_that_sessions_row() {
    let clock = Arc::new(AtomicU64::new(1_000));
    let kernel = kernel(Arc::clone(&clock));
    {
        arm(&kernel, Some("ana"), 500);
    }
    assert!(kernel.next_deadline_ms().is_some(), "the row a viewer's session armed holds no deadline");
    kernel.free_session("ana");
    assert_eq!(kernel.next_deadline_ms(), None, "the deadline was held for a row other than that session's");
}

#[test]
fn control_a_deadline_armed_in_the_program_session_is_held() {
    let clock = Arc::new(AtomicU64::new(1_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, None, 500);
    assert!(kernel.next_deadline_ms().is_some());
}


fn arm_in(kernel: &RuntimeKernel, session: &str, ms: u64) {
    arm(kernel, Some(session), ms);
}

fn state_in(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("Timer", None).map(|state| state.current_state)
}

/// A host's pass firing a due `tick` (P-058 L4): one message to the program, which fires each due row in the process
/// that owns it. A kernel served here returns once the whole firing has ended.
fn send_due(kernel: &RuntimeKernel, tick: &str) {
    assert_eq!(kernel.send_due_tick("Timer", tick), orbital_core_runtime::kernel::owners::DueTickSent::Sent);
}


/// G-ORBITAL-CORE-249: the tick's `appliesTo: armed` steps only an armed instance, so a step that ran proves it ran on
/// the armed instance of the session that armed it; the program session's and ben's instances are not armed.
#[test]
fn a_deadline_armed_in_a_session_fires_in_that_session_and_not_in_another() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm_in(&kernel, "ana", 500);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![pair("Timer", "fire")]);
    send_due(&kernel, "fire");
    assert_eq!(kernel.next_deadline_ms(), None, "the tick cleared ana's instant, read again in ana's session");
    assert_eq!(state_in(&kernel, "ana").as_deref(), Some("armed"));
    assert_ne!(state_in(&kernel, "ben").as_deref(), Some("armed"), "ben never armed");
}

/// Control: the same deadline armed in the program session fires in the program session.
#[test]
fn control_a_deadline_armed_in_the_program_session_fires_there() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, None, 500);
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    send_due(&kernel, "fire");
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
    send_due(&kernel, "fire");
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_002_000.0), "ben's row is still armed");
    assert_eq!(state_in(&kernel, "ben").as_deref(), Some("armed"));
    clock.store(1_800_000_002_000, Ordering::SeqCst);
    send_due(&kernel, "fire");
    assert_eq!(kernel.next_deadline_ms(), None);
}

/// Control: two sessions that arm the same instant hold two rows, both fired by one pass.
#[test]
fn control_two_sessions_at_one_instant_hold_two_rows() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm_in(&kernel, "ana", 500);
    arm_in(&kernel, "ben", 500);
    let apart = self::kernel(Arc::clone(&clock));
    arm_in(&apart, "ana", 500);
    arm_in(&apart, "ben", 500);
    apart.free_session("ana");
    assert_eq!(apart.next_deadline_ms(), Some(1_800_000_000_500.0), "ben holds a row of his own");
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    send_due(&kernel, "fire");
    assert_eq!(kernel.next_deadline_ms(), None, "both rows fired, each clearing its instant");
}

#[test]
fn a_sessions_row_fires_once_at_its_instant() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    for session in ["ana", "ben"] {
        let turn = kernel.host_turn(Some(session));
        crate::support::door::run(&turn, "Timer", None, "ASK", Value::Null).unwrap();
    }
    clock.store(1_800_000_001_000, Ordering::SeqCst);
    assert_eq!(due(&kernel), vec![pair("Timer", "askingStateTimeout")]);
    send_due(&kernel, "askingStateTimeout");
    assert!(due(&kernel).is_empty(), "control: each session's row fired");
    clock.store(1_800_000_001_016, Ordering::SeqCst);
    assert!(due(&kernel).is_empty(), "neither row fires again at its instant");
    {
        let turn = kernel.host_turn(Some("ana"));
        crate::support::door::run(&turn, "Timer", None, "ASK", Value::Null).unwrap();
    }
    assert!(due(&kernel).is_empty(), "ana's step leaves its entry and instant unchanged: its row stays fired");
}

/// Edge: a freed session's armed row is dropped, never fired into a session that ended (EXEC-DIST-9).
#[test]
fn a_freed_sessions_deadline_is_dropped() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm_in(&kernel, "ana", 500);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: the row was armed");
    kernel.free_session("ana");
    assert_eq!(kernel.next_deadline_ms(), None);
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    assert!(due(&kernel).is_empty());
}

fn failed_instants(kernel: &RuntimeKernel) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == "deadlineInstantsFailed").unwrap()["entries"].as_f64().unwrap() as u64
}

fn broken_at_schema() -> OrbitalSchema {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["ticks"][0]["at"] = json!(["no/such/operator", "@entity.dueAt"]);
    from_json_value(&program).unwrap()
}

#[test]
fn a_deadline_whose_at_fails_to_evaluate_is_counted() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let now = Arc::clone(&clock);
    let kernel = crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(broken_at_schema());
    arm(&kernel, None, 500);
    assert!(failed_instants(&kernel) > 0, "the failed `at` was read as naming no instant");
    assert_eq!(kernel.next_deadline_ms(), None);
}

#[test]
fn control_an_at_that_names_no_instant_is_not_counted() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = kernel(Arc::clone(&clock));
    arm(&kernel, None, 500);
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "DISARM", Value::Null).unwrap();
    assert_eq!(failed_instants(&kernel), 0);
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

fn boot_timer_kernel(clock: Arc<AtomicU64>) -> Arc<RuntimeKernel> {
    let now = Arc::clone(&clock);
    crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(boot_timer_schema())
}

fn fire_pinger(kernel: &RuntimeKernel) {
    fire_tick(kernel, "Pinger", "fire");
}

fn desk_in(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    kernel.host_turn(Some(session)).get_state("Desk", None).map(|state| state.current_state)
}

// EXEC-DIST-9: the kernel remembers no viewer for later work. A boot trait's deadline armed by a viewer's step fires
// as the program; an app that needs the asker stores the id on the row.
#[test]
fn a_boot_deadline_a_viewers_step_armed_fires_as_the_program() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = boot_timer_kernel(Arc::clone(&clock));
    crate::support::door::run(&kernel.host_turn(Some("ana")), "Desk", None, "GO", Value::Null).unwrap();
    assert_eq!(desk_in(&kernel, "ana").as_deref(), Some("waiting"));
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "the boot timer is armed in the program session");
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    fire_pinger(&kernel);
    assert_eq!(desk_in(&kernel, "ana").as_deref(), Some("waiting"), "the tick fires as the program, not as the viewer who armed it");
}

/// Control: an id the app stores on the row when arming is what the tick's step reads, and that step is the program's.
#[test]
fn control_a_boot_deadline_reads_the_user_id_its_arm_stored_on_the_row() {
    let mut program = serde_json::to_value(boot_timer_schema()).unwrap();
    let orbital = &mut program["orbitals"][0];
    orbital["entity"]["fields"].as_array_mut().unwrap().extend(
        ["askedBy", "readBy", "firedAs"].map(|name| json!({ "name": name, "type": "string" })),
    );
    let desk = &mut orbital["traits"][0];
    desk["emits"][0]["payloadSchema"] = json!([{ "name": "who", "type": "string", "required": true }]);
    desk["stateMachine"]["transitions"][0]["effects"] = json!([["emit", "KICK", { "who": "user-ana" }]]);
    let pinger = &mut orbital["traits"][1];
    for arm in [0, 1] {
        pinger["stateMachine"]["transitions"][arm]["effects"]
            .as_array_mut()
            .unwrap()
            .push(json!(["set", "@entity.askedBy", "@payload.who"]));
    }
    pinger["stateMachine"]["transitions"][2]["effects"] = json!([
        ["set", "@entity.readBy", "@entity.askedBy"],
        ["set", "@entity.firedAs", ["if", ["=", "@user.program", true], "program", "viewer"]]
    ]);
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let now = Arc::clone(&clock);
    let kernel = crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(from_json_value(&program).unwrap());
    crate::support::door::run(&kernel.host_turn(Some("ana")), "Desk", None, "GO", Value::Null).unwrap();
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    fire_pinger(&kernel);
    let row = serde_json::to_value(&kernel.program_turn().snapshot_trait("Pinger", None).entity).unwrap();
    assert_eq!(row["readBy"], json!("user-ana"), "{row}");
    assert_eq!(row["firedAs"], json!("program"), "{row}");
}

/// Control: the same timer re-armed by a step no viewer asked for fires as no one, and no viewer's page hears it.
#[test]
fn control_a_boot_deadline_rearmed_by_a_step_no_viewer_asked_for_fires_as_no_one() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = boot_timer_kernel(Arc::clone(&clock));
    crate::support::door::run(&kernel.host_turn(Some("ana")), "Desk", None, "GO", Value::Null).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Pinger", None, "ARM", Value::Null).unwrap();
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    fire_pinger(&kernel);
    assert_eq!(desk_in(&kernel, "ana").as_deref(), Some("waiting"), "ana's page hears nothing from a tick no one armed for her");
}

fn refusing_after_arm_kernel(clock: Arc<AtomicU64>) -> Arc<RuntimeKernel> {
    let now = Arc::clone(&clock);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "dueAt", "type": "string" }
            ] },
            "traits": [
                { "name": "Timer", "linkedEntity": "Item",
                  "emits": [{ "event": "KICK", "scope": "external", "payloadSchema": [{ "name": "who", "type": "string" }] }],
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                      "transitions": [{ "from": "idle", "to": "armed", "event": "ARM", "effects": [
                          ["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]],
                          ["emit", "KICK", { "who": "@payload.who" }]] }]
                  },
                  "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["log", "tick"]] }] },
                { "name": "PerWho", "linkedEntity": "Item",
                  "listens": [{ "event": "KICK", "triggers": "GOT", "source": { "kind": "trait", "trait": "Timer" }, "key": "@payload.who" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GOT" }] } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(schema)
}

#[test]
fn a_committed_step_is_armed_by_its_own_process_even_when_a_later_unit_is_refused() {
    let kernel = refusing_after_arm_kernel(Arc::new(AtomicU64::new(1_800_000_000_000)));
    let refused = crate::support::door::run(&kernel.program_turn(), "Timer", None, "ARM", from_json_value(&json!({ "who": "" })).unwrap());
    assert!(refused.is_err(), "control: the empty key refuses the dispatch: {refused:?}");
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
}

#[test]
fn control_the_same_step_with_a_good_key_is_armed_at_the_same_instant() {
    let kernel = refusing_after_arm_kernel(Arc::new(AtomicU64::new(1_800_000_000_000)));
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "ARM", from_json_value(&json!({ "who": "ana" })).unwrap()).unwrap();
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
}


// The delivery step site: Timer is stepped by a listen, not as the dispatch's seed. Red without EDITS.
fn refusing_after_delivered_arm_kernel() -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "dueAt", "type": "string" }
            ] },
            "traits": [
                { "name": "Starter", "linkedEntity": "Item",
                  "emits": [{ "event": "ARMIT", "scope": "external", "payloadSchema": [{ "name": "who", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ARMIT", { "who": "@payload.who" }]] }] } },
                { "name": "Timer", "linkedEntity": "Item",
                  "listens": [{ "event": "ARMIT", "triggers": "ARM", "source": { "kind": "trait", "trait": "Starter" } }],
                  "emits": [{ "event": "KICK", "scope": "external", "payloadSchema": [{ "name": "who", "type": "string" }] }],
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                      "transitions": [{ "from": "idle", "to": "armed", "event": "ARM", "effects": [
                          ["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]],
                          ["emit", "KICK", { "who": "@payload.who" }]] }]
                  },
                  "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["log", "tick"]] }] },
                { "name": "PerWho", "linkedEntity": "Item",
                  "listens": [{ "event": "KICK", "triggers": "GOT", "source": { "kind": "trait", "trait": "Timer" }, "key": "@payload.who" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GOT" }] } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(|| 1_800_000_000_000.0)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(schema)
}

#[test]
fn a_delivered_step_is_armed_even_when_a_later_unit_is_refused() {
    let kernel = refusing_after_delivered_arm_kernel();
    let refused = crate::support::door::run(&kernel.program_turn(), "Starter", None, "GO", from_json_value(&json!({ "who": "" })).unwrap());
    assert!(refused.is_err(), "control: the empty key refuses the dispatch: {refused:?}");
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
}

#[test]
fn control_the_same_delivered_step_with_a_good_key_is_armed() {
    let kernel = refusing_after_delivered_arm_kernel();
    crate::support::door::run(&kernel.program_turn(), "Starter", None, "GO", from_json_value(&json!({ "who": "ana" })).unwrap()).unwrap();
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0));
}

/// `Desk` on a route page sends `Line`, one row per key on the boot page, the instant its row is due.
pub(crate) fn shared_row_kernel(clock: &Arc<AtomicU64>) -> Arc<RuntimeKernel> {
    let now = Arc::clone(clock);
    let sent = json!([{ "name": "key", "type": "string" }, { "name": "ms", "type": "number" }]);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Item",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": sent }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key", "ms": "@payload.ms" }]] }] } },
                { "name": "Line", "linkedEntity": "Item",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }], "transitions": [
                      { "from": "idle", "to": "armed", "event": "WORK", "effects": [["set", "@entity.dueAt", ["time/add", "@now", "@payload.ms", "ms"]]] },
                      { "from": "armed", "to": "armed", "event": "WORK", "effects": [["set", "@entity.dueAt", ["time/add", "@now", "@payload.ms", "ms"]]] }] },
                  "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.dueAt", null]] }] }
            ],
            "pages": [
                { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] },
                { "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(schema)
}

pub(crate) fn send_work(kernel: &RuntimeKernel, viewer: &str, ms: u64) {
    crate::support::door::run(&kernel.host_turn(Some(viewer)), "Desk", None, "GO", from_json_value(&json!({ "key": "docs", "ms": ms })).unwrap()).unwrap();
}

#[test]
fn a_shared_rows_deadline_is_one_whoever_stepped_it_last() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = shared_row_kernel(&clock);
    send_work(&kernel, "ana", 500);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: ana's step armed the row");
    send_work(&kernel, "ben", 1000);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_001_000.0), "the instant ben's step replaced is still armed for ana");
    clock.store(1_800_000_001_000, Ordering::SeqCst);
    fire_tick(&kernel, "Line", "fire");
    assert_eq!(kernel.next_deadline_ms(), None, "the row fired and stays armed");
}

#[test]
fn control_two_viewers_own_rows_keep_their_own_deadlines() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let now = Arc::clone(&clock);
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Timer" }] }]);
    let kernel = crate::support::TestKernel::server()
        .config(KernelConfig { clock: Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) })
        .register(from_json_value(&program).unwrap());
    arm(&kernel, Some("ana"), 500);
    arm(&kernel, Some("ben"), 1000);
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "ben's own row took ana's deadline away");
}
