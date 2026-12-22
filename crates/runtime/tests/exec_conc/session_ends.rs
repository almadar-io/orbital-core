//! EXEC-DIST-9 / EXEC-CONC-10 (G-CROSS-686): a session's end is a message to its scheduler's mailbox, run in that owner's
//! turn after the dispatch in hand; whoever asks for it (a dropped stream, an ended request, the host) returns at once.
//! Order is decided by a controlled schedule; a bounded wait only says that something which must end did end.

use crate::support::served::served_with;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::{RequestSession, RuntimeKernel};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// A viewer's `View`: `TOUCH` marks its row.
fn viewers() -> OrbitalSchema {
    from_json_value(&json!({ "name": "viewers", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "mark", "type": "string", "default": "" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "TOUCH", "effects": [["set", "@entity.mark", "touched"]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] }] }))
    .unwrap()
}

fn unserved(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    crate::support::TestKernel::server().register(schema)
}

fn until(what: &str, ready: impl Fn() -> bool) {
    assert!(within_bound(ready), "never reached: {what}");
}

fn joined<T>(what: &str, handle: std::thread::JoinHandle<T>) -> T {
    until(what, || handle.is_finished());
    handle.join().unwrap()
}

fn within_bound(ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + BOUND;
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

/// `View`'s `TOUCH` in `session`: its row's mark once stepped, `None` when it did not step.
fn touch(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    let outcomes = crate::support::door::run(&turn, "View", None, "TOUCH", Value::Null).ok()?;
    let (_, result) = outcomes.iter().find(|(name, result)| name == "View" && result.executed)?;
    let entity: serde_json::Value = serde_json::to_value(result.entity_data.to_value()).ok()?;
    entity["mark"].as_str().map(str::to_string)
}

fn touch_on_a_thread(kernel: &Arc<RuntimeKernel>, session: &str) -> std::thread::JoinHandle<Option<String>> {
    let (kernel, session) = (Arc::clone(kernel), session.to_string());
    std::thread::spawn(move || touch(&kernel, &session))
}

fn free_on_a_thread(kernel: &Arc<RuntimeKernel>, session: &str) -> std::thread::JoinHandle<()> {
    let (kernel, session) = (Arc::clone(kernel), session.to_string());
    std::thread::spawn(move || kernel.free_session(&session))
}

fn view_state(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("View", None).map(|state| state.current_state)
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

/// A session other than `of` whose dispatches run on `of`'s session kernel.
fn neighbour_of(kernel: &RuntimeKernel, of: &str) -> String {
    let place = kernel.place_of_viewer(of).expect("a served program has session places");
    (0..512).map(|i| format!("b{i}")).find(|b| kernel.place_of_viewer(b) == Some(place)).expect("a session on the same kernel")
}

/// `session`'s `TOUCH` held by the schedule inside its unit on its session kernel.
fn held_in_its_unit(kernel: &Arc<RuntimeKernel>, session: &str) -> (Arc<Schedule>, std::thread::JoinHandle<Option<String>>) {
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let holder = touch_on_a_thread(kernel, session);
    let held = schedule.await_parked(1);
    assert!(held[0].starts_with("scheduler-") && held[0].ends_with(":unit-begin"), "{session}'s dispatch is held inside its unit on its scheduler: {held:?}");
    (schedule, holder)
}

fn ended_whole(kernel: &RuntimeKernel, session: &str) {
    until(&format!("{session}'s end ran"), || !kernel.owner_work_in_flight() && view_state(kernel, session).is_none());
    assert!(kernel.session_ended(session), "{session} is not marked ended");
    assert!(!kernel.frame_sessions().contains(&session.to_string()), "{session}'s frames outlived its end");
    assert!(kernel.program_turn().admit_request(Some(session), false, true).is_err(), "a request to the ended {session} was admitted");
}

// G-CROSS-686: ending a session never waits on another session's dispatch on their shared scheduler: the caller returns
// at once, requests to the session are refused from then on, and the end runs beside that dispatch's unit (S9, owner
// 2026-12-02: the other session is another process).
#[test]
fn ending_a_session_whose_scheduler_another_sessions_dispatch_is_inside_returns_at_once_and_ends_it_beside_that_dispatch() {
    let kernel = served_with(viewers());
    let neighbour = neighbour_of(&kernel, "tab-a");
    assert_eq!(touch(&kernel, &neighbour).as_deref(), Some("touched"));
    let (schedule, holder) = held_in_its_unit(&kernel, "tab-a");
    let freeing = free_on_a_thread(&kernel, &neighbour);
    let returned = within_bound(|| freeing.is_finished());
    let refused = returned && kernel.program_turn().admit_request(Some(neighbour.as_str()), false, true).is_err();
    let ended_beside = within_bound(|| kernel.queued_session_ends(&neighbour).is_empty() && view_state(&kernel, &neighbour).is_none());
    schedule.run_free();
    assert!(returned, "free_session({neighbour}) waited {BOUND:?} on tab-a's unit on their shared scheduler");
    assert!(ended_beside, "{neighbour}'s end waited for tab-a's unit on their shared scheduler");
    assert!(refused, "a request to {neighbour} was admitted after its end was asked for");
    joined("freeing ended", freeing);
    assert_eq!(joined("holder ended", holder).as_deref(), Some("touched"), "tab-a's dispatch did not end whole");
    ended_whole(&kernel, &neighbour);
    assert!(table(&kernel, "endedSessions") >= 1);
    assert!(!kernel.session_ended("tab-a"), "the other session ended too");
    assert_eq!(view_state(&kernel, "tab-a").as_deref(), Some("idle"), "the other session lost its state");
}

// Control: with no owners served there is no mailbox: the session ends in place, before free_session returns.
#[test]
fn control_an_unserved_kernel_ends_the_session_in_place() {
    let kernel = unserved(viewers());
    assert_eq!(touch(&kernel, "tab-b").as_deref(), Some("touched"));
    kernel.free_session("tab-b");
    assert!(kernel.session_ended("tab-b"));
    assert_eq!(view_state(&kernel, "tab-b"), None, "the session's state outlived free_session");
}

// A session's trait instances live in its own record: its end takes them with it, and another session's stay.
#[test]
fn a_freed_sessions_instances_leave_the_states_table_and_a_live_sessions_stay() {
    let kernel = unserved(viewers());
    assert_eq!(touch(&kernel, "tab-a").as_deref(), Some("touched"));
    assert_eq!(touch(&kernel, "tab-b").as_deref(), Some("touched"));
    let both = table(&kernel, "states");
    kernel.free_session("tab-b");
    assert_eq!(table(&kernel, "states"), both - 1, "the freed session's instance is still counted");
    assert_eq!(view_state(&kernel, "tab-b"), None, "the freed session's instance is still read");
    assert_eq!(view_state(&kernel, "tab-a").as_deref(), Some("idle"), "the other session lost its instance");
}

// Control: on a served kernel with nothing running on the session's scheduler, the end runs promptly.
#[test]
fn control_a_session_ended_with_its_scheduler_idle_is_ended_promptly() {
    let kernel = served_with(viewers());
    assert_eq!(touch(&kernel, "tab-b").as_deref(), Some("touched"));
    kernel.free_session("tab-b");
    ended_whole(&kernel, "tab-b");
}

// A session's end asked for while its own dispatch is inside a unit waits for that dispatch: the dispatch ends as it would
// have with no end asked for, and the session ends after it.
#[test]
fn a_session_ended_while_its_own_dispatch_is_held_ends_after_that_dispatch_whose_outcome_is_unchanged() {
    let kernel = served_with(viewers());
    let (schedule, holder) = held_in_its_unit(&kernel, "tab-a");
    let freeing = free_on_a_thread(&kernel, "tab-a");
    let returned = within_bound(|| freeing.is_finished());
    let still_running = !holder.is_finished();
    let queued = kernel.queued_session_ends("tab-a");
    schedule.run_free();
    assert!(returned, "free_session(tab-a) waited {BOUND:?} on its own held dispatch");
    assert_eq!(queued, vec![false], "the end does not wait in the session's mailbox behind its held dispatch");
    assert!(still_running, "the session's held dispatch ended before its unit was let go");
    joined("freeing ended", freeing);
    assert_eq!(joined("holder ended", holder).as_deref(), Some("touched"), "the session's dispatch in hand did not end as it would have");
    ended_whole(&kernel, "tab-a");
}

// A mount that arrives while a session's end waits for its own dispatch's turn does not overtake it: the end runs, then
// the mount revives the session with the traits it held, as a mount after an ended session does; the end, already run,
// frees nothing more. The mount's wait is a message queued behind the end in the session's mailbox, its thread waiting
// on the reply (owner 2026-12-01).
#[test]
fn a_mount_arriving_while_the_sessions_end_waits_runs_after_the_end_and_revives_it() {
    let kernel = served_with(viewers());
    let neighbour = neighbour_of(&kernel, "tab-a");
    assert_eq!(touch(&kernel, &neighbour).as_deref(), Some("touched"));
    let (schedule, holder) = held_in_its_unit(&kernel, &neighbour);
    let freeing = free_on_a_thread(&kernel, &neighbour);
    let returned = within_bound(|| freeing.is_finished());
    let mount = {
        let (kernel, session) = (Arc::clone(&kernel), neighbour.clone());
        std::thread::spawn(move || match kernel.program_turn().admit_request(Some(session.as_str()), true, true) {
            Ok(RequestSession::Client { restored, .. }) => Ok(restored.into_iter().collect::<Vec<String>>()),
            Ok(_) => Err("the mount was not admitted into its client's session".to_string()),
            Err(ended) => Err(ended.to_string()),
        })
    };
    until("the mount was admitted or its wait is queued behind the session's end", || mount.is_finished() || kernel.queued_session_ends(&neighbour) == vec![false, true]);
    let overtook = mount.is_finished();
    let queued = kernel.queued_session_ends(&neighbour);
    schedule.run_free();
    assert!(returned, "free_session({neighbour}) waited {BOUND:?} on its own held dispatch");
    assert!(!overtook, "the mount was admitted into {neighbour} before its end had run");
    assert_eq!(queued, vec![false, true], "the session's mailbox does not hold its end with the mount's wait behind it");
    joined("freeing ended", freeing);
    assert_eq!(joined("holder ended", holder).as_deref(), Some("touched"), "the session's own held dispatch did not end whole");
    assert_eq!(joined("mount ended", mount), Ok(vec!["View".to_string()]), "the mount did not revive the ended session with the traits it held");
    until("every message ran", || !kernel.owner_work_in_flight());
    assert!(!kernel.session_ended(&neighbour), "the end ran after the mount and ended the revived session");
    assert!(kernel.queued_session_ends(&neighbour).is_empty(), "an end outlived its run");
}

// Control: with no owners served, a mount arriving for a session whose end is asked for ends it in place and revives it.
#[test]
fn control_an_unserved_kernels_mount_ends_and_revives_the_session_in_place() {
    let kernel = unserved(viewers());
    assert_eq!(touch(&kernel, "tab-c").as_deref(), Some("touched"));
    kernel.free_session("tab-c");
    assert!(kernel.queued_session_ends("tab-c").is_empty(), "an unserved kernel queued an end");
    match kernel.program_turn().admit_request(Some("tab-c"), true, true) {
        Ok(RequestSession::Client { restored, .. }) => assert_eq!(restored.into_iter().collect::<Vec<String>>(), vec!["View".to_string()]),
        Ok(_) => panic!("the mount was not admitted into its client's session"),
        Err(ended) => panic!("{ended}"),
    }
    assert!(!kernel.session_ended("tab-c"));
}

/// A viewer's `Chain`: `GO` starts a chain of `n + 1` steps of `STEP`, each its own unit, so a scheduler turn yields
/// inside it and yields between its turns; `POKE` steps once.
fn chains() -> OrbitalSchema {
    from_json_value(&json!({ "name": "viewer-chains", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Chain", "linkedEntity": "Note",
            "emits": [{ "event": "STEP", "payloadSchema": [{ "name": "n", "type": "number" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }, { "name": "finished" }], "transitions": [
                { "from": "idle", "to": "idle", "event": "POKE" },
                { "from": "idle", "to": "running", "event": "GO", "effects": [["emit", "STEP", { "n": "@payload.n" }]] },
                { "from": "running", "to": "running", "event": "STEP", "guard": [">", "@payload.n", 0], "effects": [["emit", "STEP", { "n": ["-", "@payload.n", 1] }]] },
                { "from": "running", "to": "finished", "event": "STEP", "guard": ["=", "@payload.n", 0] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Chain" }] }] }] }))
    .unwrap()
}

fn chain_state(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("Chain", None).map(|state| state.current_state)
}

// EXEC-DIST-9 / P5-1b: a session's end asked for while another session's long chain on the same scheduler is between
// its yielded turns (its rest is at the front of its own mailbox) never blocks the worker that must run the chain's rest:
// the chain finishes, the session ends beside it, and nothing hangs.
#[test]
fn an_end_asked_while_another_sessions_chain_is_between_yielded_turns_never_blocks_the_chain_and_nothing_hangs() {
    use orbital_core_runtime::kernel::owners::UNITS_PER_TURN;
    let kernel = served_with(chains());
    let neighbour = neighbour_of(&kernel, "tab-a");
    {
        let turn = kernel.host_turn(Some(&neighbour));
        crate::support::door::run(&turn, "Chain", None, "POKE", Value::Null).expect("the neighbour's session is set up");
    }
    let chain = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some("tab-a"));
            crate::support::door::run(&turn, "Chain", None, "GO", from_json_value(&json!({ "n": 20 * UNITS_PER_TURN })).unwrap()).map(|_| ()).map_err(|e| e.to_string())
        })
    };
    until("tab-a's chain is running", || chain_state(&kernel, "tab-a").as_deref() == Some("running"));
    let freeing = free_on_a_thread(&kernel, &neighbour);
    assert!(within_bound(|| freeing.is_finished()), "free_session({neighbour}) waited {BOUND:?} on tab-a's chain");
    joined("freeing ended", freeing);
    let chained = within_bound(|| chain.is_finished());
    assert!(chained, "tab-a's chain never finished after {neighbour}'s end was asked for: the end blocked the worker its rest needs");
    assert_eq!(joined("chain ended", chain), Ok(()), "tab-a's chain did not end whole");
    assert_eq!(chain_state(&kernel, "tab-a").as_deref(), Some("finished"));
    until(&format!("{neighbour}'s end ran"), || !kernel.owner_work_in_flight() && chain_state(&kernel, &neighbour).is_none());
    assert!(kernel.session_ended(&neighbour));
    assert!(!kernel.session_ended("tab-a"), "the chain's session ended too");
}

/// A mount of `session` admitted on a thread of its own: the traits it restored, or why it was refused.
fn mount_on_a_thread(kernel: &Arc<RuntimeKernel>, session: &str) -> std::thread::JoinHandle<Result<Vec<String>, String>> {
    let (kernel, session) = (Arc::clone(kernel), session.to_string());
    std::thread::spawn(move || match kernel.program_turn().admit_request(Some(session.as_str()), true, true) {
        Ok(RequestSession::Client { restored, .. }) => Ok(restored.into_iter().collect()),
        Ok(_) => Err("the mount was not admitted into its client's session".to_string()),
        Err(ended) => Err(ended.to_string()),
    })
}

/// Whether a request but a mount to `session`, admitted on a thread of its own, was refused.
fn refused_on_a_thread(kernel: &Arc<RuntimeKernel>, session: &str) -> std::thread::JoinHandle<bool> {
    let (kernel, session) = (Arc::clone(kernel), session.to_string());
    std::thread::spawn(move || kernel.program_turn().admit_request(Some(session.as_str()), false, true).is_err())
}

/// The G-CROSS-686 sequence on a served kernel: `neighbour` touched, `tab-a`'s dispatch held in its unit on their shared
/// scheduler, then (when `ending`) `neighbour`'s end asked for; meanwhile a request of `neighbour` and its mount arrive.
/// Answers whether the request was refused and what the mount restored, once everything ran, after which `neighbour`,
/// `tab-a` and a session mounted afterwards are each served.
fn reconnect_beside_a_held_unit(ending: bool) -> (bool, Result<Vec<String>, String>) {
    let kernel = served_with(viewers());
    let neighbour = neighbour_of(&kernel, "tab-a");
    assert_eq!(joined("mount_on_a_thread ended", mount_on_a_thread(&kernel, &neighbour)), Ok(Vec::new()), "{neighbour}'s first mount restored something");
    assert_eq!(touch(&kernel, &neighbour).as_deref(), Some("touched"));
    let (schedule, holder) = held_in_its_unit(&kernel, &neighbour);
    if ending {
        let freeing = free_on_a_thread(&kernel, &neighbour);
        assert!(within_bound(|| freeing.is_finished()), "free_session({neighbour}) waited on its own held dispatch");
        joined("freeing ended", freeing);
    }
    let refused = refused_on_a_thread(&kernel, &neighbour);
    let answered_at_once = within_bound(|| refused.is_finished());
    let mount = mount_on_a_thread(&kernel, &neighbour);
    let waits_or_ran = within_bound(|| mount.is_finished() || kernel.queued_session_ends(&neighbour) == vec![false, true]);
    schedule.run_free();
    assert!(answered_at_once, "a request of {neighbour} was left hanging while its own dispatch was held in its unit");
    assert!(waits_or_ran, "the mount of {neighbour} was neither admitted nor queued behind its end");
    let refused = joined("refused ended", refused);
    assert_eq!(joined("holder ended", holder).as_deref(), Some("touched"), "{neighbour}'s held dispatch did not end whole");
    let restored = joined("mount ended", mount);
    until("every message ran", || !kernel.owner_work_in_flight());
    assert!(!kernel.session_ended(&neighbour), "{neighbour} is still ended after its mount");
    assert!(kernel.queued_session_ends(&neighbour).is_empty(), "an end outlived its run");
    assert_eq!(touch(&kernel, &neighbour).as_deref(), Some("touched"), "{neighbour} was not served after its mount");
    assert_eq!(touch(&kernel, "tab-a").as_deref(), Some("touched"), "tab-a was not served after it");
    let later = "tab-later";
    assert_eq!(joined("mount_on_a_thread ended", mount_on_a_thread(&kernel, later)), Ok(Vec::new()), "a fresh session's mount restored something");
    assert_eq!(touch(&kernel, later).as_deref(), Some("touched"), "a session mounted after all of it was not served");
    (refused, restored)
}

// G-CROSS-686: a session whose end is held behind its own dispatch's unit refuses its request at once, its mount runs
// after the end and revives it with the traits it held, and afterwards it, another session and a session mounted later
// are each served.
#[test]
fn g_cross_686_a_session_reconnecting_while_its_end_waits_is_refused_then_revived_and_every_session_is_served() {
    let (refused, restored) = reconnect_beside_a_held_unit(true);
    assert!(refused, "a request to the ending session was admitted");
    assert_eq!(restored, Ok(vec!["View".to_string()]), "the mount did not revive the ended session with the traits it held");
}

// Control: the same sequence with no end: the request is admitted, the mount restores nothing, everyone is served.
#[test]
fn g_cross_686_control_a_live_session_with_its_own_dispatch_held_is_admitted_and_every_session_is_served() {
    let (refused, restored) = reconnect_beside_a_held_unit(false);
    assert!(!refused, "a request to a live session was refused");
    assert_eq!(restored, Ok(Vec::new()));
}
