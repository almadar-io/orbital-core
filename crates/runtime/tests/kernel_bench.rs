//! Per-operation wall time of fixed kernel paths, for comparing commits: each test prints
//! `BENCH <name> <nanoseconds per operation> <operations>`, the median of five batches after a warm-up.

#[path = "support/mod.rs"]
mod support;

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::{DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{drive_blocking, BlockingHost, CallSite, DispatchError, DispatchOutcomes, HostAnswered, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::Arc;
use std::time::Instant;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

const WARM: usize = 2_000;
const BATCH: usize = 5_000;
const BATCHES: usize = 5;

fn bench(name: &str, mut op: impl FnMut(usize)) {
    for i in 0..WARM {
        op(i);
    }
    let mut per_op: Vec<u128> = (0..BATCHES)
        .map(|b| {
            let started = Instant::now();
            for i in 0..BATCH {
                op(WARM + b * BATCH + i);
            }
            started.elapsed().as_nanos() / BATCH as u128
        })
        .collect();
    per_op.sort_unstable();
    println!("BENCH {name} {} {}", per_op[BATCHES / 2], BATCH * BATCHES);
}

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn guard(field: &str) -> serde_json::Value {
    json!(["and", ["not", ["=", field, ""]], ["not", ["=", "@user.id", ""]]])
}

fn sets(field: &str) -> Vec<serde_json::Value> {
    vec![json!(["set", "@entity.n", ["+", "@entity.n", 1]]), json!(["set", "@entity.tag", field])]
}

/// `Step.STEP`: a guard and two `set`s. `Cascade.GO`: the same plus an emit `Echo` listens to.
fn step_program() -> OrbitalSchema {
    let mut cascade = sets("@payload.q");
    cascade.push(json!(["emit", "PING", { "q": "@payload.q" }]));
    from_json_value(&json!({ "name": "bench-step", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Count", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }, { "name": "tag", "type": "string", "default": "" }] },
        "traits": [
            { "name": "Step", "linkedEntity": "Count",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "STEP", "guard": guard("@payload.q"), "effects": sets("@payload.q") }] } },
            { "name": "Cascade", "linkedEntity": "Count",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "guard": guard("@payload.q"), "effects": cascade }] } },
            { "name": "Echo", "linkedEntity": "Count",
              "listens": [{ "event": "PING", "triggers": "PING", "source": { "kind": "trait", "trait": "Cascade" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "PING", "guard": guard("@payload.q"), "effects": sets("@payload.q") }] } }] }] }))
    .unwrap()
}

/// `Desk.SEND` emits `ROW`, delivered per `@payload.key` to a program-wide keyed row of `Line`.
fn keyed_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "bench-keyed", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }, { "name": "tag", "type": "string", "default": "" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "ROW", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "SEND", "effects": [["emit", "ROW", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [{ "event": "ROW", "triggers": "HIT", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "HIT", "guard": guard("@payload.key"), "effects": sets("@payload.key") }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// `Save.SAVE`: the step guard and a `persist create` the host answers.
fn store_program() -> OrbitalSchema {
    let emit = json!({ "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } });
    from_json_value(&json!({ "name": "bench-store", "typeContractVersion": 1, "orbitals": [{
        "name": "Notes",
        "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
            "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
        "traits": [{ "name": "Save", "linkedEntity": "Note",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "SAVE", "guard": guard("@payload.q"),
                  "effects": [["persist", "create", "Note", { "id": "n1", "title": "@payload.q" }, emit]] }] } }] }] }))
    .unwrap()
}

fn kernel_over(source: Arc<dyn EntitySource>, schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source, Default::default());
    kernel.register_schema(schema).unwrap();
    kernel
}

/// Start `trait_name.event` with `body` and drive it to its end, its asks answered from `store`.
fn step_on(kernel: &RuntimeKernel, store: &Arc<dyn EntitySource>, session: Option<&str>, trait_name: &str, event: &str, body: &Value) {
    let turn = kernel.host_turn(session);
    if session.is_some() {
        let (trait_name, event, body) = (trait_name.to_string(), event.to_string(), body.clone());
        let start: DispatchStart = Box::new(move |t| t.start_dispatch(&trait_name, None, &event, body, None, None));
        turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().unwrap();
        return;
    }
    let answer = |request: &IoRequest| BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(request);
    let started = turn.start_dispatch(trait_name, None, event, body.clone(), None, None).unwrap();
    drive_blocking(kernel, started, &answer).unwrap();
}

#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn bare_step() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = kernel_over(store.clone(), step_program());
    let body = payload(json!({ "q": "kernel" }));
    bench("bare_step", |_| step_on(&kernel, &store, None, "Step", "STEP", &body));
}

/// `bare_step` through the straight-through `dispatch` instead of `start_dispatch` driven to its end (design F.1).
#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn bare_step_straight() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = kernel_over(store, step_program());
    let body = payload(json!({ "q": "kernel" }));
    bench("bare_step_straight", |_| {
        let turn = kernel.program_turn();
        turn.dispatch("Step", None, "STEP", body.clone()).unwrap();
    });
}

