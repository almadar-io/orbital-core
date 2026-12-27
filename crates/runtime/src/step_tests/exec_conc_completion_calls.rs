//! EXEC-CONC-12 (P-058 slice 2): a host's answer run as a session or row kernel's mailbox message reaches other owners
//! as a dispatch there does. Its unit on a keyed row (from a session kernel) or on the program's state is a call to that
//! owner, never a step in place of the owner's state, and the answer waits for the reply with its own thread
//! given up. Each outcome has a twin on one kernel with no owners, which steps the same units in place.
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch, ViewerReply};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Step = (String, String, bool);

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

fn joined<T>(what: &str, handle: std::thread::JoinHandle<T>) -> T {
    until(what, || handle.is_finished());
    handle.join().unwrap()
}

/// A posted dispatch's reply, waited for on a thread of its own so a reply that never lands fails the test.
fn replied(reply: ViewerReply) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(reply.wait().map(|_| ()).map_err(|error| error.to_string())));
    rx.recv_timeout(Duration::from_secs(30)).expect("the posted dispatch was never answered")
}

/// A viewer's `View` waits on a keyed `os/wait`; its answer `WAITED` sends `WORK` to the keyed row `Line` and `BUMP` to the
/// program's `Counter`, whose replies `View` records. `ASKB`'s answer sends `BOOMB`, on which `Counter` asks the host for
/// `BOOM` (the host panics). `ASKROW` has the row `Line` wait on its own keyed ask, whose answer sends `TALLY` to `Counter`.
/// `Counter`'s `PROGASK`, the program's own work, waits on a keyed ask whose answer sends `PUSH` to the row `k7`.
fn program() -> OrbitalSchema {
    let key = json!({ "name": "key", "type": "string" });
    let n = json!({ "name": "n", "type": "number" });
    let view = json!({ "kind": "orbital", "orbital": "Ui", "trait": "View" });
    from_json_value(&json!({ "name": "completion-calls", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "number", "default": 0 }, { "name": "count", "type": "number", "default": 0 }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [
                { "event": "WORK", "scope": "external", "payloadSchema": [key, n] },
                { "event": "BUMP", "scope": "external" },
                { "event": "ASKW", "scope": "external", "payloadSchema": [key] },
                { "event": "BOOMB", "scope": "external" }],
            "listens": [
                { "event": "DONE", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Line" } },
                { "event": "BUMPED", "triggers": "COUNTED", "source": { "kind": "orbital", "orbital": "Back", "trait": "Counter" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "failed" }], "transitions": [
                { "from": "idle", "to": "idle", "event": "READ" },
                { "from": "idle", "to": "waiting", "event": "ASKC", "effects": [["os/wait", 7, { "key": "wc", "emit": { "success": "WAITC", "failure": "FAILC" } }]] },
                { "from": "waiting", "to": "idle", "event": "WAITC", "effects": [["emit", "BOOMB", {}]] },
                { "from": "waiting", "to": "failed", "event": "FAILC" },
                { "from": "idle", "to": "waiting", "event": "ASKD", "effects": [["os/wait", 7, { "key": "wd", "emit": { "success": "WAITD", "failure": "FAILC" } }]] },
                { "from": "waiting", "to": "idle", "event": "WAITD" },
                { "from": "idle", "to": "idle", "event": "ASK", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "WAITED" } }]] },
                { "from": "idle", "to": "idle", "event": "WAITED", "effects": [["emit", "WORK", { "key": "k1", "n": 3 }], ["emit", "BUMP", {}]] },
                { "from": "idle", "to": "idle", "event": "ASKB", "effects": [["os/wait", 7, { "key": "wb", "emit": { "success": "WAITB" } }]] },
                { "from": "idle", "to": "idle", "event": "WAITB", "effects": [["emit", "BOOMB", {}]] },
                { "from": "idle", "to": "idle", "event": "ASKROW", "effects": [["emit", "ASKW", { "key": "@payload.key" }]] },
                { "from": "idle", "to": "idle", "event": "SAW", "effects": [["set", "@entity.seen", "@payload.sum"]] },
                { "from": "idle", "to": "idle", "event": "COUNTED", "effects": [["set", "@entity.count", "@payload.count"]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }, { "name": "count", "type": "number", "default": 0 }] },
        "traits": [
            { "name": "Line", "linkedEntity": "Job",
              "emits": [{ "event": "DONE", "scope": "external", "payloadSchema": [{ "name": "sum", "type": "number" }] }, { "event": "TALLY", "scope": "external" }],
              "listens": [
                  { "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": view },
                  { "event": "ASKW", "triggers": "ASKW", "key": "@payload.key", "source": view },
                  { "event": "PUSH", "triggers": "PUSHED", "key": "@payload.key", "source": { "kind": "trait", "trait": "Counter" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "WORK", "effects": [["set", "@entity.sum", ["*", "@payload.n", 2]], ["emit", "DONE", { "sum": "@entity.sum" }]] },
                  { "from": "idle", "to": "asking", "event": "ASKW", "effects": [["os/wait", 7, { "key": "w2", "emit": { "success": "WAITED" } }]] },
                  { "from": "asking", "to": "idle", "event": "WAITED", "effects": [["emit", "TALLY", {}]] },
                  { "from": "idle", "to": "idle", "event": "PUSHED", "effects": [["set", "@entity.sum", "@payload.n"]] }] } },
            { "name": "Counter", "linkedEntity": "Job",
              "emits": [{ "event": "BUMPED", "scope": "external", "payloadSchema": [{ "name": "count", "type": "number" }] }, { "event": "PUSH", "scope": "external", "payloadSchema": [key, n] }],
              "listens": [
                  { "event": "BUMP", "triggers": "BUMP", "source": view },
                  { "event": "BOOMB", "triggers": "BOOMB", "source": view },
                  { "event": "TALLY", "triggers": "BUMP", "source": { "kind": "trait", "trait": "Line" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "BUMP", "effects": [["set", "@entity.count", ["+", "@entity.count", 1]], ["emit", "BUMPED", { "count": "@entity.count" }]] },
                  { "from": "idle", "to": "idle", "event": "BOOMB", "effects": [["os/getenv", "BOOM", { "emit": { "success": "ENV_OK", "failure": "ENV_BAD" } }]] },
                  { "from": "idle", "to": "idle", "event": "ENV_OK" },
                  { "from": "idle", "to": "idle", "event": "ENV_BAD" },
                  { "from": "idle", "to": "idle", "event": "PROGASK", "effects": [["os/wait", 7, { "key": "wp", "emit": { "success": "PROGWAITED" } }]] },
                  { "from": "idle", "to": "idle", "event": "PROGWAITED", "effects": [["emit", "PUSH", { "key": "k7", "n": 2 }]] }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }, { "ref": "Counter" }] }]
    }] }))
    .unwrap()
}

