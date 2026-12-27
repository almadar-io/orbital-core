//! EXEC-DIST-9 (owner ruling Q2): the viewer a step works for travels in its own chain. The kernel remembers none for a
//! keyed row, so a step the program starts later (a frame read off a shared socket) is the program's.

use crate::config::KernelConfig;
use crate::entity_source::{EntitySource, InMemoryEntityCache};
use crate::kernel::RuntimeKernel;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::{Value, ValueMap};
use std::sync::Arc;

fn trait_def(name: &str, entity: &str, states: &[&str], transitions: serde_json::Value, emits: serde_json::Value, listens: serde_json::Value) -> serde_json::Value {
    let states: Vec<serde_json::Value> = states
        .iter()
        .enumerate()
        .map(|(i, s)| if i == 0 { serde_json::json!({ "name": s, "isInitial": true }) } else { serde_json::json!({ "name": s }) })
        .collect();
    serde_json::json!({ "name": name, "linkedEntity": entity, "emits": emits, "listens": listens,
        "stateMachine": { "states": states, "transitions": transitions } })
}

fn key_field() -> serde_json::Value {
    serde_json::json!([{ "name": "key", "type": "string", "required": true }])
}

/// `answered` is the listener edge `Asker` hears ANSWERED on: from the keyed `Calls` (the fix) or straight from `Svc`.
fn kernel_with(answered_from: &str) -> Arc<RuntimeKernel> {
    let heard = serde_json::json!({ "from": "waiting", "to": "done", "event": "ANSWERED",
        "effects": [["set", "@entity.got", "@payload.key"], ["emit", "ASK", { "key": "again" }]] });
    kernel_hearing(answered_from, heard)
}

/// [`kernel_with`], `Asker` hearing its first ANSWERED by the transition `heard`.
fn kernel_hearing(answered_from: &str, heard: serde_json::Value) -> Arc<RuntimeKernel> {
    let opens = serde_json::json!({ "from": "idle", "to": "open", "event": "OPEN" });
    kernel_built(answered_from, heard, opens)
}

/// `Calls` answers in the chain that asks it, hearing no frame.
fn kernel_answering_at_once(heard: serde_json::Value) -> Arc<RuntimeKernel> {
    let opens = serde_json::json!({ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["emit", "ANSWERED", { "key": "@payload.key" }]] });
    kernel_built("Calls", heard, opens)
}

fn heard_asking_again() -> serde_json::Value {
    serde_json::json!({ "from": "waiting", "to": "done", "event": "ANSWERED",
        "effects": [["set", "@entity.got", "@payload.key"], ["emit", "ASK", { "key": "again" }]] })
}

fn kernel_built(answered_from: &str, heard: serde_json::Value, opens: serde_json::Value) -> Arc<RuntimeKernel> {
    let asker = trait_def(
        "Asker",
        "Question",
        &["idle", "waiting", "done", "twice"],
        serde_json::json!([
            { "from": "idle", "to": "waiting", "event": "GO", "effects": [["emit", "ASK", { "key": "@payload.key" }]] },
            heard,
            { "from": "done", "to": "twice", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.key"]] }
        ]),
        serde_json::json!([{ "event": "ASK", "scope": "external", "payloadSchema": key_field() }]),
        serde_json::json!([{ "event": "ANSWERED", "triggers": "ANSWERED",
            "source": { "kind": "orbital", "orbital": if answered_from == "Calls" { "Calls" } else { "Socket" }, "trait": answered_from } }]),
    );
    let svc = trait_def(
        "Svc",
        "Wire",
        &["ready"],
        serde_json::json!([
            { "from": "ready", "to": "ready", "event": "FRAME", "effects": [["emit", "REPLY", { "key": "@payload.key" }]] },
            { "from": "ready", "to": "ready", "event": "DIRECT", "effects": [["emit", "ANSWERED", { "key": "@payload.key" }]] }
        ]),
        serde_json::json!([
            { "event": "REPLY", "scope": "external", "payloadSchema": key_field() },
            { "event": "ANSWERED", "scope": "external", "payloadSchema": key_field() }
        ]),
        serde_json::json!([]),
    );
    let calls = trait_def(
        "Calls",
        "Call",
        &["idle", "open"],
        serde_json::json!([
            opens,
            { "from": "open", "to": "idle", "event": "REPLY", "effects": [["emit", "ANSWERED", { "key": "@payload.key" }]] }
        ]),
        serde_json::json!([{ "event": "ANSWERED", "scope": "external", "payloadSchema": key_field() }]),
        serde_json::json!([
            { "event": "ASK", "triggers": "OPEN", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Viewer", "trait": "Asker" } },
            { "event": "REPLY", "triggers": "REPLY", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Socket", "trait": "Svc" } }
        ]),
    );
    let entity = |name: &str, extra: serde_json::Value| {
        let mut fields = vec![serde_json::json!({ "name": "id", "type": "string" })];
        if let serde_json::Value::Array(more) = extra {
            fields.extend(more);
        }
        serde_json::json!({ "name": name, "persistence": "runtime", "fields": fields })
    };
    let schema = from_json_value(&serde_json::json!({ "name": "keyed-reply", "typeContractVersion": 1, "orbitals": [
        { "name": "Viewer", "entity": entity("Question", serde_json::json!([{ "name": "got", "type": "string", "default": "" }])),
          "traits": [asker], "pages": [{ "name": "AskPage", "path": "/", "traits": [{ "ref": "Asker" }] }] },
        { "name": "Socket", "entity": entity("Wire", serde_json::json!([])),
          "traits": [svc], "pages": [{ "name": "SocketBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Svc" }] }] },
        { "name": "Calls", "entity": entity("Call", serde_json::json!([])),
          "traits": [calls], "pages": [{ "name": "CallsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Calls" }] }] }
    ] }))
    .expect("the schema parses");
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).expect("registered");
    kernel
}

