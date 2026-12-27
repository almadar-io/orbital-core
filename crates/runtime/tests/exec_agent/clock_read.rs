// EXEC-METAL-9 (P-092 Phase 8): the `clock/` family. `clock/next` and `clock/table` read the kernel's one clock; `clock/submit`
// arms an event on the same deadline table the declared deadline ticks use (EXEC-TICK-9) and cancels it, with no timer of its own.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use crate::support::door;
use orbital_core_runtime::tick_clock::Calendar;
use serde_json::{json, Value as Json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const START: u64 = 1_000_000;

fn clock_program(grants: Json) -> OrbitalSchema {
    let sm = |transitions: Json| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions });
    let read = |event: &str, op: &str| json!({ "from": "idle", "to": "idle", "event": event, "effects": [["set", "@entity.got", [op]]] });
    from_json_value(&json!({ "name": "clock-read", "typeContractVersion": 1, "osGrants": grants, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "hits", "type": "number", "default": 0 }] },
        "traits": [
            { "name": "View", "linkedEntity": "Cart",
              "stateMachine": sm(json!([
                  { "from": "idle", "to": "idle", "event": "NOTE", "effects": [["set", "@entity.noted", true]] },
                  { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["clock/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }])) },
            { "name": "Desk", "linkedEntity": "Cart",
              "stateMachine": sm(json!([
                  read("NEXT", "clock/next"),
                  read("TABLE", "clock/table"),
                  { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["clock/submit", "@payload.cmds", { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "idle", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "idle", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }])) },
            { "name": "Sink", "linkedEntity": "Cart",
              "stateMachine": sm(json!([{ "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.hits", ["+", "@entity.hits", 1]]] }])) },
            { "name": "Beat", "linkedEntity": "Cart",
              "stateMachine": sm(json!([])),
              "ticks": [{ "name": "pulse", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }] }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Sink" }, { "ref": "Beat" }] }] }] }))
    .unwrap()
}

fn clock_kernel(grants: Json) -> (Arc<RuntimeKernel>, Arc<AtomicU64>) {
    clock_kernel_over(grants, Arc::new(InMemoryEntityCache::new()))
}

fn clock_kernel_over(grants: Json, cache: Arc<InMemoryEntityCache>) -> (Arc<RuntimeKernel>, Arc<AtomicU64>) {
    let now = Arc::new(AtomicU64::new(START));
    let seen = Arc::clone(&now);
    let mut config = KernelConfig::new(crate::support::SCHEDULER);
    config.clock = Some(Arc::new(move || seen.load(Ordering::SeqCst) as f64));
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, config);
    kernel.register_schema(clock_program(grants)).expect("the program registers");
    kernel.serve_here();
    (kernel, now)
}

fn read_granted() -> Json {
    json!({ "clock": [{ "target": "introspect", "kinds": ["read"] }] })
}

fn all_granted() -> Json {
    json!({ "clock": [{ "target": "introspect", "kinds": ["read"] }, { "target": "deadline", "kinds": ["arm", "cancel", "take"] }] })
}

fn held(kernel: &RuntimeKernel) -> Json {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Desk", None).entity).unwrap()["got"].clone()
}

fn read(kernel: &RuntimeKernel, event: &str) -> Json {
    door::run(&kernel.program_turn(), "Desk", None, event, Value::Null).expect("the read runs");
    held(kernel)
}

fn submit(kernel: &RuntimeKernel, cmds: Json) -> Json {
    door::run(&kernel.program_turn(), "Desk", None, "SUBMIT", from_json_value::<Value>(&json!({ "cmds": cmds })).unwrap()).expect("the submit runs");
    held(kernel)
}

fn answers(got: &Json) -> Vec<Json> {
    got["value"]["answers"].as_array().unwrap_or_else(|| panic!("a submit answered: {got}")).clone()
}

fn failure_kind(got: &Json, at: usize) -> Json {
    answers(got)[at]["failure"]["kind"].clone()
}

fn arm(key: &str, at: u64) -> Json {
    json!({ "arm": { "key": key, "at": at, "trait": "Sink", "event": "WORK" } })
}

fn keys(table: &Json) -> Vec<String> {
    table.as_array().unwrap_or_else(|| panic!("a list: {table}")).iter().map(|row| row["key"].as_str().unwrap().to_string()).collect()
}

fn noon() -> Calendar {
    Calendar::at(43_200_000)
}

fn hits(kernel: &RuntimeKernel) -> Json {
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Sink", None).entity).unwrap()["hits"].clone()
}

#[test]
fn clock_table_lists_the_declared_interval_tick() {
    let (kernel, _) = clock_kernel(read_granted());
    let table = read(&kernel, "TABLE");
    let rows = table.as_array().unwrap_or_else(|| panic!("a list: {table}"));
    let beat = rows.iter().find(|row| row["key"] == "Beat.pulse").unwrap_or_else(|| panic!("the interval tick is a row: {table}"));
    assert_eq!((beat["trait"].clone(), beat["kind"].clone()), (json!("Beat"), json!("interval")));
    assert!(beat["at"].as_u64().is_some_and(|at| at >= START), "{beat}");
    assert_eq!(read(&kernel, "NEXT")["key"], "Beat.pulse", "with nothing else armed the next wake is the tick's");
}

#[test]
fn clock_table_rows_name_the_tick_and_its_rows() {
    let cache = Arc::new(InMemoryEntityCache::new());
    for id in ["a", "b"] {
        cache.create("Cart", &from_json_value::<Value>(&json!({ "id": id, "hits": 0 })).unwrap()).expect("a row");
    }
    let (kernel, _) = clock_kernel_over(read_granted(), cache);
    let table = read(&kernel, "TABLE");
    let beat = table.as_array().unwrap().iter().find(|row| row["key"] == "Beat.pulse").unwrap_or_else(|| panic!("{table}"));
    assert_eq!(beat["tick"], "pulse");
    assert_eq!(beat["rows"], json!(["a", "b"]), "{beat}");
}

#[test]
fn control_clock_table_an_unkeyed_tick_reports_no_rows() {
    let (kernel, _) = clock_kernel(read_granted());
    let table = read(&kernel, "TABLE");
    let beat = table.as_array().unwrap().iter().find(|row| row["key"] == "Beat.pulse").unwrap_or_else(|| panic!("{table}"));
    assert_eq!((beat["tick"].clone(), beat["rows"].clone()), (json!("pulse"), json!([])), "{beat}");
}

#[test]
fn clock_arm_adds_a_row_and_next_moves_to_it() {
    let (kernel, _) = clock_kernel(all_granted());
    let armed = submit(&kernel, json!([arm("nudge", START + 100)]));
    assert_eq!(armed["value"]["failed"], Json::Null, "{armed}");
    let table = read(&kernel, "TABLE");
    assert!(keys(&table).contains(&"nudge".to_string()), "{table}");
    let row = table.as_array().unwrap().iter().find(|row| row["key"] == "nudge").unwrap();
    assert_eq!((row["at"].clone(), row["trait"].clone(), row["kind"].clone()), (json!(START + 100), json!("Sink"), json!("deadline")));
    let next = read(&kernel, "NEXT");
    let earliest = table.as_array().unwrap().iter().min_by_key(|row| row["at"].as_u64().unwrap_or(u64::MAX)).unwrap();
    assert_eq!((next["at"].clone(), next["key"].clone()), (earliest["at"].clone(), earliest["key"].clone()), "the host is told the earliest instant of the one table, armed rows included: {next}");
}

#[test]
fn clock_cancel_removes_the_row_and_next_moves_on() {
    let (kernel, _) = clock_kernel(all_granted());
    submit(&kernel, json!([arm("nudge", START + 100)]));
    let cancelled = submit(&kernel, json!([{ "cancel": { "key": "nudge" } }]));
    assert_eq!(cancelled["value"]["failed"], Json::Null, "{cancelled}");
    assert!(!keys(&read(&kernel, "TABLE")).contains(&"nudge".to_string()));
    assert_eq!(read(&kernel, "NEXT")["key"], "Beat.pulse");
}

#[test]
fn control_cancel_of_an_absent_key_is_not_found() {
    let (kernel, _) = clock_kernel(all_granted());
    let got = submit(&kernel, json!([{ "cancel": { "key": "never" } }, { "cancel": { "key": "later" } }]));
    assert_eq!(failure_kind(&got, 0), "not-found", "{got}");
    assert_eq!(answers(&got)[1], "skipped", "a failing command stops the list: {got}");
    assert_eq!(got["value"]["failed"], 0);
}

#[test]
fn control_arm_for_a_trait_the_program_lacks_is_not_found() {
    let (kernel, _) = clock_kernel(all_granted());
    let got = submit(&kernel, json!([{ "arm": { "key": "k", "at": START + 1, "trait": "Nobody", "event": "WORK" } }]));
    assert_eq!(failure_kind(&got, 0), "not-found", "{got}");
}

#[test]
fn clock_submit_of_n_commands_is_n_singles() {
    let list = json!([arm("a", START + 100), arm("b", START + 200), { "cancel": { "key": "a" } }]);
    let (together, _) = clock_kernel(all_granted());
    submit(&together, list.clone());
    let (apart, _) = clock_kernel(all_granted());
    for command in list.as_array().unwrap() {
        submit(&apart, json!([command]));
    }
    let (one, other) = (read(&together, "TABLE"), read(&apart, "TABLE"));
    assert_eq!(one, other);
    assert!(keys(&one).contains(&"b".to_string()) && !keys(&one).contains(&"a".to_string()), "{one}");
}

#[test]
fn control_clock_acts_without_the_deadline_grant_are_denied_and_reads_without_the_read_grant() {
    let (kernel, _) = clock_kernel(read_granted());
    let got = submit(&kernel, json!([arm("nudge", START + 100)]));
    assert_eq!(failure_kind(&got, 0), "denied", "{got}");
    let (kernel, _) = clock_kernel(json!({ "kernel": [{ "target": "introspect", "kinds": ["read"] }] }));
    for (event, op) in [("NEXT", "clock/next"), ("TABLE", "clock/table")] {
        let outcomes = door::run(&kernel.program_turn(), "Desk", None, event, Value::Null).unwrap();
        let failure = format!("{:?}", outcomes.iter().find_map(|(_, hop)| hop.failure.clone()));
        assert!(failure.contains(&format!("{op}: denied")), "{failure}");
    }
}

fn take(kernel: &RuntimeKernel, now: u64) -> Vec<Json> {
    let got = submit(kernel, json!([{ "take": { "now": now } }]));
    assert_eq!(got["value"]["failed"], Json::Null, "{got}");
    answers(&got)[0]["ticks"].as_array().unwrap_or_else(|| panic!("a take answered its ticks: {got}")).clone()
}

#[test]
fn clock_take_answers_a_due_interval_tick_and_advances_its_phase() {
    let (kernel, _) = clock_kernel(all_granted());
    assert!(take(&kernel, START).is_empty(), "the first take only captures the clock");
    let ticks = take(&kernel, START + 1000);
    assert_eq!(ticks.len(), 1, "{ticks:?}");
    assert_eq!((ticks[0]["trait"].clone(), ticks[0]["tick"].clone(), ticks[0]["rows"].clone()), (json!("Beat"), json!("pulse"), json!([""])));
    assert!(take(&kernel, START + 1000).is_empty(), "the phase advanced: nothing is due again at the same instant");
}

#[test]
fn clock_take_answers_due_deadline_rows_once() {
    let (kernel, _) = clock_kernel(all_granted());
    submit(&kernel, json!([arm("nudge", START + 100)]));
    let ticks = take(&kernel, START + 100);
    assert!(ticks.iter().any(|tick| tick["trait"] == "Sink" && tick["tick"].as_str().is_some_and(|t| t.starts_with("$armed:")) && tick["event"] == "WORK"), "{ticks:?}");
    assert!(take(&kernel, START + 100).is_empty(), "the row left the table");
}

#[test]
fn control_clock_take_before_the_instant_answers_nothing() {
    let (kernel, _) = clock_kernel(all_granted());
    submit(&kernel, json!([arm("nudge", START + 100)]));
    assert!(take(&kernel, START + 99).is_empty());
}

/// [`submit`] from the session trait `View`, as `session`'s own process.
fn submit_as(kernel: &RuntimeKernel, session: &str, cmds: Json) -> Json {
    door::run(&kernel.host_turn(Some(session)), "View", None, "SUBMIT", from_json_value::<Value>(&json!({ "cmds": cmds })).unwrap()).expect("the submit runs");
    serde_json::to_value(&kernel.host_turn(Some(session)).snapshot_trait("View", None).entity).unwrap()["got"].clone()
}

fn armed(kernel: &RuntimeKernel, key: &str) -> Vec<(Json, Json)> {
    read(kernel, "TABLE").as_array().unwrap().iter().filter(|row| row["key"] == key).map(|row| (row["session"].clone(), row["at"].clone())).collect()
}

#[test]
fn q5_a_session_cannot_cancel_or_move_another_sessions_clock_key() {
    let (kernel, _) = clock_kernel(all_granted());
    submit_as(&kernel, "s1", json!([arm("k", START + 100)]));
    let cancelled = submit_as(&kernel, "s2", json!([{ "cancel": { "key": "k" } }]));
    assert_eq!(failure_kind(&cancelled, 0), "not-found", "{cancelled}");
    let own = submit_as(&kernel, "s2", json!([arm("k", START + 500)]));
    assert_eq!(answers(&own)[0]["replaced"], false, "{own}");
    let rows = armed(&kernel, "k");
    assert!(rows.contains(&(json!("s1"), json!(START + 100))), "{rows:?}");
}

#[test]
fn control_q5_a_key_armed_again_by_its_owner_moves_its_row() {
    let (kernel, _) = clock_kernel(all_granted());
    submit_as(&kernel, "s1", json!([arm("k", START + 100)]));
    let moved = submit_as(&kernel, "s1", json!([arm("k", START + 500)]));
    assert_eq!(answers(&moved)[0]["replaced"], true, "{moved}");
    assert_eq!(armed(&kernel, "k"), vec![(json!("s1"), json!(START + 500))]);
}

#[test]
fn q4_a_take_naming_another_session_needs_the_post_grant() {
    let (kernel, _) = clock_kernel(all_granted());
    let got = submit(&kernel, json!([{ "take": { "now": START, "session": "s1" } }]));
    assert_eq!(failure_kind(&got, 0), "denied", "{got}");
}

#[test]
fn control_q4_a_granted_take_names_the_session() {
    let mut grants = all_granted();
    grants["proc"] = json!([{ "target": "mailbox", "kinds": ["post"] }]);
    let (kernel, _) = clock_kernel(grants);
    let got = submit(&kernel, json!([{ "take": { "now": START, "session": "s1" } }]));
    assert!(got["value"]["failed"].is_null(), "{got}");
}

#[test]
fn a_due_armed_row_delivers_its_event_exactly_once_and_the_next_wake_moves_on() {
    let (kernel, now) = clock_kernel(all_granted());
    submit(&kernel, json!([arm("nudge", START + 100)]));
    assert!(kernel.next_deadline_in_ms().is_some_and(|wait| wait <= 100), "the host is told the armed instant as it is told any deadline's");
    assert!(kernel.due_deadline_ticks().is_empty(), "control: not due before its instant");
    now.store(START + 100, Ordering::SeqCst);
    let due = kernel.due_deadline_ticks();
    assert_eq!(due.len(), 1, "{due:?}");
    for orbital_core_runtime::TickRef { trait_name, tick } in due {
        let (_, outcomes) = kernel.fire_due_tick(trait_name.as_str(), tick.as_str(), None);
        outcomes.expect("the firing was waited for").expect("the event dispatch ran");
    }
    assert_eq!(hits(&kernel), 1, "the event reached its trait once");
    assert!(kernel.due_deadline_ticks().is_empty(), "the row left the table as it fired");
    assert!(kernel.due_ticks_at(0, noon).iter().all(|due| !due.tick.as_str().starts_with("$armed:")), "and nothing fires it again");
    assert_eq!(hits(&kernel), 1, "exactly once");
    assert!(kernel.next_deadline_in_ms().is_none(), "the next wake moved on: no deadline remains");
    assert_eq!(read(&kernel, "NEXT")["key"], "Beat.pulse");
}

// EXEC-TICK-9, EXEC-METAL-9: an event armed in a guest (`clock/submit` with `guest`) is delivered by the guest's own tick
// pass, through the same tick start the program's clock uses.
mod guest_armed {
    use super::*;

    const EMIT: &str = r#"{ "success": "ANSWERED", "failure": "REFUSED" }"#;

    fn guest_program() -> Json {
        json!({ "name": "Guest", "typeContractVersion": 1, "orbitals": [{ "name": "G",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "hits", "type": "number", "default": 0 }] },
            "traits": [{ "name": "Sink", "linkedEntity": "Cell",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT" },
                    { "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.hits", ["+", "@entity.hits", 1]]] }] } }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Sink" }] }] }] })
    }

    fn opener() -> (Arc<RuntimeKernel>, Arc<AtomicU64>) {
        opener_of(guest_program())
    }

    fn opener_of(guest: Json) -> (Arc<RuntimeKernel>, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(START));
        let seen = Arc::clone(&now);
        (opener_clocked(guest, Arc::new(move || seen.load(Ordering::SeqCst) as f64)), now)
    }

    fn opener_clocked(guest: Json, clock: orbital_core_runtime::config::DispatchClock) -> Arc<RuntimeKernel> {
        let emit: Json = serde_json::from_str(EMIT).unwrap();
        let transitions = json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/open", "@payload.program", { "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
            { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["clock/submit", "@payload.cmds", { "emit": emit.clone() }]] },
            { "from": "idle", "to": "idle", "event": "ENTER", "effects": [["program/dispatch", "G.Sink.GO", {}, { "guest": "@entity.guest", "emit": emit }]] },
            { "from": "idle", "to": "idle", "event": "TICK", "effects": [["program/tick", { "guest": "@entity.guest", "emit": emit }]] },
            { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] },
            { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }]);
        let program = from_json_value(&json!({ "name": "Opener", "typeContractVersion": 1,
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }], "clock": [{ "target": "deadline", "kinds": ["arm"] }] },
            "orbitals": [{ "name": "Main", "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions } }] }] }))
        .unwrap();
        let mut config = KernelConfig::new(crate::support::SCHEDULER);
        config.clock = Some(clock);
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
        kernel.register_schema(program).expect("the opener registers");
        kernel.serve_here();
        let open: Value = from_json_value(&json!({ "program": guest })).unwrap();
        door::run(&kernel.program_turn(), "Opener", None, "GO", open).expect("the guest opens");
        kernel
    }

    fn entity(kernel: &RuntimeKernel) -> Json {
        serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap()
    }

    fn arm_in_guest(kernel: &RuntimeKernel, at: u64) {
        let guest = entity(kernel)["guest"].clone();
        let cmds = json!([{ "arm": { "key": "nudge", "at": at, "trait": "Sink", "event": "WORK", "guest": guest } }]);
        door::run(&kernel.program_turn(), "Opener", None, "SUBMIT", from_json_value::<Value>(&json!({ "cmds": cmds })).unwrap()).expect("the submit runs");
        assert_eq!(entity(kernel)["got"]["failed"], Json::Null, "{}", entity(kernel));
    }

    fn tick_pass(kernel: &RuntimeKernel) -> Json {
        door::run(&kernel.program_turn(), "Opener", None, "TICK", Value::Null).expect("the tick pass runs");
        entity(kernel)["got"].clone()
    }

    #[test]
    fn a_due_event_armed_in_a_guest_fires_on_the_guests_tick_pass() {
        let (kernel, now) = opener();
        arm_in_guest(&kernel, START + 100);
        now.store(START + 100, Ordering::SeqCst);
        let got = tick_pass(&kernel);
        let ran = got["ran"].as_array().unwrap_or_else(|| panic!("a tick pass answered its ran rows: {got}"));
        assert!(ran.iter().any(|row| row["trait"] == "Sink" && row["tick"].as_str().is_some_and(|t| t.starts_with("$armed:"))), "{got}");
        let again = tick_pass(&kernel);
        assert!(again["ran"].as_array().is_some_and(|ran| ran.iter().all(|row| !row["tick"].as_str().is_some_and(|t| t.starts_with("$armed:")))), "an armed event fires once: {again}");
    }

    #[test]
    fn control_an_event_armed_in_a_guest_that_is_not_due_does_not_fire_on_its_tick_pass() {
        let (kernel, _) = opener();
        arm_in_guest(&kernel, START + 100);
        let got = tick_pass(&kernel);
        let ran = got["ran"].as_array().cloned().unwrap_or_default();
        assert!(ran.iter().all(|row| !row["tick"].as_str().is_some_and(|t| t.starts_with("$armed:"))), "{got}");
    }

    /// A guest whose interval tick runs `pulse` effects each pass; the armed `nudge` event is due in the same pass.
    fn pulsing_guest(pulse: Json) -> Json {
        let mut guest = guest_program();
        guest["osGrants"] = json!({ "clock": [{ "target": "deadline", "kinds": ["arm", "cancel", "take"] }] });
        let sink = &mut guest["orbitals"][0]["traits"][0];
        sink["ticks"] = json!([{ "name": "pulse", "interval": "frame", "background": true, "effects": pulse }]);
        sink["stateMachine"]["transitions"].as_array_mut().unwrap().extend([
            json!({ "from": "idle", "to": "idle", "event": "DONE" }),
            json!({ "from": "idle", "to": "idle", "event": "FAILED" }),
        ]);
        guest
    }

    fn nudge_ran(kernel: &RuntimeKernel, now: &AtomicU64) -> bool {
        arm_in_guest(kernel, START + 100);
        now.store(START + 100, Ordering::SeqCst);
        let got = tick_pass(kernel);
        let ran = got["ran"].as_array().unwrap_or_else(|| panic!("a tick pass answered its ran rows: {got}"));
        ran.iter().any(|row| row["trait"] == "Sink" && row["tick"].as_str().is_some_and(|t| t.starts_with("$armed:")))
    }

    // P-095: the tick pass takes each due tick as it runs (deadlines.rs take_due_tick)
    #[test]
    fn a_tick_whose_step_cancels_a_due_deadline_in_the_same_pass_keeps_it_from_firing() {
        let cancel = json!([["clock/submit", [{ "cancel": { "key": "nudge" } }], { "emit": { "success": "DONE", "failure": "FAILED" } }]]);
        let (kernel, now) = opener_of(pulsing_guest(cancel));
        assert!(!nudge_ran(&kernel, &now), "the interval tick's step cancelled the due deadline before it was taken");
    }

    // P-095: the tick pass takes each due tick as it runs (deadlines.rs take_due_tick)
    #[test]
    fn control_without_the_cancel_the_due_deadline_fires_in_the_same_pass() {
        let (kernel, now) = opener_of(pulsing_guest(json!([["log", "tick"]])));
        assert!(nudge_ran(&kernel, &now), "the same pass fires the due deadline");
    }

    // G-CROSS-1274, EXEC-TICK-9: a step's pinned `now` is the one clock of every tick it runs. The wall clock below reads
    // far ahead of the pinned instant on every read but the one that stamps the dispatch.
    fn timing_guest() -> Json {
        let mut guest = guest_program();
        let sink = &mut guest["orbitals"][0]["traits"][0];
        sink["stateMachine"]["states"] = json!([{ "name": "idle", "isInitial": true }, { "name": "waiting", "timeBoundMs": 600 }, { "name": "done" }]);
        sink["stateMachine"]["transitions"] = json!([
            { "from": "idle", "to": "waiting", "event": "GO" },
            { "from": "waiting", "to": "done", "event": "TIMEOUT" }]);
        sink["ticks"] = json!([
            { "name": "wait", "interval": 100, "runsInBackground": true, "appliesTo": ["waiting"], "afterEntryMs": 600, "effects": [["log", "timeout"]] },
            { "name": "pulse", "interval": 100, "runsInBackground": true, "effects": [["log", "pulse"]] }]);
        guest
    }

    fn pinned_opener() -> (Arc<RuntimeKernel>, Arc<AtomicU64>, Arc<std::sync::atomic::AtomicBool>) {
        let pin = Arc::new(AtomicU64::new(START));
        let fresh = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (seen, stamped) = (Arc::clone(&pin), Arc::clone(&fresh));
        let clock: orbital_core_runtime::config::DispatchClock =
            Arc::new(move || seen.load(Ordering::SeqCst) as f64 + if stamped.swap(false, Ordering::SeqCst) { 0.0 } else { 10_000_000.0 });
        (opener_clocked(timing_guest(), clock), pin, fresh)
    }

    fn step_at(kernel: &RuntimeKernel, pin: &AtomicU64, fresh: &std::sync::atomic::AtomicBool, now: u64, event: &str) -> Json {
        pin.store(now, Ordering::SeqCst);
        fresh.store(true, Ordering::SeqCst);
        door::run(&kernel.program_turn(), "Opener", None, event, Value::Null).unwrap_or_else(|e| panic!("{event} runs: {e}"));
        entity(kernel)["got"].clone()
    }

    fn ran_wait(got: &Json) -> bool {
        got["ran"].as_array().is_some_and(|ran| ran.iter().any(|row| row["trait"] == "Sink" && row["tick"] == "wait"))
    }

    #[test]
    fn a_for_timeout_fires_when_a_later_step_pins_now_past_the_bound_whatever_the_wall_clock() {
        let (kernel, pin, fresh) = pinned_opener();
        step_at(&kernel, &pin, &fresh, START, "ENTER");
        assert!(!ran_wait(&step_at(&kernel, &pin, &fresh, START + 599, "TICK")), "not before T+600, though the wall clock is far past it");
        assert!(ran_wait(&step_at(&kernel, &pin, &fresh, START + 600, "TICK")), "at T+600 the step's now has reached the bound");
    }

    #[test]
    fn an_interval_tick_and_a_deadline_tick_of_one_step_read_the_same_now() {
        let (kernel, pin, fresh) = pinned_opener();
        step_at(&kernel, &pin, &fresh, START, "ENTER");
        // A guest with no host of its own starts its interval clock on its first tick pass.
        step_at(&kernel, &pin, &fresh, START, "TICK");
        let got = step_at(&kernel, &pin, &fresh, START + 600, "TICK");
        let ran = got["ran"].as_array().cloned().unwrap_or_default();
        assert!(ran_wait(&got) && ran.iter().any(|row| row["tick"] == "pulse"), "both ticks are due at the one pinned instant: {got}");
    }

    #[test]
    fn control_with_no_pinned_now_the_deadline_reads_the_wall_clock() {
        let (kernel, now) = opener_of(timing_guest());
        door::run(&kernel.program_turn(), "Opener", None, "ENTER", Value::Null).expect("ENTER runs");
        let got = tick_pass(&kernel);
        assert!(!ran_wait(&got), "not due before the bound: {got}");
        now.store(START + 600, Ordering::SeqCst);
        assert!(ran_wait(&tick_pass(&kernel)), "due once the clock reaches the bound");
    }
}
