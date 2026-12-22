//! EXEC-CONC-9b (P-058 park cost): the rest of a parked dispatch runs next on the scheduler thread whose turn landed its reply (that
//! thread's run-next slot), a session turn's end wakes only the mailboxes that may wait on it, and a dispatch that parks
//! several times ends exactly as the same dispatch waited out in place. Order is decided by the host's answers; a bounded
//! wait only says that something which must end did end.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::schedule::Schedule;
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
const CALL_TABLES: [&str; 8] = [
    "parkedCalls",
    "parkedOwnerCalls",
    "ownerCallsOpen",
    "ownerCallersWaiting",
    "sessionsWaitingOnCalls",
    "dispatchesWaitingOnSessions",
    "viewerDispatchesOpen",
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
const PARK_ROWS: [&str; 7] = ["parkResumes", "parksOnOwnerCalls", "parksOnStoreCalls", "viewerDispatchesRun", "sessionTurnWakes", "parkResumesNotReady", "resumesRunNext"];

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
/// host sees which thread stepped the row and which stepped the rest of the viewer's dispatch. `Line` is a `boot` trait:
/// a viewer's delivery to it steps the program session's row for that viewer (EXEC-DIST-9), and the row, left quiet in
/// `idle`, is dropped when its dispatch ends (EXEC-STEP-1b), so every `GO` meets a new row.
fn program() -> OrbitalSchema {
    program_of(
        json!([{ "name": "idle", "isInitial": true }]),
        json!([
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["call-service", "probe", "init", {}]] },
            { "from": "idle", "to": "idle", "event": "MARK", "effects": [["call-service", "probe", "row", {}], ["emit", "DONE", { "n": 1 }]] }]),
        json!({ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }),
    )
}

/// [`program`] with `Line` on a page of its own, so each viewer's session holds its own row of a key, and `MARK` leaving
/// the row `marked`, so it is not quiet and stays when its dispatch ends.
fn session_program() -> OrbitalSchema {
    program_of(
        json!([{ "name": "idle", "isInitial": true }, { "name": "marked" }]),
        json!([
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["call-service", "probe", "init", {}]] },
            { "from": "idle", "to": "marked", "event": "MARK", "effects": [["call-service", "probe", "row", {}], ["emit", "DONE", { "n": 1 }]] },
            { "from": "marked", "to": "marked", "event": "MARK", "effects": [["call-service", "probe", "row", {}], ["emit", "DONE", { "n": 1 }]] }]),
        json!({ "name": "Lines", "path": "/lines", "traits": [{ "ref": "Line" }] }),
    )
}

/// [`program`] whose row's `INIT` emits a `DONE` its declaration refuses: the step fails.
fn failing_init_program() -> OrbitalSchema {
    program_of(
        json!([{ "name": "idle", "isInitial": true }]),
        json!([
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["call-service", "probe", "init", {}], ["emit", "DONE", { "n": "not a number" }]] },
            { "from": "idle", "to": "idle", "event": "MARK", "effects": [["call-service", "probe", "row", {}], ["emit", "DONE", { "n": 1 }]] }]),
        json!({ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }),
    )
}

fn program_of(line_states: serde_json::Value, line_transitions: serde_json::Value, line_page: serde_json::Value) -> OrbitalSchema {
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
            "stateMachine": { "states": line_states, "transitions": line_transitions } }],
        "pages": [line_page]
    }] }))
    .unwrap()
}

/// [`program`] on a kernel whose host runs its owners. The n-th `probe/row` waits for `rows` to let n through (counted in
/// `rows_asked`), the n-th `probe/init` for `inits` (counted in `inits_asked`; all let through until a test says
/// otherwise); every probe records its method and the thread that answered it.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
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
    served_with(program())
}

fn host_answered() -> orbital_core_runtime::config::KernelConfig {
    orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..Default::default()
    }
}

