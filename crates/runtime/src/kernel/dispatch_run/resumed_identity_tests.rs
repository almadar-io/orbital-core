//! EXEC-FIELD-3 (G-CROSS-675): a viewer's ask answered later by an outside reply resumes for that viewer, so a store
//! write its cascade makes under `@user` is written, and replayed, as that viewer.

use crate::config::KernelConfig;
use crate::entity_source::{EntitySource, InMemoryEntityCache};
use crate::kernel::RuntimeKernel;
use crate::os_host::completion::KernelCompletionSink;
use crate::resumable::{CallSite, DispatchError, DispatchOutcomes};
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::value::Value;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const SETTLE: Duration = Duration::from_secs(5);

fn hold(name: &str, success: &str) -> serde_json::Value {
    json!(["program/dispatch", name, {}, { "key": "@payload.key", "emit": { "success": success, "failure": "NOPE" } }])
}

/// `deferred_store`: the store driver answers a write from a reply that arrives later, as a socket driver does.
/// `framed`: the outside answer is a frame no viewer asked for, read off a shared socket, that reaches the keyed row the
/// viewer's ask opened (EXEC-DIST-9), as an HTTP client pool's reply does; else it is the completion of the viewer's ask.
fn program(deferred_store: bool, framed: bool) -> orbital_core_base::schema::types::OrbitalSchema {
    let text = || json!({ "type": "string" });
    let batch = json!({ "name": "batch", "type": "object", "properties": { "ops": { "type": "array", "items": { "type": "object", "properties": {
        "kind": text(), "entityType": text(), "data": { "type": "object", "properties": { "id": text(), "ownerId": text() } } } } } } });
    let written = json!(["emit", "ROWS_WRITTEN", { "key": "@payload.key", "outcomes": [{ "kind": "created", "row": { "id": "n1", "ownerId": "u1" } }] }]);
    let mirror = json!(["persist", "upsert", "Mirror", { "id": "seen", "batch": "@payload.batch" }]);
    let driver = if deferred_store {
        json!([
            { "from": "ready", "to": "ready", "event": "ROWS_WRITE", "effects": [mirror, hold("Rows.RowsDriver.HOLD", "DRV_GOT")] },
            { "from": "ready", "to": "ready", "event": "DRV_GOT", "effects": [written] }
        ])
    } else {
        json!([{ "from": "ready", "to": "ready", "event": "ROWS_WRITE", "effects": [mirror, written] }])
    };
    let state = |name: &str| json!({ "name": name, "isInitial": true });
    let runtime = |name: &str| json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] });
    let keyed = || json!([{ "name": "key", "type": "string" }]);
    let answerer = if framed {
        json!([
            { "name": "Llm", "entity": runtime("Call"),
              "traits": [{ "name": "Answerer", "linkedEntity": "Call",
                  "listens": [
                      { "event": "ASK", "triggers": "OPEN", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Viewer", "trait": "Desk" } },
                      { "event": "REPLY", "triggers": "REPLY", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Socket", "trait": "Svc" } }],
                  "emits": [{ "event": "BUILT", "scope": "external", "payloadSchema": [] }],
                  "stateMachine": { "states": [state("idle"), { "name": "open" }], "transitions": [
                      { "from": "idle", "to": "open", "event": "OPEN" },
                      { "from": "open", "to": "idle", "event": "REPLY", "effects": [["emit", "BUILT", {}]] }] } }],
              "pages": [{ "name": "LlmBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Answerer" }] }] },
            { "name": "Socket", "entity": runtime("Wire"),
              "traits": [{ "name": "Svc", "linkedEntity": "Wire",
                  "emits": [{ "event": "REPLY", "scope": "external", "payloadSchema": keyed() }],
                  "stateMachine": { "states": [state("ready")], "transitions": [
                      { "from": "ready", "to": "ready", "event": "FRAME", "effects": [["emit", "REPLY", { "key": "@payload.key" }]] }] } }],
              "pages": [{ "name": "SocketBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Svc" }] }] }
        ])
    } else {
        json!([
        { "name": "Llm", "entity": runtime("Call"),
          "traits": [{ "name": "Answerer", "linkedEntity": "Call",
              "listens": [{ "event": "ASK", "triggers": "CALL", "source": { "kind": "orbital", "orbital": "Viewer", "trait": "Desk" } }],
              "emits": [{ "event": "BUILT", "scope": "external", "payloadSchema": [] }],
              "stateMachine": { "states": [state("ready")],
                  "events": [{ "key": "HOLD", "name": "HOLD", "input": true }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "CALL", "effects": [hold("Llm.Answerer.HOLD", "ANSWERED")] },
                      { "from": "ready", "to": "ready", "event": "ANSWERED", "effects": [["emit", "BUILT", {}]] }] } }],
          "pages": [{ "name": "LlmBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Answerer" }] }] }
        ])
    };
    let mut schema = json!({ "name": "resumed-identity", "typeContractVersion": 1, "orbitals": [
        { "name": "Viewer", "entity": { "name": "Visit", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Desk", "linkedEntity": "Visit",
              "listens": [{ "event": "BUILT", "triggers": "HEARD", "source": { "kind": "orbital", "orbital": "Llm", "trait": "Answerer" } }],
              "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [state("idle"), { "name": "asking" }, { "name": "heard" }], "transitions": [
                  { "from": "idle", "to": "asking", "event": "GO", "effects": [["emit", "ASK", { "key": "@payload.key" }]] },
                  { "from": "asking", "to": "heard", "event": "HEARD" }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }] },
        { "name": "Notes", "entity": { "name": "Note", "persistence": "persistent", "store": "Rows",
              "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }] },
          "traits": [{ "name": "Writer", "linkedEntity": "Note",
              "listens": [{ "event": "BUILT", "triggers": "WRITE", "source": { "kind": "orbital", "orbital": "Llm", "trait": "Answerer" } }],
              "stateMachine": { "states": [state("ready")], "transitions": [
                  { "from": "ready", "to": "ready", "event": "WRITE", "effects": [["persist", "create", "Note", { "id": "n1", "ownerId": "@user.id" }]] }] } }],
          "pages": [{ "name": "NotesBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] },
        { "name": "Rows", "entity": { "name": "Mirror", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }, batch] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [state("ready")],
                  "events": [{ "key": "ROWS_WRITE", "name": "ROWS_WRITE" }, { "key": "HOLD", "name": "HOLD", "input": true }],
                  "transitions": driver } }],
          "pages": [{ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] });
    let orbitals = schema["orbitals"].as_array_mut().expect("orbitals");
    for (at, orbital) in answerer.as_array().expect("answerer").iter().enumerate() {
        orbitals.insert(1 + at, orbital.clone());
    }
    from_json_value(&schema).expect("the schema parses")
}

struct Seen {
    /// The `ownerId` of the Note create the store driver was sent.
    owner: Option<String>,
    /// Every completion's dispatch result, as the host is told it.
    completions: Vec<Result<(), String>>,
    /// The viewer's Desk state once the answer's cascade ran: `heard` when BUILT reached the viewer's own instance.
    desk: String,
}

/// `viewer`: the session GO runs in, signed in as `u1` when `signed_in`.
fn run(deferred_store: bool, framed: bool, viewer: &str, signed_in: bool) -> Seen {
    run_keyed(deferred_store, framed, viewer, signed_in, "k1")
}

fn run_keyed(deferred_store: bool, framed: bool, viewer: &str, signed_in: bool, ask_key: &str) -> Seen {
    let config = KernelConfig {
        substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(program(deferred_store, framed)).expect("registered");
    let handles = Arc::new(crate::os_host::OsHandles::default());
    let native = Arc::new(
        crate::native_host::NativeHost::new(
            store.clone(),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
            Arc::new(|_: Option<&CallSite>, _: Value| {}),
        )
        .with_substrate_later(Some(Arc::new(|_: &str, _: &[Value]| {
            Box::new(|| {
                std::thread::sleep(Duration::from_millis(20));
                Ok(from_json_value(&json!({ "ok": true })).unwrap())
            }) as crate::native_host::SubstrateWork
        }) as Arc<crate::native_host::SubstrateLater>)),
    );
    let (told, heard) = std::sync::mpsc::channel::<Result<(), String>>();
    let told_frame = told.clone();
    let told = std::sync::Mutex::new(told);
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        Arc::new(move |request: &crate::resumable::IoRequest| native.answer(request)),
        Arc::new(move |_: &CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            let _ = told.lock().unwrap().send(result.map(|_| ()).map_err(|e| e.to_string()));
        }),
    ));
    handles.completions.set_sink(sink.clone());
    {
        let _viewer = kernel.enter_session(viewer);
        if signed_in {
            kernel.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        }
        let go = from_json_value(&json!({ "key": ask_key })).unwrap();
        let progress = kernel.start_dispatch("Desk", None, "GO", go, None, None).expect("GO started");
        sink.drive(progress).expect("GO ran");
    }
    if framed {
        let key = from_json_value(&json!({ "key": ask_key })).unwrap();
        let progress = kernel.start_dispatch("Svc", None, "FRAME", key, None, None).expect("the frame started");
        let _ = told_frame.send(sink.drive(progress).map(|_| ()).map_err(|e| e.to_string()));
    }
    let mut completions = Vec::new();
    let expected = usize::from(deferred_store) + 1;
    while completions.len() < expected {
        match heard.recv_timeout(SETTLE) {
            Ok(result) => completions.push(result),
            Err(_) => break,
        }
    }
    let owner = store
        .find("Mirror", "seen")
        .expect("the mirror reads")
        .map(|row| value_to_json(&row)["batch"]["ops"][0]["data"]["ownerId"].as_str().map(str::to_string))
        .unwrap_or_default();
    let desk = {
        let _viewer = kernel.enter_session(viewer);
        kernel.snapshot_trait("Desk", None).state
    };
    std::mem::forget(handles);
    Seen { owner, completions, desk }
}

