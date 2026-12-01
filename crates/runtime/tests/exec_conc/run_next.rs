//! P-058 park cost: the rest of a parked dispatch runs next on the scheduler thread whose turn landed its reply (that
//! thread's run-next slot), a session turn's end wakes only the mailboxes that may wait on it, and a dispatch that parks
//! several times ends exactly as the same dispatch waited out in place. Order is decided by the host's answers; a bounded
//! wait only says that something which must end did end.

use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// Every table a parked dispatch, its session's turn or its call holds.
const CALL_TABLES: [&str; 9] = [
    "parkedCalls",
    "parkedOwnerCalls",
    "ownerCallsOpen",
    "ownerCallersWaiting",
    "sessionsWaitingOnCalls",
    "dispatchesWaitingOnSessions",
    "viewerDispatchesOpen",
    "viewerSessionsDispatching",
    "yieldedTurns",
];

fn no_call_left(kernel: &RuntimeKernel, after: &str) {
    let left = || CALL_TABLES.iter().map(|name| (*name, table(kernel, name))).filter(|(_, entries)| *entries > 0).collect::<Vec<_>>();
    let deadline = Instant::now() + BOUND;
    while !left().is_empty() {
        assert!(Instant::now() < deadline, "after {after} the tables still hold {:?}", left());
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The park and resume running totals this file reads, per kernel.
const PARK_ROWS: [&str; 6] = ["parkResumes", "parksOnOwnerCalls", "parksOnStoreCalls", "viewerDispatchesRun", "sessionTurnWakes", "parkResumesNotReady"];

fn park_rows(kernel: &RuntimeKernel) -> Vec<u64> {
    PARK_ROWS.iter().map(|name| table(kernel, name)).collect()
}

/// How much each of [`PARK_ROWS`] grew between two readings.
fn grew(before: &[u64], after: &[u64]) -> std::collections::BTreeMap<&'static str, u64> {
    PARK_ROWS.iter().zip(before.iter().zip(after)).map(|(name, (before, after))| (*name, after - before)).collect()
}

/// Lets the row probes through one by one: the n-th `probe/row` waits until at least n have been let through.
#[derive(Default)]
struct Turnstile {
    through: Mutex<usize>,
    moved: Condvar,
}

impl Turnstile {
    fn wait(&self, n: usize) {
        let mut through = self.through.lock().unwrap();
        while *through < n {
            through = self.moved.wait(through).unwrap();
        }
    }

    fn let_through(&self, n: usize) {
        *self.through.lock().unwrap() = n;
        self.moved.notify_all();
    }
}

/// A viewer's `View` sends `MARK` to the keyed row `Line` on `GO` (one row) and on `TWICE` (two rows, one after the
/// other). The row asks the host `probe/row`, then reports `DONE` back to `View`, whose `SAW` asks `probe/view`: the
/// host sees which thread stepped the row and which stepped the rest of the viewer's dispatch.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "run-next", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "emits": [{ "event": "MARK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
            "listens": [{ "event": "DONE", "triggers": "SAW", "source": { "kind": "orbital", "orbital": "Back", "trait": "Line" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "READ" },
                { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "MARK", { "key": "@payload.key" }]] },
                { "from": "idle", "to": "idle", "event": "TWICE", "effects": [["emit", "MARK", { "key": "@payload.a" }], ["emit", "MARK", { "key": "@payload.b" }]] },
                { "from": "idle", "to": "idle", "event": "SAW", "effects": [["call-service", "probe", "view", {}]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
    }, {
        "name": "Back",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Line", "linkedEntity": "Job",
            "emits": [{ "event": "DONE", "scope": "external", "payloadSchema": [{ "name": "n", "type": "number" }] }],
            "listens": [{ "event": "MARK", "triggers": "MARK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["call-service", "probe", "init", {}]] },
                { "from": "idle", "to": "idle", "event": "MARK", "effects": [["call-service", "probe", "row", {}], ["emit", "DONE", { "n": 1 }]] }] } }],
        "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }]
    }] }))
    .unwrap()
}

