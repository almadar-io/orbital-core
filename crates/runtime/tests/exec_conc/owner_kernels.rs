//! EXEC-CONC-10 (P-057 Phase 4): an owner kernel has its own lane, step scope and journal over its parent's program
//! and instance tables. Two owners' dispatches run in parallel, and what each commits is the one state every kernel of
//! the program reads.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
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
    kernel.dispatch("Line", Some(row), "WORK", from_json_value(&json!({ "key": row, "n": n })).unwrap()).unwrap();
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
    kernel.get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

#[test]
fn two_owner_kernels_step_two_rows_in_parallel_and_the_program_reads_both() {
    let program = Arc::new(crate::support::TestKernel::server().register(program()));
    let n = sized(&program, Duration::from_millis(250));
    let (one, two) = (Arc::new(program.owner_kernel()), Arc::new(program.owner_kernel()));
    let started = Instant::now();
    let a = { let one = Arc::clone(&one); std::thread::spawn(move || work(&one, "a", n)) };
    let b = { let two = Arc::clone(&two); std::thread::spawn(move || work(&two, "b", n)) };
    let (took_a, took_b) = (a.join().unwrap(), b.join().unwrap());
    let both = started.elapsed();
    assert!(both < (took_a + took_b) * 3 / 4, "two owners ran one after the other: {took_a:?} + {took_b:?} took {both:?}");
    assert_eq!(state(&program, "a"), "done", "the program reads row a as owner one committed it");
    assert_eq!(state(&program, "b"), "done");
    assert_eq!(state(&two, "a"), "done", "and so does every other owner");
}

/// Control: two dispatches on one kernel take turns on its one lane.
#[test]
fn control_two_rows_on_one_kernel_run_one_after_the_other() {
    let program = Arc::new(crate::support::TestKernel::server().register(program()));
    let n = sized(&program, Duration::from_millis(250));
    let started = Instant::now();
    let a = { let p = Arc::clone(&program); std::thread::spawn(move || work(&p, "a", n)) };
    let b = { let p = Arc::clone(&program); std::thread::spawn(move || work(&p, "b", n)) };
    let (took_a, took_b) = (a.join().unwrap(), b.join().unwrap());
    let both = started.elapsed();
    assert!(both >= took_a.min(took_b) * 3 / 2, "one kernel ran two dispatches at once: {took_a:?}, {took_b:?}, {both:?}");
}

/// A program kernel whose host runs its owners (a completion sink is installed), as the native server's is.
fn served() -> Arc<RuntimeKernel> {
    served_with(program())
}

