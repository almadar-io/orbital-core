//! EXEC-CONC-13 (owner 2026-11-30 night, P-058 step 4c): a viewer's unit on a keyed row is a call to the row's owner.
//! The row's kernel steps exactly that unit and replies with what it did; the viewer's dispatch, which keeps its own
//! kernel's thread meanwhile, applies the reply where it popped the unit. Each test has a twin on one kernel with no
//! owners, which steps the unit in place.
use orbital_core_base::effect_types::Effect;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::OsCompletionSink;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

/// Wait for `ready`: a state another thread is about to reach, never a duration that is asserted on.
fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A viewer's `View` sends `WORK`, `BREAK_ROW` and `ASKW` to the keyed row `Line`. `WORK` writes the row and has the row
/// emit `FINISH` to itself, whose step reports what the first wrote and its `@prevEvents` as `DONE`, which `View`
/// records. `BREAK` sends the row `BREAK_ROW` (a name `View` has no arm for, so its own arm does not hear it, EXEC-TICK-2),
/// whose step emits a `DONE` its declaration refuses. `ASKW` makes the row ask a keyed `os/wait`.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "called", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number", "default": 0 }, { "name": "prev", "type": "number", "default": 0 }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [
                { "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }] },
                { "event": "BREAK_ROW", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "text", "type": "string" }] },
                { "event": "ASKW", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
            "listens": [{ "event": "DONE", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Line" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "READ" },
                { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "WORK", { "key": "@payload.key", "n": "@payload.n" }]] },
                { "from": "idle", "to": "idle", "event": "BREAK", "effects": [["emit", "BREAK_ROW", { "key": "@payload.key", "text": "@payload.text" }]] },
                { "from": "idle", "to": "idle", "event": "ASKROW", "effects": [["emit", "ASKW", { "key": "@payload.key" }]] },
                { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.sum"], ["set", "@entity.prev", "@payload.prev"]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }, { "name": "hits", "type": "number", "default": 0 }] },
        "traits": [{ "name": "Line", "linkedEntity": "Job",
            "emits": [{ "event": "FINISH" }, { "event": "DONE", "scope": "external", "payloadSchema": [{ "name": "sum", "type": "number" }, { "name": "prev", "type": "number" }] }],
            "listens": [
                { "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } },
                { "event": "BREAK_ROW", "triggers": "BAD", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } },
                { "event": "ASKW", "triggers": "ASKW", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "working" }, { "name": "asking" }], "transitions": [
                { "from": "idle", "to": "working", "event": "WORK", "effects": [
                    ["set", "@entity.sum", ["*", "@payload.n", 2]],
                    ["set", "@entity.hits", ["+", "@entity.hits", 1]],
                    ["render-ui", "main", { "type": "stack", "children": [] }],
                    ["emit", "FINISH", {}]] },
                { "from": "working", "to": "idle", "event": "FINISH", "effects": [["emit", "DONE", { "sum": "@entity.sum", "prev": ["array/len", "@prevEvents"] }]] },
                { "from": "idle", "to": "idle", "event": "BAD", "effects": [["emit", "DONE", { "sum": "@payload.text", "prev": 0 }]] },
                { "from": "idle", "to": "asking", "event": "ASKW", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "WAITED" } }]] },
                { "from": "asking", "to": "idle", "event": "WAITED" }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }]
    }] }))
    .unwrap()
}

/// The program on a kernel whose host runs its owners: every keyed, routed `os/*` ask defers and is recorded with its
/// call site, and every completion's run is reported as its event and the client it reached.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    ran: Arc<Mutex<Vec<(String, Option<String>)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served() -> Served {
    served_with(program())
}

fn served_with(schema: OrbitalSchema) -> Served {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let asked = Arc::clone(&asked);
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            other => native.answer(ask, other),
        })
    };
    let ran: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let ran = Arc::clone(&ran);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, client: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {
            ran.lock().unwrap().push((event.to_string(), client.map(str::to_string)));
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, ran, _handles: handles }
}