fn keyed(key: &str) -> Value {
    Value::object(ValueMap::from_iter([("key".into(), Value::string(key.to_string()))]))
}

fn ask_as(kernel: &RuntimeKernel, session: &str, key: &str) {
    kernel.host_turn(Some(session)).dispatch("Asker", None, "GO", keyed(key)).expect("the viewer asked");
}

/// A program-session dispatch no viewer asked for, as a frame read off a standing socket read is.
fn frame(kernel: &RuntimeKernel, event: &str, key: &str) {
    kernel.program_turn().dispatch("Svc", None, event, keyed(key)).expect("the frame was stepped");
}

fn asker_in(kernel: &RuntimeKernel, session: Option<&str>) -> (String, serde_json::Value) {
    let snapshot = kernel.host_turn(session).snapshot_trait("Asker", None);
    let entity = serde_json::to_value(&snapshot.entity).expect("an entity");
    (snapshot.state, entity)
}

#[test]
fn q2_a_keyed_row_step_started_by_the_program_is_the_program() {
    let kernel = kernel_with("Calls");
    ask_as(&kernel, "tab-1", "k1");
    frame(&kernel, "FRAME", "k1");
    let (state, entity) = asker_in(&kernel, Some("tab-1"));
    assert_eq!(state, "waiting", "the row remembers no viewer: {entity}");
}

#[test]
fn control_q2_a_reply_in_the_same_chain_keeps_its_asker() {
    let kernel = kernel_answering_at_once(heard_asking_again());
    ask_as(&kernel, "tab-1", "k1");
    let (state, entity) = asker_in(&kernel, Some("tab-1"));
    assert_eq!(state, "twice", "both replies reached the viewer whose chain asked: {entity}");
    assert_eq!(entity["got"], serde_json::json!("again"));
}

#[test]
fn control_the_program_sessions_instance_is_not_the_one_answered() {
    let kernel = kernel_with("Calls");
    ask_as(&kernel, "tab-1", "k1");
    frame(&kernel, "FRAME", "k1");
    let (state, _) = asker_in(&kernel, None);
    assert_ne!(state, "done", "the program session's Asker was not stepped");
}

#[test]
fn control_an_unkeyed_program_step_no_viewer_asked_for_still_answers_the_program_session() {
    let kernel = kernel_with("Svc");
    ask_as(&kernel, "tab-1", "k1");
    frame(&kernel, "DIRECT", "k1");
    let (state, _) = asker_in(&kernel, Some("tab-1"));
    assert_eq!(state, "waiting", "nothing states whom an unkeyed frame answers, so no viewer hears it");
}

#[test]
fn edge_two_viewers_each_hear_only_the_reply_their_own_chain_asked_for() {
    let kernel = kernel_answering_at_once(heard_asking_again());
    ask_as(&kernel, "tab-1", "k1");
    assert_eq!(asker_in(&kernel, Some("tab-1")).0, "twice");
    assert_eq!(asker_in(&kernel, Some("tab-2")).0, "", "tab-1's replies stepped nothing of tab-2");
    ask_as(&kernel, "tab-2", "k2");
    assert_eq!(asker_in(&kernel, Some("tab-2")).0, "twice");
}