/// The program on a kernel with a completion sink: served, the sink runs its owners and mails each answer to its owner;
/// not served (the twin), each answer runs in place on one kernel. Every keyed, routed `os/*` ask defers and is
/// recorded; each answer's run is reported as its event and the steps it made, or its error.
struct Host {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    ran: Arc<Mutex<Vec<(String, Result<Vec<Step>, String>)>>>,
    routed: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    boomed: Arc<AtomicBool>,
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
    let boomed = Arc::new(AtomicBool::new(false));
    let answer: Arc<dyn CompletionAnswerer> = {
        let (asked, boomed) = (Arc::clone(&asked), Arc::clone(&boomed));
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            IoRequest::Os { key: None, .. } if format!("{request:?}").contains("BOOM") => {
                boomed.store(true, Ordering::SeqCst);
                panic!("the host's answerer panicked on BOOM");
            }
            other => native.answer(ask, other),
        })
    };
    let ran: Arc<Mutex<Vec<(String, Result<Vec<Step>, String>)>>> = Arc::default();
    let routed: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let (ran, routed) = (Arc::clone(&ran), Arc::clone(&routed));
        Arc::new(move |_: &CallSite, event: &str, payload: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            routed.lock().unwrap().push((event.to_string(), orbital_core_base::json_value::value_to_json(payload)));
            let steps = result
                .map(|outcomes| outcomes.iter().map(|(name, step)| (name.clone(), step.event.clone().unwrap_or_default(), step.executed)).collect())
                .map_err(|error| error.to_string());
            ran.lock().unwrap().push((event.to_string(), steps));
        })
    };
    let sink = KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done);
    // The twin is a one-kernel host: its owners run on the calling thread in the canonical order (EXEC-CONC-2).
    let sink = Arc::new(if serves { sink } else { sink.on_calling_thread() });
    handles.completions.set_sink(sink.clone());
    Host { kernel, sink, answer, asked, ran, routed, boomed, _handles: handles }
}

