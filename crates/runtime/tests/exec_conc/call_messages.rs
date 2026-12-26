//! EXEC-CONC-13 / -9a: calls between processes, observed only through the public door.

use crate::support::served::served_with;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::kernel::owners::DueTickSent;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::{json, Value as Json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// A viewer's `View` calls the keyed row `B` (`HIT` steps it), and so does the boot
/// trait `Desk` (`GO`, and its tick `beat`). `B`'s `DONE` comes back to whoever listens: `View` and `Desk`.
fn program() -> OrbitalSchema {
    let call = json!([{ "name": "key", "type": "string" }, { "name": "n", "type": "string" }]);
    let idle = json!([{ "name": "idle", "isInitial": true }]);
    let view_source = json!({ "kind": "orbital", "orbital": "Ui", "trait": "View" });
    let desk_source = json!({ "kind": "trait", "trait": "Desk" });
    let row_source = json!({ "kind": "orbital", "orbital": "Back", "trait": "B" });
    let count = |field: &str| json!(["set", format!("@entity.{field}"), ["+", format!("@entity.{field}"), 1]]);
    let tell = json!(["emit", "TELL", { "key": "k1", "n": "t" }]);
    let ask = |event: &str| json!(["emit", event, { "key": "@payload.key", "n": "x" }]);
    let step = |event: &str, effects: Json| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    from_json_value(&json!({ "name": "call-messages", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number", "default": 0 }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": call }],
            "listens": [{ "event": "DONE", "triggers": "SAW", "source": row_source }],
            "stateMachine": { "states": idle, "transitions": [
                step("HIT", json!([ask("ASK")])),
                step("INIT", json!([["emit", "ASK", { "key": "k1", "n": "s" }]])),
                step("SAW", json!([count("seen")]))] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" },
            { "name": "pokes", "type": "number", "default": 0 },
            { "name": "note", "type": "string", "default": "" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "TELL", "scope": "external", "payloadSchema": call }],
              "listens": [{ "event": "DONE", "triggers": "BACK", "source": { "kind": "trait", "trait": "B" } }],
              "stateMachine": { "states": idle, "transitions": [
                  step("GO", json!([tell])),
                  step("BACK", json!([count("pokes")]))] },
              "ticks": [{ "name": "beat", "interval": 3_600_000, "runsInBackground": true, "effects": [tell] }] },
            { "name": "B", "linkedEntity": "Job",
              "emits": [{ "event": "DONE", "scope": "external" }],
              "listens": [
                  { "event": "ASK", "triggers": "RUN", "key": "@payload.key", "source": view_source },
                  { "event": "TELL", "triggers": "RUN", "key": "@payload.key", "source": desk_source }],
              "stateMachine": { "states": idle, "transitions": [
                  step("RUN", json!([count("pokes"), ["set", "@entity.note", ["str/concat", "@entity.note", "@payload.n", ","]], ["emit", "DONE", {}]]))] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "B" }] }]
    }] }))
    .unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// `event` to `trait_name` of `session` (the program's when none), from a host thread of its own.
fn post(kernel: &Arc<RuntimeKernel>, session: Option<&'static str>, trait_name: &'static str, event: &'static str, key: &'static str) -> std::thread::JoinHandle<Result<(), String>> {
    let kernel = Arc::clone(kernel);
    std::thread::spawn(move || {
        let turn = kernel.host_turn(session);
        let payload = from_json_value(&json!({ "key": key })).unwrap();
        crate::support::door::run(&turn, trait_name, None, event, payload).map(|_| ()).map_err(|e| e.to_string())
    })
}

fn done(handle: std::thread::JoinHandle<Result<(), String>>, what: &str) -> Result<(), String> {
    until(what, || handle.is_finished());
    handle.join().unwrap()
}

fn field(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, row: Option<&str>, name: &str) -> Json {
    let turn = kernel.host_turn(session);
    serde_json::to_value(&turn.snapshot_trait(trait_name, row).entity).unwrap()[name].clone()
}

fn at_rest(kernel: &RuntimeKernel) {
    until("no owner work is left", || !kernel.owner_work_in_flight());
}

// A calls B and B's answer calls A back, A a session's trait and then the program's.
#[test]
fn control_a_call_whose_answer_comes_back_to_the_caller_ends() {
    let kernel = served_with(program());
    done(post(&kernel, Some("s1"), "View", "HIT", "k1"), "HIT").expect("HIT ran");
    assert_eq!(field(&kernel, Some("s1"), "View", None, "seen"), json!(1));
    at_rest(&kernel);
    // `Desk` listens for `B` too, so it heard the answer to HIT as well.
    assert_eq!(field(&kernel, None, "Desk", None, "pokes"), json!(1));
    done(post(&kernel, None, "Desk", "GO", "k2"), "GO").expect("GO ran");
    assert_eq!(field(&kernel, None, "Desk", None, "pokes"), json!(2));
    at_rest(&kernel);
}

// One sender's messages reach one row in the order sent (EXEC-CONC-2), none lost and none twice.
#[test]
fn control_a_hundred_posts_to_one_row_run_in_the_order_posted() {
    let kernel = served_with(program());
    let turn = kernel.program_turn();
    let replies: Vec<_> = (0..100)
        .map(|n| {
            let payload = from_json_value(&json!({ "n": n.to_string() })).unwrap();
            let start = event_start("B".into(), Some("k1".into()), "RUN".into(), payload, None, None, None);
            turn.post_dispatch(ViewerDispatch::new(None, None, start).addressed_to("B", "k1"), PostTo::Viewer)
        })
        .collect();
    for reply in replies {
        reply.wait().expect("RUN ran");
    }
    at_rest(&kernel);
    let sent: String = (0..100).map(|n| format!("{n},")).collect();
    assert_eq!(field(&kernel, None, "B", Some("k1"), "note"), json!(sent));
}

#[test]
fn control_a_hundred_sessions_calling_one_row_are_each_answered_once() {
    let kernel = served_with(program());
    let callers: Vec<_> = (0..100)
        .map(|i| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                let session = format!("c{i}");
                let turn = kernel.host_turn(Some(session.as_str()));
                let payload = from_json_value(&json!({ "key": "k1" })).unwrap();
                crate::support::door::run(&turn, "View", None, "HIT", payload).map(|_| ()).map_err(|e| e.to_string())
            })
        })
        .collect();
    for caller in callers {
        done(caller, "a caller").expect("HIT ran");
    }
    at_rest(&kernel);
    assert_eq!(field(&kernel, None, "B", Some("k1"), "pokes"), json!(100));
    for i in 0..100 {
        assert_eq!(field(&kernel, Some(&format!("c{i}")), "View", None, "seen"), json!(1), "caller c{i}");
    }
}

#[test]
fn control_a_call_from_a_tick_is_answered_to_the_ticking_trait() {
    let kernel = served_with(program());
    assert_eq!(kernel.send_due_tick("Desk", "beat"), DueTickSent::Sent);
    until("the row's answer reached Desk", || field(&kernel, None, "Desk", None, "pokes") == json!(1));
    at_rest(&kernel);
    assert_eq!(field(&kernel, None, "B", Some("k1"), "pokes"), json!(1));
}