pub(crate) fn served_with(schema: OrbitalSchema) -> Arc<RuntimeKernel> {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
        Arc::new(|_: Option<&orbital_core_runtime::resumable::CallSite>, _: orbital_core_base::value::Value| {}),
    ));
    let sink = Arc::new(orbital_core_runtime::os_host::completion::KernelCompletionSink::new(
        kernel.clone(),
        Arc::new(move |request: &orbital_core_runtime::resumable::IoRequest| native.answer(request)),
        Arc::new(|_: &orbital_core_runtime::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {}),
    ));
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
    let n = sized(&kernel, Duration::from_millis(250));
    let one = work(&kernel, "solo", n);
    let rows = ["r1", "r2", "r3", "r4"];
    let started = Instant::now();
    {
        // As a completion no one awaits (a socket read on the central orb) fans out: its deliveries are sent.
        let _detached = orbital_core_runtime::kernel::owners::DetachedScope::enter();
        for row in rows {
            kernel.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": row, "n": n })).unwrap()).unwrap();
        }
    }
    wait_done(&kernel, &rows, Duration::from_secs(60));
    let all = started.elapsed();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores >= 4 {
        assert!(all < one * 3, "four rows of {one:?} each took {all:?}: their owners did not run in parallel");
    }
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
    let rows = ["h1", "h2", "h3", "h4"];
    for row in rows {
        assert!(!Arc::ptr_eq(&kernel.owner_of_site("Line", row), &kernel), "row {row} of an http page's keyed trait is a scheduler's");
    }
    assert!(Arc::ptr_eq(&kernel.owner_of_site("Desk", "singleton"), &kernel), "control: a singleton stays on the program's kernel");
    let mut n = 20_000;
    let on_owner = |row: &str, n: u64| {
        let owner = kernel.owner_of_site("Line", row);
        let started = Instant::now();
        owner.dispatch("Line", Some(row), "WORK", from_json_value(&json!({ "key": row, "n": n })).unwrap()).unwrap();
        started.elapsed()
    };
    let mut probe = 0;
    while { probe += 1; on_owner(&format!("p{probe}"), n) } < Duration::from_millis(200) && n < 50_000_000 {
        n *= 2;
    }
    let one = (0..3).map(|i| on_owner(&format!("solo{i}"), n)).min().unwrap_or_default();
    let started = Instant::now();
    let runs: Vec<_> = rows.iter().map(|row| {
        let (owner, row) = (kernel.owner_of_site("Line", row), row.to_string());
        std::thread::spawn(move || owner.dispatch("Line", Some(&row), "WORK", from_json_value(&json!({ "key": row, "n": n })).unwrap()).unwrap())
    }).collect();
    for run in runs {
        run.join().unwrap();
    }
    let all = started.elapsed();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores >= 4 {
        assert!(all < one * 3, "four http rows of {one:?} each took {all:?}: they did not run on their owners in parallel");
    }
    for row in rows {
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
        let _detached = orbital_core_runtime::kernel::owners::DetachedScope::enter();
        kernel.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "w1", "n": n })).unwrap()).unwrap();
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
    let _viewer = kernel.enter_session(session);
    let started = Instant::now();
    kernel.dispatch("View", None, "HEAVY", from_json_value(&json!({ "n": n })).unwrap()).unwrap();
    started.elapsed()
}

