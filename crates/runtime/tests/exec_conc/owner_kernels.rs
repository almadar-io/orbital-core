//! EXEC-CONC-10 (P-057 Phase 4): an owner kernel has its own step scope and journal over its parent's program
//! and instance tables. Two owners' dispatches run in parallel, and what each commits is the one state every kernel of
//! the program reads.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "owners", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "n", "type": "number" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key", "n": "@payload.n" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }], "transitions": [
                  { "from": "idle", "to": "done", "event": "WORK", "effects": [["set", "@entity.sum",
                      ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]]] }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn work(kernel: &RuntimeKernel, row: &str, n: u64) -> Duration {
    let started = Instant::now();
    kernel.program_turn().dispatch("Line", Some(row), "WORK", from_json_value(&json!({ "key": row, "n": n })).unwrap()).unwrap();
    started.elapsed()
}

/// A size of WORK that takes at least `at_least` here, on a row nobody reads afterwards.
fn sized(kernel: &RuntimeKernel, at_least: Duration) -> u64 {
    let mut n = 20_000;
    let mut probe = 0;
    loop {
        probe += 1;
        if work(kernel, &format!("probe-{probe}"), n) >= at_least || n >= 50_000_000 {
            return n;
        }
        n *= 2;
    }
}

fn state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.program_turn().get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

/// Wait for `ready`: a state another thread is about to reach, never a duration that is asserted on.
fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// S9 (owner 2026-12-02) under one process (owner 2026-12-05): a second thread's entry into a process another thread's
/// entry stands inside is never refused. Both address row `a` of `Line`, one process (P-058 L8b), so the second runs once
/// the held unit ends, and both end.
#[test]
fn a_second_entry_into_a_process_another_thread_steps_in_is_never_refused_and_runs_after_the_held_unit() {
    let program = Arc::new(crate::support::TestKernel::server().register(program()));
    let schedule = Schedule::new();
    program.follow_schedule(schedule.clone(), "k");
    let a = { let p = Arc::clone(&program); std::thread::spawn(move || work(&p, "a", 1)) };
    let held = schedule.await_parked(1);
    assert!(held.iter().all(|point| point.ends_with(":unit-begin")), "{held:?}");
    let b = { let p = Arc::clone(&program); std::thread::spawn(move || work(&p, "a", 1)) };
    std::thread::sleep(Duration::from_millis(100));
    assert!(!b.is_finished(), "the second entry stepped row a's process while its held unit ran");
    schedule.run_free();
    (a.join().unwrap(), b.join().unwrap());
    assert_eq!(state(&program, "a"), "done");
}

/// A program kernel whose host runs its owners (a completion sink is installed), as the native server's is.
fn served() -> Arc<RuntimeKernel> {
    served_with(program())
}

pub(crate) fn served_with(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    served_on(schema, false)
}

/// [`served_with`] whose owners' mailboxes run on the calling thread (EXEC-CONC-2).
pub(crate) fn served_here_with(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    served_on(schema, true)
}

fn served_on(schema: OrbitalSchema, calling_thread: bool) -> Arc<RuntimeKernel> {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default());
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let sink = orbital_core_runtime::os_host::completion::KernelCompletionSink::new(
        kernel.clone(),
        native,
        Arc::new(|_: &orbital_core_runtime::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {}),
    );
    let sink = Arc::new(if calling_thread { sink.on_calling_thread() } else { sink });
    handles.completions.set_sink(sink.clone());
    std::mem::forget(sink);
    std::mem::forget(handles);
    kernel
}

