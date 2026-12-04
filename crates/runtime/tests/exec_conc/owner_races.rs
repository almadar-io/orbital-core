//! EXEC-CONC-10 race twins (P-057 Phase 4): each race runs on a program whose host serves owners (rows and sessions on
//! scheduler kernels) and, as its twin, on one kernel with no owners (the canonical single-kernel schedule a replay
//! uses). Both must end in the same state.

use super::owner_kernels::served_with;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn unserved(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    crate::support::TestKernel::server().register(schema).shared()
}

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

/// What `trait_name`'s instance holds in the session `session` (`None`: the program session), read by a no-op `READ`.
fn field(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, name: &str) -> serde_json::Value {
    let turn = kernel.host_turn(session);
    let outcomes = turn.dispatch(trait_name, None, "READ", payload(json!({}))).unwrap();
    let (_, result) = outcomes.iter().find(|(t, _)| t == trait_name).unwrap_or_else(|| panic!("{trait_name} did not read"));
    let entity: serde_json::Value = serde_json::to_value(result.entity_data.to_value()).unwrap();
    entity[name].clone()
}

/// A shared `Counter` (a boot trait: one program-wide owner) that every viewer's `View` bumps, and asks a question
/// whose answer comes back to the asking viewer within the same dispatch.
fn shared_counter() -> OrbitalSchema {
    from_json_value(&json!({ "name": "shared", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "answer", "type": "string", "default": "" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [{ "event": "BUMP", "scope": "external" }, { "event": "Q", "scope": "external", "payloadSchema": [{ "name": "who", "type": "string" }] }],
            "listens": [{ "event": "A", "triggers": "ANSWERED", "source": { "kind": "orbital", "orbital": "Back", "trait": "Counter" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "READ" },
                { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "BUMP", {}]] },
                { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "Q", { "who": "@payload.who" }]] },
                { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.answer", "@payload.who"]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Tally", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "count", "type": "number", "default": 0 }] },
        "traits": [{ "name": "Counter", "linkedEntity": "Tally",
            "emits": [{ "event": "A", "scope": "external", "payloadSchema": [{ "name": "who", "type": "string" }] }],
            "listens": [
                { "event": "BUMP", "triggers": "BUMP", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } },
                { "event": "Q", "triggers": "Q", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "READ" },
                { "from": "idle", "to": "idle", "event": "BUMP", "effects": [["set", "@entity.count", ["+", "@entity.count", 1]]] },
                { "from": "idle", "to": "idle", "event": "Q", "effects": [["emit", "A", { "who": "@payload.who" }]] }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Counter" }] }]
    }] }))
    .unwrap()
}

fn bump_from_sessions(kernel: &Arc<RuntimeKernel>, sessions: usize, hits: usize) {
    let runs: Vec<_> = (0..sessions)
        .map(|s| {
            let kernel = Arc::clone(kernel);
            std::thread::spawn(move || {
                let turn = kernel.host_turn(Some(&format!("s{s}")));
                for _ in 0..hits {
                    turn.dispatch("View", None, "HIT", payload(json!({}))).unwrap();
                }
            })
        })
        .collect();
    for run in runs {
        run.join().unwrap();
    }
}

/// Concurrent sessions reach one shared owner only in its turn, one delivery at a time: no bump is lost.
#[test]
fn concurrent_sessions_bumping_one_shared_owner_lose_no_update() {
    let served = served_with(shared_counter());
    bump_from_sessions(&served, 8, 40);
    assert_eq!(field(&served, None, "Counter", "count"), json!(320.0), "every viewer's bump reached the shared owner once");
    let single = unserved(shared_counter());
    bump_from_sessions(&single, 8, 40);
    assert_eq!(field(&single, None, "Counter", "count"), json!(320.0), "twin: one kernel's schedule counts the same");
}