#[test]
fn edge_a_reply_after_the_row_closed_reaches_no_viewer() {
    let kernel = kernel_with("Calls");
    ask_as(&kernel, "tab-1", "k1");
    frame(&kernel, "FRAME", "k1");
    ask_as(&kernel, "tab-2", "k9");
    frame(&kernel, "FRAME", "k1");
    assert_eq!(asker_in(&kernel, Some("tab-2")).0, "waiting", "a closed row's key remembers no viewer");
}

#[test]
fn control_q2_the_row_field_holding_the_user_is_admitted_by_its_predicate() {
    let schema = from_json_value(&serde_json::json!({ "name": "owned", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Owned", "persistence": "persistent", "read_policy": true, "create_policy": ["=", "@entity.ownerId", "@user.id"],
            "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }] },
        "traits": [trait_def("Writer", "Owned", &["idle"], serde_json::json!([
            { "from": "idle", "to": "idle", "event": "GO", "effects": [["persist", "create", "Owned", { "id": "o1", "ownerId": "@user.id" }]] }]),
            serde_json::json!([]), serde_json::json!([]))],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Writer" }] }] }] }))
    .expect("the schema parses");
    let store = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone() as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).expect("registered");
    let user = from_json_value(&serde_json::json!({ "id": "u1" })).expect("a user");
    kernel.host_turn(Some("tab-1")).bind_test_identity(user);
    kernel.host_turn(Some("tab-1")).dispatch("Writer", None, "GO", Value::Null).expect("the viewer wrote");
    assert_eq!(store.list("Owned").expect("the rows").len(), 1);
}

#[test]
fn control_q4_a_session_tick_reads_its_owner() {
    let mut waiter = trait_def("Waiter", "Wait", &["idle", "armed"], serde_json::json!([
        { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] }]),
        serde_json::json!([]), serde_json::json!([]));
    waiter["ticks"] = serde_json::json!([{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"],
        "effects": [["set", "@entity.got", "@user.id"]] }]);
    let schema = from_json_value(&serde_json::json!({ "name": "waits", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Wait", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }, { "name": "got", "type": "string", "default": "" }] },
        "traits": [waiter],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Waiter" }] }] }] }))
    .expect("the schema parses");
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_800_000_000_000));
    let now = Arc::clone(&clock);
    let config = KernelConfig { clock: Some(Arc::new(move || now.load(std::sync::atomic::Ordering::SeqCst) as f64)), ..KernelConfig::new(crate::support::SCHEDULER) };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(schema).expect("registered");
    let user = from_json_value(&serde_json::json!({ "id": "u1" })).expect("a user");
    kernel.host_turn(Some("tab-1")).bind_test_identity(user);
    kernel.host_turn(Some("tab-1")).dispatch("Waiter", None, "ARM", Value::Null).expect("armed");
    clock.store(1_800_000_000_500, std::sync::atomic::Ordering::SeqCst);
    let (_, result) = kernel.fire_due_tick("Waiter", "fire", None);
    result.expect("a sent tick is answered").expect("the tick ran");
    let entity = serde_json::to_value(&kernel.host_turn(Some("tab-1")).snapshot_trait("Waiter", None).entity).expect("an entity");
    assert_eq!(entity["got"], serde_json::json!("u1"), "{entity}");
}

fn key_session(kernel: &RuntimeKernel, turn: &crate::kernel::Turn<'_>) -> Option<String> {
    let key = kernel.io.host_key_in(turn.naming_session().as_deref(), &turn.scratch(), "ask-1");
    crate::resumable::call_key_session(&key).flatten().map(str::to_string)
}

#[test]
fn exec_dist_9_an_ask_a_program_step_makes_for_a_viewer_names_that_viewer() {
    let kernel = kernel_with("Calls");
    let turn = kernel.program_turn();
    let _asker = turn.enter_asker(Some(Arc::from("tab-1")));
    assert_eq!(key_session(&kernel, &turn).as_deref(), Some("tab-1"));
}

#[test]
fn control_an_ask_a_program_step_makes_for_no_viewer_names_none() {
    let kernel = kernel_with("Calls");
    let turn = kernel.program_turn();
    assert_eq!(key_session(&kernel, &turn), None);
}

#[test]
fn control_a_store_drivers_ask_names_no_viewer_even_inside_a_viewers_step() {
    let kernel = kernel_with("Calls");
    let turn = kernel.program_turn();
    let _asker = turn.enter_asker(Some(Arc::from("tab-1")));
    let _seam = turn.enter_store_seam();
    assert_eq!(key_session(&kernel, &turn), None);
}

#[test]
fn control_an_ask_a_viewers_own_step_makes_names_its_session() {
    let kernel = kernel_with("Calls");
    let turn = kernel.host_turn(Some("tab-2"));
    assert_eq!(key_session(&kernel, &turn).as_deref(), Some("tab-2"));
}

fn frame_emits(kernel: &RuntimeKernel, key: &str) -> Vec<String> {
    let outcomes = kernel.program_turn().dispatch("Svc", None, "FRAME", keyed(key)).expect("the frame was stepped");
    crate::effects::response::EventResponse::from_process_results(&outcomes, "Svc", "FRAME")
        .emitted_events
        .into_iter()
        .map(|e| e.event)
        .collect()
}

#[test]
fn exec_dist_9_a_viewers_dispatch_naming_its_per_row_opens_the_program_wide_row_a_later_reply_answers() {
    let kernel = kernel_with("Calls");
    {
        let turn = kernel.program_turn();
        let _session = turn.enter_session("tab-1");
        let row = turn.addressed_dispatch_row("Calls", "OPEN", &keyed("k1"));
        assert_eq!(row, "k1");
        turn.dispatch("Calls", Some(row.as_str()), "OPEN", keyed("k1")).expect("the viewer opened the row");
    }
    let emitted = frame_emits(&kernel, "k1");
    assert!(emitted.iter().any(|e| e == "ANSWERED"), "the program-wide row k1 was open when its reply came: {emitted:?}");
}

#[test]
fn control_a_program_session_dispatch_naming_the_row_opens_it_too() {
    let kernel = kernel_with("Calls");
    kernel.program_turn().dispatch("Calls", Some("k1"), "OPEN", keyed("k1")).expect("the program opened the row");
    let emitted = frame_emits(&kernel, "k1");
    assert!(emitted.iter().any(|e| e == "ANSWERED"), "{emitted:?}");
}

#[test]
fn control_a_reply_for_a_row_no_one_opened_answers_nothing() {
    let kernel = kernel_with("Calls");
    {
        let turn = kernel.program_turn();
        let _session = turn.enter_session("tab-1");
        turn.dispatch("Calls", Some("k1"), "OPEN", keyed("k1")).expect("the viewer opened the row");
    }
    let emitted = frame_emits(&kernel, "k2");
    assert!(!emitted.iter().any(|e| e == "ANSWERED"), "{emitted:?}");
}

/// `Asker` hears ANSWERED only signed in, keeping who it read.
fn kernel_guarded() -> Arc<RuntimeKernel> {
    let heard = serde_json::json!({ "from": "waiting", "to": "done", "event": "ANSWERED",
        "guard": ["!=", "@user.role", "anonymous"], "effects": [["set", "@entity.got", "@user.id"]] });
    kernel_answering_at_once(heard)
}

/// The reply comes from the program-wide `Calls` and steps tab-1's Asker as tab-1's own viewer (G-STD-828).
#[test]
fn a_session_traits_step_on_a_program_wide_reply_reads_its_own_sessions_viewer() {
    let kernel = kernel_guarded();
    let user = from_json_value(&serde_json::json!({ "id": "u1", "role": "member" })).expect("a user");
    kernel.host_turn(Some("tab-1")).bind_test_identity(user);
    ask_as(&kernel, "tab-1", "k1");
    let (state, entity) = asker_in(&kernel, Some("tab-1"));
    assert_eq!(state, "done", "tab-1 is signed in: {entity}");
    assert_eq!(entity["got"], serde_json::json!("u1"));
}

#[test]
fn control_the_same_delivery_into_a_signed_out_session_is_refused() {
    let kernel = kernel_guarded();
    ask_as(&kernel, "tab-1", "k1");
    assert_eq!(asker_in(&kernel, Some("tab-1")).0, "waiting");
}

#[test]
fn a_program_wide_reply_does_not_change_who_a_session_step_ran_as() {
    let kernel = kernel_guarded();
    let user = from_json_value(&serde_json::json!({ "id": "u1", "role": "member" })).expect("a user");
    kernel.host_turn(Some("tab-1")).bind_test_identity(user);
    let outcomes = kernel.host_turn(Some("tab-1")).dispatch("Asker", None, "GO", keyed("k1")).expect("the viewer asked");
    let (_, step) = outcomes.iter().rev().find(|(name, _)| &**name == "Asker").expect("Asker stepped");
    let viewer = kernel.direct_viewer(&step.ran_as, Some("tab-1"), &kernel).expect("the judge's viewer");
    assert_eq!(viewer.get("id"), Some(&Value::string("u1".to_string())));
}