fn unserved() -> Arc<RuntimeKernel> {
    crate::support::TestKernel::server().register(program())
}

fn in_session(kernel: &RuntimeKernel, session: &str, event: &str, body: serde_json::Value) -> Result<DispatchOutcomes, String> {
    let turn = kernel.host_turn(Some(session));
    crate::support::door::run(&turn, "View", None, event, payload(body)).map_err(|e| e.to_string())
}

fn hit(kernel: &RuntimeKernel, session: &str, key: &str, n: u64) -> DispatchOutcomes {
    in_session(kernel, session, "HIT", json!({ "key": key, "n": n })).expect("HIT ran")
}

/// What `session`'s `View` holds in `name`, read by a no-op `READ`.
fn view_field(kernel: &RuntimeKernel, session: &str, name: &str) -> serde_json::Value {
    let outcomes = in_session(kernel, session, "READ", json!({})).expect("READ ran");
    let (_, result) = outcomes.iter().find(|(t, _)| t == "View").expect("View read");
    serde_json::to_value(result.entity_data.to_value()).unwrap()[name].clone()
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

fn calls_closed(kernel: &RuntimeKernel) -> bool {
    table(kernel, "ownerCallsOpen") == 0 && table(kernel, "ownerCallersWaiting") == 0
}

fn label(point: &str) -> &str {
    point.split(':').next().unwrap_or_default()
}

// EXEC-QUEUE-3: a delivery whose `with` fails is refused where the row's unit is called, and no row is made for it.
#[test]
fn a_called_unit_refuses_a_failing_with_and_makes_no_row() {
    let mut schema = serde_json::to_value(program()).unwrap();
    schema["orbitals"][1]["traits"][0]["listens"][0]["payloadMapping"] = json!({ "n": ["+", 1, "x"] });
    let served = served_with(from_json_value(&schema).unwrap());
    let refused = in_session(&served.kernel, "s1", "HIT", json!({ "key": "k1", "n": 3 })).unwrap_err();
    assert!(refused.contains("mapping-failed"), "{refused}");
    assert!(served.kernel.entity_source().find("Job", "k1").unwrap().is_none());
    until("no call is left open", || calls_closed(&served.kernel));
}

// The unit of a viewer's dispatch that steps a keyed row runs on the row's kernel, never on the viewer's session kernel.
#[test]
fn a_viewers_unit_on_a_keyed_row_steps_on_the_rows_kernel() {
    let served = served();
    let schedule = Schedule::new();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    hit(&served.kernel, "s1", "k1", 3);
    let begins: Vec<String> = schedule.passed().into_iter().filter(|p| p.ends_with(":unit-begin")).collect();
    let session = label(&begins[0]).to_string();
    assert!(session.starts_with("scheduler-"), "the viewer's own unit steps on its session kernel: {begins:?}");
    assert!(
        begins.iter().any(|p| label(p) != session && label(p) != "program"),
        "every unit of the viewer's dispatch stepped on its session kernel, the row's on none of its own: {begins:?}"
    );
    until("no call is left open", || calls_closed(&served.kernel));
}

// session -> row -> row -> session: the row's second step reads what its first (called) step wrote, and the viewer's
// last step reads what the row reported.
#[test]
fn a_session_to_row_to_session_cascade_reads_what_the_rows_steps_wrote() {
    let served = served();
    for kernel in [Arc::clone(&served.kernel), unserved()] {
        hit(&kernel, "s1", "k1", 3);
        assert_eq!(view_field(&kernel, "s1", "seen"), json!(6), "the viewer saw the sum the row's first step wrote");
    }
}

// The viewer's response carries the row's outcomes, their render and their emits, in step order.
#[test]
fn the_viewers_response_carries_the_rows_outcomes_renders_and_emits() {
    let served = served();
    let shape = |outcomes: &DispatchOutcomes| -> Vec<(String, String, String, bool, Vec<String>)> {
        outcomes
            .iter()
            .map(|(t, r)| {
                let effects = r.effect_results.iter().map(|e| match &e.effect {
                    Effect::RenderUi { slot, .. } => format!("render:{slot}"),
                    Effect::Emit { event, .. } => format!("emit:{event}"),
                    _ => "other".to_string(),
                });
                (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone(), r.executed, effects.collect())
            })
            .collect()
    };
    let called = shape(&hit(&served.kernel, "s1", "k1", 2));
    let in_place = shape(&hit(&unserved(), "s1", "k1", 2));
    assert_eq!(called, in_place, "the called path's outcomes differ from one kernel stepping the row in place");
    let line: Vec<_> = called.iter().filter(|(t, ..)| t == "Line").collect();
    assert!(line.iter().any(|(_, event, _, _, effects)| event == "WORK" && effects.iter().any(|e| e == "render:main")), "the row's render is in the response: {called:?}");
    assert!(line.iter().any(|(_, event, _, _, effects)| event == "FINISH" && effects.iter().any(|e| e == "emit:DONE")), "the row's emit is in the response: {called:?}");
    assert!(called.iter().any(|(t, event, ..)| t == "View" && event == "SAW"), "the viewer's step after the row's is in the response: {called:?}");
}

// A called unit whose step asks the host (the row's own reads and writes) is answered and replayed on the row's owner
// inside a resumable dispatch, and the caller's row drops that read the row park and replay as any unit does.
#[test]
fn a_called_unit_that_asks_the_host_runs_in_a_resumable_dispatch() {
    let served = served();
    {
        let turn = served.kernel.host_turn(Some("s1"));
        let start: DispatchStart = event_start("View".into(), None, "HIT".into(), payload(json!({ "key": "k4", "n": 5 })), None, None, None);
        turn.post_dispatch(ViewerDispatch::new(Some("tab-1".to_string()), None, start), PostTo::Viewer).wait().expect("HIT ran to its end");
    }
    assert_eq!(view_field(&served.kernel, "s1", "seen"), json!(10), "the viewer saw what the called row wrote");
    until("no call is left open", || calls_closed(&served.kernel));
}

// `@prevEvents` of a row across two called steps of one dispatch is what one kernel stepping them in place gives.
#[test]
fn a_rows_prev_events_across_two_calls_are_what_the_in_place_step_gives() {
    let served = served();
    let seen: Vec<serde_json::Value> = [Arc::clone(&served.kernel), unserved()]
        .into_iter()
        .map(|kernel| {
            hit(&kernel, "s1", "k1", 1);
            view_field(&kernel, "s1", "prev")
        })
        .collect();
    assert!(seen[0].as_f64().is_some_and(|prev| prev >= 1.0), "the row's second step did not see its earlier deliveries: {}", seen[0]);
    assert_eq!(seen[0], seen[1], "twin: one kernel stepping in place saw the same");
}

// EXEC-CONC-13 (owner 2026-11-30, Q1): while a session's dispatch waits on its call to a row whose kernel is held, a
// second dispatch of the same session does not step.
#[test]
fn a_sessions_second_dispatch_waits_while_its_first_waits_on_a_call_to_a_held_row() {
    let served = served();
    let kernel = Arc::clone(&served.kernel);
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let first = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || in_session(&kernel, "s1", "HIT", json!({ "key": "k1", "n": 3 })))
    };
    let seed = schedule.await_parked(1)[0].clone();
    let session = label(&seed).to_string();
    schedule.let_pass(&session);
    schedule.allow(&seed);
    let deadline = Instant::now() + Duration::from_secs(30);
    let row_point = loop {
        if let Some(point) = schedule.await_parked(1).into_iter().find(|p| label(p) != session) {
            break point;
        }
        assert!(Instant::now() < deadline, "the row's unit never stopped on a kernel of its own");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(row_point.ends_with(":unit-begin"), "the call is held at the row's unit: {row_point}");
    let session_units = |schedule: &Schedule| schedule.passed().iter().filter(|p| **p == format!("{session}:unit-begin")).count();
    let stepped_before = session_units(&schedule);
    let second = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || in_session(&kernel, "s1", "READ", json!({})))
    };
    until("one call is open and its caller waits on it", || table(&kernel, "ownerCallsOpen") == 1 && table(&kernel, "ownerCallersWaiting") == 1);
    assert!(!second.is_finished(), "the session's second dispatch ran while its first waited on a call");
    assert_eq!(session_units(&schedule), stepped_before, "the session stepped a unit while its dispatch waited on a call");
    schedule.run_free();
    first.join().unwrap().expect("the first dispatch ended");
    second.join().unwrap().expect("the second dispatch ran once the first had ended");
    until("no call is left open", || calls_closed(&kernel));
}

