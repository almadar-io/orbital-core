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

/// Owner rulings 2026-12-25 on in-flight calls: a left page's instance ends with its calls, a key names one open call,
/// and an answer with no transition is dropped and says so.
mod in_flight {
    use super::{until, BOUND};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::OrbitalSchema;
    use orbital_core_base::value::Value;
    use orbital_core_runtime::effects::response::{EventRequest, LifecycleEvent, MountSeed};
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch, ViewerReply};
    use orbital_core_runtime::kernel::RuntimeKernel;
    use orbital_core_runtime::os_host::completion::{CompletionDone, Completions, KernelCompletionSink, OsSessionPending};
    use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    const TAB: &str = "tab";

    fn payload(value: serde_json::Value) -> Value {
        from_json_value(&value).unwrap()
    }

    fn replied(reply: ViewerReply) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(reply.wait().map(|_| ()).map_err(|error| error.to_string())));
        rx.recv_timeout(BOUND).expect("the posted dispatch was never answered")
    }

    fn call(key: &str, success: &str) -> serde_json::Value {
        json!(["call-service", "svc", "work", {}, { "key": key, "emit": { "success": success, "failure": "FAILED" } }])
    }

    fn pages() -> OrbitalSchema {
        from_json_value(&json!({ "name": "in-flight", "typeContractVersion": 1, "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "note", "type": "string", "default": "" }] },
            "traits": [
                { "name": "View", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "done" }, { "name": "stale" }, { "name": "refused" }, { "name": "moved" }],
                    "transitions": [
                        { "from": "idle", "to": "asking", "event": "ASK", "effects": [call("k", "ANSWERED")] },
                        { "from": "asking", "to": "asking", "event": "ASK", "effects": [call("k", "ANSWERED")] },
                        { "from": "idle", "to": "stale", "event": "ANSWERED" },
                        { "from": "asking", "to": "done", "event": "ANSWERED" },
                        { "from": "refused", "to": "done", "event": "ANSWERED" },
                        { "from": "asking", "to": "refused", "event": "FAILED", "effects": [["set", "@entity.note", "@payload.error"]] },
                        { "from": "asking", "to": "moved", "event": "MOVE" },
                        { "from": "idle", "to": "asking", "event": "ASKA", "effects": [call("a", "A")] },
                        { "from": "asking", "to": "asking", "event": "ASKB", "effects": [call("b", "B")] },
                        { "from": "asking", "to": "asking", "event": "A", "effects": [["set", "@entity.note", ["str/concat", "@entity.note", "a"]]] },
                        { "from": "asking", "to": "asking", "event": "B", "effects": [["set", "@entity.note", ["str/concat", "@entity.note", "b"]]] }
                    ] } },
                { "name": "Keeper", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }, { "name": "done" }],
                    "transitions": [
                        { "from": "idle", "to": "asking", "event": "KEEP", "effects": [call("kept", "KEPT")] },
                        { "from": "asking", "to": "done", "event": "KEPT" }] } },
                { "name": "Other", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }
            ],
            "pages": [
                { "name": "Home", "path": "/", "traits": [{ "ref": "View" }] },
                { "name": "Away", "path": "/away", "traits": [{ "ref": "Other" }] },
                { "name": "Kept", "path": "/kept", "traits": [{ "ref": "Keeper" }] }]
        }] }))
        .unwrap()
    }

    type Gate = std::sync::mpsc::Sender<Result<Value, String>>;

    struct Served {
        kernel: Arc<RuntimeKernel>,
        completions: Arc<Completions>,
        gates: Arc<Mutex<Vec<(String, Gate)>>>,
        ran: Arc<Mutex<Vec<String>>>,
        _sink: Arc<KernelCompletionSink>,
        _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
    }

    fn served() -> Served {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        // With no service handler the kernel fails a `call-service` itself and the host is never asked.
        let mut config = orbital_core_runtime::config::KernelConfig::default();
        config.service_handler = Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>);
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, config);
        kernel.register_schema(pages()).unwrap();
        let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
        let completions = Arc::clone(&handles.completions);
        let gates: Arc<Mutex<Vec<(String, Gate)>>> = Arc::default();
        let answer = {
            let (completions, gates) = (Arc::clone(&completions), Arc::clone(&gates));
            crate::support::answers(move |_: &_, request: &IoRequest| match request {
                IoRequest::CallService { key: Some(key), site: Some(site), .. } => {
                    let (tx, rx) = std::sync::mpsc::channel::<Result<Value, String>>();
                    let answer = Completions::defer_service(&completions, key, site, move || {
                        rx.recv().unwrap_or_else(|_| Err("gate dropped".to_string()))
                    });
                    if matches!(answer, IoAnswer::ServiceDeferred) {
                        gates.lock().unwrap().push((key.clone(), tx));
                    }
                    answer
                }
                other => panic!("unexpected ask {other:?}"),
            })
        };
        let ran: Arc<Mutex<Vec<String>>> = Arc::default();
        let done: Arc<CompletionDone> = {
            let ran = Arc::clone(&ran);
            Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {
                ran.lock().unwrap().push(event.to_string());
            })
        };
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done).on_calling_thread());
        handles.completions.set_sink(sink.clone());
        kernel.set_session_pending(Arc::new(OsSessionPending::new(Arc::clone(&handles.completions), Arc::clone(&sink))));
        let served = Served { kernel, completions, gates, ran, _sink: sink, _handles: handles };
        open(&served, "/", "View");
        served
    }

    /// What a server host runs for a page mount before its seeds, and the page it announces.
    fn open(s: &Served, route: &str, seed: &str) {
        let request = EventRequest {
            event: "INIT".to_string(),
            client_id: Some(TAB.to_string()),
            mount: Some(vec![MountSeed { r#trait: seed.to_string(), event: LifecycleEvent::Init }]),
            route: Some(route.to_string()),
            ..Default::default()
        };
        let turn = s.kernel.host_turn(Some(TAB));
        turn.seed_carried_request(&request);
        turn.record_route_page(route).unwrap();
    }

    fn send(s: &Served, event: &str) {
        send_to(s, "View", event);
    }

    fn send_to(s: &Served, trait_name: &str, event: &str) {
        let turn = s.kernel.host_turn(Some(TAB));
        let start: DispatchStart = event_start(trait_name.into(), None, event.into(), payload(json!({})), None, None, None);
        replied(turn.post_dispatch(ViewerDispatch::new(Some(TAB.to_string()), None, start), PostTo::Viewer)).unwrap();
    }

    fn leave(s: &Served) {
        open(s, "/away", "Other");
    }

    /// Answer the oldest gate of a call the kernel ended: it delivers nothing, so nothing is waited for but the work.
    fn answer_late(s: &Served) {
        let (key, gate) = s.gates.lock().unwrap().remove(0);
        assert!(!s.completions.live_keys().contains(&key), "{key} is still open");
        let _ = gate.send(Ok(payload(json!({ "ok": true }))));
        until("the late answer settled", || {
            s.kernel.settle_host_work();
            !s.kernel.owner_work_in_flight()
        });
    }

    /// Release the oldest gate and wait for its route to run.
    fn answer(s: &Served) {
        let (key, gate) = s.gates.lock().unwrap().remove(0);
        answer_gate(s, key, gate);
    }

    fn answer_gate(s: &Served, key: String, gate: Gate) {
        assert!(s.completions.live_keys().contains(&key), "no open call under {key}");
        let before = s.ran.lock().unwrap().len();
        let _ = gate.send(Ok(payload(json!({ "ok": true }))));
        until("the answer ran", || {
            s.kernel.settle_host_work();
            s.ran.lock().unwrap().len() > before && !s.kernel.owner_work_in_flight()
        });
    }

    fn state(s: &Served) -> String {
        s.kernel.host_turn(Some(TAB)).get_state("View", None).map(|t| t.current_state).unwrap_or_else(|| "idle".into())
    }

    fn note(s: &Served) -> String {
        let entity = serde_json::to_value(&s.kernel.host_turn(Some(TAB)).snapshot_trait("View", None).entity).unwrap();
        entity["note"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn control_an_answer_on_the_open_page_lands() {
        let s = served();
        send(&s, "ASK");
        answer(&s);
        assert_eq!(state(&s), "done");
    }

    // Ruling (1): leaving a route page ends its instance's open calls, and the host is told to stop.
    #[test]
    fn leaving_a_route_page_ends_its_keyed_call_and_the_host_stops() {
        let s = served();
        send(&s, "ASK");
        assert_eq!(s.completions.live_keys().len(), 1);
        leave(&s);
        assert!(s.completions.live_keys().is_empty(), "the left instance's call is still open");
        answer_late(&s);
        assert_eq!(state(&s), "idle", "the late answer stepped somebody");
        assert!(s.ran.lock().unwrap().is_empty());
    }

    // Ruling (1): coming back starts a new instance, which never hears the old one's answer.
    #[test]
    fn an_answer_after_re_entry_does_not_reach_the_new_instance() {
        let s = served();
        send(&s, "ASK");
        leave(&s);
        open(&s, "/", "View");
        answer_late(&s);
        assert_eq!(state(&s), "idle", "the old instance's answer stepped the new one");
    }

    // Rulings (1) and (2): the new instance's ask under the same key is no duplicate of the ended one.
    #[test]
    fn the_new_instance_asks_the_same_key_again_and_hears_only_its_own_answer() {
        let s = served();
        send(&s, "ASK");
        leave(&s);
        open(&s, "/", "View");
        send(&s, "ASK");
        assert_eq!(state(&s), "asking", "refused as a duplicate of the left instance's call: {}", note(&s));
        let (_, old) = s.gates.lock().unwrap().remove(0);
        let _ = old.send(Ok(payload(json!({ "old": true }))));
        answer(&s);
        assert_eq!(state(&s), "done");
        assert_eq!(s.ran.lock().unwrap().len(), 1, "the ended call's answer ran too");
    }

    // Ruling (1): opening the same page again starts it from the top (EXEC-SEED-8), its calls included.
    #[test]
    fn opening_the_page_again_ends_the_calls_of_its_earlier_visit() {
        let s = served();
        send(&s, "ASK");
        open(&s, "/", "View");
        assert!(s.completions.live_keys().is_empty());
        answer_late(&s);
        assert_eq!(state(&s), "idle");
    }

    // Control (EXEC-QUEUE-15): a server-run trait serves every page, so work sent to one off its own page goes on when
    // another page is left.
    #[test]
    fn control_leaving_a_page_ends_no_call_of_a_trait_of_a_third_page() {
        let s = served();
        send_to(&s, "Keeper", "KEEP");
        leave(&s);
        assert_eq!(s.completions.live_keys().len(), 1);
        answer(&s);
        assert_eq!(s.kernel.host_turn(Some(TAB)).get_state("Keeper", None).map(|t| t.current_state).as_deref(), Some("done"));
    }

    // Control (EXEC-SEED-8): a release with no other page opened is the same visit until one is.
    #[test]
    fn control_a_release_alone_keeps_the_call() {
        let s = served();
        send(&s, "ASK");
        let release = EventRequest { event: "$UNMOUNT".into(), unmount: Some(vec!["View".into()]), client_id: Some(TAB.into()), ..Default::default() };
        assert!(s.kernel.release_request("Ui", &release).is_some());
        assert_eq!(s.completions.live_keys().len(), 1);
        answer(&s);
        assert_eq!(state(&s), "done");
    }

    // Ruling (2): a second call under an open key is refused by name and the first keeps running.
    #[test]
    fn the_same_key_asked_while_open_is_refused_by_name_and_the_first_is_kept() {
        let s = served();
        send(&s, "ASK");
        send(&s, "ASK");
        assert_eq!(state(&s), "refused");
        assert!(note(&s).contains("already has a completion pending"), "{}", note(&s));
        assert_eq!(s.completions.live_keys().len(), 1, "the first call stays open");
        answer(&s);
        assert_eq!(state(&s), "done");
    }

    // Ruling (3), control: an answer with no transition steps nothing.
    #[test]
    fn control_an_answer_with_no_transition_steps_nothing() {
        let s = served();
        send(&s, "ASK");
        send(&s, "MOVE");
        answer(&s);
        assert_eq!(state(&s), "moved");
    }

    struct Traced(Arc<Mutex<Vec<String>>>);

    impl tracing::Subscriber for Traced {
        fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(String);
            impl tracing::field::Visit for Fields {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    self.0.push_str(&format!("{}={value:?};", field.name()));
                }
            }
            if event.metadata().target() == "almadar:trace:delivery" {
                let mut fields = Fields(String::new());
                event.record(&mut fields);
                self.0.lock().unwrap().push(fields.0);
            }
        }
    }

    /// The `completion dropped` delivery lines written while the open call's answer runs.
    fn dropped_while_answering(s: &Served) -> Vec<String> {
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        tracing::subscriber::with_default(Traced(lines.clone()), || answer(s));
        let lines = lines.lock().unwrap();
        lines.iter().filter(|line| line.contains("completion dropped")).cloned().collect()
    }

    // Ruling (3): the dropped answer says so, with one delivery trace line.
    #[test]
    fn an_answer_with_no_transition_writes_one_delivery_trace_line() {
        let s = served();
        send(&s, "ASK");
        send(&s, "MOVE");
        let dropped = dropped_while_answering(&s);
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].contains("ANSWERED") && dropped[0].contains("View") && dropped[0].contains("no-matching-transition"), "{dropped:?}");
    }

    #[test]
    fn control_a_handled_answer_writes_no_dropped_line() {
        let s = served();
        send(&s, "ASK");
        let dropped = dropped_while_answering(&s);
        assert_eq!(state(&s), "done");
        assert!(dropped.is_empty(), "{dropped:?}");
    }

    // Ruling (4): each request is sent when made, and answers run in the order they arrive.
    #[test]
    fn two_keyed_asks_back_to_back_are_both_sent_and_handled_in_arrival_order() {
        let s = served();
        send(&s, "ASKA");
        send(&s, "ASKB");
        assert_eq!(s.completions.live_keys().len(), 2, "the second is sent as made");
        let second = s.gates.lock().unwrap().remove(1);
        answer_gate(&s, second.0, second.1);
        answer(&s);
        assert_eq!(note(&s), "ba");
    }

    // EXEC-DIST-9, a count of owed work: the tab goes while its ask is out; the session is held by the ask and ends
    // when the answer has run, with no pass over sessions asked for.
    #[test]
    fn control_a_tab_closed_while_its_ask_is_out_ends_after_the_answer_and_no_pass() {
        let s = served();
        let tab = s.kernel.open_session_stream(TAB);
        send(&s, "ASK");
        drop(tab);
        s.kernel.settle_host_work();
        assert!(!s.kernel.session_ended(TAB), "the session ended with its ask still out");
        assert!(s.kernel.queued_session_ends(TAB).is_empty(), "an end was asked for while work is owed");
        answer(&s);
        until("the session ended once its last work did", || {
            s.kernel.settle_host_work();
            s.kernel.session_ended(TAB)
        });
        assert_eq!(*s.ran.lock().unwrap(), vec!["ANSWERED".to_string()], "the answer did not run before the end");
        assert!(s.completions.live_keys().is_empty());
    }

    // The same, the tab back before the answer: the wanted end is withdrawn and the answer lands on the live session.
    #[test]
    fn control_a_tab_that_reconnects_before_the_answer_is_not_ended_by_it() {
        let s = served();
        let first = s.kernel.open_session_stream(TAB);
        send(&s, "ASK");
        drop(first);
        let again = s.kernel.open_session_stream(TAB);
        answer(&s);
        s.kernel.settle_host_work();
        assert!(!s.kernel.session_ended(TAB), "a reconnected session was ended by its earlier drop");
        assert_eq!(state(&s), "done");
        drop(again);
        until("the second close ends it", || {
            s.kernel.settle_host_work();
            s.kernel.session_ended(TAB)
        });
    }
}

