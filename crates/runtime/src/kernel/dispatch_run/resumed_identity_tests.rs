//! EXEC-FIELD-3 (G-CROSS-675): the completion of a viewer's own ask resumes for that viewer, so a store write its
//! cascade makes under `@user` is written, and replayed, as that viewer; a frame no viewer asked for is a visitor's.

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

/// A keyed ask the host answers later: the request form of `program/dispatch`. The kernel runs the plain form itself.
fn hold(name: &str, success: &str) -> serde_json::Value {
    hold_keyed(name, "@payload.key", success)
}

fn hold_keyed(name: &str, key: &str, success: &str) -> serde_json::Value {
    let mut parts = name.split('.');
    let request = json!({ "orbital": parts.next(), "targetTrait": parts.next(), "event": parts.next() });
    json!(["program/dispatch", name, {}, request, { "key": key, "emit": { "success": success, "failure": "NOPE" } }])
}

/// A run that blocks (a park nobody wakes) fails here and never hangs the test.
fn bounded<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    bounded_named("the run", run)
}

fn bounded_named<T: Send + 'static>(what: &str, run: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(run()));
    result.recv_timeout(SETTLE * 3).unwrap_or_else(|error| panic!("{what} did not end: {error}"))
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
        { "name": "Notes", "entity": { "name": "Note", "persistence": "persistent", "store": "Rows", "create_policy": true,
              "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }] },
          "traits": [{ "name": "Writer", "linkedEntity": "Note",
              "listens": [{ "event": "BUILT", "triggers": "WRITE", "source": { "kind": "orbital", "orbital": "Llm", "trait": "Answerer" } }],
              "stateMachine": { "states": [state("ready")], "transitions": [
                  { "from": "ready", "to": "ready", "event": "WRITE", "effects": [["persist", "create", "Note", { "id": "n1", "ownerId": "@user.id" }]] }] } }],
          "pages": [{ "name": "NotesBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] },
        { "name": "Rows", "entity": { "name": "Mirror", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "fields": [{ "name": "id", "type": "string" }, batch] },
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
    /// The events `viewer`'s live stream was sent, when its page was mounted.
    pushed: Vec<String>,
}

/// `viewer`: the session GO runs in, signed in as `u1` when `signed_in`.
fn run(deferred_store: bool, framed: bool, viewer: &str, signed_in: bool) -> Seen {
    run_keyed(deferred_store, framed, viewer, signed_in, "k1")
}

fn run_keyed(deferred_store: bool, framed: bool, viewer: &str, signed_in: bool, ask_key: &str) -> Seen {
    let (viewer, ask_key) = (viewer.to_string(), ask_key.to_string());
    bounded(move || drive_keyed(deferred_store, framed, &viewer, signed_in, &ask_key))
}

fn drive_keyed(deferred_store: bool, framed: bool, viewer: &str, signed_in: bool, ask_key: &str) -> Seen {
    drive_schema(program(deferred_store, framed), deferred_store, framed, viewer, signed_in, ask_key)
}

fn drive_schema(schema: orbital_core_base::schema::types::OrbitalSchema, deferred_store: bool, framed: bool, viewer: &str, signed_in: bool, ask_key: &str) -> Seen {
    drive_page(schema, deferred_store, framed, viewer, signed_in, ask_key, None)
}

/// `mounted`: the traits `viewer`'s route page mounts, with its live stream open.
fn drive_page(schema: orbital_core_base::schema::types::OrbitalSchema, deferred_store: bool, framed: bool, viewer: &str, signed_in: bool, ask_key: &str, mounted: Option<&[&str]>) -> Seen {
    let config = KernelConfig {
        substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
        ..crate::support::threads_config()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).expect("registered");
    let handles = Arc::new(crate::os_host::OsHandles::default());
    let native = Arc::new(
        crate::native_host::NativeHost::new(
            store.clone(),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate_later(Some(Arc::new(|_: &str, _: &[Value], _: &crate::resumable::Asker| {
            Box::new(|| {
                std::thread::sleep(Duration::from_millis(20));
                Ok(from_json_value(&json!({ "ok": true })).unwrap())
            }) as crate::native_host::SubstrateWork
        }) as Arc<crate::native_host::SubstrateLater>)),
    );
    let mut stream = mounted.map(|traits| {
        let stream = kernel.open_live_stream(viewer, None).expect("the live stream opens");
        kernel.mount_client(viewer, "Viewer", traits.iter().copied());
        stream
    });
    let (told, heard) = std::sync::mpsc::channel::<Result<DispatchOutcomes, String>>();
    let told_frame = told.clone();
    let told = std::sync::Mutex::new(told);
    let publishing = mounted.map(|_| Arc::downgrade(&kernel));
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(move |site: &CallSite, event: &str, payload: &Value, client_id: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            // As a host does: a completion's or a sent delivery's emits reach the live feed from its report.
            if let (Some(kernel), Ok(outcomes)) = (publishing.as_ref().and_then(std::sync::Weak::upgrade), &result) {
                let ran = crate::HostRan { orbital: site.orbital.clone(), trait_name: &site.trait_name, event, payload, entity_id: Some(&site.entity_id) };
                for item in kernel.completion_publish(&ran, outcomes, client_id) {
                    kernel.live_publish(&item);
                }
            }
            let _ = told.lock().unwrap().send(result.map_err(|e| e.to_string()));
        }),
    ));
    handles.completions.set_sink(sink.clone());
    {
        let at = kernel.host_turn(Some(viewer));
        if signed_in {
            at.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        }
        let go = from_json_value(&json!({ "key": ask_key })).unwrap();
        let progress = at.start_dispatch("Desk", None, "GO", go, None, None).expect("GO started");
        sink.drive(progress).expect("GO ran");
    }
    if framed {
        let key = from_json_value(&json!({ "key": ask_key })).unwrap();
        let progress = kernel.host_turn(None).start_dispatch("Svc", None, "FRAME", key, None, None).expect("the frame started");
        let result = sink.drive(progress).map_err(|e| e.to_string());
        if let (Some(_), Ok(outcomes)) = (mounted, &result) {
            let response = crate::effects::EventResponse::from_process_results(outcomes, "Svc", "FRAME");
            for item in kernel.live_items_of(&response, None) {
                kernel.live_publish(&item);
            }
        }
        let _ = told_frame.send(result);
    }
    let mut completions = Vec::new();
    let expected = usize::from(deferred_store) + 1;
    while completions.len() < expected {
        match heard.recv_timeout(SETTLE) {
            Ok(result) => completions.push(result.map(|_| ())),
            Err(_) => break,
        }
    }
    // Every sent delivery is reported too, in no fixed order: a page is read once the reports have gone quiet.
    if mounted.is_some() {
        while let Ok(result) = heard.recv_timeout(Duration::from_millis(500)) {
            completions.push(result.map(|_| ()));
        }
    }
    let mut pushed = Vec::new();
    if let Some(stream) = stream.as_mut() {
        while let Some(frame) = stream.next(&kernel).expect("the stream reads") {
            pushed.push(frame.item.event);
        }
    }
    let owner = store
        .find("Mirror", "seen")
        .expect("the mirror reads")
        .map(|row| value_to_json(&row)["batch"]["ops"][0]["data"]["ownerId"].as_str().map(str::to_string))
        .unwrap_or_default();
    let desk = {
        let at = kernel.host_turn(Some(viewer));
        at.snapshot_trait("Desk", None).state
    };
    std::mem::forget(handles);
    Seen { owner, completions, desk, pushed }
}

/// The deferred store driver holding on the plain keyed form, which the kernel runs itself.
fn own_hold_program(framed: bool) -> orbital_core_base::schema::types::OrbitalSchema {
    let mut schema = value_to_json(&orbital_core_base::value_serialize::to_value(&program(true, framed)).expect("serializes"));
    let hold = json!(["program/dispatch", "Rows.RowsDriver.HOLD", {}, { "key": "@payload.key", "emit": { "success": "DRV_GOT", "failure": "NOPE" } }]);
    let orbitals = schema["orbitals"].as_array_mut().expect("orbitals");
    let rows = orbitals.iter_mut().find(|orbital| orbital["name"] == "Rows").expect("Rows");
    rows["traits"][0]["stateMachine"]["transitions"][0]["effects"][1] = hold;
    from_json_value(&schema).expect("the schema parses")
}

/// EXEC-CONC-14: a driver's own dispatch while a frame's cascade waits on it ends, answered or refused; it never hangs.
#[test]
fn a_store_driver_dispatching_to_itself_under_a_framed_write_ends() {
    let seen = bounded_named("the framed write waiting on a store driver that dispatches to itself", || {
        drive_schema(own_hold_program(true), true, true, "tab-a", true, "k1")
    });
    assert!(seen.completions.iter().all(Result::is_ok), "a dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("anonymous"), "completions: {:?}", seen.completions);
}

#[test]
fn control_a_store_driver_dispatching_to_itself_under_the_viewers_own_completion_ends() {
    let seen = bounded_named("the viewer's completion waiting on a store driver that dispatches to itself", || {
        drive_schema(own_hold_program(false), true, false, "tab-a", true, "k1")
    });
    assert!(seen.completions.iter().all(Result::is_ok), "a dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("u1"), "completions: {:?}", seen.completions);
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

/// A keyed row remembers no viewer: a frame naming no session is a signed-out visitor, whoever opened the row.
#[test]
fn a_frame_no_viewer_asked_for_answers_the_viewers_keyed_row_and_its_cascade_writes_as_a_visitor() {
    let seen = run(true, true, "tab-a", true);
    assert!(seen.completions.iter().all(Result::is_ok), "a dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("anonymous"), "completions: {:?}", seen.completions);
}

#[test]
fn control_a_frame_answering_an_anonymous_viewers_keyed_row_writes_as_the_anonymous_viewer() {
    let seen = run(true, true, "tab-b", false);
    assert!(seen.completions.iter().all(Result::is_ok), "a dispatch failed: {:?}", seen.completions);
    assert_eq!(seen.owner.as_deref(), Some("anonymous"), "completions: {:?}", seen.completions);
}

/// The run of a framed answer with `tab-a`'s route page mounting `mounted`.
fn run_on_page(mounted: &'static [&'static str], ask_key: &str) -> Seen {
    let ask_key = ask_key.to_string();
    bounded(move || drive_page(screen_program(), true, true, "tab-a", true, &ask_key, Some(mounted)))
}

/// The framed program whose Home page also places `Screen`, a browser-run listener of BUILT: `Desk` runs on the server.
fn screen_program() -> orbital_core_base::schema::types::OrbitalSchema {
    let mut schema = value_to_json(&orbital_core_base::value_serialize::to_value(&program(true, true)).expect("serializes"));
    let screen = json!({ "name": "Screen", "linkedEntity": "Visit", "dispatch": "client",
        "listens": [{ "event": "BUILT", "triggers": "HEARD", "source": { "kind": "orbital", "orbital": "Llm", "trait": "Answerer" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } });
    let viewer = &mut schema["orbitals"][0];
    viewer["traits"].as_array_mut().expect("traits").push(screen);
    viewer["pages"][0]["traits"].as_array_mut().expect("page traits").push(json!({ "ref": "Screen" }));
    from_json_value(&schema).expect("the schema parses")
}

/// The box's shape (std-drawing, 2026-12-08): a frame's cascade reaches the page whose mounted trait listens, whichever
/// owner kernel the answer's row runs on. The frame names no session, so it steps no viewer's instance in the server.
#[test]
fn an_answer_on_any_keyed_row_is_pushed_to_the_page_that_listens() {
    let missed: Vec<String> = (0..24)
        .map(|n| format!("k{n}"))
        .filter(|key| {
            let seen = run_on_page(&["Desk", "Screen"], key);
            assert_eq!(seen.desk, "asking", "no remembered viewer is stepped for {key}");
            !seen.pushed.iter().any(|event| event == "BUILT")
        })
        .collect();
    assert!(missed.is_empty(), "BUILT never reached the viewer's page for keys {missed:?}");
}

#[test]
fn control_a_page_mounting_no_listener_is_pushed_nothing() {
    let seen = run_on_page(&[], "k1");
    assert!(!seen.pushed.iter().any(|event| event == "BUILT"), "pushed: {:?}", seen.pushed);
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
    due: crate::tick_clock::DueTicks,
    /// The boot trait's state after the host's tick pass ran the due ticks: `fired` when the deadline fired.
    answerer: String,
}

fn run_deadline(in_completion: bool, ask_key: &str) -> Fired {
    let ask_key = ask_key.to_string();
    bounded(move || drive_deadline(in_completion, &ask_key))
}

fn drive_deadline(in_completion: bool, ask_key: &str) -> Fired {
    let config = KernelConfig {
        substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
        ..crate::support::threads_config()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(deadline_program(in_completion)).expect("registered");
    let handles = Arc::new(crate::os_host::OsHandles::default());
    let native = Arc::new(
        crate::native_host::NativeHost::new(
            store.clone(),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate_later(Some(Arc::new(|_: &str, _: &[Value], _: &crate::resumable::Asker| {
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
        native,
        Arc::new(move |_: &CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            let _ = told.lock().unwrap().send(result.map(|_| ()).map_err(|e| e.to_string()));
        }),
    ));
    handles.completions.set_sink(sink.clone());
    {
        let at = kernel.host_turn(Some("tab-a"));
        at.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        let go = from_json_value(&json!({ "key": ask_key })).unwrap();
        let progress = at.start_dispatch("Desk", None, "GO", go, None, None).expect("GO started");
        sink.drive(progress).expect("GO ran");
    }
    heard.recv_timeout(SETTLE).expect("the answer ran").expect("the answer's dispatch");
    let armed = kernel.next_deadline_ms();
    std::thread::sleep(Duration::from_millis(60));
    let due = kernel.due_deadline_ticks();
    for crate::tick_clock::TickRef { trait_name, tick } in &due {
        let progress = kernel.host_turn(None).start_dispatch_tick(trait_name, None, tick).expect("the tick started");
        sink.drive(progress).expect("the tick ran");
    }
    let answerer = kernel.host_turn(None).snapshot_trait("Answerer", None).state;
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

/// A boot trait that answers the viewer's ask in the step the ask reaches it, with no I/O (std-drawing's path builder
/// refusing a second build as busy, 2026-12-08); `held`: it answers after a deferred completion instead.
fn reply_program(held: bool) -> orbital_core_base::schema::types::OrbitalSchema {
    let state = |name: &str| json!({ "name": name, "isInitial": true });
    let answer = json!(["emit", "BUILT", {}]);
    let transitions = if held {
        json!([
            { "from": "ready", "to": "ready", "event": "CALL", "effects": [hold("Llm.Answerer.HOLD", "ANSWERED")] },
            { "from": "ready", "to": "ready", "event": "ANSWERED", "effects": [answer] }
        ])
    } else {
        json!([{ "from": "ready", "to": "ready", "event": "CALL", "effects": [answer] }])
    };
    from_json_value(&json!({ "name": "viewer-reply", "typeContractVersion": 1, "orbitals": [
        { "name": "Viewer", "entity": { "name": "Visit", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Desk", "linkedEntity": "Visit",
              "listens": [{ "event": "BUILT", "triggers": "HEARD", "source": { "kind": "orbital", "orbital": "Llm", "trait": "Answerer" } }],
              "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [state("idle"), { "name": "asking" }, { "name": "heard" }], "transitions": [
                  { "from": "idle", "to": "asking", "event": "GO", "effects": [["emit", "ASK", { "key": "@payload.key" }]] },
                  { "from": "asking", "to": "heard", "event": "HEARD" }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Desk" }] }] },
        { "name": "Llm", "entity": { "name": "Call", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Answerer", "linkedEntity": "Call",
              "listens": [{ "event": "ASK", "triggers": "CALL", "source": { "kind": "orbital", "orbital": "Viewer", "trait": "Desk" } }],
              "emits": [{ "event": "BUILT", "scope": "external", "payloadSchema": [] }],
              "stateMachine": { "states": [state("ready")], "events": [{ "key": "HOLD", "name": "HOLD", "input": true }], "transitions": transitions } }],
          "pages": [{ "name": "LlmBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "Answerer" }] }] }
    ] }))
    .expect("the schema parses")
}

/// The viewer's Desk state once the boot trait's answer settled.
fn run_reply(held: bool, viewer: &str) -> String {
    let viewer = viewer.to_string();
    bounded(move || drive_reply(held, &viewer))
}

fn drive_reply(held: bool, viewer: &str) -> String {
    let config = KernelConfig {
        substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
        ..crate::support::threads_config()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(reply_program(held)).expect("registered");
    let handles = Arc::new(crate::os_host::OsHandles::default());
    let native = Arc::new(
        crate::native_host::NativeHost::new(
            store.clone(),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate_later(Some(Arc::new(|_: &str, _: &[Value], _: &crate::resumable::Asker| {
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
        native,
        Arc::new(move |_: &CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            let _ = told.lock().unwrap().send(result.map(|_| ()).map_err(|e| e.to_string()));
        }),
    ));
    handles.completions.set_sink(sink.clone());
    {
        let at = kernel.host_turn(Some(viewer));
        at.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        let go = from_json_value(&json!({ "key": "k1" })).unwrap();
        let progress = at.start_dispatch("Desk", None, "GO", go, None, None).expect("GO started");
        sink.drive(progress).expect("GO ran");
    }
    if held {
        heard.recv_timeout(SETTLE).expect("the answer ran").expect("the answer's dispatch");
    }
    let desk = {
        let at = kernel.host_turn(Some(viewer));
        at.snapshot_trait("Desk", None).state
    };
    std::mem::forget(handles);
    desk
}

/// The box's lost refusal (std-drawing, 2026-12-08): a boot trait's answer in the step the viewer's ask reached it never
/// reached the asking viewer's page trait.
#[test]
fn a_boot_traits_answer_in_the_viewers_own_dispatch_reaches_the_asking_viewers_page_trait() {
    let missed: Vec<String> = (0..24).map(|n| format!("tab-{n}")).filter(|viewer| run_reply(false, viewer) != "heard").collect();
    assert!(missed.is_empty(), "BUILT never reached the Desk of viewers {missed:?}");
}

/// Control: the same answer after a deferred completion reaches the asking viewer's page trait.
#[test]
fn control_a_boot_traits_answer_after_a_completion_reaches_the_asking_viewers_page_trait() {
    let missed: Vec<String> = (0..24).map(|n| format!("tab-{n}")).filter(|viewer| run_reply(true, viewer) != "heard").collect();
    assert!(missed.is_empty(), "BUILT never reached the Desk of viewers {missed:?}");
}

/// A boot trait that holds one call at a time: a second viewer's ask while the first is held is answered at once (busy).
fn busy_program() -> orbital_core_base::schema::types::OrbitalSchema {
    let state = |name: &str| json!({ "name": name, "isInitial": true });
    let mut schema = value_to_json(&orbital_core_base::value_serialize::to_value(&reply_program(true)).expect("serializes"));
    schema["orbitals"][1]["traits"][0]["stateMachine"] = json!({
        "states": [state("ready"), { "name": "busy" }],
        "events": [{ "key": "HOLD", "name": "HOLD", "input": true }],
        "transitions": [
            { "from": "ready", "to": "busy", "event": "CALL", "effects": [hold("Llm.Answerer.HOLD", "ANSWERED")] },
            { "from": "busy", "to": "busy", "event": "CALL", "effects": [["emit", "BUILT", {}]] },
            { "from": "busy", "to": "ready", "event": "ANSWERED", "effects": [["emit", "BUILT", {}]] }
        ]
    });
    from_json_value(&schema).expect("the schema parses")
}

/// The second viewer's Desk state right after its ask, while the first viewer's call is still held.
fn run_busy(first: &str, second: &str) -> String {
    let (first, second) = (first.to_string(), second.to_string());
    bounded(move || drive_busy(&first, &second))
}

fn drive_busy(first: &str, second: &str) -> String {
    let config = KernelConfig {
        substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
        ..crate::support::threads_config()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(busy_program()).expect("registered");
    let handles = Arc::new(crate::os_host::OsHandles::default());
    let native = Arc::new(
        crate::native_host::NativeHost::new(
            store.clone(),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate_later(Some(Arc::new(|_: &str, _: &[Value], _: &crate::resumable::Asker| {
            Box::new(|| {
                std::thread::sleep(Duration::from_millis(500));
                Ok(from_json_value(&json!({ "ok": true })).unwrap())
            }) as crate::native_host::SubstrateWork
        }) as Arc<crate::native_host::SubstrateLater>)),
    );
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    for viewer in [first, second] {
        let at = kernel.host_turn(Some(viewer));
        at.bind_test_identity(from_json_value(&json!({ "id": viewer })).unwrap());
        let go = from_json_value(&json!({ "key": viewer })).unwrap();
        let progress = at.start_dispatch("Desk", None, "GO", go, None, None).expect("GO started");
        sink.drive(progress).expect("GO ran");
    }
    let desk = {
        let at = kernel.host_turn(Some(second));
        at.snapshot_trait("Desk", None).state
    };
    std::mem::forget(handles);
    desk
}

/// The box's lost busy refusal (std-drawing, 2026-12-08): a second viewer asking while the first viewer's call is held hears
/// the boot trait's answer at once.
#[test]
fn a_second_viewers_ask_while_the_first_is_held_is_answered_to_the_second_viewer() {
    let missed: Vec<String> = (0..24)
        .map(|n| format!("tab-b{n}"))
        .filter(|second| run_busy("tab-a", second) != "heard")
        .collect();
    assert!(missed.is_empty(), "the busy answer never reached the Desk of viewers {missed:?}");
}

/// How the asking viewer's session fares while the boot trait's two chained calls run.
#[derive(Clone, Copy, PartialEq)]
enum Away {
    /// The tab stays connected.
    Never,
    /// The tab's only live stream drops after its ask, and a quiet check runs while the first call's answer is being
    /// delivered (a tick pass on another thread, std-drawing's hidden tab, 2026-12-08).
    StreamDropsMidway,
    /// The session is freed before the first call answers.
    Freed,
}

/// A boot trait that answers the viewer's ask after two chained calls, as std-drawing's path builder does; the viewer's
/// Desk also hears BUILT from `idle`, so a reply stepped from rebuilt defaults shows as `heard`.
fn chained_program(heard_from_idle: bool) -> orbital_core_base::schema::types::OrbitalSchema {
    let state = |name: &str| json!({ "name": name, "isInitial": true });
    let mut schema = value_to_json(&orbital_core_base::value_serialize::to_value(&reply_program(true)).expect("serializes"));
    schema["orbitals"][1]["traits"][0]["stateMachine"] = json!({
        "states": [state("ready")],
        "events": [{ "key": "HOLD", "name": "HOLD", "input": true }],
        "transitions": [
            { "from": "ready", "to": "ready", "event": "CALL", "effects": [hold("Llm.Answerer.HOLD", "ANSWERED")] },
            { "from": "ready", "to": "ready", "event": "ANSWERED",
              "effects": [hold_keyed("Llm.Answerer.HOLD", "k2", "ANSWERED2")] },
            { "from": "ready", "to": "ready", "event": "ANSWERED2", "effects": [["emit", "BUILT", {}]] }
        ]
    });
    if heard_from_idle {
        if let Some(transitions) = schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut() {
            transitions.push(json!({ "from": "idle", "to": "heard", "event": "HEARD" }));
        }
    }
    // The Desk tells the program once it has heard. The program's Witness outlives the tab's session, so what it holds
    // shows the reply reached the Desk whether or not the session has ended since (a dropped session ends when the work
    // owed to it has, EXEC-DIST-9).
    let desk = &mut schema["orbitals"][0]["traits"][0];
    if let Some(emits) = desk["emits"].as_array_mut() {
        emits.push(json!({ "event": "DONE", "scope": "external", "payloadSchema": [] }));
    }
    if let Some(transitions) = desk["stateMachine"]["transitions"].as_array_mut() {
        for transition in transitions.iter_mut().filter(|transition| transition["event"] == "HEARD") {
            transition["effects"] = json!([["emit", "DONE", {}]]);
        }
    }
    let llm = &mut schema["orbitals"][1];
    if let Some(traits) = llm["traits"].as_array_mut() {
        traits.push(json!({ "name": "Witness", "linkedEntity": "Call",
            "listens": [{ "event": "DONE", "triggers": "TOLD", "source": { "kind": "orbital", "orbital": "Viewer", "trait": "Desk" } }],
            "stateMachine": { "states": [state("waiting"), { "name": "told" }], "transitions": [{ "from": "waiting", "to": "told", "event": "TOLD" }] } }));
    }
    if let Some(mounted) = llm["pages"][0]["traits"].as_array_mut() {
        mounted.push(json!({ "ref": "Witness" }));
    }
    from_json_value(&schema).expect("the schema parses")
}

struct Chained {
    desk: String,
    ended: bool,
    /// The program's Witness heard the Desk: the reply reached the Desk, whether or not the session has ended since.
    told: bool,
    /// The quiet check that ran while an answer was being delivered ended the session.
    freed_at_check: bool,
}

fn run_chained(away: Away, viewer: &str) -> Chained {
    let viewer = viewer.to_string();
    bounded(move || drive_chained(away, &viewer))
}

fn drive_chained(away: Away, viewer: &str) -> Chained {
    let config = KernelConfig {
        substrate_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::SubstrateHandler>),
        ..crate::support::threads_config()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(chained_program(away == Away::Freed)).expect("registered");
    let handles = Arc::new(crate::os_host::OsHandles::default());
    let native = Arc::new(
        crate::native_host::NativeHost::new(
            store.clone(),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            crate::os_host::OsGrants::default(),
            handles.clone(),
        )
        .with_substrate_later(Some(Arc::new(|_: &str, _: &[Value], _: &crate::resumable::Asker| {
            Box::new(|| {
                std::thread::sleep(Duration::from_millis(20));
                Ok(from_json_value(&json!({ "ok": true })).unwrap())
            }) as crate::native_host::SubstrateWork
        }) as Arc<crate::native_host::SubstrateLater>)),
    );
    let (told, heard) = std::sync::mpsc::channel::<Result<(), String>>();
    let told = std::sync::Mutex::new(told);
    let asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let checking = kernel.clone();
    let tab = viewer.to_string();
    let freed_at_check = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let freed = freed_at_check.clone();
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        crate::os_host::completion::answers(move |ask: &_, request: &crate::resumable::IoRequest| {
            if matches!(request, crate::resumable::IoRequest::Substrate { .. })
                && asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1
                && away == Away::StreamDropsMidway
            {
                checking.free_quiet_sessions();
                // This check's own verdict: a dropped session ends once the work owed to it has (EXEC-DIST-9), so
                // whether it has ended by the run's end says nothing about this moment.
                freed.store(checking.session_ended(&tab), std::sync::atomic::Ordering::SeqCst);
            }
            native.answer(ask, request)
        }),
        Arc::new(move |_: &CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            let _ = told.lock().unwrap().send(result.map(|_| ()).map_err(|e| e.to_string()));
        }),
    ));
    handles.completions.set_sink(sink.clone());
    kernel.set_session_pending(Arc::new(crate::os_host::completion::OsSessionPending::new(handles.completions.clone(), sink.clone())));
    let stream = kernel.open_session_stream(viewer);
    {
        let at = kernel.host_turn(Some(viewer));
        at.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        let go = from_json_value(&json!({ "key": "k1" })).unwrap();
        let progress = at.start_dispatch("Desk", None, "GO", go, None, None).expect("GO started");
        sink.drive(progress).expect("GO ran");
    }
    match away {
        Away::Never => std::mem::forget(stream),
        Away::StreamDropsMidway => {
            drop(stream);
            kernel.settle_host_work();
        }
        Away::Freed => {
            std::mem::forget(stream);
            kernel.free_session(viewer);
        }
    }
    for _ in 0..2 {
        match heard.recv_timeout(SETTLE) {
            Ok(result) => result.expect("the answer's dispatch"),
            // EXEC-DIST-9: an answer arriving for an ended session is dropped and runs nothing, so it may never be told.
            Err(_) if away == Away::Freed => break,
            Err(waited) => panic!("the answer ran: {waited}"),
        }
    }
    let ended = kernel.session_ended(viewer);
    let desk = {
        let at = kernel.host_turn(Some(viewer));
        at.snapshot_trait("Desk", None).state
    };
    // The Desk tells the program's Witness when it hears: read off the program, it outlives the tab's session.
    let witness = || kernel.program_turn().snapshot_trait("Witness", None).state == "told";
    let deadline = orbital_core_base::time_util::now_millis() + SETTLE.as_millis() as i64;
    while away != Away::Freed && !witness() && orbital_core_base::time_util::now_millis() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let told = witness();
    std::mem::forget(handles);
    Chained { desk, ended, told, freed_at_check: freed_at_check.load(std::sync::atomic::Ordering::SeqCst) }
}

/// G-CROSS-1045 (std-drawing, 2026-12-08): the tab's stream drops while the boot trait works for it, and a quiet check
/// runs while an answer is being delivered; the session is not quiet then, so the reply still reaches its Desk.
#[test]
fn a_viewers_session_is_held_while_an_answer_to_its_ask_is_being_delivered() {
    let missed: Vec<String> = (0..12)
        .map(|n| format!("tab-{n}"))
        .filter(|viewer| {
            let seen = run_chained(Away::StreamDropsMidway, viewer);
            seen.freed_at_check || !seen.told
        })
        .collect();
    assert!(missed.is_empty(), "the quiet check freed the session under its own work, or BUILT never reached the Desk, for {missed:?}");
}

/// Control: a tab that stays connected hears the reply after both calls.
#[test]
fn control_a_connected_viewer_hears_the_reply_after_two_chained_calls() {
    let seen = run_chained(Away::Never, "tab-a");
    assert!(!seen.ended && seen.desk == "heard", "desk {} ended {}", seen.desk, seen.ended);
}

/// EXEC-DIST-9: a reply for a viewer whose session has ended is dropped; it never steps the viewer's traits from
/// rebuilt defaults (std-drawing's StudioHome taking its not-building arm, 2026-12-08).
#[test]
fn a_reply_for_an_ended_session_is_dropped_not_stepped_from_defaults() {
    let seen = run_chained(Away::Freed, "tab-a");
    assert!(seen.ended, "the freed session was revived by the reply");
    assert_ne!(seen.desk, "heard", "the reply stepped the ended session's Desk from defaults");
}