fn served_with(schema: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), host_answered());
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let (rows, rows_asked, probes) = (Arc::new(Turnstile::default()), Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
    let (inits, inits_asked) = (Arc::new(Turnstile::default()), Arc::new(AtomicUsize::new(0)));
    inits.let_through(usize::MAX);
    let answer: Arc<dyn CompletionAnswerer> = {
        let (rows, rows_asked, probes) = (Arc::clone(&rows), Arc::clone(&rows_asked), Arc::clone(&probes));
        let (inits, inits_asked) = (Arc::clone(&inits), Arc::clone(&inits_asked));
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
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
            other => native.answer(ask, other),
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
        let turn = kernel.host_turn(Some(&viewer));
        let start: orbital_core_runtime::kernel::viewer_dispatch::DispatchStart = Box::new(move |turn| turn.start_dispatch("View", None, event, payload(body), None, None));
        let begun = match turn.send_viewer_dispatch(ViewerDispatch::new(Some(viewer.clone()), None, start)) {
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
    in_place_result(served, session, event, body).expect("the twin waited out in place succeeded")
}

fn in_place_result(served: &Served, session: &str, event: &'static str, body: serde_json::Value) -> Result<DispatchOutcomes, String> {
    let (kernel, sink, answer, session) = (Arc::clone(&served.kernel), Arc::clone(&served.sink), Arc::clone(&served.answer), session.to_string());
    std::thread::spawn(move || {
        let turn = kernel.host_turn(Some(&session));
        let scope = sink.begin_dispatch();
        let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
        let result = turn.start_dispatch("View", None, event, payload(body), None, None).and_then(|progress| drive_blocking(&kernel, progress, &ask));
        drop(scope);
        result.map_err(|e| e.to_string())
    })
    .join()
    .expect("the twin's thread")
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

/// Each step a dispatch reported whose transition fired, the rows' `INIT` included, as `<trait>:<event>`.
fn ran(outcomes: &DispatchOutcomes) -> Vec<String> {
    outcomes.iter().filter_map(|(t, r)| r.event.as_deref().map(|event| format!("{t}:{event}"))).collect()
}

/// `event` with `body` to `View` for `session` on a second kernel of its own that one host drives to its end: the twin a
/// dispatch on the served kernel is compared with.
fn alone(schema: OrbitalSchema, session: &str, event: &str, body: serde_json::Value) -> Result<DispatchOutcomes, String> {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), host_answered());
    kernel.register_schema(schema).unwrap();
    let native = orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        Arc::new(orbital_core_runtime::os_host::OsHandles::default()),
    );
    let sink = crate::support::hosted(
        &kernel,
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::CallService { key: None, .. } => IoAnswer::Service(Ok(Value::Null)),
            other => native.answer(ask, other),
        }),
    );
    let turn = kernel.host_turn(Some(session));
    turn.start_dispatch("View", None, event, payload(body), None, None).and_then(|progress| sink.drive(progress)).map_err(|e| e.to_string())
}

/// The calls each park numbered after `since` waited on.
fn parked_on(served: &Served, since: u64) -> Vec<String> {
    parks_since(served, since).into_iter().map(|(_, what)| what).collect()
}

