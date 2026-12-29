// EXEC-DIST-9 (owner ruling Q2): a program-wide trait's unasked tick is one firing and a boot deadline fires as the
// program whoever armed it (no remembered viewer); a session trait's tick is each holding session's own process.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::effects::response::{EventRequest, PageSight};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::kernel::owners::DueTickSent;
use orbital_core_runtime::kernel::schedule::{RecordedMessage, Schedule};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

fn entity(name: &str) -> serde_json::Value {
    json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] })
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [
            { "name": "Source", "entity": entity("Clock"),
              "traits": [{
                  "name": "Ticker", "linkedEntity": "Clock",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "PULSED", "name": "PULSED" }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "PULSED",
                          "effects": [["emit", "ACTED", {}]] }]
                  },
                  "ticks": [{ "name": "beat", "interval": 10, "effects": [["emit", "PULSED", {}]] }],
                  "emits": [{ "event": "PULSED" }, { "event": "ACTED", "scope": "external" }]
              }],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Ticker" }] }] },
            { "name": "View", "entity": entity("Frame"),
              "traits": [{
                  "name": "Stage", "linkedEntity": "Frame",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
                      "events": [{ "key": "ACTED", "name": "ACTED" }],
                      "transitions": [{ "from": "idle", "to": "seen", "event": "ACTED" }]
                  },
                  "listens": [{ "event": "ACTED", "triggers": "ACTED", "source": { "kind": "orbital", "orbital": "Source", "trait": "Ticker" } }]
              }],
              "pages": [{ "name": "Show", "path": "/show", "traits": [{ "ref": "Stage" }] }] }
        ]
    }))
    .unwrap()
}

fn fire(server: &EmbeddedServer) {
    server.drive_due(0);
    let request = server.drive_due(10).requests.remove("Source").and_then(|mut ticks| ticks.pop()).expect("the kernel mints the due beat");
    match server.start("Source", request).unwrap() {
        ServerProgress::Done(_) => {}
        _ => panic!("the fixture asks the host for nothing"),
    }
}

fn stage_in(server: &EmbeddedServer, session: Option<&str>) -> String {
    server.kernel().host_turn(session).snapshot_trait("Stage", None).state
}