#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn bare_cascade() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = kernel_over(store.clone(), step_program());
    let body = payload(json!({ "q": "kernel" }));
    bench("bare_cascade", |_| step_on(&kernel, &store, None, "Cascade", "GO", &body));
}

const ROWS: [&str; 4] = ["r0", "r1", "r2", "r3"];

#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn bare_keyed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = kernel_over(store.clone(), keyed_program());
    let bodies: Vec<Value> = ROWS.iter().map(|row| payload(json!({ "key": row }))).collect();
    bench("bare_keyed", |i| step_on(&kernel, &store, None, "Desk", "SEND", &bodies[i % ROWS.len()]));
}

/// `bare_step` in a named client session signed in as `u1`, so the step's `@user` is that session's identity.
#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn bare_user_step() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = kernel_over(store.clone(), step_program());
    support::identity::enable(&kernel, &[]);
    support::identity::sign_in_as(&kernel, "tab-a", "u1", json!({}));
    let body = payload(json!({ "q": "kernel" }));
    bench("bare_user_step", |_| step_on(&kernel, &store, Some("tab-a"), "Step", "STEP", &body));
}

#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn session_step() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = EmbeddedServer::new(step_program()).unwrap();
    support::identity::enable(server.kernel(), &[]);
    let signed = support::identity::sign_in_server(&server, "tab-a", "u1", json!({}));
    assert!(signed.success, "{:?}", signed.error);
    let request = EventRequest {
        event: "STEP".to_string(),
        target_trait: Some("Step".to_string()),
        client_id: Some("tab-a".to_string()),
        payload: Some(payload(json!({ "q": "kernel" }))),
        ..Default::default()
    };
    bench("session_step", |_| match server.start("Main", request.clone()).unwrap() {
        ServerProgress::Done(response) => assert!(response.success, "{:?}", response.error),
        _ => panic!("a lone runtime step never asks the host or queues"),
    });
}

#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn store_step() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let kernel = kernel_over(Arc::new(HostAnswered) as Arc<dyn EntitySource>, store_program());
    let answer = |request: &IoRequest| match request {
        IoRequest::CreateRow { data, .. } => IoAnswer::Row(Ok(data.clone())),
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(Vec::new())),
        IoRequest::QueryRows { .. } => IoAnswer::QueryUnsupported("no push-down".to_string()),
        other => panic!("unexpected {other:?}"),
    };
    let body = payload(json!({ "q": "kernel" }));
    bench("store_step", |_| {
        let turn = kernel.program_turn();
        let started = turn.start_dispatch("Save", None, "SAVE", body.clone(), None, None).unwrap();
        drive_blocking(&kernel, started, &answer).unwrap();
    });
}

/// The keyed program on a kernel whose host runs its owners, as the native server's is: each `Line` row is a scheduler's.
fn served_keyed_kernel() -> Arc<RuntimeKernel> {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = kernel_over(store.clone(), keyed_program());
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let sink = Arc::new(orbital_core_runtime::os_host::completion::KernelCompletionSink::new(
        kernel.clone(),
        Arc::new(move |ask: &_, request: &IoRequest| native.answer(ask, request)),
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    std::mem::forget(sink);
    std::mem::forget(handles);
    kernel
}

/// `bare_keyed` on a served kernel: each delivery is a call to the row's scheduler, run on a scheduler thread, and back.
#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn served_keyed() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let kernel = served_keyed_kernel();
    for row in ROWS {
        assert!(kernel.place_of_site("Line", row).is_some(), "row {row} is a scheduler's");
    }
    let bodies: Vec<Value> = ROWS.iter().map(|row| payload(json!({ "key": row }))).collect();
    bench("served_keyed", |i| {
        let turn = kernel.program_turn();
        turn.dispatch("Desk", None, "SEND", bodies[i % ROWS.len()].clone()).unwrap();
    });
}

/// `served_keyed` from two threads at once, each delivering to its own row's scheduler; the time is the wall clock of a
/// batch over every delivery both made, so a lock the two owners share shows as a number above `served_keyed`'s half.
#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn served_two_owners() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let kernel = served_keyed_kernel();
    assert_ne!(kernel.place_of_site("Line", ROWS[0]), kernel.place_of_site("Line", ROWS[1]), "rows r0 and r1 are two schedulers'");
    let bodies: Vec<Value> = ROWS[..2].iter().map(|row| payload(json!({ "key": row }))).collect();
    let run = |count: usize| {
        std::thread::scope(|scope| {
            for body in &bodies {
                let kernel = &kernel;
                scope.spawn(move || {
                    for _ in 0..count {
                        let turn = kernel.program_turn();
                        turn.dispatch("Desk", None, "SEND", body.clone()).unwrap();
                    }
                });
            }
        });
    };
    run(WARM);
    let mut per_op: Vec<u128> = (0..BATCHES)
        .map(|_| {
            let started = Instant::now();
            run(BATCH);
            started.elapsed().as_nanos() / (BATCH * bodies.len()) as u128
        })
        .collect();
    per_op.sort_unstable();
    println!("BENCH served_two_owners {} {}", per_op[BATCHES / 2], BATCH * bodies.len() * BATCHES);
}

