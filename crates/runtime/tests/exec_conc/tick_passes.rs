//! P-058 L4: a tick pass is data, the due ticks it found; each is a program message of its own, run in bounded turns that park on a
//! store call, sent again only once its last firing has ended, dropped and counted when the mailbox is full.

use super::owner_kernels::served_with;
use orbital_core_base::bus_event::tick_event_key;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::json_value::value_to_json;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::owners::DueTickSent;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "ticking", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Desk", "linkedEntity": "Job",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }] }] }] }))
    .unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

// A due tick is the program's own message: it runs on a scheduler thread, never the sender's, and a schedule records it
// on the program's mailbox.
#[test]
fn a_due_tick_is_recorded_as_the_programs_message_and_runs_on_a_scheduler_thread() {
    let kernel = served_with(program());
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    assert_eq!(kernel.send_due_tick("Desk", "t"), DueTickSent::Sent);
    until("the tick's message ran", || schedule.passed().iter().any(|point| point == "program:message:due-tick:Desk:t") && !kernel.owner_work_in_flight());
}

// Control: a kernel with no owners served sends nothing; the host fires the tick where it is.
#[test]
fn control_with_no_owners_served_a_due_tick_is_not_sent() {
    let kernel = crate::support::TestKernel::server().register(program());
    assert_eq!(kernel.send_due_tick("Desk", "t"), DueTickSent::Unserved);
}

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// The program's `Clock` counts its ticks `a`, `b` and `c`, and its tick `look` reads the store-bound `Ticket` t1, whose
/// `Rows` driver answers only once its keyed `os/wait` completes. A viewer's `View` bumps the program's `Counter` (`HIT`).
/// The program's `Sender` touches the keyed row of `Line` that `SEND_TOUCH` names, and its tick `touch` the row `ticked`.
fn due_program() -> OrbitalSchema {
    let id = json!({ "name": "id", "type": "string" });
    let idle = json!({ "name": "idle", "isInitial": true });
    let bump = |field: &str| json!(["set", format!("@entity.{field}"), ["+", format!("@entity.{field}"), 1]]);
    let every = |name: &str, effects: serde_json::Value| json!({ "name": name, "interval": 1000, "runsInBackground": true, "effects": effects });
    from_json_value(&json!({ "name": "due-ticks", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows", "fields": [id, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [id] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "BUMP", "scope": "external" }],
              "stateMachine": { "states": [idle], "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "BUMP", {}]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Back",
          "entity": { "name": "Clockwork", "persistence": "runtime", "fields": [id,
              { "name": "count", "type": "number", "default": 0 },
              { "name": "hits", "type": "number", "default": 0 },
              { "name": "looked", "type": "string", "default": "" }] },
          "traits": [
              { "name": "Clock", "linkedEntity": "Clockwork",
                "stateMachine": { "states": [idle], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SEEN", "effects": [["set", "@entity.looked", "seen"]] },
                    { "from": "idle", "to": "idle", "event": "UNSEEN", "effects": [["set", "@entity.looked", "unseen"]] }] },
                "ticks": [
                    every("a", json!([bump("count")])),
                    every("b", json!([bump("count")])),
                    every("c", json!([bump("count")])),
                    every("look", json!([["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]]))] },
              { "name": "Counter", "linkedEntity": "Clockwork",
                "listens": [{ "event": "BUMP", "triggers": "BUMP", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [idle], "transitions": [{ "from": "idle", "to": "idle", "event": "BUMP", "effects": [bump("hits")] }] } }],
          "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Clock" }, { "ref": "Counter" }] }] },
        { "name": "Lines",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [id] },
          "traits": [
              { "name": "Sender", "linkedEntity": "Job",
                "emits": [{ "event": "TOUCH", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                "stateMachine": { "states": [idle], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SEND_TOUCH", "effects": [["emit", "TOUCH", { "key": "@payload.key" }]] }] },
                "ticks": [every("touch", json!([["emit", "TOUCH", { "key": "ticked" }]]))] },
              { "name": "Line", "linkedEntity": "Job",
                "listens": [{ "event": "TOUCH", "triggers": "TOUCH", "key": "@payload.key", "source": { "kind": "trait", "trait": "Sender" } }],
                "stateMachine": { "states": [idle, { "name": "touched" }], "transitions": [{ "from": "idle", "to": "touched", "event": "TOUCH" }] } }],
          "pages": [{ "name": "Lines", "path": "", "protocol": "boot", "traits": [{ "ref": "Sender" }, { "ref": "Line" }] }] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [id] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "ready", "to": "ready", "event": "ROW_READ",
                        "effects": [["os/wait", 7, { "key": "@payload.key", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAITED",
                        "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "from the driver" } }]] },
                      { "from": "ready", "to": "ready", "event": "WAIT_FAILED",
                        "effects": [["emit", "STORE_FAILED", { "key": "@payload.key", "message": "@payload.error" }]] }] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

/// [`due_program`] on a kernel whose host runs its owners. Every keyed, routed `os/*` ask (the driver's `os/wait`) is
/// recorded and deferred, and each owner message's cascade is reported with its first event. With `crash`, the kernel's
/// clock panics the first time it is read once `crash` is armed.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served(crash: Option<Arc<AtomicBool>>) -> Served {
    let clock = crash.map(|armed| {
        let clock: orbital_core_runtime::config::DispatchClock = Arc::new(move || {
            if armed.swap(false, Ordering::SeqCst) {
                panic!("an injected clock crash");
            }
            1_000.0
        });
        clock
    });
    served_clocked(clock)
}

/// [`served`] whose clock panics on every read while `broken` holds.
fn served_broken(broken: Arc<AtomicBool>) -> Served {
    let clock: orbital_core_runtime::config::DispatchClock = Arc::new(move || {
        if broken.load(Ordering::SeqCst) {
            panic!("an injected clock crash on every read");
        }
        1_000.0
    });
    served_clocked(Some(clock))
}

fn served_clocked(clock: Option<orbital_core_runtime::config::DispatchClock>) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig { clock, ..Default::default() };
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(due_program()).unwrap();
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
    let reports: Arc<Mutex<Vec<(String, Result<DispatchOutcomes, String>)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let reports = Arc::clone(&reports);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            reports.lock().unwrap().push((event.to_string(), result.map_err(|e| e.to_string())));
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, asked, reports, _handles: handles }
}

/// The reports of the owner messages whose cascade began with `event`.
fn reports_of(served: &Served, event: &str) -> Vec<Result<DispatchOutcomes, String>> {
    served.reports.lock().unwrap().iter().filter(|(first, _)| first == event).map(|(_, result)| result.clone()).collect()
}

/// `field` of `trait_name`'s singleton.
fn field(kernel: &RuntimeKernel, trait_name: &str, field: &str) -> serde_json::Value {
    serde_json::to_value(&kernel.host_turn(None).snapshot_trait(trait_name, None).entity).unwrap()[field].clone()
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.host_turn(None).get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

/// No due tick is open and no owner has work.
fn settled(kernel: &RuntimeKernel) -> bool {
    table(kernel, "dueTicksOpen") == 0 && !kernel.owner_work_in_flight()
}

type Begun = (bool, Result<DispatchOutcomes, String>);

/// `event` to `View` for `viewer`, begun as a host's request thread begins it, on a thread of its own.
fn begin_call(kernel: &Arc<RuntimeKernel>, viewer: &str, event: &'static str) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(kernel), viewer.to_string());
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(&viewer));
        let program = Arc::clone(&kernel);
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = Box::new(move |_| program.start_dispatch("View", None, event, Value::Null, None, None));
        let begun = match turn.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

fn ended(begun: &Receiver<Begun>, what: &str) {
    let (sent, result) = begun.recv_timeout(Duration::from_secs(30)).unwrap_or_else(|_| panic!("{what} did not end"));
    assert!(sent, "{what} was not sent to its owner");
    if let Err(error) = result {
        panic!("{what} failed: {error}");
    }
}

/// Complete every driver ask the host was given, as it is given, until `done`.
fn complete_asks_until(served: &Served, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut completed = 0;
    loop {
        let fresh: Vec<(String, CallSite)> = served.asked.lock().unwrap()[completed..].to_vec();
        for (key, site) in fresh {
            let sink = Arc::clone(&served.sink);
            std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))))).join().unwrap();
            completed += 1;
        }
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Under a schedule that picks, every point of the program's and its owners' kernels passes; the picks still wait.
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

// P-058 L4, decided by the schedule (every mailbox on one picking thread): a due tick whose step reads the store parks
// instead of holding the only thread, so its driver's pass runs, and holds the program meanwhile; a viewer's call to the
// program's `Counter` is answered while it is parked. Red under the pass that ran every tick in place: the tick waited
// on its store call holding the program's mailbox and the one thread. A tick whose firing is still parked is not sent
// again; once it ended it is.
#[test]
fn a_due_tick_that_reads_a_store_parks_and_a_viewers_call_to_the_program_is_answered_meanwhile() {
    let served = served(None);
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    ended(&begin_call(&served.kernel, "warm", "HIT"), "the warm-up");
    let look = tick_event_key("look");
    let parks = table(&served.kernel, "parksOnStoreCalls");
    assert_eq!(served.kernel.send_due_tick("Clock", "look"), DueTickSent::Sent);
    until("the due tick is parked on its store call and holds the program", || {
        table(&served.kernel, "parkedCalls") == 1 && table(&served.kernel, "ownersHeldByParks") == 1 && served.asked.lock().unwrap().len() == 1
    });
    assert_eq!(table(&served.kernel, "parksOnStoreCalls"), parks + 1);
    assert!(reports_of(&served, &look).is_empty(), "the tick ended before its driver answered");
    ended(&begin_call(&served.kernel, "viewer", "HIT"), "the viewer's call to the program while the tick is parked");
    assert_eq!(field(&served.kernel, "Counter", "hits"), json!(2.0), "the viewer's call did not reach the program's singleton");
    assert_eq!(table(&served.kernel, "parkedCalls"), 1, "the parked tick ran before its reply landed");
    let coalesced = table(&served.kernel, "dueTicksCoalesced");
    assert_eq!(served.kernel.send_due_tick("Clock", "look"), DueTickSent::Coalesced, "a tick whose firing is still parked was sent again");
    assert_eq!(table(&served.kernel, "dueTicksCoalesced"), coalesced + 1);
    complete_asks_until(&served, "the parked tick ended", || !reports_of(&served, &look).is_empty());
    assert!(reports_of(&served, &look)[0].is_ok(), "{:?}", reports_of(&served, &look));
    until("the tick is no longer open", || settled(&served.kernel));
    assert_eq!(field(&served.kernel, "Clock", "looked"), json!("seen"));
    assert_eq!(table(&served.kernel, "ownersHeldByParks"), 0);
    assert_eq!(table(&served.kernel, "parkResumesNotReady"), 0, "a parked tick was resumed before its reply landed");
    assert_eq!(served.kernel.send_due_tick("Clock", "look"), DueTickSent::Sent, "control: once its firing ended the tick is sent again");
    complete_asks_until(&served, "the second firing ended", || reports_of(&served, &look).len() == 2 && settled(&served.kernel));
}

// P-058 L4: each due tick is a program message of its own, run in the order sent (EXEC-TICK-6's order of the pass's due
// ticks, now the program mailbox's arrival order); a tick already queued is not queued a second time. A tick that
// touches only the program's own state steps nothing of another owner's in place.
#[test]
fn due_ticks_run_one_message_each_in_the_order_sent_and_a_queued_tick_is_not_queued_twice() {
    let served = served(None);
    let schedule = picks_held(&served.kernel);
    let (program_ticks, foreign) = (table(&served.kernel, "lockPathForeignProgramTick"), table(&served.kernel, "lockPathForeignSteps"));
    for tick in ["a", "b", "c"] {
        assert_eq!(served.kernel.send_due_tick("Clock", tick), DueTickSent::Sent, "{tick}");
    }
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Coalesced, "a queued tick was queued twice");
    assert_eq!(table(&served.kernel, "dueTicksOpen"), 3);
    // `let_pass` wakes no waiting picker; running free does, and picks the mailbox ready longest as `pick` would.
    schedule.run_free();
    until("every due tick ended", || settled(&served.kernel));
    let ran: Vec<String> = schedule.passed().iter().filter_map(|point| point.strip_prefix("program:message:due-tick:Clock:").map(str::to_string)).collect();
    assert_eq!(ran, ["a", "b", "c"]);
    assert_eq!(field(&served.kernel, "Clock", "count"), json!(3.0));
    assert_eq!(table(&served.kernel, "lockPathForeignProgramTick"), program_ticks, "a tick on the program's own state stepped another owner in place");
    assert_eq!(table(&served.kernel, "lockPathForeignSteps"), foreign);
}

// P-058 L4 under one process (EXEC-CONC-15): the program is one process with one mailbox. Each due tick is one message
// and one scheduler turn of its own, and a message the program sends after them (the `SEND_TOUCH` dispatch, whose
// delivery to the row exists only once it ran) waits its turn behind them in arrival order; the row's message follows.
// Replaces the pass-era claim that another owner's message runs between the pass's ticks: the program's own messages
// never interleave with each other.
#[test]
fn a_pass_of_many_due_ticks_is_one_turn_per_tick_and_the_programs_next_message_waits_behind_them() {
    let served = served(None);
    let schedule = picks_held(&served.kernel);
    for tick in ["a", "b", "c"] {
        assert_eq!(served.kernel.send_due_tick("Clock", tick), DueTickSent::Sent, "{tick}");
    }
    {
        let _detached = served.kernel.enter_detached();
        served.kernel.host_turn(None).dispatch("Sender", None, "SEND_TOUCH", payload(json!({ "key": "between" }))).unwrap();
    }
    schedule.run_free();
    until("the ticks and the row's message ran", || settled(&served.kernel) && line_state(&served.kernel, "between") == "touched");
    let passed = schedule.passed();
    let at = |suffix: &str| passed.iter().position(|point| point.ends_with(suffix)).unwrap_or_else(|| panic!("{suffix} never ran: {passed:?}"));
    let (first, second, last) = (at(":message:due-tick:Clock:a"), at(":message:due-tick:Clock:b"), at(":message:due-tick:Clock:c"));
    let (dispatch, row) = (at("program:message:dispatch"), at(":message:deliver:Line:TOUCH"));
    assert!(first < second && second < last && last < dispatch && dispatch < row, "the program's messages did not run in arrival order, the row's after them: {passed:?}");
    let turns = |from: usize, to: usize| passed[from..to].iter().filter(|point| *point == "pick:program").count();
    assert!(turns(first, second) >= 1 && turns(second, last) >= 1, "two due ticks ran in one turn: {passed:?}");
}

// P-058 L4: a due tick that panics is its own message: it is contained, its tick may be sent again, and the next ticks
// run.
#[test]
fn a_due_tick_that_panics_is_contained_and_the_next_due_tick_runs() {
    let armed = Arc::new(AtomicBool::new(false));
    let served = served(Some(Arc::clone(&armed)));
    armed.store(true, Ordering::SeqCst);
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Sent);
    until("the crashed tick is no longer open", || !armed.load(Ordering::SeqCst) && settled(&served.kernel));
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Sent, "the crashed tick was left open");
    assert_eq!(served.kernel.send_due_tick("Clock", "b"), DueTickSent::Sent);
    until("the next ticks ran", || settled(&served.kernel) && field(&served.kernel, "Clock", "count") == json!(2.0));
}

// EXEC-TICK-10 (owner 2026-12-01, Erlang restart intensity): a tick whose run crashes every time is sent again only
// until it has crashed more than the supervisor's limit within its window; then it is given up on, counted, and no
// longer sent, while another tick goes on.
#[test]
fn a_due_tick_that_panics_every_time_is_given_up_after_the_restart_limit() {
    use orbital_core_runtime::os_host::supervise::MAX_RESTARTS;
    let broken = Arc::new(AtomicBool::new(true));
    let served = served_broken(Arc::clone(&broken));
    for sent in 0..=MAX_RESTARTS {
        assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Sent, "send {sent} is within the limit");
        until("the crashed tick is no longer open", || settled(&served.kernel));
    }
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::GivenUp, "a tick past the limit was sent again");
    assert_eq!(table(&served.kernel, "ticksGivenUp"), 1);
    assert_eq!(table(&served.kernel, "dueTicksOpen"), 0, "a given-up tick was left open");
    broken.store(false, Ordering::SeqCst);
    assert_eq!(served.kernel.send_due_tick("Clock", "b"), DueTickSent::Sent, "another tick of the trait stopped with it");
    until("the other tick ran", || settled(&served.kernel) && field(&served.kernel, "Clock", "count") == json!(1.0));
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::GivenUp, "the given-up tick came back with a healthy clock");
}