/// EXEC-CONC-10: once a host runs the program's owners, each viewer's dispatches run on that viewer's scheduler, so
/// independent sessions run in parallel; each still commits its own instance.
#[test]
fn a_served_programs_sessions_run_in_parallel() {
    let kernel = served_with(session_program());
    let mut n = 20_000;
    while heavy_in(&kernel, "probe", n) < Duration::from_millis(200) && n < 50_000_000 {
        n *= 2;
    }
    let one = heavy_in(&kernel, "probe", n);
    let sessions = ["s1", "s2", "s3", "s4"];
    let started = Instant::now();
    let runs: Vec<_> = sessions.iter().map(|session| {
        let (kernel, session) = (Arc::clone(&kernel), session.to_string());
        std::thread::spawn(move || heavy_in(&kernel, &session, n))
    }).collect();
    for run in runs {
        run.join().unwrap();
    }
    let all = started.elapsed();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores >= 4 {
        assert!(all < one * 3, "four sessions of {one:?} each took {all:?}: they did not run in parallel");
    }
    for session in sessions {
        let _viewer = kernel.enter_session(session);
        assert_eq!(kernel.get_state("View", None).map(|s| s.current_state).as_deref(), Some("idle"), "session {session} has its own instance");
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
    let kernel = served_with(guarded_session_program());
    let mut n = 20_000;
    while heavy_in(&kernel, "probe", n) < Duration::from_millis(200) && n < 50_000_000 {
        n *= 2;
    }
    let sessions = ["g1", "g2", "g3", "g4"];
    let serial: Duration = sessions.iter().map(|session| heavy_in(&kernel, &format!("{session}-serial"), n)).sum();
    let started = Instant::now();
    let runs: Vec<_> = sessions.iter().map(|session| {
        let (kernel, session) = (Arc::clone(&kernel), session.to_string());
        std::thread::spawn(move || heavy_in(&kernel, &session, n))
    }).collect();
    for run in runs {
        run.join().unwrap();
    }
    let all = started.elapsed();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    if cores >= 4 {
        assert!(all * 4 < serial * 3, "four sessions whose guards took {serial:?} one after another took {all:?} at once: the guards did not run in parallel");
    }
    for session in sessions {
        let _viewer = kernel.enter_session(session);
        assert_eq!(kernel.get_state("View", None).map(|s| s.current_state).as_deref(), Some("seen"), "session {session} committed its own state");
    }
}

/// Control: on a kernel no host serves owners for, sessions take turns on its one lane.
#[test]
fn control_unserved_sessions_take_turns() {
    let kernel = Arc::new(crate::support::TestKernel::server().register(session_program()));
    let mut n = 20_000;
    while heavy_in(&kernel, "probe", n) < Duration::from_millis(150) && n < 50_000_000 {
        n *= 2;
    }
    let one = (0..3).map(|_| heavy_in(&kernel, "probe", n)).min().unwrap_or_default();
    let started = Instant::now();
    let runs: Vec<_> = ["s1", "s2"].iter().map(|session| {
        let (kernel, session) = (Arc::clone(&kernel), session.to_string());
        std::thread::spawn(move || heavy_in(&kernel, &session, n))
    }).collect();
    for run in runs {
        run.join().unwrap();
    }
    assert!(started.elapsed() >= one * 3 / 2, "one kernel ran two sessions at once");
}

/// Control: a host's dispatch awaits its whole cascade, so the rows it reaches are stepped (on their owners' turns)
/// before it returns, never sent.
#[test]
fn control_a_hosts_dispatch_has_its_rows_done_when_it_returns() {
    let kernel = served();
    kernel.dispatch("Desk", None, "GO", from_json_value(&json!({ "key": "h1", "n": 1000 })).unwrap()).unwrap();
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
    let singleton = |name: &str| kernel.get_state(name, None).map(|s| s.current_state).unwrap_or_default();
    let one = (0..3)
        .map(|_| {
            let started = Instant::now();
            kernel.dispatch("S0", None, "WORK", from_json_value(&json!({ "n": 400_000 })).unwrap()).unwrap();
            started.elapsed()
        })
        .min()
        .unwrap_or_default();
    let started = Instant::now();
    {
        let _detached = orbital_core_runtime::kernel::owners::DetachedScope::enter();
        kernel.dispatch("Hub", None, "GO", from_json_value(&json!({ "n": 400_000 })).unwrap()).unwrap();
    }
    assert!((1..8).all(|i| singleton(&format!("S{i}")) == "done"), "the detached dispatch stepped every singleton in place, none was sent");
    assert!(started.elapsed() >= one * 5, "eight singletons ran apart: {:?} for {one:?} each", started.elapsed());
}

/// Control: with no host serving owners the same work runs on the program's one lane.
#[test]
fn control_unserved_singletons_run_one_after_the_other() {
    let kernel = Arc::new(crate::support::TestKernel::server().register(singletons_program()));
    let one = (0..3)
        .map(|_| {
            let started = Instant::now();
            kernel.dispatch("S0", None, "WORK", from_json_value(&json!({ "n": 400_000 })).unwrap()).unwrap();
            started.elapsed()
        })
        .min()
        .unwrap_or_default();
    let started = Instant::now();
    kernel.dispatch("Hub", None, "GO", from_json_value(&json!({ "n": 400_000 })).unwrap()).unwrap();
    assert!(started.elapsed() >= one * 5, "one lane ran seven singletons at once");
}

struct NoRunner;

impl orbital_core_runtime::kernel::owners::OwnerRunner for NoRunner {
    fn run_owned(&self, _: &RuntimeKernel, _: (&str, &str, &str), _: orbital_core_runtime::resumable::Progress<orbital_core_runtime::resumable::DispatchOutcomes>) {}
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
        assert!(!Arc::ptr_eq(&kernel.owner_of_site("Line", "h1"), &kernel), "the keyed row is a scheduler's, so the pool was made");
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