/// A viewer's `Opener` opens a guest of its own on `GO`.
fn guest_openers() -> OrbitalSchema {
    from_json_value(&json!({ "name": "guest-openers", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string", "default": "" }] },
        "traits": [{ "name": "Opener", "linkedEntity": "Run",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [
                    ["program/open", "@payload.program", { "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                { "from": "idle", "to": "idle", "event": "REFUSED" }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Opener" }] }] }] }))
    .unwrap()
}

fn guest_of(kernel: &RuntimeKernel, session: &str) -> String {
    let program = serde_json::to_value(viewers()).unwrap();
    let turn = kernel.host_turn(Some(session));
    let payload = from_json_value(&json!({ "program": program })).unwrap();
    crate::support::door::run(&turn, "Opener", None, "GO", payload).expect("the session opens a guest");
    let mut handle = String::new();
    let deadline = Instant::now() + BOUND;
    while handle.is_empty() {
        assert!(Instant::now() < deadline, "{session}'s guest never opened");
        kernel.settle_host_work();
        let entity = serde_json::to_value(&kernel.host_turn(Some(session)).snapshot_trait("Opener", None).entity).unwrap();
        handle = entity["guest"].as_str().unwrap_or_default().to_string();
    }
    handle
}

// EXEC-DIST-9, EXEC-CONC-7: a closed tab's session ends and takes the guest it opened with it; another tab's stays.
#[test]
fn control_a_tab_closed_with_a_guest_open_ends_its_session_and_that_guest_alone() {
    let kernel = served_with(guest_openers());
    let (leaving, staying) = (kernel.open_session_stream("tab-a"), kernel.open_session_stream("tab-b"));
    let (gone, kept) = (guest_of(&kernel, "tab-a"), guest_of(&kernel, "tab-b"));
    assert!(kernel.guest_kernel(&gone).is_some() && kernel.guest_kernel(&kept).is_some());
    drop(leaving);
    until("tab-a's session and its guest ended", || {
        kernel.settle_host_work();
        kernel.session_ended("tab-a") && kernel.guest_kernel(&gone).is_none()
    });
    assert!(!kernel.session_ended("tab-b"));
    assert!(kernel.guest_kernel(&kept).is_some(), "another session's guest was closed");
    drop(staying);
}