// Control: a tick that panics once and then succeeds is never given up on, however often it is sent after.
#[test]
fn control_a_due_tick_that_panics_once_keeps_running() {
    use orbital_core_runtime::os_host::supervise::MAX_RESTARTS;
    let armed = Arc::new(AtomicBool::new(true));
    let served = served(Some(Arc::clone(&armed)));
    for _ in 0..=MAX_RESTARTS + 4 {
        assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Sent);
        until("the tick ended", || settled(&served.kernel));
    }
    assert_eq!(table(&served.kernel, "ticksGivenUp"), 0);
    assert_eq!(field(&served.kernel, "Clock", "count"), json!((MAX_RESTARTS + 4) as f64));
}

// P-058 L4: a due tick a full program mailbox refuses is dropped and counted, never waited for and never left open.
#[test]
fn a_due_tick_a_full_program_mailbox_refuses_is_dropped_and_counted() {
    const MAILBOX_BOUND: usize = 65_536;
    let served = served(None);
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    for index in 0..MAILBOX_BOUND {
        assert_eq!(served.kernel.send_due_tick("Clock", &format!("filler-{index}")), DueTickSent::Sent);
    }
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Refused);
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Refused, "a refused tick was left open");
    assert_eq!(table(&served.kernel, "dueTicksRefused"), 2);
    assert_eq!(table(&served.kernel, "dueTicksOpen"), MAILBOX_BOUND as u64);
    // `let_pass` wakes no waiting picker; running free does, and picks the mailbox ready longest as `pick` would.
    schedule.run_free();
    until("the mailbox drained", || settled(&served.kernel));
    assert_eq!(served.kernel.send_due_tick("Clock", "a"), DueTickSent::Sent, "control: with room again the tick is sent");
    until("the tick ran", || settled(&served.kernel) && field(&served.kernel, "Clock", "count") == json!(1.0));
}