// Control: detached work on a keyed row is still a message to the row's owner, never a call.
#[test]
fn control_detached_work_on_a_keyed_row_is_still_sent() {
    let served = served();
    let outcomes = crate::support::door::run(&served.kernel.host_turn(Some("s1")).detached(), "View", None, "HIT", payload(json!({ "key": "k9", "n": 2 }))).expect("HIT ran");
    assert!(!outcomes.iter().any(|(t, _)| t == "Line"), "a detached dispatch stepped the row itself");
    until("the row's owner stepped the message", || served.kernel.program_turn().get_state("Line", Some("k9")).is_some_and(|s| s.current_state == "idle") && !served.kernel.owner_work_in_flight());
    assert!(calls_closed(&served.kernel), "a detached dispatch made a call");
}

// A row step that fails ends the caller's dispatch with that failure, as in place, and leaves no call open.
#[test]
fn a_called_step_that_fails_ends_the_callers_dispatch_and_leaves_no_call_open() {
    let served = served();
    let failed = [&served.kernel, &unserved()].map(|kernel| in_session(kernel, "s1", "BREAK", json!({ "key": "k2", "text": "not a number" })));
    assert!(failed[0].is_err(), "the caller's dispatch ended without the row's failure: {:?}", failed[0].as_ref().map(|o| o.len()));
    assert!(failed[1].is_err(), "twin: the in-place step fails too");
    until("no call is left open", || calls_closed(&served.kernel));
}

