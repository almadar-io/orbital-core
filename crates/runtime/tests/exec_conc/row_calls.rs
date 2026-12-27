//! P-058 L6: the program's and a row kernel's own mailbox turns call the owners of the state they reach and park on the
//! call, holding the program or only their own row instance. The plan's cycles 2 (a row's answer calls the program while
//! the program's tick calls that row) and 3 (two rows' answers call each other's rows) finish on one picking thread:
//! every caller parks, calls are always admitted, and a parked row turn holds only its own row. Each outcome has a twin
//! on one kernel with no owners.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::owners::DueTickSent;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The keyed rows `A` and `B` each wait on a keyed `os/wait` a viewer's `GO_A`/`GO_B` asks for; `A`'s answer `AW` tells
/// the row of `B` its ask named (`TO_B`), `B`'s answer `BW` the row of `A` (`TO_A`); a row told counts `pokes`. `GO_A2`
/// has `A` wait on another ask whose answer `AW2` bumps the program's `Counter`, whose tick `push` tells the row `a1`.
fn program() -> OrbitalSchema {
    let key = json!({ "name": "key", "type": "string" });
    let peer = json!({ "name": "peer", "type": "string" });
    let idle = json!({ "name": "idle", "isInitial": true });
    let view = json!({ "kind": "orbital", "orbital": "Ui", "trait": "View" });
    let poked = |state: &str| json!({ "from": state, "to": state, "event": "POKED", "effects": [["set", "@entity.pokes", ["+", "@entity.pokes", 1]]] });
    let row = |name: &str, asks: &str, tells: &str, told: &str, from: &str, wait: &str, answered: &str| {
        let mut listens = vec![
            json!({ "event": asks, "triggers": "ASK", "key": "@payload.key", "source": view }),
            json!({ "event": told, "triggers": "POKED", "key": "@payload.key", "source": { "kind": "trait", "trait": from } }),
        ];
        let mut emits = vec![json!({ "event": tells, "scope": "external", "payloadSchema": [key] })];
        let mut transitions = vec![
            json!({ "from": "idle", "to": "waiting", "event": "ASK", "effects": [["set", "@entity.peer", "@payload.peer"], ["os/wait", 7, { "key": wait, "emit": { "success": answered } }]] }),
            json!({ "from": "waiting", "to": "idle", "event": answered, "effects": [["emit", tells, { "key": "@entity.peer" }]] }),
            poked("idle"),
            poked("waiting"),
        ];
        if name == "A" {
            listens.push(json!({ "event": "ASKA2", "triggers": "ASK2", "key": "@payload.key", "source": view }));
            listens.push(json!({ "event": "PUSH", "triggers": "POKED", "key": "@payload.key", "source": { "kind": "trait", "trait": "Counter" } }));
            emits.push(json!({ "event": "BUMP", "scope": "external" }));
            transitions.push(json!({ "from": "idle", "to": "waiting", "event": "ASK2", "effects": [["os/wait", 7, { "key": "wa2", "emit": { "success": "AW2" } }]] }));
            transitions.push(json!({ "from": "waiting", "to": "idle", "event": "AW2", "effects": [["emit", "BUMP", {}]] }));
        }
        json!({ "name": name, "linkedEntity": "Job", "emits": emits, "listens": listens,
            "stateMachine": { "states": [idle, { "name": "waiting" }], "transitions": transitions } })
    };
    from_json_value(&json!({ "name": "row-calls", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [
                { "event": "ASKA", "scope": "external", "payloadSchema": [key, peer] },
                { "event": "ASKB", "scope": "external", "payloadSchema": [key, peer] },
                { "event": "ASKA2", "scope": "external", "payloadSchema": [key] }],
            "stateMachine": { "states": [idle], "transitions": [
                { "from": "idle", "to": "idle", "event": "GO_A", "effects": [["emit", "ASKA", { "key": "@payload.key", "peer": "@payload.peer" }]] },
                { "from": "idle", "to": "idle", "event": "GO_B", "effects": [["emit", "ASKB", { "key": "@payload.key", "peer": "@payload.peer" }]] },
                { "from": "idle", "to": "idle", "event": "GO_A2", "effects": [["emit", "ASKA2", { "key": "@payload.key" }]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [
            { "name": "id", "type": "string" },
            { "name": "peer", "type": "string", "default": "" },
            { "name": "pokes", "type": "number", "default": 0 },
            { "name": "hits", "type": "number", "default": 0 }] },
        "traits": [
            row("A", "ASKA", "TO_B", "TO_A", "B", "wa", "AW"),
            row("B", "ASKB", "TO_A", "TO_B", "A", "wb", "BW"),
            { "name": "Counter", "linkedEntity": "Job",
              "emits": [{ "event": "PUSH", "scope": "external", "payloadSchema": [key] }],
              "listens": [{ "event": "BUMP", "triggers": "BUMP", "source": { "kind": "trait", "trait": "A" } }],
              "stateMachine": { "states": [idle], "transitions": [
                  { "from": "idle", "to": "idle", "event": "BUMP", "effects": [["set", "@entity.hits", ["+", "@entity.hits", 1]]] }] },
              "ticks": [{ "name": "push", "interval": 1000, "runsInBackground": true, "effects": [["emit", "PUSH", { "key": "a1" }]] }] }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "A" }, { "ref": "B" }, { "ref": "Counter" }] }]
    }] }))
    .unwrap()
}