/// `trait_name`'s `event` run to its end as a host serves it, in `session` for tab `tab-1` or as the program's own work:
/// the keyed ask it deferred.
fn ask(host: &Host, session: Option<&str>, trait_name: &str, event: &str, body: serde_json::Value) -> (String, CallSite) {
    let before = host.asked.lock().unwrap().len();
    {
        let turn = host.kernel.host_turn(session);
        if session.is_some() {
            let (trait_name, event) = (trait_name.to_string(), event.to_string());
            let start: DispatchStart = event_start(trait_name, None, event, payload(body), None, None, None);
            let reply = turn.post_dispatch(ViewerDispatch::new(Some("tab-1".to_string()), None, start), PostTo::Viewer);
            replied(reply).expect("the asking dispatch ran to its end");
        } else {
            let scope = host.sink.begin_dispatch();
            let inner = Arc::clone(&host.answer);
            let answer = |request: &IoRequest| scope.answer(&|r| inner.answer(&orbital_core_runtime::kernel::Answering::outside(), r), request);
            let started = turn.start_dispatch(trait_name, None, event, payload(body), None, None).expect("the asking dispatch started");
            drive_blocking(&host.kernel, started, &answer).expect("the asking dispatch ran to its end");
        }
    }
    until("the ask was deferred", || host.asked.lock().unwrap().len() > before);
    host.asked.lock().unwrap()[before].clone()
}

/// The host answers `asked` from a thread of its own, and the answer's run is reported.
fn answer_and_wait(host: &Host, (key, site): (String, CallSite)) -> (String, Result<Vec<Step>, String>) {
    let before = host.ran.lock().unwrap().len();
    let sink = Arc::clone(&host.sink);
    joined("the completion call returned", std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))));
    until("the answer ran and every owner is idle", || {
        host.kernel.settle_host_work();
        host.ran.lock().unwrap().len() > before && !host.kernel.owner_work_in_flight()
    });
    host.ran.lock().unwrap()[before].clone()
}

// EXEC-CONC-3: the thread that brings a keyed completion runs no turn of it; a host caller's drain does.
#[test]
fn a_completion_on_a_calling_thread_kernel_runs_only_on_a_host_callers_drain() {
    let here = host(false);
    let (key, site) = ask(&here, Some("s1"), "View", "ASK", json!({}));
    let sink = Arc::clone(&here.sink);
    joined("the completion call returned", std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))));
    assert!(here.ran.lock().unwrap().is_empty(), "the answering thread ran the answer's turn");
    until("the answer ran on this thread's drain", || {
        here.kernel.settle_host_work();
        !here.ran.lock().unwrap().is_empty()
    });
}