#[test]
fn a_viewers_ask_answered_later_writes_its_store_row_as_that_viewer_when_the_store_answers_later_too() {
    let seen = run(true, false, "tab-a", true);
    assert!(seen.completions.iter().all(Result::is_ok), "a completion's dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("u1"), "completions: {:?}", seen.completions);
}

#[test]
fn a_viewers_ask_answered_later_writes_its_store_row_as_that_viewer_when_the_store_answers_in_place() {
    let seen = run(false, false, "tab-a", true);
    assert!(seen.completions.iter().all(Result::is_ok), "a completion's dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("u1"), "completions: {:?}", seen.completions);
}

#[test]
fn control_an_anonymous_viewers_ask_answered_later_writes_as_the_anonymous_viewer() {
    let seen = run(true, false, "tab-b", false);
    assert!(seen.completions.iter().all(Result::is_ok), "a completion's dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("anonymous"), "completions: {:?}", seen.completions);
}

#[test]
fn a_frame_no_viewer_asked_for_answers_the_viewers_keyed_row_and_its_cascade_writes_as_that_viewer() {
    let seen = run(true, true, "tab-a", true);
    assert!(seen.completions.iter().all(Result::is_ok), "a dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("u1"), "completions: {:?}", seen.completions);
}

#[test]
fn control_a_frame_answering_an_anonymous_viewers_keyed_row_writes_as_the_anonymous_viewer() {
    let seen = run(true, true, "tab-b", false);
    assert!(seen.completions.iter().all(Result::is_ok), "a dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("anonymous"), "completions: {:?}", seen.completions);
}

/// The box's shape (std-drawing, 2026-12-08): the answer's cascade reaches the asking viewer's own page trait, whichever
/// owner kernel the answer's row runs on.
#[test]
fn an_answer_on_any_keyed_row_reaches_the_asking_viewers_page_trait() {
    let missed: Vec<String> = (0..24)
        .map(|n| format!("k{n}"))
        .filter(|key| run_keyed(true, true, "tab-a", true, key).desk != "heard")
        .collect();
    assert!(missed.is_empty(), "BUILT never reached the viewer's Desk for keys {missed:?}");
}

#[test]
fn an_answer_to_the_viewers_own_ask_reaches_the_asking_viewers_page_trait() {
    let missed: Vec<String> = (0..24)
        .map(|n| format!("k{n}"))
        .filter(|key| run_keyed(true, false, "tab-a", true, key).desk != "heard")
        .collect();
    assert!(missed.is_empty(), "BUILT never reached the viewer's Desk for keys {missed:?}");
}

/// `in_completion`: the boot trait arms its deadline in the step the deferred answer runs (std-delay armed by a request a
/// viewer's ask made, std-drawing 2026-12-08), else in the step that made the call.
fn deadline_program(in_completion: bool) -> orbital_core_base::schema::types::OrbitalSchema {
    let state = |name: &str| json!({ "name": name, "isInitial": true });
    let arm = json!(["set", "@entity.dueAt", ["time/add", "@now", 30, "ms"]]);
    let call = if in_completion { json!([hold("Llm.Answerer.HOLD", "ANSWERED")]) } else { json!([arm.clone(), hold("Llm.Answerer.HOLD", "ANSWERED")]) };
    let (after_call, answered) = if in_completion {
        ("waiting", json!({ "from": "waiting", "to": "armed", "event": "ANSWERED", "effects": [arm] }))
    } else {
        ("armed", json!({ "from": "armed", "to": "armed", "event": "ANSWERED" }))
    };
    from_json_value(&json!({ "name": "resumed-deadline", "typeContractVersion": 1, "orbitals": [
        { "name": "Viewer", "entity": { "name": "Visit", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Desk", "linkedEntity": "Visit",
              "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [state("idle"), { "name": "asking" }], "transitions": [
                  { "from": "idle", "to": "asking", "event": "GO", "effects": [["emit", "ASK", { "key": "@payload.key" }]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }] },
        { "name": "Llm", "entity": { "name": "Call", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
          "traits": [{ "name": "Answerer", "linkedEntity": "Call",
              "listens": [{ "event": "ASK", "triggers": "CALL", "source": { "kind": "orbital", "orbital": "Viewer", "trait": "Desk" } }],
              "stateMachine": { "states": [state("ready"), { "name": "waiting" }, { "name": "armed" }, { "name": "fired" }],
                  "events": [{ "key": "HOLD", "name": "HOLD", "input": true }],
                  "transitions": [
                      { "from": "ready", "to": after_call, "event": "CALL", "effects": call },
                      answered,
                      { "from": "armed", "to": "fired", "event": "FIRED", "effects": [["set", "@entity.dueAt", null]] }] },
              "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["emit", "FIRED", {}]] }] }],
          "pages": [{ "name": "LlmBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Answerer" }] }] }
    ] }))
    .expect("the schema parses")
}

struct Fired {
    /// The earliest armed deadline once the ask's answer ran.
    armed: Option<f64>,
    /// The deadline ticks due once their instant passed.
    due: Vec<(String, String)>,
    /// The boot trait's state after the host's tick pass ran the due ticks: `fired` when the deadline fired.
    answerer: String,
}

fn run_deadline(in_completion: bool, ask_key: &str) -> Fired {
    let config = KernelConfig {
        substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
        ..Default::default()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(deadline_program(in_completion)).expect("registered");
    let handles = Arc::new(crate::os_host::OsHandles::default());
    let native = Arc::new(
        crate::native_host::NativeHost::new(
            store.clone(),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
            Arc::new(|_: Option<&CallSite>, _: Value| {}),
        )
        .with_substrate_later(Some(Arc::new(|_: &str, _: &[Value]| {
            Box::new(|| {
                std::thread::sleep(Duration::from_millis(20));
                Ok(from_json_value(&json!({ "ok": true })).unwrap())
            }) as crate::native_host::SubstrateWork
        }) as Arc<crate::native_host::SubstrateLater>)),
    );
    let (told, heard) = std::sync::mpsc::channel::<Result<(), String>>();
    let told = std::sync::Mutex::new(told);
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        Arc::new(move |request: &crate::resumable::IoRequest| native.answer(request)),
        Arc::new(move |_: &CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            let _ = told.lock().unwrap().send(result.map(|_| ()).map_err(|e| e.to_string()));
        }),
    ));
    handles.completions.set_sink(sink.clone());
    {
        let _viewer = kernel.enter_session("tab-a");
        kernel.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        let go = from_json_value(&json!({ "key": ask_key })).unwrap();
        let progress = kernel.start_dispatch("Desk", None, "GO", go, None, None).expect("GO started");
        sink.drive(progress).expect("GO ran");
    }
    heard.recv_timeout(SETTLE).expect("the answer ran").expect("the answer's dispatch");
    let armed = kernel.next_deadline_ms();
    std::thread::sleep(Duration::from_millis(60));
    let due = kernel.due_deadline_ticks();
    for (trait_name, tick) in &due {
        let progress = kernel.start_dispatch_tick(trait_name, None, tick).expect("the tick started");
        sink.drive(progress).expect("the tick ran");
    }
    let answerer = kernel.snapshot_trait("Answerer", None).state;
    std::mem::forget(handles);
    Fired { armed, due, answerer }
}

/// The box's hang (std-drawing, 2026-12-08): a request's deadline armed in the step its viewer-asked answer ran never fired.
#[test]
fn a_deadline_armed_by_the_answer_to_a_viewers_ask_fires() {
    let missed: Vec<String> = (0..12)
        .map(|n| format!("k{n}"))
        .filter(|key| run_deadline(true, key).answerer != "fired")
        .collect();
    let one = run_deadline(true, "k0");
    assert!(missed.is_empty(), "the deadline never fired for keys {missed:?} (armed {:?}, due {:?})", one.armed, one.due);
}

/// Control: the same deadline armed in the step that made the call fires.
#[test]
fn control_a_deadline_armed_by_the_viewers_ask_itself_fires() {
    let missed: Vec<String> = (0..12)
        .map(|n| format!("k{n}"))
        .filter(|key| run_deadline(false, key).answerer != "fired")
        .collect();
    let one = run_deadline(false, "k0");
    assert!(missed.is_empty(), "the deadline never fired for keys {missed:?} (armed {:?}, due {:?})", one.armed, one.due);
}