/// [`program`] on a kernel whose host runs its owners. The n-th `probe/row` waits for `rows` to let n through (counted in
/// `rows_asked`), the n-th `probe/init` for `inits` (counted in `inits_asked`; all let through until a test says
/// otherwise); every probe records its method and the thread that answered it.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<CompletionAnswerer>,
    rows: Arc<Turnstile>,
    rows_asked: Arc<AtomicUsize>,
    inits: Arc<Turnstile>,
    inits_asked: Arc<AtomicUsize>,
    probes: Arc<Mutex<Vec<(String, String)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

/// A test that holds a row inside a host answer holds a scheduler thread the scheduler cannot replace: one at a time.
fn held_one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static HELD: Mutex<()> = Mutex::new(());
    HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn served() -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    };
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
    kernel.register_schema(program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&CallSite>, _: Value| {}),
    ));
    let (rows, rows_asked, probes) = (Arc::new(Turnstile::default()), Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
    let (inits, inits_asked) = (Arc::new(Turnstile::default()), Arc::new(AtomicUsize::new(0)));
    inits.let_through(usize::MAX);
    let answer: Arc<CompletionAnswerer> = {
        let (rows, rows_asked, probes) = (Arc::clone(&rows), Arc::clone(&rows_asked), Arc::clone(&probes));
        let (inits, inits_asked) = (Arc::clone(&inits), Arc::clone(&inits_asked));
        Arc::new(move |request: &IoRequest| match request {
            IoRequest::CallService { key: None, method, .. } => {
                if method == "row" {
                    let n = rows_asked.fetch_add(1, Ordering::SeqCst) + 1;
                    rows.wait(n);
                }
                if method == "init" {
                    let n = inits_asked.fetch_add(1, Ordering::SeqCst) + 1;
                    inits.wait(n);
                }
                probes.lock().unwrap().push((method.to_string(), std::thread::current().name().unwrap_or_default().to_string()));
                IoAnswer::Service(Ok(Value::Null))
            }
            other => native.answer(other),
        })
    };
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, rows, rows_asked, inits, inits_asked, probes, _handles: handles }
}

type Begun = (bool, Result<DispatchOutcomes, String>);

/// `event` with `body` to `View` for `viewer`, begun as a host's request thread begins it, on a thread of its own.
fn begin(kernel: &Arc<RuntimeKernel>, viewer: &str, event: &'static str, body: serde_json::Value) -> Receiver<Begun> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (kernel, viewer) = (Arc::clone(kernel), viewer.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&viewer);
        let program = Arc::clone(&kernel);
        let start = Box::new(move || program.start_dispatch("View", None, event, payload(body), None, None));
        let begun = match kernel.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, None, start)) {
            Ok(reply) => (true, reply.wait().map_err(|e| e.to_string())),
            Err(_) => (false, Err("answered back to run in place".to_string())),
        };
        let _ = tx.send(begun);
    });
    rx
}

fn ended(begun: &Receiver<Begun>, what: &str) -> DispatchOutcomes {
    let (sent, result) = begun.recv_timeout(BOUND).unwrap_or_else(|_| panic!("{what} did not end within {BOUND:?}"));
    assert!(sent, "{what} was not sent to its owner");
    result.unwrap_or_else(|error| panic!("{what} failed: {error}"))
}

/// The same dispatch driven to its end by a host's thread in place, never as a message: its calls wait in place.
fn in_place(served: &Served, session: &str, event: &'static str, body: serde_json::Value) -> DispatchOutcomes {
    let (kernel, sink, answer, session) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), session.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&session);
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&*answer, request);
        let result = kernel.start_dispatch("View", None, event, payload(body), None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
        drop(scope);
        result.map_err(|e| e.to_string())
    })
    .join()
    .expect("the twin's thread")
    .expect("the twin waited out in place succeeded")
}

