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
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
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
    answer: Arc<CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    ran: Arc<Mutex<Vec<Report>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn host(serves: bool) -> Host {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let answer: Arc<CompletionAnswerer> = {
        let asked = Arc::clone(&asked);
        Arc::new(move |request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            other => native.answer(other),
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
    Host { kernel, sink, answer, asked, ran, _handles: handles }
}

/// The viewer `s1`'s `event` to `View` run to its end as a host serves it: the keyed ask it made its row defer.
fn ask(host: &Host, event: &str, body: serde_json::Value) -> (String, CallSite) {
    let before = host.asked.lock().unwrap().len();
    {
        let turn = host.kernel.host_turn(Some("s1"));
        let scope = host.sink.begin_dispatch_for(Some("tab-1"));
        let inner = Arc::clone(&host.answer);
        let answer = |request: &IoRequest| scope.answer(&*inner, request);
        let started = turn.start_dispatch("View", None, event, payload(body), None, None).expect("the asking dispatch started");
        drive_blocking(&host.kernel, started, &answer).expect("the asking dispatch ran to its end");
    }
    until("the row's ask was deferred", || host.asked.lock().unwrap().len() > before);
    host.asked.lock().unwrap()[before].clone()
}

/// The host answers `asked` from a thread of its own; the answer is mailed to its owner, or run there with none served.
fn answer(host: &Host, (key, site): (String, CallSite)) {
    let sink = Arc::clone(&host.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

const FOREIGN: [&str; 4] = ["lockPathForeignSteps", "lockPathForeignRowKernel", "lockPathForeignProgramTick", "lockPathForeignCompletionRow"];

fn foreign(kernel: &RuntimeKernel) -> Vec<u64> {
    FOREIGN.iter().map(|name| table(kernel, name)).collect()
}

fn field(kernel: &RuntimeKernel, trait_name: &str, row: Option<&str>, name: &str) -> serde_json::Value {
    serde_json::to_value(&kernel.host_turn(None).snapshot_trait(trait_name, row).entity).unwrap()[name].clone()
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

/// The scheduler label of the one call to `<trait>:<event>` that ran, `scheduler-<n>`.
fn called_on(schedule: &Schedule, unit: &str) -> String {
    let suffix = format!(":message:call:{unit}");
    let calls: Vec<String> = schedule.passed().into_iter().filter(|point| point.ends_with(&suffix)).collect();
    assert_eq!(calls.len(), 1, "{unit} was not called once: {:?}", schedule.passed());
    calls[0].split(':').next().unwrap_or_default().to_string()
}

/// A row of `B` a row kernel other than `a1`'s of `A` owns.
fn row_elsewhere(kernel: &Arc<RuntimeKernel>) -> String {
    let a = kernel.owner_of_site("A", "a1");
    assert!(!Arc::ptr_eq(&a, kernel), "the row a1 runs on a row kernel");
    (0..512).map(|i| format!("b{i}")).find(|row| !Arc::ptr_eq(&kernel.owner_of_site("B", row), &a)).expect("two row kernels")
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
    let before = foreign(&served.kernel);
    answer(&served, asked_a);
    answer(&served, asked_b);
    schedule.run_free();
    until("both answers ran and nothing is held", || served.ran.lock().unwrap().len() == 2 && at_rest(&served.kernel));
    let ran = served.ran.lock().unwrap().clone();
    assert!(ran.iter().all(|(_, result)| result.is_ok()), "{ran:?}");
    assert_eq!(foreign(&served.kernel), before, "a row's answer stepped the other row kernel's row in place: {FOREIGN:?}");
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
        assert_eq!(field(kernel, "A", Some("a1"), "pokes"), json!(1.0));
        assert_eq!(field(kernel, "B", Some(&b), "pokes"), json!(1.0));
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
    let before = foreign(&served.kernel);
    assert_eq!(served.kernel.send_due_tick("Counter", "push"), DueTickSent::Sent);
    answer(&served, asked);
    schedule.run_free();
    until("the tick and the answer ran and nothing is held", || served.ran.lock().unwrap().len() == 2 && at_rest(&served.kernel));
    let ran = served.ran.lock().unwrap().clone();
    assert!(ran.iter().all(|(_, result)| result.is_ok()), "{ran:?}");
    assert_eq!(foreign(&served.kernel), before, "the tick or the answer stepped another owner's state in place: {FOREIGN:?}");
    assert!(called_on(&schedule, "A:POKED").starts_with("scheduler-"), "the tick's step of the row was not a call on its kernel");
    assert_eq!(called_on(&schedule, "Counter:BUMP"), "program", "the answer's step of the singleton was not a call on the program's kernel");
    assert_eq!(field(&served.kernel, "A", Some("a1"), "pokes"), json!(1.0));
    assert_eq!(field(&served.kernel, "Counter", None, "hits"), json!(1.0));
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
    assert_eq!(field(&twin.kernel, "A", Some("a1"), "pokes"), json!(1.0));
    assert_eq!(field(&twin.kernel, "Counter", None, "hits"), json!(1.0));
}