fn wait_done(kernel: &RuntimeKernel, rows: &[&str], within: Duration) -> Duration {
    let started = Instant::now();
    while rows.iter().any(|row| state(kernel, row) != "done") {
        assert!(started.elapsed() < within, "rows {rows:?} not done within {within:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
    started.elapsed()
}

/// EXEC-CONC-10: once a host runs the program's owners, the deliveries a shared trait makes to two program-wide rows
/// are messages to those rows' schedulers, which step them in parallel; the program reads both rows as committed.
#[test]
fn a_served_program_steps_its_rows_on_their_owners_in_parallel() {
    let kernel = served();
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let rows: Vec<String> = (0..16).map(|i| format!("r{i}")).collect();
    {
        // As a completion no one awaits (a socket read on the central orb) fans out: its deliveries are sent.
        for row in &rows {
            kernel.detached_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": row, "n": 1 })).unwrap()).unwrap();
        }
    }
    // With two schedulers or more, two of them are inside a unit of a row of theirs at once.
    if std::thread::available_parallelism().map_or(1, |n| n.get()) >= 3 {
        let stopped = schedule.await_parked_apart(2);
        assert!(stopped.iter().all(|point| point.starts_with("scheduler-") && point.ends_with(":unit-begin")), "{stopped:?}");
    }
    schedule.run_free();
    until("every row is done", || rows.iter().all(|row| state(&kernel, row) == "done"));
}

fn http_program() -> OrbitalSchema {
    let mut schema = serde_json::to_value(program()).unwrap();
    schema["orbitals"][0]["pages"] = json!([{ "name": "Api", "path": "/", "protocol": "http", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }]);
    from_json_value(&schema).unwrap()
}

/// EXEC-CONC-10: a keyed row of a trait on a server endpoint page is an owner a scheduler runs, whether the page is
/// `boot` or `http` (a server's connection and request rows): a completion of its ask steps on that scheduler, so rows
/// run in parallel instead of in turn on the program's kernel.
#[test]
fn a_served_http_endpoints_keyed_rows_are_owned_by_schedulers_and_run_in_parallel() {
    let kernel = served_with(http_program());
    let rows: Vec<String> = (0..16).map(|i| format!("h{i}")).collect();
    for row in &rows {
        assert!(kernel.place_of_site("Line", row).is_some(), "row {row} of an http page's keyed trait is a scheduler's");
    }
    assert!(kernel.place_of_site("Desk", "singleton").is_none(), "control: a singleton stays on the program's own");
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let runs: Vec<_> = rows.iter().map(|row| {
        let (kernel, row) = (Arc::clone(&kernel), row.clone());
        std::thread::spawn(move || {
            kernel.program_turn().dispatch("Line", Some(&row), "WORK", from_json_value(&json!({ "key": row, "n": 1 })).unwrap()).unwrap()
        })
    }).collect();
    // With two scheduler threads or more, two http rows are inside a unit at once. A `scheduler-<n>` label is the row's
    // place, not a thread (P-058 W16 slice 3), so two rows of one place may stand there together.
    if std::thread::available_parallelism().map_or(1, |n| n.get()) >= 3 {
        let stopped = schedule.await_parked_apart(2);
        assert!(stopped.iter().all(|point| point.starts_with("scheduler-") && point.ends_with(":unit-begin")), "{stopped:?}");
    }
    schedule.run_free();
    for run in runs {
        run.join().unwrap();
    }
    for row in &rows {
        assert_eq!(state(&kernel, row), "done", "row {row} committed");
    }
}

/// A host that ends a program once it is idle counts an owner's mailbox as work in flight (`orb run` ended a load
/// driver whose rows were still running on their owners, 2026-11-28).
#[test]
fn an_owners_running_message_is_work_in_flight_until_it_ends() {
    let kernel = served();
    let n = sized(&kernel, Duration::from_millis(200));
    {
        kernel.detached_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "w1", "n": n })).unwrap()).unwrap();
    }
    assert!(kernel.owner_work_in_flight(), "the row's message is waiting or running");
    wait_done(&kernel, &["w1"], Duration::from_secs(30));
    assert!(wait_idle(&kernel), "once the row is done its owner is idle again");
}

fn wait_idle(kernel: &RuntimeKernel) -> bool {
    let started = Instant::now();
    while kernel.owner_work_in_flight() {
        if started.elapsed() > Duration::from_secs(10) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn session_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "sessions", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
        "traits": [{ "name": "View", "linkedEntity": "Job",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "HEAVY", "effects": [["set", "@entity.sum",
                    ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] }] }))
    .unwrap()
}

fn heavy_in(kernel: &RuntimeKernel, session: &str, n: u64) -> Duration {
    let turn = kernel.host_turn(Some(session));
    let started = Instant::now();
    turn.dispatch("View", None, "HEAVY", from_json_value(&json!({ "n": n })).unwrap()).unwrap();
    started.elapsed()
}