/// [`schema`] with `Ticker` on a boot page (one program-wide instance) and `Stage` run by the browser.
fn program_wide_schema() -> OrbitalSchema {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["pages"] = json!([{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Ticker" }] }]);
    program["orbitals"][1]["traits"][0]["dispatch"] = json!("client");
    from_json_value(&program).unwrap()
}

#[test]
fn q2_an_unasked_tick_runs_once() {
    let server = EmbeddedServer::new(program_wide_schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    server.drive_due(0);
    let request = server.drive_due(10).requests.remove("Source").and_then(|mut ticks| ticks.pop()).expect("the kernel mints the due beat");
    let ServerProgress::Done(response) = server.start("Source", request).unwrap() else { panic!("the fixture asks the host for nothing") };
    let pulses = response.emitted_events.iter().filter(|emitted| emitted.event == "PULSED").count();
    assert_eq!(pulses, 1, "one firing of a program-wide trait, however many sessions mounted it: {response:?}");
}

// G-CROSS-1142: a session trait's tick is each holding session's own process stepping.
#[test]
fn a_session_traits_tick_steps_each_mounted_sessions_instance() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(stage_in(&server, Some("tab-1")), "seen");
    assert_eq!(stage_in(&server, Some("tab-2")), "seen");
}

/// Each session's beat is a message to that session: an ask one of them makes never parks the program's own beat.
#[test]
fn one_sessions_parked_tick_does_not_delay_another_sessions_tick() {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["ticks"][0]["effects"] = json!([["emit", "PULSED", {}], ["call-service", "svc", "work", {}]]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    let mut parked: Vec<_> = std::iter::from_fn(|| server.next())
        .map(|(_, progress)| match progress.unwrap() {
            ServerProgress::Await { flight, requests } => (flight, requests),
            _ => panic!("each session's beat asks the host"),
        })
        .collect();
    assert_eq!(parked.len(), 2, "neither session's ask holds back the other's beat");
    let seen = || ["tab-1", "tab-2"].iter().filter(|tab| stage_in(&server, Some(tab)) == "seen").count();
    for answered in 1..=2 {
        let (flight, requests) = parked.pop().expect("one ask per session");
        let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
        assert!(matches!(server.resume(flight, replies).unwrap(), ServerProgress::Done(_)));
        assert_eq!(seen(), answered, "only an answered session's beat goes on");
    }
}

/// Two tabs with a live stream each, and the beat parked on its ask in both.
fn parked_beats() -> (EmbeddedServer, [u64; 2], Vec<(u64, ServerProgress)>) {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["ticks"][0]["effects"] = json!([["emit", "PULSED", {}], ["call-service", "svc", "work", {}]]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    let streams = ["tab-1", "tab-2"].map(|tab| {
        server.mount_client(tab, "Source", vec!["Ticker".to_string()]);
        server.open_live_stream(tab, None).expect("the client opens its stream")
    });
    fire(&server);
    let parked: Vec<_> = std::iter::from_fn(|| server.next()).map(|(ticket, progress)| (ticket, progress.unwrap())).collect();
    assert_eq!(parked.len(), 2);
    (server, streams, parked)
}

fn answer_all(server: &EmbeddedServer, parked: Vec<(u64, ServerProgress)>) {
    for (_, progress) in parked {
        let ServerProgress::Await { flight, requests } = progress else { panic!("each session's beat asks the host") };
        let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
        assert!(matches!(server.resume(flight, replies).unwrap(), ServerProgress::Done(_)));
    }
    while server.next().is_some() {}
}

// EXEC-DIST-9: the end of the last turn a dropped session is owed ends it, with no tick pass and no timer.
#[test]
fn a_dropped_session_ends_when_its_parked_beat_ends() {
    let (server, streams, parked) = parked_beats();
    assert!(server.close_live_stream(streams[0]));
    assert!(!server.kernel().session_ended("tab-1"), "a session with a parked turn was ended under it");
    answer_all(&server, parked);
    assert!(server.kernel().session_ended("tab-1"));
}

/// One page with two timers whose work overlaps. The first is parked on its ask when the page says it is hidden and, when
/// `closed`, its stream closes: whether the second one still steps once the first is answered. The host keeps no page.
fn a_second_timer_beats(closed: bool) -> bool {
    let mut program = serde_json::to_value(schema()).unwrap();
    let mut tick = program["orbitals"][0]["traits"][0]["ticks"][0].clone();
    tick["effects"] = json!([["emit", "PULSED", {}], ["call-service", "svc", "work", {}]]);
    let mut late = tick.clone();
    late["name"] = json!("late");
    late["interval"] = json!(500);
    program["orbitals"][0]["traits"][0]["ticks"] = json!([tick, late]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    let stream = server.open_live_stream("tab-1", None).expect("the client opens its stream");
    fire(&server);
    let mut parked: Vec<_> = std::iter::from_fn(|| server.next()).map(|(_, progress)| progress.unwrap()).collect();
    assert_eq!(parked.len(), 1, "the first timer's beat is parked on its ask");
    let hidden = EventRequest { client_id: Some("tab-1".to_string()), sight: Some(PageSight::Hidden), ..Default::default() };
    assert!(matches!(server.start("Source", hidden).unwrap(), ServerProgress::Done(_)));
    if closed {
        assert!(server.close_live_stream(stream));
    }
    for request in server.drive_due(500).requests.remove("Source").unwrap_or_default() {
        assert!(matches!(server.start("Source", request).unwrap(), ServerProgress::Done(_)));
    }
    let Some(ServerProgress::Await { flight, requests }) = parked.pop() else { panic!("the first beat asks the host") };
    let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
    assert!(matches!(server.resume(flight, replies).unwrap(), ServerProgress::Done(_)));
    std::iter::from_fn(|| server.next()).any(|(_, progress)| matches!(progress, Ok(ServerProgress::Await { .. })))
}

/// EXEC-DIST-9: a session that only waits to end is owed no new beat, hidden or not, so timers that overlap never keep it.
#[test]
fn a_hidden_session_that_waits_to_end_gets_no_new_beat() {
    assert!(!a_second_timer_beats(true));
}

#[test]
fn control_a_hidden_session_with_its_stream_open_still_beats() {
    assert!(a_second_timer_beats(false));
}

#[test]
fn control_a_session_with_its_stream_open_outlives_its_parked_beat() {
    let (server, _streams, parked) = parked_beats();
    answer_all(&server, parked);
    assert!(!server.kernel().session_ended("tab-1"));
}

#[test]
fn an_asked_firing_answers_after_every_sessions_beat_ran() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    let schedule = Schedule::new();
    server.kernel().follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let (sent, result) = server.kernel().fire_due_tick("Ticker", "beat", None);
    assert_eq!(sent, DueTickSent::Sent);
    result.expect("a sent tick is answered").expect("the tick ran");
    let recorded = server.kernel().recorded_schedule();
    let mut beaten: Vec<&str> = recorded.iter().filter(|entry| entry.message() == RecordedMessage::Tick).map(|entry| entry.process.as_str()).collect();
    beaten.sort_unstable();
    assert_eq!(beaten, ["session-trait:Ticker@tab-1", "session-trait:Ticker@tab-2"], "every session's beat ran before the answer");
    // The beat's emit to `Stage`, another process, is a send: it runs after.
    server.kernel().settle_host_work();
    assert_eq!(stage_in(&server, Some("tab-1")), "seen");
    assert_eq!(stage_in(&server, Some("tab-2")), "seen");
}

#[test]
fn control_an_unasked_firing_is_not_held_open_by_a_parked_beat() {
    let (server, _streams, _parked) = parked_beats();
    assert_eq!(server.kernel().send_due_tick("Ticker", "beat"), DueTickSent::Sent);
}

fn asks(server: &EmbeddedServer) -> Vec<(u64, ServerProgress)> {
    std::iter::from_fn(|| server.next()).map(|(ticket, progress)| (ticket, progress.unwrap())).collect()
}

// EXEC-TICK-10: a session's parked beat coalesces only that session's next beat.
#[test]
fn one_sessions_parked_beat_under_an_asked_pass_does_not_hold_another_sessions_next_beat() {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["ticks"][0]["effects"] = json!([["emit", "PULSED", {}], ["call-service", "svc", "work", {}]]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    server.drive_due(0);
    let (sent, reply) = server.kernel().post_fired_tick("Ticker", "beat", None);
    assert_eq!(sent, DueTickSent::Sent);
    let mut first = asks(&server);
    assert_eq!(first.len(), 2);
    answer_all(&server, vec![first.pop().expect("one session's ask")]);

    let request = server.drive_due(10).requests.remove("Source").and_then(|mut ticks| ticks.pop()).expect("a parked session holds no other session's beat");
    assert!(matches!(server.start("Source", request).unwrap(), ServerProgress::Done(_)));
    let next = asks(&server);
    assert_eq!(next.len(), 1, "control: the parked session's own next beat coalesces, the other's runs");

    // The later firing's beat is still parked: the asked pass waits for its own firing's beats only.
    answer_all(&server, first);
    reply.expect("a sent tick is answered").wait().expect("the asked tick ran");
}

#[test]
fn control_each_holding_session_steps_once_per_beat() {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][1]["traits"][0]["stateMachine"]["transitions"] = json!([
        { "from": "idle", "to": "seen", "event": "ACTED" },
        { "from": "seen", "to": "idle", "event": "ACTED" }
    ]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(stage_in(&server, Some("tab-1")), "seen");
    assert_eq!(stage_in(&server, Some("tab-2")), "seen");
    let request = server.drive_due(20).requests.remove("Source").and_then(|mut ticks| ticks.pop()).expect("the kernel mints the next beat");
    assert!(matches!(server.start("Source", request).unwrap(), ServerProgress::Done(_)));
    assert_eq!(stage_in(&server, Some("tab-1")), "idle");
    assert_eq!(stage_in(&server, Some("tab-2")), "idle");
}

#[test]
fn control_an_ended_sessions_instance_no_longer_ticks() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    server.kernel().free_session("tab-2");
    fire(&server);
    assert_eq!(stage_in(&server, Some("tab-1")), "seen");
    assert_ne!(stage_in(&server, Some("tab-2")), "seen");
}

/// The pulses of one due `[background]` beat no session holds, with `Ticker` on its route page or on no page.
fn unheld_background_pulses(paged: bool) -> usize {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["ticks"][0]["runsInBackground"] = json!(true);
    if !paged {
        program["orbitals"][0]["pages"] = json!([]);
    }
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    server.drive_due(0);
    let request = server.drive_due(10).requests.remove("Source").and_then(|mut ticks| ticks.pop()).expect("the kernel mints the due beat");
    let ServerProgress::Done(response) = server.start("Source", request).unwrap() else { panic!("the fixture asks the host for nothing") };
    response.emitted_events.iter().filter(|emitted| emitted.event == "PULSED").count()
}

#[test]
fn q2_a_session_traits_tick_with_no_holding_session_steps_nothing() {
    assert_eq!(unheld_background_pulses(true), 0);
}

#[test]
fn control_a_trait_no_page_lists_still_ticks_once() {
    assert_eq!(unheld_background_pulses(false), 1);
}

/// The wake named after one pass over the `[background]` route-page `Ticker`, held by `sessions`.
fn background_wake(sessions: &[&str]) -> Option<u64> {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"][0]["ticks"][0]["runsInBackground"] = json!(true);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    for session in sessions {
        server.mount_client(session, "Source", vec!["Ticker".to_string()]);
    }
    server.drive_due(0);
    server.kernel().next_wake_in_ms(0)
}

#[test]
fn a_background_session_tick_with_no_holder_names_no_wake() {
    assert_eq!(background_wake(&[]), None);
}

#[test]
fn control_a_held_background_session_tick_names_its_wake() {
    assert!(background_wake(&["tab-1"]).is_some());
}

/// `Desk` (a page trait) kicks the boot timer `Pinger`, whose deadline tick answers it.
fn boot_timer_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Item",
                  "emits": [{ "event": "KICK", "scope": "external" }],
                  "listens": [{ "event": "PINGED", "triggers": "PINGED", "source": { "kind": "trait", "trait": "Pinger" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "done" }],
                      "transitions": [
                          { "from": "idle", "to": "waiting", "event": "GO", "effects": [["emit", "KICK"]] },
                          { "from": "waiting", "to": "done", "event": "PINGED" }] } },
                { "name": "Pinger", "linkedEntity": "Item",
                  "emits": [{ "event": "PINGED", "scope": "external" }],
                  "listens": [{ "event": "KICK", "triggers": "ARM", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                      "events": [{ "key": "ARM", "name": "ARM", "input": true }],
                      "transitions": [
                          { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] },
                          { "from": "armed", "to": "idle", "event": "DUE", "effects": [["emit", "PINGED"]] }] },
                  "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["emit", "DUE"]] }] }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] },
                      { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Pinger" }] }]
        }]
    }))
    .unwrap()
}