/// The row `Line` of `key` in `session`: its state, `None` when the session holds no row of that key.
fn line_state(served: &Served, session: &str, key: &str) -> Option<String> {
    let turn = served.kernel.host_turn(Some(session));
    turn.get_state("Line", Some(key)).map(|state| state.current_state)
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
// takes anything from its run queue (`resumesRunNext`, `runNextUsed`). The row is
// new (see [`program`]): its owner creates it and steps its `INIT` and then `MARK` in the one call, so the dispatch makes
// exactly one call, `Line:MARK`, and parks once.
#[test]
fn a_reply_landed_in_a_turn_runs_its_callers_rest_next_on_that_thread() {
    let _one_held = held_one_at_a_time();
    let served = served();
    served.rows.let_through(usize::MAX);
    ended(&begin(&served.kernel, "next-warm", "READ", json!({})), "the warm-up read");
    let base = served.rows_asked.load(Ordering::SeqCst);
    served.rows.let_through(base);
    let (rows, used, since) = (park_rows(&served.kernel), table(&served.kernel, "runNextUsed"), last_park(&served));
    let go = begin(&served.kernel, "next-go", "GO", json!({ "key": "n1" }));
    assert_eq!(parked_at_row_probe(&served, base + 1, since), [MARK]);
    // Until the caller's wake is on its call and its mailbox turn is over, a reply that lands resumes it on the caller's
    // own thread: the row is held in its probe until then.
    until("the parked caller awaits only its reply", || served.kernel.parked_owner_calls_awaiting_reply() == 1);
    served.rows.let_through(base + 1);
    let outcomes = ended(&go, "the parked caller");
    let parks = parks_since(&served, since);
    println!("the parks of one GO on a new row: {parks:?}");
    assert_eq!(parks.iter().map(|(_, what)| what.as_str()).collect::<Vec<_>>(), [MARK], "{parks:?}");
    assert!(steps(&outcomes).iter().any(|(t, event, ..)| t == "View" && event == "SAW"), "the row's report back is missing: {:?}", steps(&outcomes));
    // S9: the probes are host asks, answered on the I/O pool; where the rest ran is read from the run-next rows below.
    for probe in ["row", "view"] {
        assert_eq!(thread_of(&served, probe), "dispatch-worker", "probe/{probe} was answered off the dispatch lane");
    }
    assert!(table(&served.kernel, "runNextUsed") > used, "no turn was taken from a run-next slot");
    let grown = grew(&rows, &park_rows(&served.kernel));
    for (row, count) in [("parksOnOwnerCalls", 1), ("parkResumes", 1), ("viewerDispatchesRun", 1), ("sessionTurnWakes", 0), ("parksOnStoreCalls", 0), ("parkResumesNotReady", 0), ("resumesRunNext", 1)] {
        assert_eq!(grown[row], count, "{row}: {grown:?}; parks {parks:?}");
    }
    no_call_left(&served.kernel, "the parked caller ended");
}

// A dispatch that sends two `MARK`s to one new row of its session's own (see [`session_program`]) parks exactly twice,
// once on each `Line:MARK`: the first call creates the row and steps its `INIT` and `MARK`, the second finds it `marked`.
// A parked process holds only itself: handing its turn back wakes no other mailbox; no resume finds its call unanswered; its outcomes equal the same
// dispatch whose calls wait in place and the same dispatch on a kernel of its own; nothing is left. (`TWICE` to two
// keys would not park: two distinct rows of the program session run as keyed children, which wait on their calls in
// place, EXEC-CONC-1a.)
#[test]
fn a_dispatch_parked_on_several_calls_ends_as_its_twin_waited_in_place() {
    let _one_held = held_one_at_a_time();
    let served = served_with(session_program());
    served.rows.let_through(usize::MAX);
    ended(&begin(&served.kernel, "twice-warm", "READ", json!({})), "the warm-up read");
    let (base, inits) = (served.rows_asked.load(Ordering::SeqCst), served.inits_asked.load(Ordering::SeqCst));
    served.rows.let_through(base);
    let (rows, since) = (park_rows(&served.kernel), last_park(&served));
    let twice = begin(&served.kernel, "twice", "TWICE", json!({ "a": "tw", "b": "tw" }));
    assert_eq!(parked_at_row_probe(&served, base + 1, since), [MARK]);
    served.rows.let_through(usize::MAX);
    let parked = ended(&twice, "the dispatch calling one row twice");
    let parks = parks_since(&served, since);
    println!("the parks of one TWICE on one new row: {parks:?}");
    assert_eq!(parked_on(&served, since), [MARK, MARK], "{parks:?}");
    let grown = grew(&rows, &park_rows(&served.kernel));
    for (row, count) in [("parksOnOwnerCalls", 2), ("parkResumes", 2), ("viewerDispatchesRun", 1), ("sessionTurnWakes", 0), ("parksOnStoreCalls", 0), ("parkResumesNotReady", 0)] {
        assert_eq!(grown[row], count, "{row}: {grown:?}; parks {parks:?}");
    }
    assert_eq!(served.inits_asked.load(Ordering::SeqCst) - inits, 1, "the row's INIT ran other than once");
    assert_eq!(ran(&parked).iter().filter(|step| *step == "Line:INIT").count(), 1, "{:?}", ran(&parked));
    no_call_left(&served.kernel, "the parked dispatch ended");
    let twin = in_place(&served, "twice-twin", "TWICE", json!({ "a": "tw", "b": "tw" }));
    let alone = alone(session_program(), "twice-alone", "TWICE", json!({ "a": "tw", "b": "tw" })).expect("the dispatch on a kernel of its own");
    for other in [&twin, &alone] {
        assert_eq!(ran(&parked), ran(other), "the parked dispatch differs from its twin");
        assert_eq!(steps(&parked), steps(other), "the parked dispatch differs from its twin");
    }
    assert_eq!(line_state(&served, "twice", "tw").as_deref(), Some("marked"));
    no_call_left(&served.kernel, "the twin ended");
}

// Owner 2026-12-01: a session's first delivery to a new keyed row is ONE call. The row's owner creates the row, steps its
// `INIT` and then `MARK` as two units of the one called unit, and replies once; the caller applies both in that order.
// The caller parks once, on `Line:MARK`, and ends as the same dispatch waited out in place, as the same dispatch on a
// kernel of its own, and as the three calls this replaced did.
#[test]
fn a_first_delivery_to_a_new_row_is_one_call() {
    let _one_held = held_one_at_a_time();
    let served = served();
    served.rows.let_through(usize::MAX);
    ended(&begin(&served.kernel, "new-warm", "READ", json!({})), "the warm-up read");
    let (rows_base, inits_base) = (served.rows_asked.load(Ordering::SeqCst), served.inits_asked.load(Ordering::SeqCst));
    let (rows, since) = (park_rows(&served.kernel), last_park(&served));
    let go = ended(&begin(&served.kernel, "new-go", "GO", json!({ "key": "f1" })), "the first delivery to a new row");
    let parks = parks_since(&served, since);
    println!("the parks of one GO on a new row: {parks:?}");
    assert_eq!(parked_on(&served, since), [MARK], "{parks:?}");
    let grown = grew(&rows, &park_rows(&served.kernel));
    for (row, count) in [("parksOnOwnerCalls", 1), ("parkResumes", 1), ("viewerDispatchesRun", 1), ("sessionTurnWakes", 0), ("parksOnStoreCalls", 0), ("parkResumesNotReady", 0)] {
        assert_eq!(grown[row], count, "{row}: {grown:?}; parks {parks:?}");
    }
    assert_eq!((served.rows_asked.load(Ordering::SeqCst) - rows_base, served.inits_asked.load(Ordering::SeqCst) - inits_base), (1, 1));
    assert_eq!(ran(&go), ["View:GO", "Line:INIT", "Line:MARK", "View:SAW"]);
    no_call_left(&served.kernel, "the first delivery to a new row ended");
    let twin = in_place(&served, "new-twin", "GO", json!({ "key": "f2" }));
    let alone = alone(program(), "new-alone", "GO", json!({ "key": "f3" })).expect("the dispatch on a kernel of its own");
    for other in [&twin, &alone] {
        assert_eq!(ran(&go), ran(other), "the one call differs from its twin");
        assert_eq!(steps(&go), steps(other), "the one call differs from its twin");
    }
    no_call_left(&served.kernel, "the twin ended");
}

// A second session's first delivery to the same key initialises the row of that session (one call each, an `INIT` each);
// the first session's next delivery finds its row `marked` and is one call with no `INIT`, as before.
#[test]
fn a_second_sessions_first_delivery_to_a_key_initialises_its_own_row_in_one_call() {
    let _one_held = held_one_at_a_time();
    let served = served_with(session_program());
    served.rows.let_through(usize::MAX);
    ended(&begin(&served.kernel, "own-warm", "READ", json!({})), "the warm-up read");
    let mut runs = Vec::new();
    for (session, inits) in [("own-a", 1), ("own-b", 1), ("own-a", 0)] {
        let (before, since) = (served.inits_asked.load(Ordering::SeqCst), last_park(&served));
        let go = ended(&begin(&served.kernel, session, "GO", json!({ "key": "k1" })), "a GO to k1");
        assert_eq!(parked_on(&served, since), [MARK], "{session}");
        assert_eq!(served.inits_asked.load(Ordering::SeqCst) - before, inits, "{session}: INIT ran other than {inits} times");
        runs.push(ran(&go));
    }
    assert_eq!(runs[0], ["View:GO", "Line:INIT", "Line:MARK", "View:SAW"]);
    assert_eq!(runs[1], runs[0], "the second session's row was not its own");
    assert_eq!(runs[2], ["View:GO", "Line:MARK", "View:SAW"]);
    for session in ["own-a", "own-b"] {
        assert_eq!(line_state(&served, session, "k1").as_deref(), Some("marked"), "{session}");
    }
    let alone = alone(session_program(), "own-alone", "GO", json!({ "key": "k1" })).expect("the dispatch on a kernel of its own");
    assert_eq!(ran(&alone), runs[0]);
    no_call_left(&served.kernel, "the three GOs ended");
}

// The row's `INIT` fails: the delivery never runs (`probe/row` is never asked) and the dispatch ends with `INIT`'s
// failure, as it does waited out in place and on a kernel of its own. One call.
#[test]
fn an_init_that_fails_ends_the_dispatch_and_the_delivery_never_runs() {
    let _one_held = held_one_at_a_time();
    let served = served_with(failing_init_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    served.rows.let_through(usize::MAX);
    ended(&begin(&served.kernel, "fail-warm", "READ", json!({})), "the warm-up read");
    let (rows_base, inits_base, since) = (served.rows_asked.load(Ordering::SeqCst), served.inits_asked.load(Ordering::SeqCst), last_park(&served));
    let (sent, parked) = begin(&served.kernel, "fail-go", "GO", json!({ "key": "x1" })).recv_timeout(BOUND).expect("the failing GO ended");
    assert!(sent);
    assert_eq!(parked_on(&served, since), [MARK]);
    let refused = "Line emitted Payload validation failed for event 'DONE'";
    let twin = in_place_result(&served, "fail-twin", "GO", json!({ "key": "x2" }));
    let alone = alone(failing_init_program(), "fail-alone", "GO", json!({ "key": "x3" }));
    for (what, result) in [("parked", &parked), ("in place", &twin), ("alone", &alone)] {
        let error = result.as_ref().err().unwrap_or_else(|| panic!("the {what} GO did not fail"));
        assert!(error.contains(refused), "the {what} GO failed otherwise: {error}");
    }
    assert_eq!(served.rows_asked.load(Ordering::SeqCst), rows_base, "a delivery ran after its row's INIT failed");
    assert_eq!(served.inits_asked.load(Ordering::SeqCst) - inits_base, 2, "INIT ran other than once per GO");
    no_call_left(&served.kernel, "the failing GOs ended");
}

// EXEC-SEED-2 on a row owner: another delivery for a row whose owner is initialising it waits in that owner's mailbox
// until the whole call (`INIT` and the delivery) has ended; it never steps between them. Session `a`'s call is held
// inside its row's `probe/init`; session `b`'s call to the same key waits, parked, with nothing of it stepped; once
// released, `a`'s `INIT` and `MARK` run, then `b`'s own `INIT` and `MARK`.
#[test]
fn a_call_for_a_row_its_owner_is_initialising_waits_for_the_whole_call() {
    let _one_held = held_one_at_a_time();
    let served = served_with(session_program());
    served.rows.let_through(usize::MAX);
    ended(&begin(&served.kernel, "hold-warm", "READ", json!({})), "the warm-up read");
    let (rows_base, inits_base, since) = (served.rows_asked.load(Ordering::SeqCst), served.inits_asked.load(Ordering::SeqCst), last_park(&served));
    let probes_base = served.probes.lock().unwrap().len();
    served.inits.let_through(inits_base);
    let a = begin(&served.kernel, "hold-a", "GO", json!({ "key": "h1" }));
    until("a's row is inside its INIT's probe", || served.inits_asked.load(Ordering::SeqCst) == inits_base + 1);
    let b = begin(&served.kernel, "hold-b", "GO", json!({ "key": "h1" }));
    until("both callers are parked", || table(&served.kernel, "parkedOwnerCalls") == 2);
    assert_eq!(served.kernel.parked_owner_call_units(), [MARK, MARK]);
    assert_eq!((served.inits_asked.load(Ordering::SeqCst), served.rows_asked.load(Ordering::SeqCst)), (inits_base + 1, rows_base), "a step ran while a's row was inside its INIT");
    served.inits.let_through(usize::MAX);
    let (a, b) = (ended(&a, "a's GO"), ended(&b, "b's GO"));
    let probes: Vec<String> = served.probes.lock().unwrap()[probes_base..].iter().map(|(method, _)| method.clone()).filter(|method| method != "view").collect();
    assert_eq!(probes, ["init", "row", "init", "row"], "another call stepped between a row's INIT and its delivery");
    assert_eq!(parked_on(&served, since), [MARK, MARK]);
    for outcomes in [&a, &b] {
        assert_eq!(ran(outcomes), ["View:GO", "Line:INIT", "Line:MARK", "View:SAW"]);
    }
    no_call_left(&served.kernel, "both GOs ended");
}

// Control: a dispatch a host's thread drives waits on its calls in place: nothing parks, resumes or runs next.
#[test]
fn control_a_dispatch_a_hosts_thread_drives_parks_nothing() {
    let _one_held = held_one_at_a_time();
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