const FOREIGN_REASONS: [&str; 9] = [
    "lockPathForeignChild",
    "lockPathForeignCompletionRow",
    "lockPathForeignFrameProgram",
    "lockPathForeignFrameRow",
    "lockPathForeignProgramTick",
    "lockPathForeignProgramHost",
    "lockPathForeignRowKernel",
    "lockPathForeignNested",
    "lockPathForeignHeldLane",
];

// P-058 L4: a due tick whose cascade reaches a keyed row a row kernel owns reaches it, and whatever of that crossing is
// stepped in place is never counted as a host's turn on the program: a due tick is the program's tick.
#[test]
fn a_due_tick_whose_cascade_reaches_a_row_touches_it_and_never_counts_as_a_hosts_turn() {
    let served = served(None);
    let before: Vec<u64> = FOREIGN_REASONS.iter().map(|name| table(&served.kernel, name)).collect();
    assert_eq!(served.kernel.send_due_tick("Sender", "touch"), DueTickSent::Sent);
    until("the tick touched its row", || settled(&served.kernel) && line_state(&served.kernel, "ticked") == "touched");
    let deltas: Vec<(&str, u64)> = FOREIGN_REASONS.iter().zip(&before).map(|(name, was)| (*name, table(&served.kernel, name) - was)).collect();
    eprintln!("foreign steps of a due tick's crossing: {deltas:?}");
    assert_eq!(table(&served.kernel, "lockPathForeignProgramHost"), before[5], "a due tick's step counted as a host's turn: {deltas:?}");
}