#[test]
fn q2_a_deadline_fires_as_the_program_whoever_armed_it() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let now = Arc::clone(&clock);
    let kernel = crate::support::TestKernel::server()
        .config({ let mut c = KernelConfig::new(crate::support::SCHEDULER); c.clock = Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)); c })
        .register(boot_timer_schema());
    crate::support::door::run(&kernel.host_turn(Some("ana")), "Desk", None, "GO", Value::Null).unwrap();
    clock.store(1_800_000_000_500, Ordering::SeqCst);
    let (sent, result) = kernel.fire_due_tick("Pinger", "fire", None);
    assert_eq!(sent, DueTickSent::Sent);
    result.expect("a sent tick is answered").expect("the tick ran");
    assert_eq!(kernel.program_turn().snapshot_trait("Pinger", None).state, "idle", "the deadline fired");
    assert_eq!(kernel.host_turn(Some("ana")).snapshot_trait("Desk", None).state, "waiting", "the kernel remembered no viewer for it");
}

#[test]
fn control_the_program_sessions_instance_is_not_the_one_that_hears_it() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(stage_in(&server, None), "", "the program session holds no instance of a page trait, so none heard it (EXEC-ENDPOINT-3)");
}

#[test]
fn control_a_session_that_never_mounted_the_trait_hears_nothing() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(stage_in(&server, Some("other")), "", "a session that never mounted the trait holds no instance, so none heard it (EXEC-ENDPOINT-3)");
}