fn field(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, row: Option<&str>, name: &str) -> serde_json::Value {
    let turn = kernel.host_turn(session);
    serde_json::to_value(&turn.snapshot_trait(trait_name, row).entity).unwrap()[name].clone()
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

/// Every call answered, no caller waiting, no host scope or session turn kept.
fn at_baseline(kernel: &RuntimeKernel) -> bool {
    ["ownerCallsOpen", "ownerCallersWaiting", "sessionsWaitingOnCalls", "parkedCalls"].iter().all(|name| table(kernel, name) == 0)
}

fn following(kernel: &RuntimeKernel) -> Arc<Schedule> {
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule
}

fn passed_with(schedule: &Schedule, part: &str) -> Vec<String> {
    schedule.passed().into_iter().filter(|point| point.contains(part)).collect()
}

// A viewer's answer run on its session kernel calls the keyed row and the program's singleton its route reaches: no unit
// steps another owner's state in place, the answer waits for each reply with its thread given up, and what it did is what
// one kernel stepping the same units in place does.
#[test]
fn a_viewers_answer_on_its_session_kernel_calls_the_row_and_the_singleton_it_reaches() {
    let served = host(true);
    let schedule = following(&served.kernel);
    let asked = ask(&served, Some("s1"), "View", "ASK", json!({}));
    let ran = answer_and_wait(&served, asked);
    let row_calls = passed_with(&schedule, ":message:call:Line:");
    let program_calls = passed_with(&schedule, "program:message:call:Counter:");
    // A missing row is created by its first call, which replies with the row's init and the delivery to call again.
    let row_label = row_calls.first().and_then(|point| point.split(':').next()).unwrap_or_default().to_string();
    assert!(row_label.starts_with("scheduler-") && row_calls.iter().all(|point| point.starts_with(&format!("{row_label}:"))), "the row's units were not called on its kernel: {:?}", schedule.passed());
    assert_eq!(program_calls.len(), 1, "the singleton's unit was not called on the program's kernel: {:?}", schedule.passed());
    let completion = passed_with(&schedule, ":message:completion:");
    let label = completion.first().and_then(|point| point.split(':').next()).expect("the answer ran as a mailbox message").to_string();
    assert!(label.starts_with("scheduler-") && !row_calls[0].starts_with(&format!("{label}:")), "the answer ran on its session kernel, the row's unit elsewhere: {completion:?} {row_calls:?}");
    until("every call is answered and nothing is kept", || at_baseline(&served.kernel));

    let twin = host(false);
    let twin_ran = answer_and_wait(&twin, ask(&twin, Some("s1"), "View", "ASK", json!({})));
    assert!(ran.1.is_ok(), "the answer failed: {ran:?}");
    assert_eq!(ran, twin_ran, "the called answer's steps differ from one kernel stepping them in place");
    for kernel in [&served.kernel, &twin.kernel] {
        assert_eq!(field(kernel, None, "Line", Some("k1"), "sum"), json!(6));
        assert_eq!(field(kernel, None, "Counter", None, "count"), json!(1));
        assert_eq!(field(kernel, Some("s1"), "View", None, "seen"), json!(6), "the viewer saw what the row reported");
        assert_eq!(field(kernel, Some("s1"), "View", None, "count"), json!(1), "the viewer saw what the singleton reported");
    }
}

// A row's answer, asked for a viewer, run on the row's kernel calls the program's singleton it reaches instead of stepping
// the program's state in place; what it did is what the in-place twin does.
#[test]
fn a_rows_answer_on_its_row_kernel_calls_the_programs_singleton() {
    let served = host(true);
    let schedule = following(&served.kernel);
    let asked = ask(&served, Some("s1"), "View", "ASKROW", json!({ "key": "k5" }));
    assert!(served.kernel.place_of_site("Line", "k5").is_some(), "the row runs on an owner place");
    let ran = answer_and_wait(&served, asked);
    assert_eq!(passed_with(&schedule, "program:message:call:Counter:").len(), 1, "the singleton's unit was not called on the program's kernel: {:?}", schedule.passed());
    until("every call is answered and nothing is kept", || at_baseline(&served.kernel));

    let twin = host(false);
    let twin_ran = answer_and_wait(&twin, ask(&twin, Some("s1"), "View", "ASKROW", json!({ "key": "k5" })));
    assert!(ran.1.is_ok(), "the answer failed: {ran:?}");
    assert_eq!(ran, twin_ran, "the called answer's steps differ from one kernel stepping them in place");
    for kernel in [&served.kernel, &twin.kernel] {
        assert_eq!(field(kernel, None, "Counter", None, "count"), json!(1));
        assert_eq!(field(kernel, Some("s1"), "View", None, "count"), json!(1), "the viewer saw what the singleton reported");
    }
}

// Control: the program's own answer, which nobody waits on, still sends its delivery to the row's owner: no call.
#[test]
fn control_the_programs_detached_answer_still_sends_to_the_rows_owner() {
    let served = host(true);
    let schedule = following(&served.kernel);
    let asked = ask(&served, None, "Counter", "PROGASK", json!({}));
    let ran = answer_and_wait(&served, asked);
    assert!(ran.1.is_ok(), "the answer failed: {ran:?}");
    until("the row's owner stepped the message", || field(&served.kernel, None, "Line", Some("k7"), "sum") == json!(2) && !served.kernel.owner_work_in_flight());
    assert!(passed_with(&schedule, ":message:call:").is_empty(), "a detached answer made a call: {:?}", schedule.passed());
    assert_eq!(passed_with(&schedule, ":message:deliver:Line:").len(), 1, "the row's delivery was not sent: {:?}", schedule.passed());
    until("nothing is kept", || at_baseline(&served.kernel));
}

// The callee crashes: the answer's run ends with the crash, the owners go on serving, and nothing is left open.
#[test]
fn an_answer_whose_callee_crashes_ends_with_the_crash_and_the_owners_go_on() {
    let served = host(true);
    let (event, crashed) = answer_and_wait(&served, ask(&served, Some("s1"), "View", "ASKB", json!({})));
    assert!(served.boomed.load(Ordering::SeqCst), "the callee never asked for BOOM");
    assert_eq!(event, "WAITB");
    assert!(crashed.as_ref().is_err_and(|error| error.contains("crashed")), "the answer did not end with the callee's crash: {crashed:?}");
    until("nothing is kept after the crash", || at_baseline(&served.kernel));
    let (_, next) = answer_and_wait(&served, ask(&served, Some("s1"), "View", "ASK", json!({})));
    assert!(next.is_ok(), "the next answer did not run: {next:?}");
    assert_eq!(field(&served.kernel, None, "Counter", None, "count"), json!(1), "the program's kernel did not serve its next call");
    until("nothing is kept", || at_baseline(&served.kernel));
}

fn state_of(kernel: &RuntimeKernel, session: &str, trait_name: &str) -> String {
    let turn = kernel.host_turn(Some(session));
    turn.snapshot_trait(trait_name, None).state.to_string()
}

// EXEC-CALL-1: a success route whose run ends in a crash, not a refused payload, still reaches the asker's declared failure
// route as `{ error, kind: crashed, key }`, and the asker leaves its waiting state: a failure is a named end that travels.
#[test]
fn a_success_route_whose_dispatch_crashes_reaches_the_askers_failure_route_with_kind_crashed() {
    let served = host(true);
    let (event, ended) = answer_and_wait(&served, ask(&served, Some("s1"), "View", "ASKC", json!({})));
    assert!(served.boomed.load(Ordering::SeqCst), "the callee never asked for BOOM");
    assert_eq!(event, "FAILC", "the asker did not hear its failure route");
    assert!(ended.is_ok(), "the failure route did not run: {ended:?}");
    let routed = served.routed.lock().unwrap().last().cloned().expect("a route was reported");
    assert_eq!((routed.0.as_str(), routed.1["kind"].clone()), ("FAILC", json!("crashed")), "{routed:?}");
    assert!(routed.1["error"].as_str().is_some_and(|error| error.contains("crashed")), "{routed:?}");
    assert_eq!(state_of(&served.kernel, "s1", "View"), "failed", "the asker is still waiting");
    until("nothing is kept after the crash", || at_baseline(&served.kernel));
}

// Control: the same asker whose success route runs does not reach its failure route.
#[test]
fn control_a_success_route_that_runs_leaves_the_askers_failure_route_unheard() {
    let served = host(true);
    let (event, ended) = answer_and_wait(&served, ask(&served, Some("s1"), "View", "ASKD", json!({})));
    assert_eq!(event, "WAITD");
    assert!(ended.is_ok(), "{ended:?}");
    assert_eq!(state_of(&served.kernel, "s1", "View"), "idle");
    let routed: Vec<String> = served.routed.lock().unwrap().iter().map(|(event, _)| event.clone()).collect();
    assert_eq!(routed, vec!["WAITD".to_string()], "a route beside the success route was run");
}

// The viewer's session is ended while its answer waits on a call: the end waits for the answer, which runs whole, then
// ends the session; nothing is left open.
#[test]
fn a_session_ended_while_its_answer_waits_on_a_call_ends_after_the_answer() {
    let served = host(true);
    let asked = ask(&served, Some("s1"), "View", "ASK", json!({}));
    let schedule = Schedule::new();
    for index in 0..64 {
        schedule.let_pass(&format!("scheduler-{index}"));
    }
    served.kernel.follow_schedule(schedule.clone(), "program");
    let answering = {
        let sink = Arc::clone(&served.sink);
        let (key, site) = asked;
        std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 })))))
    };
    let held = schedule.await_parked(1);
    assert_eq!(held, vec!["program:unit-begin".to_string()], "the singleton's called unit is held on the program's kernel");
    until("the answer waits for the reply with its thread given up, keeping its session's turn", || {
        !passed_with(&schedule, ":reply-wait").is_empty() && table(&served.kernel, "sessionsWaitingOnCalls") == 1
    });
    let session_place = served.kernel.place_of_viewer("s1");
    assert!(session_place.is_some(), "a served program has session places");
    let neighbour = (0..512)
        .map(|i| format!("b{i}"))
        .find(|b| served.kernel.place_of_viewer(b) == session_place)
        .expect("a session on the same kernel");
    let entered = {
        let kernel = Arc::clone(&served.kernel);
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some(&neighbour));
            let start: DispatchStart = event_start("View".into(), None, "READ".into(), Value::Null, None, None, None);
            replied(turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer))
        })
    };
    until("a host thread's step on the session kernel ran while the answer waits", || entered.is_finished());
    joined("entered ended", entered).expect("the neighbour's step ran");
    let freeing = {
        let kernel = Arc::clone(&served.kernel);
        std::thread::spawn(move || kernel.free_session("s1"))
    };
    until("ending the session returned at once", || freeing.is_finished());
    assert!(served.ran.lock().unwrap().is_empty(), "the answer ended before its call was answered");
    assert_eq!(table(&served.kernel, "sessionsWaitingOnCalls"), 1, "the session's end took the turn of the answer still waiting");
    schedule.run_free();
    joined("answering ended", answering);
    joined("freeing ended", freeing);
    until("the answer ran and the session's end ran after it", || !served.ran.lock().unwrap().is_empty() && !served.kernel.owner_work_in_flight());
    let ran = served.ran.lock().unwrap()[0].clone();
    assert_eq!(ran.0, "WAITED");
    assert!(ran.1.is_ok(), "the answer did not run whole: {ran:?}");
    assert!(served.kernel.session_ended("s1"));
    assert_eq!(field(&served.kernel, None, "Line", Some("k1"), "sum"), json!(6), "the answer's call to the row did not run");
    assert_eq!(field(&served.kernel, None, "Counter", None, "count"), json!(1), "the call reached the singleton once");
    until("nothing is kept", || at_baseline(&served.kernel));
}