type Report = (String, Result<usize, String>);

/// The program on a kernel with a completion sink: served, its owners run on schedulers; not served (the twin), each
/// answer runs in place on one kernel. Every keyed `os/*` ask defers and is recorded; each answer's and owner message's
/// run is reported with its event and how many steps it made.
struct Host {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    ran: Arc<Mutex<Vec<Report>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn host(serves: bool) -> Host {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
    kernel.register_schema(program()).unwrap();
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
    let ran: Arc<Mutex<Vec<Report>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let ran = Arc::clone(&ran);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            ran.lock().unwrap().push((event.to_string(), result.map(|outcomes| outcomes.len()).map_err(|error| error.to_string())));
        })
    };
    let sink = KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done);
    // The twin is a one-kernel host: its owners run on the calling thread in the canonical order (EXEC-CONC-2).
    let sink = Arc::new(if serves { sink } else { sink.on_calling_thread() });
    handles.completions.set_sink(sink.clone());
    Host { kernel, sink, asked, ran, _handles: handles }
}

/// The viewer `s1`'s `event` to `View` run to its end as a host serves it: the keyed ask it made its row defer.
fn ask(host: &Host, event: &str, body: serde_json::Value) -> (String, CallSite) {
    let before = host.asked.lock().unwrap().len();
    {
        let turn = host.kernel.host_turn(Some("s1"));
        let event = event.to_string();
        let start: DispatchStart = event_start("View".into(), None, event, payload(body), None, None, None);
        turn.post_dispatch(ViewerDispatch::new(Some("tab-1".to_string()), None, start), PostTo::Viewer).wait().expect("the asking dispatch ran to its end");
    }
    until("the row's ask was deferred", || host.asked.lock().unwrap().len() > before);
    host.asked.lock().unwrap()[before].clone()
}

