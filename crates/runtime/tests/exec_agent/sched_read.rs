// EXEC-METAL-8 (P-092 Phase 7): the `sched/` family. `sched/slots`, `sched/queues`, `sched/recorded` and `sched/units` read
// the scheduler the kernel runs on; `sched/submit` runs a typed command list through the scheduler's own functions.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::{RecordedEntry, RecordedMessage, Schedule};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::{json, Value as Json};
use std::sync::Arc;

fn sched_program(grants: Json) -> OrbitalSchema {
    let sm = |transitions: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
    let read = |event: &str, op: &str| json!({ "from": "idle", "to": "idle", "event": event, "effects": [["set", "@entity.got", [op]]] });
    from_json_value(&json!({ "name": "sched-read", "typeContractVersion": 1, "osGrants": grants, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Cart",
              "stateMachine": sm(json!([{ "from": "idle", "to": "idle", "event": "NOTE", "effects": [["set", "@entity.noted", true]] }])) },
            { "name": "Desk", "linkedEntity": "Cart",
              "stateMachine": sm(json!([
                  read("SLOTS", "sched/slots"),
                  read("QUEUES", "sched/queues"),
                  read("RECORDED", "sched/recorded"),
                  read("UNITS", "sched/units"),
                  { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["sched/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "idle", "event": "PSUBMIT", "effects": [["proc/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "idle", "event": "POST_TAKE", "effects": [
                      ["proc/submit", [{ "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]],
                      ["sched/submit", [{ "take": { "queue": "here", "process": "Line#r9" } }], { "emit": { "success": "ANSWER", "failure": "ANSWER" } }],
                      ["set", "@entity.queues", ["sched/queues"]]] },
                  { "from": "idle", "to": "idle", "event": "POST_STEAL", "effects": [
                      ["proc/submit", [{ "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]],
                      ["sched/submit", [{ "steal": { "from": "here", "to": "slot:9999", "process": "Line#r9" } }], { "emit": { "success": "ANSWER", "failure": "ANSWER" } }],
                      ["set", "@entity.queues", ["sched/queues"]]] },
                  { "from": "idle", "to": "idle", "event": "ANSWER", "effects": [["set", "@entity.answer", "@payload"]] },
                  { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }])) },
            { "name": "Line", "linkedEntity": "Cart",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": sm(json!([{ "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.me", true]] }])) }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn sched_kernel(grants: Json) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(sched_program(grants)).expect("the program registers");
    kernel.serve_here();
    kernel
}

fn read_granted() -> Json {
    json!({ "sched": [{ "target": "introspect", "kinds": ["read"] }] })
}

fn all_granted() -> Json {
    json!({ "sched": [
        { "target": "introspect", "kinds": ["read"] },
        { "target": "queue", "kinds": ["push", "take", "run", "steal", "park", "unpark"] }],
        "proc": [
        { "target": "lifecycle", "kinds": ["create", "drop"] },
        { "target": "mailbox", "kinds": ["post", "take", "hold", "release", "monitor"] }] })
}

fn held(kernel: &RuntimeKernel) -> Json {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Desk", None).entity).unwrap()["got"].clone()
}

fn read(kernel: &RuntimeKernel, event: &str) -> Json {
    crate::support::door::run(&kernel.program_turn(), "Desk", None, event, Value::Null).expect("the read runs");
    held(kernel)
}

fn submit(kernel: &RuntimeKernel, cmds: Json) -> Json {
    crate::support::door::run(&kernel.program_turn(), "Desk", None, "SUBMIT", from_json_value::<Value>(&json!({ "cmds": cmds })).unwrap()).expect("the submit runs");
    held(kernel)
}

fn psubmit(kernel: &RuntimeKernel, cmds: Json) -> Json {
    crate::support::door::run(&kernel.program_turn(), "Desk", None, "PSUBMIT", from_json_value::<Value>(&json!({ "cmds": cmds })).unwrap()).expect("the submit runs");
    held(kernel)
}

/// Run what is runnable now; a turn parked on an ask is not waited for.
fn settle(kernel: &RuntimeKernel) {
    kernel.settle_host_work();
}

/// Wait until the row has run the mail ahead of this: its mailbox is in order, and admits nothing while a turn of it
/// waits on an ask, so a later dispatch's own reply comes after.
fn row_ran(kernel: &RuntimeKernel) {
    let _ = crate::support::door::run(&kernel.program_turn(), "Line", Some("r9"), "SETTLED", Value::Null);
}

fn posted(kernel: &RuntimeKernel) {
    psubmit(kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }, { "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]));
}

fn line_ran(kernel: &RuntimeKernel) -> Json {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Line", Some("r9")).entity).unwrap()["me"].clone()
}

fn created(kernel: &RuntimeKernel) {
    psubmit(kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
}

fn step(kernel: &RuntimeKernel, event: &str) -> (Json, Vec<String>) {
    crate::support::door::run(&kernel.program_turn(), "Desk", None, event, Value::Null).expect("the step runs");
    let entity = serde_json::to_value(&kernel.program_turn().snapshot_trait("Desk", None).entity).unwrap();
    let entries = entity["queues"][0]["entries"].as_array().unwrap_or_else(|| panic!("the here queue: {entity}")).iter().map(|entry| entry["process"].as_str().unwrap().to_string()).collect();
    (entity["answer"].clone(), entries)
}

fn answers(got: &Json) -> Vec<Json> {
    got["value"]["answers"].as_array().unwrap_or_else(|| panic!("a submit answered: {got}")).clone()
}

fn failure_kind(got: &Json, at: usize) -> Json {
    answers(got)[at]["failure"]["kind"].clone()
}

#[test]
fn sched_units_answers_the_units_a_turn_runs() {
    let units = read(&sched_kernel(read_granted()), "UNITS");
    assert_eq!(units["perTurn"], 64, "UNITS_PER_TURN (EXEC-CONC-9): {units}");
    assert!(units["left"].is_null() || units["left"].as_u64().is_some_and(|left| left <= 64), "left is a count within the turn's budget, or none when no turn is armed: {units}");
}

#[test]
fn sched_slots_lists_each_slot_from_zero_with_its_queue_length() {
    let slots = read(&sched_kernel(read_granted()), "SLOTS");
    let slots = slots.as_array().unwrap_or_else(|| panic!("a list: {slots}"));
    for (at, slot) in slots.iter().enumerate() {
        assert_eq!(slot["slot"], at, "slots are numbered from zero in order: {slot}");
        assert!(slot["queued"].is_number() && slot["sleeping"].is_boolean(), "{slot}");
    }
}

#[test]
fn sched_queues_lists_the_here_queue_first_then_each_slot_in_pick_order() {
    let queues = read(&sched_kernel(read_granted()), "QUEUES");
    let queues = queues.as_array().unwrap_or_else(|| panic!("a list: {queues}"));
    assert_eq!(queues[0]["queue"], "here", "a kernel every host serves has its calling-thread queue: {queues:?}");
    for (at, queue) in queues.iter().skip(1).enumerate() {
        assert_eq!(queue["queue"], format!("slot:{at}"), "{queue}");
    }
    for queue in queues {
        let keys: Vec<(u64, u64)> = queue["entries"].as_array().unwrap_or_else(|| panic!("entries: {queue}")).iter().map(|entry| (entry["rank"].as_u64().unwrap(), entry["arrival"].as_u64().unwrap())).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "the lowest rank first, then the earliest arrival: {queue}");
    }
}

#[test]
fn control_sched_reads_without_the_grant_are_denied() {
    let kernel = sched_kernel(json!({ "kernel": [{ "target": "introspect", "kinds": ["read"] }] }));
    for (event, op) in [("SLOTS", "sched/slots"), ("QUEUES", "sched/queues"), ("RECORDED", "sched/recorded"), ("UNITS", "sched/units")] {
        let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, event, Value::Null).unwrap();
        let failure = format!("{:?}", outcomes.iter().find_map(|(_, hop)| hop.failure.clone()));
        assert!(failure.contains(&format!("{op}: denied")), "{failure}");
    }
}

fn followed(kernel: &Arc<RuntimeKernel>) -> Arc<Schedule> {
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    schedule
}

#[test]
fn sched_recorded_reads_the_followed_schedule_and_feeds_back_in_the_same_order() {
    let kernel = sched_kernel(read_granted());
    followed(&kernel);
    read(&kernel, "UNITS");
    let seen = read(&kernel, "RECORDED");
    let seen = seen.as_array().unwrap_or_else(|| panic!("a list: {seen}")).clone();
    assert!(!seen.is_empty(), "the first dispatch's message was recorded when its turn ended");
    let entries: Vec<RecordedEntry> = seen.iter().map(|record| RecordedEntry::read(&from_json_value::<Value>(record).unwrap()).unwrap_or_else(|why| panic!("{why}: {record}"))).collect();
    assert_eq!(serde_json::to_value(&entries).unwrap(), Json::Array(seen.clone()), "read, then fed back, is the same record");
    let native = serde_json::to_value(kernel.recorded_schedule()).unwrap();
    assert_eq!(native.as_array().unwrap()[..seen.len()], seen[..], "the read is the native schedule's own order");
    let allowed = Schedule::new().allow_recorded("program", &entries);
    assert_eq!(allowed.len(), entries.len(), "one point allowed per recorded message, in order");
    assert!(allowed.iter().all(|point| point.starts_with("program:")), "{allowed:?}");
}

type Begun = std::sync::mpsc::Receiver<Result<(), String>>;

fn note_as(kernel: &Arc<RuntimeKernel>, session: &str) -> Begun {
    use orbital_core_runtime::kernel::viewer_dispatch::{event_start, ViewerDispatch};
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, session) = (Arc::clone(kernel), session.to_string());
    std::thread::spawn(move || {
        let start = event_start("View".into(), None, "NOTE".into(), Value::Null, None, None, None);
        let sent = kernel.host_turn(Some(session.as_str())).send_viewer_dispatch(ViewerDispatch::new(Some(session.clone()), None, start));
        let _ = tx.send(match sent {
            Ok(reply) => reply.wait().map(|_| ()).map_err(|e| e.to_string()),
            Err(_) => Err("answered back to run in place".to_string()),
        });
    });
    rx
}

/// Each session's NOTE dispatched in `arrival` order: one at a time, each ended before the next begins, or all begun at
/// once (a followed recording holds the ones that are not next).
fn arrive(kernel: &Arc<RuntimeKernel>, arrival: &[&str], together: bool) {
    let end = |session: &str, begun: Begun| {
        begun.recv_timeout(std::time::Duration::from_secs(30)).unwrap_or_else(|_| panic!("{session}'s dispatch did not end")).unwrap_or_else(|e| panic!("{session}'s dispatch failed: {e}"));
    };
    if together {
        let all: Vec<_> = arrival.iter().map(|session| (*session, note_as(kernel, session))).collect();
        all.into_iter().for_each(|(session, begun)| end(session, begun));
    } else {
        arrival.iter().for_each(|session| end(session, note_as(kernel, session)));
    }
}

fn session_order(entries: &[RecordedEntry]) -> Vec<(String, RecordedMessage, Option<String>, Option<String>)> {
    entries.iter().filter(|e| e.process.starts_with("session")).map(|e| (e.process.clone(), e.message(), e.trait_name().map(str::to_string), e.event().map(str::to_string))).collect()
}

fn noted(kernel: &Arc<RuntimeKernel>, session: &str) -> Json {
    serde_json::to_value(&kernel.host_turn(Some(session)).snapshot_trait("View", None).entity).unwrap()["noted"].clone()
}

/// `arrival`'s dispatches under a one-slot picker that runs free, then `sched/recorded` read as data: the entries, the
/// kernel, and the order its sessions' messages ran in.
fn recorded_by_operator(arrival: &[&str]) -> (Arc<RuntimeKernel>, Vec<RecordedEntry>) {
    let kernel = sched_kernel(read_granted());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    kernel.follow_schedule(schedule, "program");
    arrive(&kernel, arrival, false);
    let seen = read(&kernel, "RECORDED");
    let entries = seen.as_array().unwrap_or_else(|| panic!("a list: {seen}")).iter().map(|record| RecordedEntry::read(&from_json_value::<Value>(record).unwrap()).unwrap_or_else(|why| panic!("{why}: {record}"))).collect();
    (kernel, entries)
}

/// Kernel B: the same program following the entries `sched/recorded` gave, the dispatches arriving in `arrival` order.
fn replayed_by_following(entries: &[RecordedEntry], arrival: &[&str]) -> (Arc<RuntimeKernel>, Vec<RecordedEntry>) {
    let kernel = sched_kernel(read_granted());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    let allowed = schedule.allow_recorded("program", entries);
    assert_eq!(allowed.len(), entries.len());
    arrive(&kernel, arrival, true);
    let ran = schedule.recorded();
    (kernel, ran)
}

// G-CROSS-993: the order of two sessions' messages, read as `sched/recorded` data and followed by a second kernel, is the
// order the second kernel runs them in, whichever order its dispatches arrive in.
#[test]
fn sched_recorded_two_interleaved_sessions_replay_in_the_recorded_order() {
    let (a, entries) = recorded_by_operator(&["s1", "s2", "s1", "s2"]);
    let first = session_order(&entries);
    assert_eq!(first.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["session-trait:View@s1", "session-trait:View@s2", "session-trait:View@s1", "session-trait:View@s2"], "{entries:?}");
    let (b, ran) = replayed_by_following(&entries, &["s2", "s1", "s2", "s1"]);
    assert_eq!(session_order(&ran), first, "the followed kernel ran its sessions' messages in another order than the recorded one");
    for session in ["s1", "s2"] {
        assert_eq!(noted(&b, session), noted(&a, session), "{session}'s final state");
    }
}

#[test]
fn control_sched_recorded_single_process_order_is_its_own_arrival_order() {
    let (a, entries) = recorded_by_operator(&["s1", "s1"]);
    let first = session_order(&entries);
    assert_eq!(first.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["session-trait:View@s1", "session-trait:View@s1"], "{entries:?}");
    let (b, ran) = replayed_by_following(&entries, &["s1", "s1"]);
    assert_eq!(session_order(&ran), first);
    assert_eq!(noted(&b, "s1"), noted(&a, "s1"));
}

// Control: with no recording followed, a free picking schedule keeps the pick rule: arrival order across sessions.
#[test]
fn control_sched_recorded_unfollowed_picker_keeps_arrival_order() {
    let kernel = sched_kernel(read_granted());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    arrive(&kernel, &["s2", "s1", "s2"], false);
    let order: Vec<_> = session_order(&schedule.recorded()).into_iter().map(|e| e.0).collect();
    assert_eq!(order, ["session-trait:View@s2", "session-trait:View@s1", "session-trait:View@s2"]);
}

#[test]
fn control_sched_recorded_is_empty_while_no_schedule_is_followed_and_a_bad_record_is_refused() {
    assert_eq!(read(&sched_kernel(read_granted()), "RECORDED"), json!([]));
    for bad in [json!({ "process": "program" }), json!({ "process": "program", "message": "nope" }), json!({ "process": "program", "message": "dispatch", "extra": 1 }), json!({ "process": "program", "message": "dispatch", "units": -1 })] {
        assert!(RecordedEntry::read(&from_json_value::<Value>(&bad).unwrap()).is_err(), "{bad}");
    }
    let good = json!({ "process": "Line#r1", "message": "deliver", "trait": "Line", "event": "WORK", "units": 2, "parked": false });
    let entry = RecordedEntry::read(&from_json_value::<Value>(&good).unwrap()).unwrap();
    assert_eq!(serde_json::to_value(&entry).unwrap(), good, "control: a good record reads back as itself");
}

#[test]
fn sched_submit_push_answers_whether_it_woke_a_mailbox() {
    let got = submit(&sched_kernel(all_granted()), json!([{ "push": { "id": "program" } }]));
    assert_eq!((got["value"]["failed"].clone(), answers(&got)[0].clone()), (Json::Null, json!({ "pushed": false })), "the program holds no mail to wake: {got}");
}

#[test]
fn control_sched_submit_push_of_a_process_nobody_holds_is_refused_as_not_found() {
    let got = submit(&sched_kernel(all_granted()), json!([{ "push": { "id": "Line#nobody" } }]));
    assert_eq!((got["value"]["failed"].clone(), failure_kind(&got, 0)), (json!(0), json!("not-found")), "{got}");
}

fn take() -> Json {
    json!({ "take": { "queue": "here", "process": "Line#r9" } })
}

fn run() -> Json {
    json!({ "run": { "process": "Line#r9" } })
}

#[test]
fn sched_submit_take_removes_the_runnable_and_it_does_not_run_until_run() {
    let kernel = sched_kernel(all_granted());
    created(&kernel);
    let (got, queued) = step(&kernel, "POST_TAKE");
    assert_eq!((got["value"]["failed"].clone(), answers(&got)[0]["process"].clone()), (Json::Null, json!("Line#r9")), "{got}");
    assert!(answers(&got)[0]["rank"].is_number() && answers(&got)[0]["arrival"].is_number(), "{got}");
    assert_eq!(queued, Vec::<String>::new(), "the taken runnable left the queue");
    settle(&kernel);
    assert_eq!(line_ran(&kernel), Json::Null, "a taken runnable does not run by the pick rule");
    let ran = submit(&kernel, json!([run()]));
    assert_eq!(answers(&ran)[0], json!({ "process": "Line#r9", "more": false }), "{ran}");
    row_ran(&kernel);
    assert_eq!(line_ran(&kernel), json!(true), "run executed the trait's transition");
}

#[test]
fn control_sched_submit_without_a_take_the_runnable_runs_by_the_pick_rule() {
    let kernel = sched_kernel(all_granted());
    posted(&kernel);
    row_ran(&kernel);
    assert_eq!(line_ran(&kernel), json!(true));
}

#[test]
fn control_sched_submit_take_or_run_of_an_absent_process_is_not_found() {
    let kernel = sched_kernel(all_granted());
    let got = submit(&kernel, json!([take()]));
    assert_eq!((got["value"]["failed"].clone(), failure_kind(&got, 0)), (json!(0), json!("not-found")), "{got}");
    let got = submit(&kernel, json!([run()]));
    assert_eq!((got["value"]["failed"].clone(), failure_kind(&got, 0)), (json!(0), json!("not-found")), "{got}");
    let got = submit(&kernel, json!([{ "take": { "queue": "slot:9999", "process": "Line#r9" } }]));
    assert_eq!(failure_kind(&got, 0), "not-found", "no such queue: {got}");
}

#[test]
fn sched_submit_steal_to_a_queue_that_does_not_exist_loses_nothing() {
    let kernel = sched_kernel(all_granted());
    created(&kernel);
    let (got, queued) = step(&kernel, "POST_STEAL");
    assert_eq!(failure_kind(&got, 0), "not-found", "{got}");
    assert_eq!(queued, vec!["Line#r9".to_string()], "the runnable stayed where it was");
    let same = submit(&kernel, json!([{ "steal": { "from": "here", "to": "here", "process": "Line#r9" } }]));
    assert_eq!(failure_kind(&same, 0), "invalid", "{same}");
}

#[test]
fn sched_submit_park_blocks_the_process_and_unpark_lets_its_turn_run() {
    let kernel = sched_kernel(all_granted());
    psubmit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let parked = submit(&kernel, json!([{ "park": { "process": "Line#r9" } }]));
    assert_eq!(parked["value"]["failed"], Json::Null, "{parked}");
    psubmit(&kernel, json!([{ "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]));
    settle(&kernel);
    assert_eq!(line_ran(&kernel), Json::Null, "a parked process runs none of its mail");
    let freed = submit(&kernel, json!([{ "unpark": { "process": "Line#r9" } }]));
    assert_eq!(freed["value"]["failed"], Json::Null, "{freed}");
    row_ran(&kernel);
    assert_eq!(line_ran(&kernel), json!(true), "the unparked process ran its mail");
}

#[test]
fn sched_submit_a_failed_list_gives_back_the_holds_its_parks_took() {
    let kernel = sched_kernel(all_granted());
    created(&kernel);
    let got = submit(&kernel, json!([{ "park": { "process": "Line#r9" } }, { "push": { "id": "Line#nobody" } }]));
    assert_eq!(got["value"]["failed"], 1, "{got}");
    psubmit(&kernel, json!([{ "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]));
    row_ran(&kernel);
    assert_eq!(line_ran(&kernel), json!(true), "the failed list's park was given back, so the mail ran");
}

#[test]
fn control_sched_submit_a_successful_park_list_keeps_the_hold() {
    let kernel = sched_kernel(all_granted());
    created(&kernel);
    let got = submit(&kernel, json!([{ "park": { "process": "Line#r9" } }]));
    assert_eq!(got["value"]["failed"], Json::Null, "{got}");
    psubmit(&kernel, json!([{ "post": { "id": "Line#r9", "message": { "event": "WORK" } } }]));
    settle(&kernel);
    assert_eq!(line_ran(&kernel), Json::Null, "a successful list keeps its park");
}

#[test]
fn control_sched_submit_unpark_without_a_park_is_refused() {
    let kernel = sched_kernel(all_granted());
    psubmit(&kernel, json!([{ "create": { "kind": "row", "key": "Line#r9" } }]));
    let got = submit(&kernel, json!([{ "unpark": { "process": "Line#r9" } }]));
    assert_eq!((got["value"]["failed"].clone(), failure_kind(&got, 0)), (json!(0), json!("invalid")), "{got}");
}

#[test]
fn control_sched_submit_a_command_without_its_grant_is_denied() {
    let kernel = sched_kernel(json!({ "sched": [{ "target": "queue", "kinds": ["push", "take"] }] }));
    let got = submit(&kernel, json!([run()]));
    assert_eq!((got["value"]["failed"].clone(), failure_kind(&got, 0)), (json!(0), json!("denied")), "run is its own kind: {got}");
    let allowed = submit(&kernel, json!([{ "push": { "id": "program" } }]));
    assert_eq!(allowed["value"]["failed"], Json::Null, "control: the kind it holds runs: {allowed}");
    let introspect_only = sched_kernel(read_granted());
    let got = submit(&introspect_only, json!([{ "push": { "id": "program" } }]));
    assert_eq!(failure_kind(&got, 0), "denied", "read does not grant a queue act: {got}");
}

#[test]
fn sched_submit_n_commands_in_one_list_equal_n_single_submits() {
    let commands = vec![json!({ "push": { "id": "program" } }), json!({ "push": { "id": "program" } }), take()];
    let listed = sched_kernel(all_granted());
    let together = submit(&listed, Json::Array(commands.clone()));
    let singles = sched_kernel(all_granted());
    let apart: Vec<Json> = commands.iter().map(|command| answers(&submit(&singles, json!([command])))[0].clone()).collect();
    assert_eq!(answers(&together)[0..2], apart[0..2], "one answer per command, the same as when each went alone");
    assert_eq!(answers(&together)[2]["failure"]["kind"], apart[2]["failure"]["kind"], "{together}");
}

#[test]
fn sched_submit_a_failing_middle_command_stops_the_list_and_later_commands_do_not_run() {
    let kernel = sched_kernel(all_granted());
    let got = submit(&kernel, json!([
        { "push": { "id": "program" } },
        { "push": { "id": "Line#nobody" } },
        { "push": { "id": "program" } }]));
    assert_eq!(got["value"]["failed"], 1, "{got}");
    let all = answers(&got);
    assert_eq!((all[0].clone(), all[1]["failure"]["kind"].clone(), all[2].clone()), (json!({ "pushed": false }), json!("not-found"), json!("skipped")), "{got}");
}