/// Run the mailed beats, publish what the kernel holds, and count each client's frames that carry `ACTED`.
fn acted_frames(server: &EmbeddedServer, clients: [&str; 2]) -> [usize; 2] {
    let streams = clients.map(|client| server.open_live_stream(client, None).expect("the client opens its stream"));
    while server.next().is_some() {}
    for item in server.wake(10).relayed {
        server.live_release(&serde_json::to_string(&item).expect("an item serializes")).expect("the item is released");
    }
    streams.map(|stream| {
        std::iter::from_fn(|| Some(server.live_stream_next(stream).expect("the stream reads")).filter(|frame| frame != "null"))
            .filter(|frame| frame.contains("ACTED"))
            .count()
    })
}

// A session's beat is a due tick of that session: its outcome is published to it (EXEC-DIST-9).
#[test]
fn a_session_ticks_emit_reaches_that_sessions_client() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    fire(&server);
    assert_eq!(acted_frames(&server, ["tab-1", "tab-2"]), [1, 1], "each session hears its own beat and not the other's");
}

#[test]
fn control_a_program_wide_ticks_emit_reaches_its_listener() {
    let server = EmbeddedServer::new(program_wide_schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "View", vec!["Stage".to_string()]);
    server.mount_client("tab-2", "Source", Vec::new());
    server.drive_due(0);
    assert_eq!(server.kernel().send_due_tick("Ticker", "beat"), DueTickSent::Sent);
    assert_eq!(acted_frames(&server, ["tab-1", "tab-2"]), [1, 0]);
}