// A keyed ask a called step makes is the caller's: its completion waits until the caller's dispatch has ended, then
// runs and is reported to the caller's client.
#[test]
fn a_keyed_ask_a_called_step_makes_is_booked_as_the_callers() {
    let served = served();
    let scope = {
        let scope = served.sink.begin_dispatch_for(Some("tab-1"));
        let turn = scope.turn(&served.kernel, Some("s1"));
        let inner = Arc::clone(&served.answer);
        let answer = |request: &IoRequest| scope.answer(&|r| inner.answer(&orbital_core_runtime::kernel::Answering::outside(), r), request);
        let started = turn.start_dispatch("View", None, "ASKROW", payload(json!({ "key": "k3" })), None, None).expect("ASKROW started");
        drive_blocking(&served.kernel, started, &answer).expect("ASKROW ran to its end");
        scope
    };
    let (key, site) = served.asked.lock().unwrap().last().cloned().expect("the row deferred its ask");
    {
        let sink = Arc::clone(&served.sink);
        let (key, site) = (key.clone(), site.clone());
        std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
    }
    until("the completion waits in the row's mailbox", || table(&served.kernel, "mailboxes") == 1);
    assert!(served.ran.lock().unwrap().is_empty(), "the completion ran while the caller's dispatch was open");
    drop(scope);
    until("the completion ran once the caller's dispatch ended", || !served.ran.lock().unwrap().is_empty() && !served.kernel.owner_work_in_flight());
    assert_eq!(served.ran.lock().unwrap()[0], ("WAITED".to_string(), Some("tab-1".to_string())), "the completion reached the caller's client");
    // Back in `idle` with every field at its default and no ask open, the row is quiet and is dropped.
    assert_eq!(served.kernel.program_turn().get_state("Line", Some("k3")).map(|s| s.current_state), None);
    until("no call is left open", || calls_closed(&served.kernel));
}