// Control: a kernel with no owners served answers a due tick back for its host to fire where it is.
#[test]
fn control_with_no_owners_served_a_due_tick_is_answered_back() {
    let kernel = crate::support::TestKernel::server().register(due_program());
    assert_eq!(kernel.send_due_tick("Clock", "a"), DueTickSent::Unserved);
    assert_eq!(table(&kernel, "dueTicksOpen"), 0);
}

// One scheduler: an unwatched hosted guest's tick pass is a message in its own kernel's program mailbox, recorded by a
// schedule that follows that kernel, never work a timer thread queues or runs itself.
mod guest_ticker {
    use super::*;
    use orbital_core_runtime::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};

    struct Host {
        kernel: Arc<RuntimeKernel>,
        crashing: bool,
    }

    impl GuestHost for Host {
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.kernel)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Option<String> {
            None
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
            self.kernel.reregister_schema(schema).map_err(|e| e.to_string())
        }
        fn mount(&self, _: Option<&str>, _: &[orbital_core_runtime::effects::response::MountSeed], _: Value) -> Result<DispatchOutcomes, String> {
            Ok(Default::default())
        }
        fn dispatch(&self, _: &str, _: Option<&str>, _: &str, _: Value) -> Result<DispatchOutcomes, String> {
            Ok(Default::default())
        }
        fn request(&self, _: &Value, _: &orbital_core_base::value::ValueMap) -> Result<Value, orbital_core_runtime::effects::executor::SubstrateFailure> {
            Ok(Value::Null)
        }
        fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
            if self.crashing {
                panic!("an injected tick pass crash");
            }
            Ok(Default::default())
        }
    }

    struct Hosting(Arc<Host>);

    impl GuestHosting for Hosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            Arc::clone(&self.0) as Arc<dyn GuestHost>
        }
    }

    fn opener(guest_kernel: Arc<RuntimeKernel>) -> (RuntimeKernel, String) {
        opener_of(guest_kernel, false)
    }

    fn opener_of(guest_kernel: Arc<RuntimeKernel>, crashing: bool) -> (RuntimeKernel, String) {
        let schema = from_json_value(&json!({ "name": "opener", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }, { "name": "guest", "type": "string", "default": "" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [
                        ["program/open", "@payload.program", { "split": true }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [] }] } }] }] }))
        .unwrap();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), Default::default());
        kernel.register_schema(schema).unwrap();
        kernel.set_guest_hosting(Arc::new(Hosting(Arc::new(Host { kernel: guest_kernel, crashing }))));
        let guest = kernel.host_turn(None).dispatch("Opener", None, "GO", payload(json!({ "program": serde_json::to_value(program()).unwrap() }))).unwrap();
        drop(guest);
        let handle = serde_json::to_value(&kernel.host_turn(None).snapshot_trait("Opener", None).entity).unwrap()["guest"].as_str().unwrap_or_default().to_string();
        (kernel, handle)
    }

    fn passes(schedule: &Schedule) -> usize {
        schedule.passed().iter().filter(|point| point.starts_with("guest:message:guest-tick-pass")).count()
    }

    #[test]
    fn an_unwatched_guests_tick_pass_is_recorded_as_a_message_of_its_kernel() {
        let guest_kernel = served_with(program());
        let schedule = Schedule::new();
        schedule.run_free();
        guest_kernel.follow_schedule(schedule.clone(), "guest");
        let (_opener, handle) = opener(guest_kernel);
        assert!(handle.starts_with("guest-"), "{handle}");
        until("the unwatched guest's tick pass was a recorded message", || passes(&schedule) >= 2);
    }

    // EXEC-TICK-10: a guest whose tick pass panics every time is given up on after the restart limit: its passes stop,
    // it is counted, and the guest itself goes on.
    #[test]
    fn a_guests_tick_pass_that_panics_every_time_is_given_up_after_the_restart_limit() {
        use orbital_core_runtime::os_host::supervise::MAX_RESTARTS;
        let guest_kernel = served_with(program());
        let schedule = Schedule::new();
        schedule.run_free();
        guest_kernel.follow_schedule(schedule.clone(), "guest");
        let (_opener, _handle) = opener_of(Arc::clone(&guest_kernel), true);
        until("the guest's tick pass was given up on", || table(&guest_kernel, "ticksGivenUp") == 1);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(passes(&schedule), MAX_RESTARTS + 1, "a given-up pass was sent again: {:?}", schedule.passed());
    }

    // Control: a pass that never panics is never given up on.
    #[test]
    fn control_a_guests_tick_pass_that_does_not_panic_is_never_given_up() {
        let guest_kernel = served_with(program());
        let schedule = Schedule::new();
        schedule.run_free();
        guest_kernel.follow_schedule(schedule.clone(), "guest");
        let (_opener, _handle) = opener(Arc::clone(&guest_kernel));
        until("twelve passes ran", || passes(&schedule) >= 12);
        assert_eq!(table(&guest_kernel, "ticksGivenUp"), 0);
    }

    // Control: while a viewer's stream ticks the guest, the timer sends nothing.
    #[test]
    fn control_a_watched_guest_is_not_ticked_by_the_timer() {
        let guest_kernel = served_with(program());
        let schedule = Schedule::new();
        schedule.run_free();
        guest_kernel.follow_schedule(schedule.clone(), "guest");
        let (opener, handle) = opener(guest_kernel);
        for _ in 0..30 {
            opener.host_turn(None).guest_tick_pass(&handle).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(passes(&schedule), 0, "{:?}", schedule.passed());
    }
}