/// EXEC-CONC-10: once a host runs the program's owners, each viewer's dispatches run on that viewer's scheduler, so
/// independent sessions run in parallel; each still commits its own instance.
#[test]
fn a_served_programs_sessions_run_in_parallel() {
    let kernel = served_with(session_program());
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let runs: Vec<_> = (0..8)
        .map(|i| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || heavy_in(&kernel, &format!("s{i}"), 1))
        })
        .collect();
    // With two schedulers or more, two viewers' dispatches are each inside a unit at once, on a scheduler.
    if std::thread::available_parallelism().map_or(1, |n| n.get()) >= 3 {
        let stopped = schedule.await_parked_apart(2);
        assert!(stopped.iter().all(|point| point.starts_with("scheduler-") && point.ends_with(":unit-begin")), "{stopped:?}");
    }
    schedule.run_free();
    for run in runs {
        run.join().unwrap();
    }
}

fn guarded_session_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "guarded", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "View", "linkedEntity": "Job",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }], "transitions": [
                { "from": "idle", "to": "seen", "event": "HEAVY", "guard": [">",
                    ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]], -1] },
                { "from": "seen", "to": "seen", "event": "HEAVY", "guard": [">",
                    ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]], -1] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] }] }))
    .unwrap()
}

/// EXEC-CONC-10: a transition's guard is evaluated on its owner's turn without a kernel-wide lock, so sessions whose
/// guards are heavy still run in parallel, and each commits its own instance's state.
#[test]
fn a_served_programs_sessions_evaluate_their_guards_in_parallel() {
    /// Let the kernel labelled `label` pass each point it stops at, one at a time, until it is stopped at `point`.
    fn step_to(schedule: &Schedule, label: &str, point: &str) {
        let target = format!("{label}:{point}");
        let parked_here = || schedule.await_parked(0).into_iter().find(|p| p.strip_prefix(label).is_some_and(|rest| rest.starts_with(':')));
        loop {
            until(&format!("{label} stops at a point"), || parked_here().is_some());
            let at = parked_here().unwrap();
            if at == target {
                return;
            }
            let passes = |p: &str| schedule.passed().iter().filter(|q| q.as_str() == p).count();
            let before = passes(at.as_str());
            schedule.allow(&at);
            until(&format!("{at} passes"), || passes(at.as_str()) > before);
        }
    }
    let kernel = served_with(guarded_session_program());
    let scheduler = |session: &str| kernel.place_of_viewer(session).expect("a host serves the program's owners");
    let first = "g0".to_string();
    // Two sessions on two schedulers, when there are two (three cores or more); else they take turns on one.
    let second = (1..256).map(|i| format!("g{i}")).find(|session| scheduler(first.as_str()) != scheduler(session.as_str()));
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let sessions: Vec<String> = std::iter::once(first).chain(second.clone()).collect();
    if second.is_none() {
        schedule.run_free();
    }
    let runs: Vec<_> = sessions.iter().map(|session| {
        let (kernel, session) = (Arc::clone(&kernel), session.clone());
        std::thread::spawn(move || heavy_in(&kernel, &session, 1_000))
    }).collect();
    if second.is_some() {
        let entered = schedule.await_parked_apart(2);
        assert!(entered.iter().all(|point| point.starts_with("scheduler-") && point.ends_with(":unit-begin")), "{entered:?}");
        assert_ne!(entered[0], entered[1], "two sessions stepped on one scheduler at once");
        for point in &entered {
            step_to(&schedule, point.strip_suffix(":unit-begin").unwrap(), "guard-end");
        }
        // Both sessions have evaluated their guards and are held there at once: neither guard waited for the other.
        let stopped = schedule.await_parked_apart(2);
        assert_eq!(stopped.len(), 2, "{stopped:?}");
        assert!(stopped.iter().all(|point| point.starts_with("scheduler-") && point.ends_with(":guard-end")), "{stopped:?}");
        assert_ne!(stopped[0], stopped[1], "two sessions' guards ran on one scheduler");
        schedule.run_free();
    }
    for run in runs {
        run.join().unwrap();
    }
    for session in &sessions {
        let turn = kernel.host_turn(Some(session.as_str()));
        assert_eq!(turn.get_state("View", None).map(|s| s.current_state).as_deref(), Some("seen"), "session {session} committed its own state");
    }
}