/// A session asks the shared owner and the answer comes back to that session in the same dispatch, never to another,
/// while other sessions ask at the same time.
#[test]
fn a_session_to_shared_to_session_reply_returns_to_the_asking_session_only() {
    for kernel in [served_with(shared_counter()), unserved(shared_counter())] {
        let runs: Vec<_> = (0..8)
            .map(|s| {
                let kernel = Arc::clone(&kernel);
                std::thread::spawn(move || {
                    let session = format!("s{s}");
                    let turn = kernel.host_turn(Some(&session));
                    for round in 0..20 {
                        turn.dispatch("View", None, "ASK", payload(json!({ "who": format!("{session}-{round}") }))).unwrap();
                    }
                })
            })
            .collect();
        for run in runs {
            run.join().unwrap();
        }
        for s in 0..8 {
            let session = format!("s{s}");
            assert_eq!(field(&kernel, Some(&session), "View", "answer"), json!(format!("{session}-19")), "session {session} holds its own last answer");
        }
    }
}

/// Tickets in the store; `Desk` takes one only while it is unused (`persist delete … { where }`, EXEC-STEP-8).
fn ticket_desk() -> OrbitalSchema {
    from_json_value(&json!({ "name": "tickets", "typeContractVersion": 1, "orbitals": [{
        "name": "Tickets",
        "entity": { "name": "Ticket", "persistence": "persistent", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" }, "collection": "tickets", "fields": [{ "name": "id", "type": "string" }, { "name": "used", "type": "boolean", "default": false }] },
        "traits": [{ "name": "Desk", "linkedEntity": "Ticket",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "TAKE", "effects": [["persist", "delete", "Ticket", "@payload.id", { "where": ["fn", "row", ["=", "@row.used", false]] }]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }]
    }] }))
    .unwrap()
}

fn race_for_the_ticket(kernel: &Arc<RuntimeKernel>, sessions: usize) -> usize {
    kernel.entity_source().create("Ticket", &payload(json!({ "id": "t1", "used": false }))).unwrap();
    // The host's store honours conditional writes, as the embedded hosts declare for theirs: the take is one write it
    // decides, never a read and a write other sessions can slip between.
    kernel.set_write_capabilities("Ticket", orbital_core_runtime::row_query::WriteCapabilities::full());
    let runs: Vec<_> = (0..sessions)
        .map(|s| {
            let kernel = Arc::clone(kernel);
            std::thread::spawn(move || {
                let turn = kernel.host_turn(Some(&format!("s{s}")));
                let outcomes = turn.dispatch("Desk", None, "TAKE", payload(json!({ "id": "t1" }))).unwrap();
                outcomes.iter().flat_map(|(_, r)| r.effect_results.iter()).filter(|r| matches!(r.effect, orbital_core_base::effect_types::Effect::Persist { .. }) && !r.is_failed()).count()
            })
        })
        .collect();
    runs.into_iter().map(|run| run.join().unwrap()).sum()
}

/// Sessions racing a conditional take on one row: exactly one wins, the rest find it gone.
#[test]
fn sessions_racing_a_conditional_take_have_exactly_one_winner() {
    assert_eq!(race_for_the_ticket(&served_with(ticket_desk()), 8), 1, "one session took the ticket");
    assert_eq!(race_for_the_ticket(&unserved(ticket_desk()), 8), 1, "twin: one kernel's schedule has one winner too");
}

/// `Desk` sends `WORK` (heavy) then, in a later dispatch, `NEXT` to the row `key`; the row reaches `second` only if
/// `NEXT` waits for `WORK`, and `early` if it overtakes it. A `WORK` step also emits `FINISH`, which the row handles
/// itself: a follow-on with no `per` of its own that must step the same row, never the trait's singleton.
fn ordered_rows() -> OrbitalSchema {
    from_json_value(&json!({ "name": "ordered", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }] },
                        { "event": "NEXT", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key", "n": "@payload.n" }]] },
                  { "from": "idle", "to": "idle", "event": "THEN", "effects": [["emit", "NEXT", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "emits": [{ "event": "FINISH" }],
              "listens": [
                  { "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } },
                  { "event": "NEXT", "triggers": "NEXT", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "working" }, { "name": "done" }, { "name": "second" }, { "name": "early" }], "transitions": [
                  { "from": "idle", "to": "working", "event": "WORK", "effects": [["set", "@entity.sum",
                      ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]], ["emit", "FINISH", {}]] },
                  { "from": "working", "to": "done", "event": "FINISH" },
                  { "from": "done", "to": "second", "event": "NEXT" },
                  { "from": "idle", "to": "early", "event": "NEXT" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn line_state(kernel: &RuntimeKernel, row: Option<&str>) -> String {
    kernel.host_turn(None).get_state("Line", row).map(|s| s.current_state).unwrap_or_default()
}

/// Wait for `ready`: a state another thread is about to reach, never a duration that is asserted on.
fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_for(kernel: &RuntimeKernel, row: &str, state: &str) {
    let started = Instant::now();
    while line_state(kernel, Some(row)) != state {
        assert!(started.elapsed() < Duration::from_secs(60), "row {row} never reached {state}: {}", line_state(kernel, Some(row)));
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Two messages to one busy row owner arrive in the order they were sent: the second waits for the first.
#[test]
fn a_message_to_a_busy_row_owner_waits_for_the_one_before_it() {
    let kernel = served_with(ordered_rows());
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    {
        let _detached = kernel.enter_detached();
        kernel.host_turn(None).dispatch("Desk", None, "GO", payload(json!({ "key": "x", "n": 10 }))).unwrap();
    }
    let held = schedule.await_parked(1);
    let work = held[0].clone();
    assert!(work.starts_with("scheduler-") && work.ends_with(":unit-begin"), "WORK is held on the row's scheduler: {held:?}");
    {
        // NEXT is sent while WORK is held inside its unit on the row's owner.
        let _detached = kernel.enter_detached();
        kernel.host_turn(None).dispatch("Desk", None, "THEN", payload(json!({ "key": "x" }))).unwrap();
    }
    schedule.allow(&work);
    schedule.await_at(&format!("{}:unit-end", work.strip_suffix(":unit-begin").unwrap()));
    schedule.run_free();
    wait_for(&kernel, "x", "second");
    let single = unserved(ordered_rows());
    single.host_turn(None).dispatch("Desk", None, "GO", payload(json!({ "key": "x", "n": 10 }))).unwrap();
    single.host_turn(None).dispatch("Desk", None, "THEN", payload(json!({ "key": "x" }))).unwrap();
    assert_eq!(line_state(&single, Some("x")), "second", "twin: one kernel's schedule ends the same");
}

/// A row's own follow-on (`FINISH`, which carries no `per`) steps the row that emitted it on that row's owner, never
/// the trait's singleton, whether it was sent or stepped in place.
#[test]
fn a_rows_own_follow_on_steps_the_same_row_on_every_schedule() {
    let single = unserved(ordered_rows());
    single.host_turn(None).dispatch("Desk", None, "GO", payload(json!({ "key": "f", "n": 10 }))).unwrap();
    assert_eq!(line_state(&single, Some("f")), "done", "twin: one kernel's schedule");
    assert!(matches!(line_state(&single, None).as_str(), "" | "idle"), "the singleton never stepped: {}", line_state(&single, None));
    let hosted = served_with(ordered_rows());
    hosted.host_turn(None).dispatch("Desk", None, "GO", payload(json!({ "key": "f", "n": 10 }))).unwrap();
    assert_eq!(line_state(&hosted, Some("f")), "done", "a host's awaited dispatch steps it in place on the row's turn");
    assert!(matches!(line_state(&hosted, None).as_str(), "" | "idle"), "the singleton never stepped: {}", line_state(&hosted, None));
    let kernel = served_with(ordered_rows());
    {
        let _detached = kernel.enter_detached();
        kernel.host_turn(None).dispatch("Desk", None, "GO", payload(json!({ "key": "f", "n": 10 }))).unwrap();
    }
    wait_for(&kernel, "f", "done");
    assert!(matches!(line_state(&kernel, None).as_str(), "" | "idle"), "the singleton never stepped: {}", line_state(&kernel, None));
}

/// A session freed while its scheduler steps it is freed in that owner's turn: the running dispatch ends whole, a later
/// message of the session is dropped with a named end (its messages are dropped once its end is asked for), the session
/// is gone after, and the other sessions carry on.
#[test]
fn a_session_freed_while_its_dispatch_runs_is_freed_after_it_and_others_carry_on() {
    let kernel = served_with(shared_counter());
    let _ = field(&kernel, Some("doomed"), "View", "answer");
    let _owner = kernel.viewer_owner("doomed").expect("a host serves the program's owners");
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let running = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let _viewer = kernel.enter_session("doomed");
            (0..200).map(|_| kernel.host_turn(Some("doomed")).dispatch("View", None, "HIT", payload(json!({}))).map(|_| ()).map_err(|e| e.to_string())).collect::<Vec<_>>()
        })
    };
    let held = schedule.await_parked(1);
    assert!(held[0].starts_with("scheduler-") && held[0].ends_with(":unit-begin"), "the session's first dispatch is held on its scheduler: {held:?}");
    let freeing = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || kernel.free_session("doomed"))
    };
    until("the free returns without waiting for the session owner's turn", || freeing.is_finished());
    assert!({ let turn = kernel.host_turn(Some("doomed")); turn.get_state("View", None).is_some() }, "the session was freed while its dispatch was inside a unit");
    schedule.run_free();
    freeing.join().unwrap();
    let ran = running.join().unwrap();
    assert_eq!(ran[0], Ok(()), "the dispatch in hand when the free landed ended whole, never torn by the free");
    let ended_whole = ran.iter().filter(|result| result.is_ok()).count();
    assert!(ran.iter().all(|result| result.as_ref().err().is_none_or(|why| why.contains("ended"))), "a message to the freed session was dropped with a named end, never torn: {ran:?}");
    kernel.free_session("doomed");
    until("the session's end ran", || !kernel.owner_work_in_flight());
    assert!(!kernel.frame_sessions().contains(&"doomed".to_string()), "the session is gone once freed");
    bump_from_sessions(&kernel, 2, 5);
    // The other sessions' ten bumps are all there; the freed session adds at most one per dispatch that ended whole (a
    // delivery it sent after its end was asked is a message of an ended session and is dropped unrun), never more.
    let count = field(&kernel, None, "Counter", "count").as_f64().expect("the shared counter holds a number");
    assert!(count >= 10.0 && count <= (ended_whole + 10) as f64, "the shared owner lost another session's bump or counted a dropped dispatch: {count} of {ended_whole} whole dispatches plus 10");
}


/// Viewers' `View` sends heavy `WORK` to a program-wide row: each viewer runs on its session's scheduler and steps the
/// row on the row's scheduler, so two viewers whose rows sit on each other's schedulers each wait on the other.
fn viewers_feeding_rows() -> OrbitalSchema {
    from_json_value(&json!({ "name": "crossed", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "WORK", { "key": "@payload.key", "n": "@payload.n" }]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
        "traits": [{ "name": "Line", "linkedEntity": "Job",
            "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.sum",
                    ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]]] }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }]
    }] }))
    .unwrap()
}

/// Viewers on every scheduler each step rows on every other scheduler at once: no two of them may wait on each other.
#[test]
fn viewers_stepping_rows_on_each_others_schedulers_never_deadlock() {
    let kernel = served_with(viewers_feeding_rows());
    let (done, finished) = std::sync::mpsc::channel();
    for s in 0..16 {
        let (kernel, done) = (Arc::clone(&kernel), done.clone());
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some(&format!("v{s}")));
            for round in 0..20 {
                turn.dispatch("View", None, "HIT", payload(json!({ "key": format!("k{}", (s * 7 + round * 3) % 23), "n": 2_000 }))).unwrap();
            }
            done.send(()).unwrap();
        });
    }
    for _ in 0..16 {
        finished.recv_timeout(Duration::from_secs(60)).expect("a viewer never finished: viewers deadlocked waiting on each other's schedulers");
    }
}