/// The host answers `asked` from a thread of its own; the answer is mailed to its owner, or run there with none served.
fn answer(host: &Host, (key, site): (String, CallSite)) {
    let sink = Arc::clone(&host.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
    host.kernel.settle_host_work();
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

fn field(kernel: &RuntimeKernel, trait_name: &str, row: Option<&str>, name: &str) -> serde_json::Value {
    serde_json::to_value(&kernel.program_turn().snapshot_trait(trait_name, row).entity).unwrap()[name].clone()
}

/// Nothing is open, waiting, parked or held.
fn at_rest(kernel: &RuntimeKernel) -> bool {
    !kernel.owner_work_in_flight()
        && ["ownerCallsOpen", "ownerCallersWaiting", "parkedCalls", "ownersHeldByParks", "rowInstancesHeldByParks", "dueTicksOpen"].iter().all(|name| table(kernel, name) == 0)
}

/// Every mailbox of the program on one picking thread that picks nothing until the test runs it free; every point passes.
fn picks_held(kernel: &RuntimeKernel) -> Arc<Schedule> {
    let schedule = Schedule::new();
    schedule.pick_runnables();
    schedule.let_pass("program");
    for index in 0..512 {
        schedule.let_pass(&format!("scheduler-{index}"));
    }
    kernel.follow_schedule(schedule.clone(), "program");
    schedule
}

/// The viewer's `View.GO` calls the keyed row `Line`, which renders when `line_renders` and sends `ON` to the keyed row
/// `Tail`, which renders when `tail_renders`.
fn painted_rows(line_renders: bool, tail_renders: bool) -> u64 {
    let key = json!({ "name": "key", "type": "string" });
    let idle = json!({ "name": "idle", "isInitial": true });
    let draw = json!(["render-ui", "main", { "type": "typography", "content": "@payload.key" }]);
    let effects = |renders: bool, then: Vec<serde_json::Value>| renders.then(|| draw.clone()).into_iter().chain(then).collect::<Vec<_>>();
    let program: OrbitalSchema = from_json_value(&json!({ "name": "row-paints", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": [key] }],
            "stateMachine": { "states": [idle], "transitions": [
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ASK", { "key": "@payload.key" }]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Line", "linkedEntity": "Job",
              "emits": [{ "event": "ON", "scope": "external", "payloadSchema": [key] }],
              "listens": [{ "event": "ASK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
              "stateMachine": { "states": [idle], "transitions": [
                  { "from": "idle", "to": "idle", "event": "WORK", "effects": effects(line_renders, vec![json!(["emit", "ON", { "key": "@payload.key" }])]) }] } },
            { "name": "Tail", "linkedEntity": "Job",
              "listens": [{ "event": "ON", "triggers": "ON", "key": "@payload.key", "source": { "kind": "trait", "trait": "Line" } }],
              "stateMachine": { "states": [idle], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ON", "effects": effects(tail_renders, Vec::new()) }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }, { "ref": "Tail" }] }]
    }] }))
    .unwrap();
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
    kernel.register_schema(program).unwrap();
    let _sink = crate::support::hosted(&kernel, crate::support::answers(|_, _| IoAnswer::ServiceDeferred));
    {
        let turn = kernel.host_turn(Some("s1"));
        crate::support::door::run_as(&turn, Some("tab-1"), "View", None, "GO", payload(json!({ "key": "k1" }))).expect("the viewer's dispatch ran");
    }
    until("the rows are at rest", || {
        kernel.settle_host_work();
        at_rest(&kernel) && table(&kernel, "mailboxes") == 0
    });
    table(&kernel, "renders")
}

#[test]
fn a_called_rows_render_reaches_the_viewer_with_its_reply() {
    assert_eq!(painted_rows(true, false), 1);
}

#[test]
fn a_sent_rows_render_reaches_the_viewer_by_message() {
    assert_eq!(painted_rows(false, true), 1);
}

#[test]
fn control_rows_that_render_nothing_leave_no_render() {
    assert_eq!(painted_rows(false, false), 0);
}

/// The scheduler label of the one call to `<trait>:<event>` that ran, `scheduler-<n>`.
fn called_on(schedule: &Schedule, unit: &str) -> String {
    let suffix = format!(":message:call:{unit}");
    let calls: Vec<String> = schedule.passed().into_iter().filter(|point| point.ends_with(&suffix)).collect();
    assert_eq!(calls.len(), 1, "{unit} was not called once: {:?}", schedule.passed());
    calls[0].split(':').next().unwrap_or_default().to_string()
}

/// A row of `B` a row kernel other than `a1`'s of `A` owns.
fn row_elsewhere(kernel: &Arc<RuntimeKernel>) -> String {
    let a = kernel.place_of_site("A", "a1");
    assert!(a.is_some(), "the row a1 runs on an owner place");
    (0..512).map(|i| format!("b{i}")).find(|row| kernel.place_of_site("B", row) != a).expect("two owner places")
}

// P-058 L6, cycle 3, decided by the schedule: the answers of two rows on two row kernels each call the other's row, on one
// picking thread. Each parks on its call holding only its own row, and the other's call is admitted, so both end; no
// step of either crossing is made in place. Red under the row kernel that steps another row kernel's row in place (a
// `completion-row` foreign step each, no call).
#[test]
fn two_rows_answers_that_call_each_others_rows_both_end() {
    let served = host(true);
    let b = row_elsewhere(&served.kernel);
    let asked_a = ask(&served, "GO_A", json!({ "key": "a1", "peer": b }));
    let asked_b = ask(&served, "GO_B", json!({ "key": b, "peer": "a1" }));
    until("the asks' dispatches are over", || !served.kernel.owner_work_in_flight());
    let schedule = picks_held(&served.kernel);
    answer(&served, asked_a);
    answer(&served, asked_b);
    schedule.run_free();
    until("both answers ran and nothing is held", || served.ran.lock().unwrap().len() == 2 && at_rest(&served.kernel));
    let ran = served.ran.lock().unwrap().clone();
    assert!(ran.iter().all(|(_, result)| result.is_ok()), "{ran:?}");
    let (to_b, to_a) = (called_on(&schedule, "B:POKED"), called_on(&schedule, "A:POKED"));
    assert!(to_b.starts_with("scheduler-") && to_a.starts_with("scheduler-") && to_a != to_b, "each row was called on its own kernel: {to_a} {to_b}");
    assert!(table(&served.kernel, "parksOnOwnerCalls") >= 2, "the answers waited on their calls in place");

    let twin = host(false);
    let (twin_a, twin_b) = (ask(&twin, "GO_A", json!({ "key": "a1", "peer": b })), ask(&twin, "GO_B", json!({ "key": b, "peer": "a1" })));
    answer(&twin, twin_a);
    answer(&twin, twin_b);
    until("the twin's answers ran", || twin.ran.lock().unwrap().len() == 2);
    let mut served_ran = ran;
    let mut twin_ran = twin.ran.lock().unwrap().clone();
    served_ran.sort();
    twin_ran.sort();
    assert_eq!(served_ran, twin_ran, "the called answers differ from one kernel stepping them in place");
    for kernel in [&served.kernel, &twin.kernel] {
        assert_eq!(field(kernel, "A", Some("a1"), "pokes"), json!(1));
        assert_eq!(field(kernel, "B", Some(&b), "pokes"), json!(1));
    }
}

// P-058 L6, cycle 2, decided by the schedule: the program's due tick calls the row `a1` while that row's answer calls the
// program's `Counter`, on one picking thread. The tick parks holding the program, the row's answer parks holding only
// its row, and each call is admitted, so both end. Red under the tick that steps the row in place (a foreign step).
#[test]
fn a_rows_answer_calling_the_program_while_the_programs_tick_calls_that_row_both_end() {
    let served = host(true);
    let asked = ask(&served, "GO_A2", json!({ "key": "a1" }));
    until("the ask's dispatch is over", || !served.kernel.owner_work_in_flight());
    let schedule = picks_held(&served.kernel);
    assert_eq!(served.kernel.send_due_tick("Counter", "push"), DueTickSent::Sent);
    answer(&served, asked);
    schedule.run_free();
    until("the tick and the answer ran and nothing is held", || served.ran.lock().unwrap().len() == 2 && at_rest(&served.kernel));
    let ran = served.ran.lock().unwrap().clone();
    assert!(ran.iter().all(|(_, result)| result.is_ok()), "{ran:?}");
    assert!(called_on(&schedule, "A:POKED").starts_with("scheduler-"), "the tick's step of the row was not a call on its kernel");
    assert_eq!(called_on(&schedule, "Counter:BUMP"), "program", "the answer's step of the singleton was not a call on the program's kernel");
    assert_eq!(field(&served.kernel, "A", Some("a1"), "pokes"), json!(1));
    assert_eq!(field(&served.kernel, "Counter", None, "hits"), json!(1));
}

// Control: on one kernel run by the calling-thread scheduler (EXEC-CONC-2) the same tick and answer are messages run in the
// canonical order, to the same end.
#[test]
fn control_on_one_kernel_the_tick_and_the_answer_run_on_the_calling_thread_to_the_same_end() {
    let twin = host(false);
    let asked = ask(&twin, "GO_A2", json!({ "key": "a1" }));
    assert_eq!(twin.kernel.send_due_tick("Counter", "push"), DueTickSent::Sent);
    answer(&twin, asked);
    until("the tick and the answer ran and nothing is held", || twin.ran.lock().unwrap().len() == 2 && at_rest(&twin.kernel));
    let ran = twin.ran.lock().unwrap().clone();
    assert!(ran.iter().all(|(_, result)| result.is_ok()), "{ran:?}");
    assert_eq!(field(&twin.kernel, "A", Some("a1"), "pokes"), json!(1));
    assert_eq!(field(&twin.kernel, "Counter", None, "hits"), json!(1));
}

// EXEC-DIST-9 (G-CROSS-1045): a row's step answering an ask a viewer's message caused works for that viewer. The tab
// closing while that answer waits to run does not end the session; it ends when the answer's dispatch does.
#[test]
fn control_a_tab_closed_while_a_row_works_for_it_ends_after_that_work() {
    let served = host(true);
    served.kernel.set_session_pending(Arc::new(orbital_core_runtime::os_host::completion::OsSessionPending::new(
        Arc::clone(&served._handles.completions),
        Arc::clone(&served.sink),
    )));
    let tab = served.kernel.open_session_stream("s1");
    let asked = ask(&served, "GO_A", json!({ "key": "a1", "peer": "b1" }));
    until("the ask's dispatch is over", || !served.kernel.owner_work_in_flight());
    let schedule = picks_held(&served.kernel);
    answer(&served, asked);
    drop(tab);
    assert!(!served.kernel.session_ended("s1"), "the session ended under a row's work for it");
    assert!(served.kernel.queued_session_ends("s1").is_empty(), "an end was asked for while the row's answer waits");
    schedule.run_free();
    until("the answer ran and the session ended", || {
        served.kernel.settle_host_work();
        served.ran.lock().unwrap().len() == 1 && served.kernel.session_ended("s1")
    });
    assert!(served.ran.lock().unwrap().iter().all(|(_, result)| result.is_ok()));
    assert_eq!(field(&served.kernel, "B", Some("b1"), "pokes"), json!(1), "the row's work was cut short by the tab closing");
}