/// Control: a host's dispatch awaits its whole cascade, so the rows it reaches are stepped (on their owners' turns)
/// before it returns, never sent.
#[test]
fn control_a_hosts_dispatch_has_its_rows_done_when_it_returns() {
    let kernel = served();
    kernel.program_turn().dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "h1", "n": 1000 })).unwrap()).unwrap();
    assert_eq!(state(&kernel, "h1"), "done");
    assert!(!kernel.owner_work_in_flight(), "nothing was sent");
}

/// Eight program-wide singletons (boot traits, each one gen_server-like owner) that `Hub` sends heavy work to.
fn singletons_program() -> OrbitalSchema {
    let heavy = |name: String| json!({ "name": name, "linkedEntity": "Job",
        "listens": [{ "event": format!("{name}_GO"), "triggers": "WORK", "source": { "kind": "trait", "trait": "Hub" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }], "transitions": (["idle", "done"].iter().map(|from| json!(
            { "from": from, "to": "done", "event": "WORK", "effects": [["set", "@entity.sum",
                ["array/reduce", ["array/map", ["array/range", "@payload.n"], ["fn", "i", ["*", "@i", 2]]], 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]]] })).collect::<Vec<_>>()) } });
    let names: Vec<String> = (0..8).map(|i| format!("S{i}")).collect();
    let mut traits = vec![json!({ "name": "Hub", "linkedEntity": "Job",
        "emits": names.iter().map(|n| json!({ "event": format!("{n}_GO"), "scope": "external", "payloadSchema": [{ "name": "n", "type": "number" }] })).collect::<Vec<_>>(),
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "GO", "effects": names.iter().map(|n| json!(["emit", format!("{n}_GO"), { "n": "@payload.n" }])).collect::<Vec<_>>() }] } })];
    traits.extend(names.iter().cloned().map(heavy));
    let refs: Vec<_> = std::iter::once("Hub".to_string()).chain(names.iter().cloned()).map(|n| json!({ "ref": n })).collect();
    from_json_value(&json!({ "name": "singletons", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "sum", "type": "number", "default": 0 }] },
        "traits": traits,
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": refs }] }] }))
    .unwrap()
}

/// EXEC-CONC-10 (owner 2026-11-29): a program-wide singleton is not an owner of its own; every singleton stays on the
/// program's kernel, so detached work reaching eight of them runs one after the other there and each cascade stays
/// whole, as std programs rely on (`orb validate` lost its answer when singletons ran apart).
#[test]
fn a_served_programs_singletons_stay_on_the_program_kernel_one_after_the_other() {
    let kernel = served_with(singletons_program());
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let singleton = |name: &str| kernel.program_turn().get_state(name, None).map(|s| s.current_state).unwrap_or_default();
    {
        kernel.detached_turn().dispatch("Hub", None, "GO", from_json_value(&json!({ "n": 1 })).unwrap()).unwrap();
    }
    assert!((1..8).all(|i| singleton(&format!("S{i}")) == "done"), "the detached dispatch stepped every singleton in place, none was sent");
    let passed = schedule.passed();
    assert!(passed.iter().all(|point| point.starts_with("program:")), "a singleton stepped on a scheduler: {passed:?}");
    assert!(!passed.windows(2).any(|pair| pair[0] == "program:unit-begin" && pair[1] == "program:unit-begin"), "two singletons stepped at once: {passed:?}");
}

/// Control: with no host serving owners the same work runs one singleton after the other.
#[test]
fn control_unserved_singletons_run_one_after_the_other() {
    let kernel = Arc::new(crate::support::TestKernel::server().register(singletons_program()));
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "k");
    schedule.run_free();
    kernel.program_turn().dispatch("Hub", None, "GO", from_json_value(&json!({ "n": 1 })).unwrap()).unwrap();
    let passed = schedule.passed();
    assert!(passed.len() >= 16, "the hub and its seven singletons each stepped: {passed:?}");
    assert!(!passed.windows(2).any(|pair| pair[0] == "k:unit-begin" && pair[1] == "k:unit-begin"), "one process ran two singletons at once: {passed:?}");
}