// P-058 L3: a host's answer run as its owner's mailbox message parks on the calls it waits on.

/// Every mailbox of `kernel`'s program on one picking thread: a turn that held it while it waited on another mailbox's
/// message would never be answered.
fn picking(kernel: &RuntimeKernel) -> Arc<Schedule> {
    let schedule = Schedule::new();
    schedule.pick_runnables();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    schedule
}

// P-058 L3, decided by the schedule: a viewer's answer on its session kernel calls the keyed row and the program's
// singleton on the one picking thread. It parks on each call instead of holding the thread the callees' mailboxes need,
// and what it did is what one kernel stepping the same units in place does.
#[test]
fn on_one_picking_thread_a_viewers_answer_parks_on_its_calls_to_the_row_and_the_singleton() {
    let served = host(true);
    let _schedule = picking(&served.kernel);
    let asked = ask(&served, Some("s1"), "View", "ASK", json!({}));
    let parks = table(&served.kernel, "parksOnOwnerCalls");
    let ran = answer_and_wait(&served, asked);
    assert!(ran.1.is_ok(), "the answer failed: {ran:?}");
    assert!(table(&served.kernel, "parksOnOwnerCalls") > parks, "the answer waited on its calls in place");
    until("every call is answered and nothing is kept", || at_baseline(&served.kernel));
    let twin = host(false);
    let twin_ran = answer_and_wait(&twin, ask(&twin, Some("s1"), "View", "ASK", json!({})));
    assert_eq!(ran, twin_ran, "the parked answer's steps differ from one kernel stepping them in place");
    for kernel in [&served.kernel, &twin.kernel] {
        assert_eq!(field(kernel, None, "Line", Some("k1"), "sum"), json!(6));
        assert_eq!(field(kernel, None, "Counter", None, "count"), json!(1));
        assert_eq!(field(kernel, Some("s1"), "View", None, "seen"), json!(6), "the viewer saw what the row reported");
    }
}

// P-058 L3, decided by the schedule: a row's answer on its row kernel calls the program's singleton on the one picking
// thread and parks on the call; what it did is what the in-place twin does.
#[test]
fn on_one_picking_thread_a_rows_answer_parks_on_its_call_to_the_programs_singleton() {
    let served = host(true);
    let _schedule = picking(&served.kernel);
    let asked = ask(&served, Some("s1"), "View", "ASKROW", json!({ "key": "k5" }));
    let parks = table(&served.kernel, "parksOnOwnerCalls");
    let ran = answer_and_wait(&served, asked);
    assert!(ran.1.is_ok(), "the answer failed: {ran:?}");
    assert!(table(&served.kernel, "parksOnOwnerCalls") > parks, "the row's answer waited on its call in place");
    until("every call is answered and nothing is kept", || at_baseline(&served.kernel));
    let twin = host(false);
    let twin_ran = answer_and_wait(&twin, ask(&twin, Some("s1"), "View", "ASKROW", json!({ "key": "k5" })));
    assert_eq!(ran, twin_ran, "the parked answer's steps differ from one kernel stepping them in place");
    for kernel in [&served.kernel, &twin.kernel] {
        assert_eq!(field(kernel, None, "Counter", None, "count"), json!(1));
    }
}