// A thousand tabs closing at once, from several host threads: each session ends once, by its own message, and nothing
// of any of them is left.
#[test]
fn control_a_thousand_sessions_closed_at_once_all_end_and_leave_nothing() {
    const SESSIONS: usize = 1_000;
    const HOSTS: usize = 8;
    let kernel = served_with(viewers());
    let counted = ["sessionLives", "states", "sessionsEnding", "mailboxes"];
    let before: Vec<u64> = counted.iter().map(|name| table(&kernel, name)).collect();
    let mut hosts: Vec<Vec<(String, _)>> = (0..HOSTS).map(|_| Vec::new()).collect();
    for i in 0..SESSIONS {
        let session = format!("tab-{i}");
        let stream = kernel.open_session_stream(&session);
        assert_eq!(touch(&kernel, &session).as_deref(), Some("touched"));
        hosts[i % HOSTS].push((session, stream));
    }
    let closing: Vec<_> = hosts
        .into_iter()
        .map(|tabs| {
            std::thread::spawn(move || {
                tabs.into_iter()
                    .map(|(session, stream)| {
                        drop(stream);
                        session
                    })
                    .collect::<Vec<String>>()
            })
        })
        .collect();
    let closed: Vec<String> = closing.into_iter().flat_map(|host| joined("a host closed its tabs", host)).collect();
    until("every session ended", || {
        kernel.settle_host_work();
        !kernel.owner_work_in_flight() && closed.iter().all(|session| kernel.session_ended(session))
    });
    let after: Vec<u64> = counted.iter().map(|name| table(&kernel, name)).collect();
    assert_eq!(after, before, "{counted:?} left something behind");
}