/// Each step a dispatch reported, without the rows' `INIT`: trait, event, state, whether it fired, renders and emits.
fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String, bool, Vec<String>)> {
    outcomes
        .iter()
        .filter(|(_, r)| r.event.as_deref().is_some_and(|event| event != "INIT"))
        .map(|(t, r)| {
            let effects = r.effect_results.iter().filter_map(|e| match &e.effect {
                Effect::RenderUi { slot, .. } => Some(format!("render:{slot}")),
                Effect::Emit { event, .. } => Some(format!("emit:{event}")),
                _ => None,
            });
            (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone(), r.executed, effects.collect())
        })
        .collect()
}

/// The thread that answered the last `probe/<method>`.
fn thread_of(served: &Served, method: &str) -> String {
    served.probes.lock().unwrap().iter().rev().find(|(asked, _)| asked == method).map(|(_, thread)| thread.clone()).unwrap_or_else(|| panic!("probe/{method} was never asked"))
}

/// The latest park the kernel numbered, 0 before any.
fn last_park(served: &Served) -> u64 {
    served.kernel.recent_parks().last().map_or(0, |(at, _)| *at)
}

/// The parks numbered after `since`, each with the call it waited on.
fn parks_since(served: &Served, since: u64) -> Vec<(u64, String)> {
    served.kernel.recent_parks().into_iter().filter(|(at, _)| *at > since).collect()
}

