//! P-058 Phase 5 (P5-2): a host's tick timer only sends; its pass is the program's message, run by a scheduler thread,
//! and a pass still queued or running when the timer fires again is not queued a second time.
//! P-058 L4: the pass only finds the due ticks; each is a program message of its own, run in bounded turns that park on a
//! store call, sent again only once its last firing has ended, dropped and counted when the mailbox is full.

use super::owner_kernels::served_with;
use orbital_core_base::bus_event::tick_event_key;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::json_value::value_to_json;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::owners::{DetachedScope, DueTickSent};
use orbital_core_runtime::kernel::owners::{TickPassFn, TickPassSent};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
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

fn recording() -> (TickPassFn, Arc<Mutex<Vec<String>>>) {
    let ran: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&ran);
    let pass: TickPassFn = Arc::new(move || seen.lock().unwrap().push(std::thread::current().name().unwrap_or("unnamed").to_string()));
    (pass, ran)
}

// P5-2: the timer's thread runs no kernel code; the pass runs on a scheduler thread.
#[test]
fn a_tick_pass_runs_on_a_scheduler_thread_not_the_timers() {
    let kernel = served_with(program());
    let (pass, ran) = recording();
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::Sent);
    until("the pass ran", || !ran.lock().unwrap().is_empty());
    let thread = ran.lock().unwrap()[0].clone();
    assert!(thread.starts_with("orb-sched-"), "the tick pass ran on `{thread}`");
}

// Control: a kernel with no owners served runs the pass on the timer's own thread, as before.
#[test]
fn control_with_no_owners_served_the_pass_runs_on_the_timers_thread() {
    let kernel = crate::support::TestKernel::server().register(program());
    let (pass, ran) = recording();
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::RanHere);
    let here = std::thread::current().name().unwrap_or("unnamed").to_string();
    assert_eq!(*ran.lock().unwrap(), [here]);
}

// The pass is the program's own message: a schedule records it on the program's mailbox.
#[test]
fn a_tick_pass_is_recorded_as_the_programs_message() {
    let kernel = served_with(program());
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    let (pass, ran) = recording();
    kernel.send_tick_pass(&pass);
    until("the pass ran", || !ran.lock().unwrap().is_empty() && !kernel.owner_work_in_flight());
    assert!(schedule.passed().iter().any(|point| point == "program:message:tick-pass"), "{:?}", schedule.passed());
}

// A slow pass does not pile passes up: firings while one is queued or running are coalesced, and the next firing after
// it ends is sent again.
#[test]
fn a_slow_tick_pass_does_not_pile_up_passes() {
    let kernel = served_with(program());
    let runs = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let pass: TickPassFn = {
        let (runs, gate) = (Arc::clone(&runs), Arc::clone(&gate));
        Arc::new(move || {
            runs.fetch_add(1, Ordering::SeqCst);
            let (open, opened) = &*gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = opened.wait(open).unwrap();
            }
        })
    };
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::Sent);
    until("the first pass is running", || runs.load(Ordering::SeqCst) == 1);
    let firings: Vec<TickPassSent> = (0..10).map(|_| kernel.send_tick_pass(&pass)).collect();
    assert!(firings.iter().all(|sent| *sent == TickPassSent::Coalesced), "{firings:?}");
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    until("the pass ended", || !kernel.owner_work_in_flight());
    assert_eq!(runs.load(Ordering::SeqCst), 1, "coalesced firings ran");
    assert_eq!(kernel.send_tick_pass(&pass), TickPassSent::Sent, "control: a firing after the pass ended is sent");
    until("the next pass ran", || runs.load(Ordering::SeqCst) == 2);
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
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let clock = crash.map(|armed| {
        let clock: orbital_core_runtime::config::DispatchClock = Arc::new(move || {
            if armed.swap(false, Ordering::SeqCst) {
                panic!("an injected clock crash");
            }
            1_000.0
        });
        clock
    });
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
    serde_json::to_value(&kernel.snapshot_trait(trait_name, None).entity).unwrap()[field].clone()
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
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
        let _viewer = kernel.enter_session(&viewer);
        let program = Arc::clone(&kernel);
        let start = Box::new(move || program.start_dispatch("View", None, event, Value::Null, None, None));
        let begun = match kernel.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, None, start)) {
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

// P-058 L4, decided by the schedule: a pass's due ticks are bounded, one message per turn, so a row's message sent after
// the first of them runs before the last. Red under the one-message pass: every tick ran in the pass's one turn.
#[test]
fn a_pass_of_many_due_ticks_lets_another_owners_message_run_between_its_ticks() {
    let served = served(None);
    let schedule = picks_held(&served.kernel);
    for tick in ["a", "b", "c"] {
        assert_eq!(served.kernel.send_due_tick("Clock", tick), DueTickSent::Sent, "{tick}");
    }
    {
        let _detached = DetachedScope::enter();
        served.kernel.dispatch("Sender", None, "SEND_TOUCH", payload(json!({ "key": "between" }))).unwrap();
    }
    // `let_pass` wakes no waiting picker; running free does, and picks the mailbox ready longest as `pick` would.
    schedule.run_free();
    until("the ticks and the row's message ran", || settled(&served.kernel) && line_state(&served.kernel, "between") == "touched");
    let passed = schedule.passed();
    let at = |suffix: &str| passed.iter().position(|point| point.ends_with(suffix)).unwrap_or_else(|| panic!("{suffix} never ran: {passed:?}"));
    let (first, row, last) = (at(":message:due-tick:Clock:a"), at(":message:deliver:Line:TOUCH"), at(":message:due-tick:Clock:c"));
    assert!(first < row && row < last, "the row's message did not run between the ticks: {passed:?}");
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

// P-058 L4: a due tick a full program mailbox refuses is dropped and counted, never waited for and never left open.
#[test]
fn a_due_tick_a_full_program_mailbox_refuses_is_dropped_and_counted() {
    const MAILBOX_BOUND: usize = 65_536;
    let served = served(None);
    let schedule = picks_held(&served.kernel);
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