/// [`schema`] with `Ticker` on a deadline tick each session arms for its own row.
fn deadline_schema() -> OrbitalSchema {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["entity"]["fields"] = json!([{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }]);
    let ticker = &mut program["orbitals"][0]["traits"][0];
    ticker["stateMachine"] = json!({
        "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
        "events": [{ "key": "ARM", "name": "ARM" }, { "key": "PULSED", "name": "PULSED" }],
        "transitions": [
            { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 0, "ms"]]] },
            { "from": "armed", "to": "idle", "event": "PULSED", "effects": [["emit", "ACTED", {}]] }
        ]
    });
    ticker["ticks"] = json!([{ "name": "fire", "at": "@entity.dueAt", "appliesTo": ["armed"], "effects": [["emit", "PULSED", {}]] }]);
    from_json_value(&program).unwrap()
}

#[test]
fn a_session_armed_deadline_row_ticks_emit_reaches_that_sessions_client() {
    let server = EmbeddedServer::new(deadline_schema(), crate::support::SCHEDULER).unwrap();
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    server.mount_client("tab-2", "Source", vec!["Ticker".to_string()]);
    crate::support::door::run(&server.kernel().host_turn(Some("tab-1")), "Ticker", None, "ARM", Value::Null).unwrap();
    let (sent, result) = server.kernel().fire_due_tick("Ticker", "fire", None);
    assert_eq!(sent, DueTickSent::Sent);
    result.expect("a sent tick is answered").expect("the tick ran");
    assert_eq!(acted_frames(&server, ["tab-1", "tab-2"]), [1, 0]);
}