/// A clean mid-size program: 24 traits, each with four guarded transitions of a `let`, two `set`s, an `if` and a
/// `render-ui` of a small tree, over one entity of eight fields.
fn mid_size_program() -> OrbitalSchema {
    let card = |label: &str| json!({ "type": "stack", "children": [
        { "type": "typography", "content": ["str/concat", label, ": ", "@entity.n"] },
        { "type": "button", "label": "Next", "event": "STEP", "disabled": ["<", "@entity.n", 0] },
        { "type": "badge", "content": ["if", [">", ["array/len", "@entity.tags"], 2], "many", "few"] }] });
    let transition = |event: &str| json!({ "from": "idle", "to": "idle", "event": event,
        "guard": ["and", ["not", ["=", "@payload.q", ""]], [">=", "@entity.n", 0]],
        "effects": [
            ["let", [["next", ["+", "@entity.n", 1]]], ["set", "@entity.n", "@next"]],
            ["set", "@entity.tags", ["array/append", "@entity.tags", "@payload.q"]],
            ["if", [">", "@entity.n", 10], ["emit", "BIG", { "n": "@entity.n" }], ["emit", "SMALL", { "n": "@entity.n" }]],
            ["render-ui", "main", card(event)]] });
    let transitions: Vec<serde_json::Value> = ["A", "B", "C", "D"].into_iter().map(transition).collect();
    let traits: Vec<serde_json::Value> = (0..24)
        .map(|i| json!({ "name": format!("T{i}"), "linkedEntity": "Count", "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": transitions.clone() } }))
        .collect();
    from_json_value(&json!({ "name": "bench-load", "typeContractVersion": 1, "orbitals": [{
        "name": "Main",
        "entity": { "name": "Count", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 },
            { "name": "tags", "type": "array", "items": { "type": "string" }, "default": [] },
            { "name": "label", "type": "string", "default": "" }, { "name": "on", "type": "boolean", "default": false },
            { "name": "at", "type": "instant", "default": "1970-01-01T00:00:00Z" }, { "name": "score", "type": "number", "default": 1 },
            { "name": "kind", "type": "string", "values": ["a", "b"], "default": "a" }] },
        "traits": traits }] }))
    .unwrap()
}

/// Registration of `mid_size_program` in a fresh kernel, with the check at load off and on (`BENCH` lines in the same
/// format; fewer operations, a registration being far costlier than a step), and the walk alone.
#[test]
#[ignore = "G-ORBITAL-CORE-259: benchmark, run by name"]
fn load_check_register() {
    use orbital_core_runtime::config::{KernelConfig, LoadCheck};
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let program = mid_size_program();
    assert!(orbital_core_runtime::kernel::load_check::check(&program).is_empty(), "the bench program is clean");
    let time = |name: &str, op: &dyn Fn()| {
        const WARM: usize = 20;
        const BATCH: usize = 200;
        for _ in 0..WARM {
            op();
        }
        let mut per_op: Vec<u128> = (0..BATCHES)
            .map(|_| {
                let started = Instant::now();
                for _ in 0..BATCH {
                    op();
                }
                started.elapsed().as_nanos() / BATCH as u128
            })
            .collect();
        per_op.sort_unstable();
        println!("BENCH {name} {} {}", per_op[BATCHES / 2], BATCH * BATCHES);
    };
    let register = |mode: LoadCheck| {
        let program = program.clone();
        move || {
            let kernel = RuntimeKernel::new(
                RuntimeEnvironment::Server,
                Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
                KernelConfig { load_check: mode, ..KernelConfig::default() },
            );
            kernel.register_schema(program.clone()).unwrap();
        }
    };
    time("load_check_register_off", &register(LoadCheck::Off));
    time("load_check_register_report", &register(LoadCheck::Report));
    time("load_check_walk", &|| assert!(orbital_core_runtime::kernel::load_check::check(&program).is_empty()));
}