/// Wait until one dispatch is parked on an owner call while `held` holds (the callee inside a probe, or its mailbox busy);
/// print and answer the unit it is parked on.
fn parked_while(served: &Served, what: &str, since: u64, held: impl Fn() -> bool) -> Vec<String> {
    let deadline = Instant::now() + BOUND;
    while !(table(&served.kernel, "parkedOwnerCalls") == 1 && held()) {
        assert!(
            Instant::now() < deadline,
            "never parked while {what}: rows asked {}, inits asked {}, parked {}, parks so far {:?}",
            served.rows_asked.load(Ordering::SeqCst),
            served.inits_asked.load(Ordering::SeqCst),
            table(&served.kernel, "parkedOwnerCalls"),
            parks_since(served, since)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let units = served.kernel.parked_owner_call_units();
    println!("parked while {what} on {units:?}; parks so far {:?}", parks_since(served, since));
    units
}

/// [`parked_while`] the row is inside its `n`-th `probe/row`.
fn parked_at_row_probe(served: &Served, n: usize, since: u64) -> Vec<String> {
    parked_while(served, &format!("the row is inside probe/row {n}"), since, || served.rows_asked.load(Ordering::SeqCst) == n)
}

/// What `MARK`'s keyed row is called for once it exists: the one unit, `Line:MARK`.
const MARK: &str = "Line:MARK";

// Run next: the row's step lands its reply in a turn on scheduler thread T; the caller's rest runs next on T, before T
// takes anything from its run queue, so the host sees the row and the caller's next step on the same thread. The row
// instance exists for the caller's session (a keyed row's instance is the session's own: its state key carries the
// session, so a first `GO` waited out in place in the same session made it), so the dispatch makes exactly one call,
// `Line:MARK`, and parks once.
#[test]
fn a_reply_landed_in_a_turn_runs_its_callers_rest_next_on_that_thread() {
    let _one_held = held_one_at_a_time();
    let served = served();
    served.rows.let_through(usize::MAX);
    in_place(&served, "next-go", "GO", json!({ "key": "n1" }));
    ended(&begin(&served.kernel, "next-warm", "READ", json!({})), "the warm-up read");
    let base = served.rows_asked.load(Ordering::SeqCst);
    served.rows.let_through(base);
    let (rows, used, since) = (park_rows(&served.kernel), table(&served.kernel, "runNextUsed"), last_park(&served));
    let go = begin(&served.kernel, "next-go", "GO", json!({ "key": "n1" }));
    assert_eq!(parked_at_row_probe(&served, base + 1, since), [MARK]);
    served.rows.let_through(base + 1);
    let outcomes = ended(&go, "the parked caller");
    let parks = parks_since(&served, since);
    println!("the parks of one GO on an existing row: {parks:?}");
    assert_eq!(parks.iter().map(|(_, what)| what.as_str()).collect::<Vec<_>>(), [MARK], "{parks:?}");
    assert!(steps(&outcomes).iter().any(|(t, event, ..)| t == "View" && event == "SAW"), "the row's report back is missing: {:?}", steps(&outcomes));
    let (row, view) = (thread_of(&served, "row"), thread_of(&served, "view"));
    assert!(row.starts_with("orb-sched"), "the row stepped on {row}");
    assert_eq!(view, row, "the caller's rest ran on {view}, not next on {row}, the thread whose turn landed its reply");
    assert!(table(&served.kernel, "runNextUsed") > used, "no turn was taken from a run-next slot");
    let grown = grew(&rows, &park_rows(&served.kernel));
    for (row, count) in [("parksOnOwnerCalls", 1), ("parkResumes", 1), ("viewerDispatchesRun", 1), ("sessionTurnWakes", 1), ("parksOnStoreCalls", 0), ("parkResumesNotReady", 0)] {
        assert_eq!(grown[row], count, "{row}: {grown:?}; parks {parks:?}");
    }
    no_call_left(&served.kernel, "the parked caller ended");
}

// A dispatch that calls two rows whose instances exist for its session one after the other parks exactly twice, once on each `Line:MARK`; each park's
// session turn wakes only its own mailbox; no resume finds its call unanswered; its outcomes equal the same dispatch
// whose calls wait in place; nothing is left.
#[test]
fn a_dispatch_parked_on_several_calls_ends_as_its_twin_waited_in_place() {
    let _one_held = held_one_at_a_time();
    let served = served();
    served.rows.let_through(usize::MAX);
    in_place(&served, "twice", "TWICE", json!({ "a": "ta", "b": "tb" }));
    ended(&begin(&served.kernel, "twice-warm", "READ", json!({})), "the warm-up read");
    let base = served.rows_asked.load(Ordering::SeqCst);
    served.rows.let_through(base);
    let (rows, since) = (park_rows(&served.kernel), last_park(&served));
    let twice = begin(&served.kernel, "twice", "TWICE", json!({ "a": "ta", "b": "tb" }));
    assert_eq!(parked_at_row_probe(&served, base + 1, since), [MARK]);
    served.rows.let_through(base + 1);
    assert_eq!(parked_at_row_probe(&served, base + 2, since), [MARK]);
    served.rows.let_through(base + 2);
    let parked = ended(&twice, "the dispatch calling two rows");
    let parks = parks_since(&served, since);
    println!("the parks of one TWICE on existing rows: {parks:?}");
    assert_eq!(parks.iter().map(|(_, what)| what.as_str()).collect::<Vec<_>>(), [MARK, MARK], "{parks:?}");
    let grown = grew(&rows, &park_rows(&served.kernel));
    for (row, count) in [("parksOnOwnerCalls", 2), ("parkResumes", 2), ("viewerDispatchesRun", 1), ("sessionTurnWakes", 2), ("parksOnStoreCalls", 0), ("parkResumesNotReady", 0)] {
        assert_eq!(grown[row], count, "{row}: {grown:?}; parks {parks:?}");
    }
    no_call_left(&served.kernel, "the parked dispatch ended");
    served.rows.let_through(usize::MAX);
    let twin = in_place(&served, "twice-twin", "TWICE", json!({ "a": "ta", "b": "tb" }));
    assert_eq!(steps(&parked).iter().filter(|(t, event, ..)| t == "View" && event == "SAW").count(), 2, "{:?}", steps(&parked));
    assert_eq!(steps(&parked), steps(&twin), "the parked dispatch differs from its twin waited out in place");
    no_call_left(&served.kernel, "the twin ended");
}

/// `event` with `body` to `View` driven to its end in place on a thread of its own, as [`in_place`] drives it, without
/// waiting for it.
fn in_place_spawned(served: &Served, session: &str, event: &'static str, body: serde_json::Value) -> std::thread::JoinHandle<DispatchOutcomes> {
    let (kernel, sink, answer, session) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), session.to_string());
    std::thread::spawn(move || {
        let _viewer = kernel.enter_session(&session);
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&*answer, request);
        let result = kernel.start_dispatch("View", None, event, payload(body), None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
        drop(scope);
        result.expect("the holder waited out in place succeeded")
    })
}