// EXEC-CONC-10 (owner 2026-11-30, Q3): sessions and program-wide rows run on separate scheduler kernels, so a row's
// owner is never a kernel a viewer's dispatch runs on.
#[test]
fn no_row_is_owned_by_a_viewers_session_kernel() {
    let kernel = served();
    let sessions: Vec<usize> = (0..64).map(|s| kernel.place_of_viewer(&format!("s{s}")).expect("a host serves the program's owners")).collect();
    for row in (0..64).map(|r| format!("k{r}")) {
        let place = kernel.place_of_site("Line", &row);
        assert!(!sessions.iter().any(|session| Some(*session) == place), "row {row} is owned by a viewer's session place");
    }
}

// Control: both sessions and rows are owned by scheduler kernels, never by the program's kernel.
#[test]
fn control_sessions_and_rows_are_both_owned_by_schedulers() {
    let kernel = served();
    for i in 0..64 {
        assert!(kernel.place_of_viewer(&format!("s{i}")).is_some(), "session s{i} runs on the program's own place");
        assert!(kernel.place_of_site("Line", &format!("k{i}")).is_some(), "row k{i} is owned by the program's own place");
    }
}

struct NoRunner;

struct NoAnswers;

impl orbital_core_runtime::kernel::process_drive::AskScope for NoAnswers {
    fn answer(&self, _: &RuntimeKernel, _: &orbital_core_runtime::kernel::Answering, _: &orbital_core_runtime::resumable::IoRequest) -> orbital_core_runtime::resumable::IoAnswer {
        orbital_core_runtime::resumable::IoAnswer::Unprovided
    }
    fn start_later(&self, _: &RuntimeKernel, _: &orbital_core_runtime::kernel::Answering, _: &orbital_core_runtime::resumable::IoRequest, done: orbital_core_runtime::resumable::LaterDone) {
        done(orbital_core_runtime::resumable::IoAnswer::Unprovided)
    }
}

impl orbital_core_runtime::kernel::owners::OwnerRunner for NoRunner {
    fn scope(&self, _: orbital_core_runtime::kernel::process_drive::AskScopeOf<'_>) -> Box<dyn orbital_core_runtime::kernel::process_drive::AskScope> {
        Box::new(NoAnswers)
    }
    fn report(&self, _: &orbital_core_runtime::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>) {}
    fn run_completion(&self, _: &RuntimeKernel, _: &orbital_core_runtime::kernel::Turn<'_>, _: orbital_core_runtime::kernel::owners::OwnerCompletion, _: bool) {}
    fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
        false
    }
}

/// Drops a served program kernel, after its owner pool was made when `make_pool`, and says whether the program's store
/// outlived it.
fn store_outlives_dropped_program(make_pool: bool) -> bool {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(http_program()).unwrap();
    let runner: Arc<dyn orbital_core_runtime::kernel::owners::OwnerRunner> = Arc::new(NoRunner);
    kernel.serve_owners(Arc::downgrade(&runner));
    if make_pool {
        assert!(kernel.place_of_site("Line", "h1").is_some(), "the keyed row is a scheduler's, so the pool was made");
    }
    let program = Arc::downgrade(&kernel);
    let held = Arc::downgrade(&store);
    drop((kernel, store, runner));
    assert!(program.upgrade().is_none(), "the program kernel itself is freed");
    held.upgrade().is_some()
}

/// The central orb opens and closes app programs all day: a closed program's owner schedulers and everything they share
/// (its schemas, tables and store) go with its kernel (G-CROSS-632).
#[test]
fn a_dropped_program_frees_its_owner_schedulers() {
    assert!(!store_outlives_dropped_program(true), "the owner pool kept the closed program's schedulers and store alive");
}

/// Control: a program that never made its owner pool frees its store too.
#[test]
fn control_a_dropped_program_without_owners_frees_its_store() {
    assert!(!store_outlives_dropped_program(false));
}