/// The background beat of `Ticker` on the route page "/", with its `stepOwner` stated or not.
fn owned_job(step_owner: Option<&str>) -> EmbeddedServer {
    let mut program = serde_json::to_value(schema()).unwrap();
    let ticker = &mut program["orbitals"][0]["traits"][0];
    ticker["ticks"][0]["runsInBackground"] = json!(true);
    if let Some(owner) = step_owner {
        ticker["config"] = json!({ "stepOwner": { "type": "string", "values": ["viewer", "program", "row"], "default": owner } });
    }
    EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap()
}

/// How often the beat ran by its own clock, over two intervals, driven only at the instants the kernel names.
fn beats_unattended(server: &EmbeddedServer) -> usize {
    server.drive_due(0);
    let mut beats = 0;
    for now in [10, 20] {
        if server.kernel().next_wake_in_ms(now - 10).is_none() {
            continue;
        }
        for request in server.drive_due(now).requests.remove("Source").into_iter().flatten() {
            let ServerProgress::Done(response) = server.start("Source", request).unwrap() else { panic!("the fixture asks the host for nothing") };
            beats += response.emitted_events.iter().filter(|emitted| emitted.event == "PULSED").count();
        }
    }
    beats
}

// EXEC-OWNER-1: the stated owner wins over the page, so the job runs from the program's start with no client ever there.
#[test]
fn a_background_job_that_states_the_program_as_its_owner_runs_with_no_client_ever_there() {
    assert_eq!(beats_unattended(&owned_job(Some("program"))), 2, "one beat per interval");
}

#[test]
fn control_the_same_job_with_no_stated_owner_waits_for_a_viewer() {
    assert_eq!(beats_unattended(&owned_job(None)), 0);
}

#[test]
fn a_program_owned_job_still_beats_once_while_and_after_a_client_had_its_page_open() {
    let server = owned_job(Some("program"));
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    let stream = server.open_live_stream("tab-1", None).expect("the client opens its stream");
    assert_eq!(beats_unattended(&server), 2, "one instance, not one per viewer");
    assert!(server.close_live_stream(stream));
    let request = server.drive_due(30).requests.remove("Source").and_then(|mut ticks| ticks.pop()).expect("the beat after the client left");
    assert!(matches!(server.start("Source", request).unwrap(), ServerProgress::Done(_)));
}

/// Whether one sent beat of `server`'s `Ticker` was a message of the program's process.
fn beat_went_through_the_program(server: &EmbeddedServer) -> bool {
    server.mount_client("tab-1", "Source", vec!["Ticker".to_string()]);
    let schedule = Schedule::new();
    server.kernel().follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let (sent, result) = server.kernel().fire_due_tick("Ticker", "beat", None);
    assert_eq!(sent, DueTickSent::Sent);
    result.expect("a sent tick is answered").expect("the tick ran");
    server.kernel().recorded_schedule().iter().any(|entry| entry.message() == RecordedMessage::DueTick)
}

// EXEC-TICK-10: a session's beat is mailed to that session; the program's process is not between them.
#[test]
fn a_session_traits_beat_is_no_message_of_the_program() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    assert!(!beat_went_through_the_program(&server));
    server.kernel().settle_host_work();
    assert_eq!(stage_in(&server, Some("tab-1")), "seen");
}

#[test]
fn control_a_program_wide_beat_is_a_message_of_the_program() {
    let server = EmbeddedServer::new(program_wide_schema(), crate::support::SCHEDULER).unwrap();
    assert!(beat_went_through_the_program(&server));
}