// The first delivery to a keyed row with no instance yet for the caller's session is three calls, each parked on: the
// `MARK` call finds the row missing, creates it and answers with its `INIT` and the delivery again; then `INIT`, then
// `MARK`, each a call of its own. Each is made to wait on its callee so the caller parks on all three: the first queued
// behind another session's `MARK` on the same row owner, held inside its probe; the other two inside their own probes.
#[test]
fn a_first_delivery_to_a_new_row_is_three_calls_each_parked_on() {
    let _one_held = held_one_at_a_time();
    let served = served();
    ended(&begin(&served.kernel, "new-warm", "READ", json!({})), "the warm-up read");
    let (rows_base, inits_base) = (served.rows_asked.load(Ordering::SeqCst), served.inits_asked.load(Ordering::SeqCst));
    served.rows.let_through(rows_base);
    served.inits.let_through(inits_base + 1);
    let holder = in_place_spawned(&served, "new-holder", "GO", json!({ "key": "f1" }));
    until("the other session's MARK holds the row's owner inside its probe", || served.rows_asked.load(Ordering::SeqCst) == rows_base + 1);
    let (rows, since) = (park_rows(&served.kernel), last_park(&served));
    let go = begin(&served.kernel, "new-go", "GO", json!({ "key": "f1" }));
    assert_eq!(parked_while(&served, "the row's owner runs the other session's MARK", since, || true), [MARK]);
    served.rows.let_through(rows_base + 1);
    holder.join().expect("the holder ended");
    assert_eq!(parked_while(&served, "the row is inside its INIT's probe", since, || served.inits_asked.load(Ordering::SeqCst) == inits_base + 2), ["Line:INIT"]);
    served.inits.let_through(inits_base + 2);
    assert_eq!(parked_at_row_probe(&served, rows_base + 2, since), [MARK]);
    served.rows.let_through(rows_base + 2);
    ended(&go, "the first delivery to a new row");
    let parks = parks_since(&served, since);
    println!("the parks of one GO on a new row: {parks:?}");
    assert_eq!(parks.iter().map(|(_, what)| what.as_str()).collect::<Vec<_>>(), [MARK, "Line:INIT", MARK], "{parks:?}");
    let grown = grew(&rows, &park_rows(&served.kernel));
    for (row, count) in [("parksOnOwnerCalls", 3), ("parkResumes", 3), ("viewerDispatchesRun", 1), ("sessionTurnWakes", 3), ("parkResumesNotReady", 0)] {
        assert_eq!(grown[row], count, "{row}: {grown:?}; parks {parks:?}");
    }
    no_call_left(&served.kernel, "the first delivery to a new row ended");
}

// Control: a dispatch a host's thread drives waits on its calls in place: nothing parks, resumes or runs next.
#[test]
fn control_a_dispatch_a_hosts_thread_drives_parks_nothing() {
    let served = served();
    served.rows.let_through(usize::MAX);
    let rows = park_rows(&served.kernel);
    let outcomes = in_place(&served, "host-go", "GO", json!({ "key": "h1" }));
    assert!(steps(&outcomes).iter().any(|(t, event, ..)| t == "View" && event == "SAW"), "{:?}", steps(&outcomes));
    let grown = grew(&rows, &park_rows(&served.kernel));
    for row in ["parkResumes", "parksOnOwnerCalls", "viewerDispatchesRun"] {
        assert_eq!(grown[row], 0, "{grown:?}");
    }
    no_call_left(&served.kernel, "the dispatch driven in place");
}
