//! EXEC-CONC-2: a kernel whose owners no scheduler thread serves runs the same mailboxes on the calling thread, in the
//! canonical order, and gives the outcomes a served kernel gives. A crossing is a call or a send, never a step in place.
use crate::support::served::{served_here_with, served_with};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::kernel::owners::UNITS_PER_TURN;
use orbital_core_runtime::kernel::schedule::{RecordedMessage, Schedule};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn program() -> OrbitalSchema {
    from_json_value(&program_json()).unwrap()
}

/// [`program`] whose row asks the host `os/getenv PROBE` in its `WORK` step.
fn probing_program() -> OrbitalSchema {
    let mut program = program_json();
    let transitions = &mut program["orbitals"][0]["traits"][1]["stateMachine"]["transitions"];
    transitions[0]["effects"] = json!([["os/getenv", "PROBE", { "emit": { "success": "ENV_OK", "failure": "ENV_BAD" } }]]);
    let transitions = transitions.as_array_mut().expect("the row's transitions");
    for event in ["ENV_OK", "ENV_BAD"] {
        transitions.push(json!({ "from": "done", "to": "done", "event": event }));
    }
    from_json_value(&program).unwrap()
}

fn program_json() -> serde_json::Value {
    json!({ "name": "crossings", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "sent" }], "transitions": [
                  { "from": "idle", "to": "sent", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "twice" }], "transitions": [
                  { "from": "idle", "to": "done", "event": "WORK" },
                  { "from": "done", "to": "twice", "event": "WORK" }] } }],
        "pages": [
            { "name": "Front", "path": "/", "traits": [{ "ref": "Desk" }] },
            { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }] }] })
}

/// [`program`] with `Desk` on the `boot` page too: one program-wide instance.
fn boot_desk_program() -> OrbitalSchema {
    let mut program = program_json();
    program["orbitals"][0]["pages"] = json!([{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }]);
    from_json_value(&program).unwrap()
}

fn joined<T>(what: &str, handle: std::thread::JoinHandle<T>) -> T {
    until(what, || handle.is_finished());
    handle.join().unwrap()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn state(kernel: &RuntimeKernel, session: Option<&str>, trait_name: &str, row: Option<&str>) -> String {
    kernel.host_turn(session).get_state(trait_name, row).map(|state| state.current_state).unwrap_or_default()
}

/// A viewer's dispatch whose unit reaches a keyed row: a message to the row's process, then the dispatch ends. The
/// viewer's own `Desk` is its session process's state, read in that session.
fn viewer_reaches_a_row(kernel: &Arc<RuntimeKernel>) -> (String, String, Vec<(String, String)>) {
    let steps = {
        let turn = kernel.host_turn(Some("viewer"));
        let outcomes = crate::support::door::run(&turn, "Desk", None, "GO", from_json_value(&json!({ "key": "k1" })).unwrap()).unwrap();
        outcomes.iter().filter(|(_, r)| r.executed).map(|(name, r)| (name.clone(), r.new_state.clone())).collect()
    };
    until("the row stepped", || {
        kernel.settle_host_work();
        state(kernel, None, "Line", Some("k1")) == "done" && !kernel.owner_work_in_flight()
    });
    let desk = state(kernel, Some("viewer"), "Desk", None);
    (desk, state(kernel, None, "Line", Some("k1")), steps)
}

// A served kernel and one that runs its mailboxes on the calling thread give the same outcomes for the same dispatch.
#[test]
fn a_calling_thread_kernel_and_a_served_one_give_the_same_outcomes() {
    let served = viewer_reaches_a_row(&served_with(program()));
    let here = viewer_reaches_a_row(&served_here_with(program()));
    assert_eq!(here, served);
    assert_eq!((here.0.as_str(), here.1.as_str()), ("sent", "done"));
}

/// The threads the host was asked `os/getenv PROBE` on.
type ProbedOn = Arc<std::sync::Mutex<Vec<std::thread::ThreadId>>>;

fn probing_kernel(calling_thread: bool) -> (Arc<RuntimeKernel>, ProbedOn) {
    probing_kernel_answering(calling_thread, || {})
}

fn probing_kernel_answering(calling_thread: bool, on_probe: impl Fn() + Send + Sync + 'static) -> (Arc<RuntimeKernel>, ProbedOn) {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::os::{OsError, OsErrorKind};
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_runtime::os_host::completion::KernelCompletionSink;
    use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
    kernel.register_schema(probing_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let probed: ProbedOn = Arc::default();
    let answer = {
        let probed = Arc::clone(&probed);
        crate::support::answers(move |ask: &_, request: &IoRequest| {
            if !format!("{request:?}").contains("PROBE") {
                return native.answer(ask, request);
            }
            probed.lock().unwrap().push(std::thread::current().id());
            on_probe();
            IoAnswer::Os(Err(OsError::new(OsErrorKind::Io, "probed")))
        })
    };
    let done = Arc::new(|_: &CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = KernelCompletionSink::new(kernel.clone(), answer, done);
    let sink = Arc::new(if calling_thread { sink.on_calling_thread() } else { sink });
    handles.completions.set_sink(sink.clone());
    std::mem::forget(sink);
    std::mem::forget(handles);
    (kernel, probed)
}

// On the calling thread no scheduler thread runs kernel code: the row's process runs inside the sender's call, and its
// host ask is answered off that turn (EXEC-CONC-3).
#[test]
fn the_calling_thread_kernel_runs_its_row_processes_on_the_calling_thread() {
    let kernel = served_here_with(program());
    let before = kernel.recent_parks().len();
    let _ = viewer_reaches_a_row(&kernel);
    assert_eq!(kernel.parked_call_count(), 0, "a call on the calling thread left a parked dispatch");
    assert!(kernel.recent_parks().len() >= before);

    let caller = std::thread::current().id();
    let (here, probed) = probing_kernel(true);
    let _ = viewer_reaches_a_row(&here);
    let probed = probed.lock().unwrap().clone();
    assert!(!probed.is_empty() && probed.iter().all(|thread| *thread != caller), "the row's ask was answered inside its turn: {probed:?}, caller {caller:?}");

    let (served, probed) = probing_kernel(false);
    let _ = viewer_reaches_a_row(&served);
    let probed = probed.lock().unwrap().clone();
    assert!(!probed.is_empty() && probed.iter().all(|thread| *thread != caller), "control: a served kernel's row ran on the caller: {probed:?}");
}

/// Both rows' asks are out at once: each answer waits, bounded, for the other to have been asked.
fn both_asks_out(calling_thread: bool) -> bool {
    let asked = Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
    let together = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (kernel, _) = {
        let (asked, together) = (Arc::clone(&asked), Arc::clone(&together));
        probing_kernel_answering(calling_thread, move || {
            let (count, more) = &*asked;
            let mut count = count.lock().unwrap();
            *count += 1;
            more.notify_all();
            let (count, _) = more.wait_timeout_while(count, Duration::from_secs(5), |count| *count < 2).unwrap();
            if *count >= 2 {
                together.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        })
    };
    let threads: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|key| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                let turn = kernel.host_turn(Some(&format!("viewer-{key}")));
                crate::support::door::run(&turn, "Desk", None, "GO", from_json_value(&json!({ "key": key })).unwrap()).unwrap();
            })
        })
        .collect();
    for thread in threads {
        joined("both dispatches ended", thread);
    }
    until("both rows stepped", || {
        kernel.settle_host_work();
        ["a", "b"].into_iter().all(|key| state(&kernel, None, "Line", Some(key)) == "done") && !kernel.owner_work_in_flight()
    });
    together.load(std::sync::atomic::Ordering::SeqCst)
}

#[test]
fn a_calling_thread_kernels_ask_holds_no_turn_while_it_is_answered() {
    assert!(both_asks_out(true), "the second row's ask waited for the first one's answer");
}

#[test]
fn control_a_served_kernels_asks_are_out_together() {
    assert!(both_asks_out(false));
}

/// A thread that waits on a reply of its own drains what is runnable on a kernel no scheduler thread serves, so the
/// messages sent before it (a detached delivery) have run when it returns: a send only enqueues.
fn settle(kernel: &RuntimeKernel) {
    crate::support::door::run(&kernel.program_turn(), "Line", Some("settle"), "WORK", from_json_value(&json!({ "key": "settle" })).unwrap()).unwrap();
}

// A detached delivery is a message to the row's process, the same on both: the row steps once the sender's turn has ended
// and a thread waits (a send only enqueues; on a calling-thread kernel the next waiter runs it).
#[test]
fn a_detached_delivery_is_a_message_on_both() {
    for kernel in [served_with(boot_desk_program()), served_here_with(boot_desk_program())] {
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(schedule.clone(), "program");
        {
            crate::support::door::run(&kernel.detached_turn(), "Desk", None, "GO", from_json_value(&json!({ "key": "k2" })).unwrap()).unwrap();
        }
        settle(&kernel);
        until("the row stepped", || state(&kernel, None, "Line", Some("k2")) == "done" && !kernel.owner_work_in_flight());
        assert_eq!(state(&kernel, None, "Desk", None), "sent");
        let passed = schedule.passed();
        assert_eq!(passed.iter().filter(|point| point.ends_with(":message:deliver:Line:WORK")).count(), 1, "the delivery was not one message: {passed:?}");
    }
}

// EXEC-CONC-2: two host threads on one calling-thread kernel share one run queue and one drain token, so every dispatch
// reaches its row and no turn is lost or doubled.
#[test]
fn two_host_threads_on_a_calling_thread_kernel_run_every_row_once() {
    let kernel = served_here_with(program());
    let threads: Vec<_> = (0..2)
        .map(|thread| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                for at in 0..25 {
                    let turn = kernel.host_turn(Some(&format!("viewer-{thread}-{at}")));
                    crate::support::door::run(&turn, "Desk", None, "GO", from_json_value(&json!({ "key": format!("k{thread}-{at}") })).unwrap()).unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        joined("thread ended", thread);
    }
    until("every row stepped", || !kernel.owner_work_in_flight());
    for thread in 0..2 {
        for at in 0..25 {
            assert_eq!(state(&kernel, None, "Line", Some(&format!("k{thread}-{at}"))), "done");
        }
    }
}

// Control: one thread alone reaches its rows in the order it dispatched: a viewer's delivery to a row is a call it waits
// on (EXEC-CONC-11), so each row has run when its dispatch is answered.
#[test]
fn one_host_thread_on_a_calling_thread_kernel_reaches_its_rows_in_order() {
    let kernel = served_here_with(program());
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    for at in 0..6 {
        {
            let turn = kernel.host_turn(Some(&format!("viewer-{at}")));
            crate::support::door::run(&turn, "Desk", None, "GO", from_json_value(&json!({ "key": format!("k{at}") })).unwrap()).unwrap();
        }
        // The row is the program's: read outside the viewer's session, as the viewer's own reads would not find it.
        if at > 0 {
            assert_eq!(state(&kernel, None, "Line", Some(&format!("k{}", at - 1))), "done", "row {} was not reached by the time the next dispatch was answered", at - 1);
        }
    }
    until("every row stepped", || !kernel.owner_work_in_flight());
    let delivered: Vec<String> = schedule.recorded().into_iter().filter(|entry| entry.message() == RecordedMessage::Call).map(|entry| entry.process).collect();
    assert_eq!(delivered.len(), 6, "{delivered:?}");
    for (at, process) in delivered.iter().enumerate() {
        assert!(process.ends_with(&format!("#k{at}")), "the rows were reached out of order: {delivered:?}");
    }
}

fn chains() -> OrbitalSchema {
    from_json_value(&json!({ "name": "host-chains", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "Chain", "linkedEntity": "Note",
            "emits": [{ "event": "STEP", "payloadSchema": [{ "name": "n", "type": "number" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }, { "name": "finished" }], "transitions": [
                { "from": "idle", "to": "idle", "event": "POKE" },
                { "from": "idle", "to": "running", "event": "GO", "effects": [["emit", "STEP", { "n": "@payload.n" }]] },
                { "from": "running", "to": "running", "event": "STEP", "guard": [">", "@payload.n", 0], "effects": [["emit", "STEP", { "n": ["-", "@payload.n", 1] }]] },
                { "from": "running", "to": "finished", "event": "STEP", "guard": ["=", "@payload.n", 0] },
                { "from": "idle", "to": "running", "event": "STEP", "guard": [">", "@payload.n", 0], "effects": [["emit", "STEP", { "n": ["-", "@payload.n", 1] }]] },
                { "from": "idle", "to": "finished", "event": "STEP", "guard": ["=", "@payload.n", 0] }] },
            "ticks": [
                { "name": "long", "interval": "frame", "effects": [["emit", "STEP", { "n": 200 }]] },
                { "name": "short", "interval": "frame", "effects": [["emit", "STEP", { "n": 16 }]] }] }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Chain" }] }] }] }))
    .unwrap()
}

fn chain_state(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("Chain", None).map(|state| state.current_state)
}

/// A session other than `of` that runs on another session kernel. A kernel no host serves has none, so every session is
/// apart and the first is taken.
fn apart_from(kernel: &RuntimeKernel, of: &str) -> String {
    let own = kernel.place_of_viewer(of);
    (0..512)
        .map(|i| format!("b{i}"))
        .find(|other| match (&own, kernel.place_of_viewer(other)) {
            (Some(own), Some(other)) => *own != other,
            _ => true,
        })
        .expect("a session on another session kernel")
}

/// A host entry that pokes a session, and the point it is held at inside its step: a dispatch at its unit, a
/// `process_event` (one trait's step, no worklist unit) at its guard.
type Entry = (fn(&RuntimeKernel, &str) -> Result<(), String>, &'static str);

const BY_DISPATCH: Entry = (poke_by_dispatch, ":unit-begin");
const BY_PROCESS_EVENT: Entry = (poke_by_process_event, ":guard-begin");

fn go(n: usize, session: &'static str) -> impl FnOnce(&RuntimeKernel) -> Result<(), String> + Send + 'static {
    move |kernel| crate::support::door::run(&kernel.host_turn(Some(session)), "Chain", None, "GO", from_json_value(&json!({ "n": n })).unwrap()).map(|_| ()).map_err(|e| e.to_string())
}

fn tick(name: &'static str, session: &'static str) -> impl FnOnce(&RuntimeKernel) -> Result<(), String> + Send + 'static {
    move |kernel| kernel.host_turn(Some(session)).dispatch_tick("Ui", "Chain", None, name, None).map(|_| ()).map_err(|e| e.to_string())
}

fn poke_by_dispatch(kernel: &RuntimeKernel, session: &str) -> Result<(), String> {
    crate::support::door::run(&kernel.host_turn(Some(session)), "Chain", None, "POKE", orbital_core_base::value::Value::Null).map(|_| ()).map_err(|e| e.to_string())
}

fn poke_by_process_event(kernel: &RuntimeKernel, session: &str) -> Result<(), String> {
    kernel.host_turn(Some(session)).process_event("Chain", None, "POKE", orbital_core_base::value::Value::Null).map(|_| ()).map_err(|e| e.to_string())
}

/// The state of tab-a's chain when `other`'s `poke`, sent while tab-a's chain `start` is held inside its first unit, has
/// been answered. The poke stands inside its own step beside the held chain before either is let go.
/// The turns the chain `start` begins yielded at the budget (`turn-yield`), run while another session's `poke` runs on a
/// thread of its own; both end whole.
fn chain_yields_beside_a_poke(kernel: &Arc<RuntimeKernel>, start: impl FnOnce(&RuntimeKernel) -> Result<(), String> + Send + 'static, (poke, stands_at): Entry) -> usize {
    let other = apart_from(kernel, "tab-a");
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let chain = {
        let kernel = Arc::clone(kernel);
        std::thread::spawn(move || {
            start(&kernel)
        })
    };
    let held = schedule.await_parked(1);
    assert!(held[0].ends_with(":unit-begin"), "the chain is held inside its first unit: {held:?}");
    let poke = {
        let kernel = Arc::clone(kernel);
        std::thread::spawn(move || poke(&kernel, &other))
    };
    let beside = schedule.await_parked(2);
    assert!(beside[1].ends_with(stands_at), "the poke is not inside its step beside the held chain: {beside:?}");
    schedule.run_free();
    assert_eq!(joined("poke ended", poke), Ok(()));
    assert_eq!(joined("chain ended", chain), Ok(()));
    assert_eq!(chain_state(kernel, "tab-a").as_deref(), Some("finished"), "the chain did not end whole");
    schedule.passed().iter().filter(|point| point.ends_with(":turn-yield")).count()
}

// One scheduler, one budget (S7): a host's dispatch on a kernel no host serves is a message of its session's process and
// runs as turns bounded at `UNITS_PER_TURN` units, so a 200-unit cascade yields at 64. Another session's message runs on
// its own waiting thread meanwhile (owner 2026-12-05: a process is the token).
#[test]
fn a_200_unit_cascade_on_a_no_pool_kernel_yields_at_the_turn_budget() {
    let kernel = crate::support::TestKernel::server().register(chains());
    let yields = chain_yields_beside_a_poke(&kernel, go(200, "tab-a"), BY_DISPATCH);
    assert!(yields >= 1, "the cascade ran unbounded");
    assert!(yields <= 200 / UNITS_PER_TURN + 1, "the cascade yielded under the budget: {yields} times");
}

// Control: a cascade inside one turn's budget ends in one turn.
#[test]
fn control_a_cascade_within_the_turn_budget_ends_in_one_turn_on_a_no_pool_kernel() {
    let kernel = crate::support::TestKernel::server().register(chains());
    assert_eq!(chain_yields_beside_a_poke(&kernel, go(UNITS_PER_TURN / 4, "tab-a"), BY_DISPATCH), 0, "a short cascade yielded");
}

// Every host entry is one path: a tick's cascade is bounded like a dispatch's. Red while a tick runs its cascade in
// place.
#[test]
fn a_tick_with_a_200_unit_cascade_on_a_no_pool_kernel_yields_at_the_turn_budget() {
    let kernel = crate::support::TestKernel::server().register(chains());
    let yields = chain_yields_beside_a_poke(&kernel, tick("long", "tab-a"), BY_DISPATCH);
    assert!(yields >= 1, "the tick cascade ran unbounded");
    assert!(yields <= 200 / UNITS_PER_TURN + 1, "the cascade yielded under the budget: {yields} times");
}

// Control: a tick whose cascade is inside one turn's budget ends in one turn.
#[test]
fn control_a_tick_within_the_turn_budget_ends_in_one_turn_on_a_no_pool_kernel() {
    let kernel = crate::support::TestKernel::server().register(chains());
    assert_eq!(chain_yields_beside_a_poke(&kernel, tick("short", "tab-a"), BY_DISPATCH), 0, "a short tick cascade yielded");
}

// A `process_event` is a message too: a long cascade beside it yields at the budget all the same.
#[test]
fn a_process_event_on_a_no_pool_kernel_runs_between_the_turns_of_a_200_unit_cascade() {
    let kernel = crate::support::TestKernel::server().register(chains());
    let yields = chain_yields_beside_a_poke(&kernel, go(200, "tab-a"), BY_PROCESS_EVENT);
    assert!(yields >= 1, "the cascade ran unbounded");
    assert!(yields <= 200 / UNITS_PER_TURN + 1, "the cascade yielded under the budget: {yields} times");
}

// Control: a short cascade beside a process event ends in one turn.
#[test]
fn control_a_process_event_after_a_short_cascade_runs_after_its_turn() {
    let kernel = crate::support::TestKernel::server().register(chains());
    assert_eq!(chain_yields_beside_a_poke(&kernel, go(UNITS_PER_TURN / 4, "tab-a"), BY_PROCESS_EVENT), 0, "a short cascade yielded");
}

fn dispatches_under_a_schedule(kernel: &Arc<RuntimeKernel>) -> Vec<String> {
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    crate::support::door::run(&kernel.program_turn(), "Desk", None, "GO", from_json_value(&json!({ "key": "k9" })).unwrap()).unwrap();
    schedule.passed().into_iter().filter(|point| point.contains(":message:dispatch")).collect()
}

// Every host entry is a send: on a kernel a host's own threads serve, a program-level entry is a message of the Program
// mailbox, its caller waiting on the reply, never a run in place on the host's thread.
#[test]
fn a_host_entry_on_a_threaded_kernel_is_a_program_mailbox_message() {
    let sent = dispatches_under_a_schedule(&served_with(boot_desk_program()));
    assert!(sent.iter().any(|point| point.starts_with("program:")), "the host's entry was not a Program-mailbox message: {sent:?}");
}

// Owner 2026-12-02: a program's calling-thread queue and drain token are its own. Program B's chain is held inside its
// first unit with B's token taken; a dispatch of program A still runs and returns (A's own work), and B's chain is not
// run by A's caller. Red while one process-global queue and token serve every program.
#[test]
fn a_caller_of_one_program_never_waits_on_or_runs_another_programs_work() {
    let (a, b) = (crate::support::TestKernel::server().register(chains()), crate::support::TestKernel::server().register(chains()));
    let schedule = Schedule::new();
    b.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let held = {
        let b = Arc::clone(&b);
        std::thread::spawn(move || {
            go(200, "tab-b")(&b)
        })
    };
    let parked = schedule.await_parked(1);
    assert!(parked[0].ends_with(":unit-begin"), "program B's chain is held inside its first unit: {parked:?}");
    let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let caller = {
        let (a, answered) = (Arc::clone(&a), Arc::clone(&answered));
        std::thread::spawn(move || {
            let result = poke_by_dispatch(&a, "tab-a");
            answered.store(true, std::sync::atomic::Ordering::SeqCst);
            result
        })
    };
    until("program A's own dispatch is answered while program B is held", || answered.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!held.is_finished(), "program B's chain ended: program A's caller ran it");
    schedule.run_free();
    assert_eq!(joined("caller ended", caller), Ok(()));
    assert_eq!(joined("held ended", held), Ok(()));
    assert_eq!(chain_state(&b, "tab-b").as_deref(), Some("finished"));
}

fn quiet(kernel: &RuntimeKernel) {
    until("the kernel went quiet", || {
        kernel.settle_host_work();
        !kernel.owner_work_in_flight()
    });
}

/// One script, each dispatch run to quiet before the next: every mailbox message in the order it ran, and the rows' ends.
fn order_of_a_script(kernel: &Arc<RuntimeKernel>) -> (Vec<String>, Vec<String>) {
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    for (at, key) in ["k0", "k1", "k0", "k1"].into_iter().enumerate() {
        let turn = kernel.host_turn(Some(&format!("viewer-{at}")));
        crate::support::door::run(&turn, "Desk", None, "GO", from_json_value(&json!({ "key": key })).unwrap()).unwrap();
        quiet(kernel);
    }
    let order = schedule.recorded().into_iter().map(|entry| format!("{:?} {}", entry.message(), entry.process)).collect();
    let rows = ["k0", "k1"].into_iter().map(|key| state(kernel, None, "Line", Some(key))).collect();
    (order, rows)
}

// EXEC-CONC-2, one scheduler: the same script runs the same messages in the same order on both.
#[test]
fn a_served_and_a_calling_thread_kernel_run_one_script_in_one_order() {
    let served = order_of_a_script(&served_with(program()));
    let here = order_of_a_script(&served_here_with(program()));
    assert_eq!(served.1, ["twice", "twice"]);
    assert!(!served.0.is_empty(), "nothing was recorded");
    assert_eq!(here, served);
}

#[test]
fn two_host_threads_sending_to_the_same_rows_lose_and_double_nothing() {
    let kernel = served_here_with(program());
    let schedule = Schedule::new();
    schedule.run_free();
    kernel.follow_schedule(schedule.clone(), "program");
    let threads: Vec<_> = (0..2)
        .map(|thread| {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                for at in 0..25 {
                    let turn = kernel.host_turn(Some(&format!("viewer-{thread}-{at}")));
                    crate::support::door::run(&turn, "Desk", None, "GO", from_json_value(&json!({ "key": format!("s{at}") })).unwrap()).unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        joined("thread ended", thread);
    }
    quiet(&kernel);
    let recorded = schedule.recorded();
    for at in 0..25 {
        assert_eq!(state(&kernel, None, "Line", Some(&format!("s{at}"))), "twice");
        let row = format!("#s{at}");
        let reached = recorded.iter().filter(|entry| entry.message() == RecordedMessage::Call && entry.process.ends_with(&row)).count();
        assert_eq!(reached, 2, "row s{at}");
    }
}

// A second host thread is queued behind a turn in progress, never refused as a self-wait.
#[test]
fn a_host_thread_arriving_while_another_is_inside_a_turn_is_not_refused() {
    let kernel = served_here_with(chains());
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let held = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || go(1, "tab-a")(&kernel))
    };
    let parked = schedule.await_parked(1);
    assert!(parked[0].ends_with(":unit-begin"), "{parked:?}");
    let second = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || poke_by_dispatch(&kernel, "tab-b"))
    };
    // Gives the second thread time to arrive; the assertions hold however far it got.
    std::thread::sleep(Duration::from_millis(100));
    schedule.run_free();
    assert_eq!(joined("second ended", second), Ok(()));
    assert_eq!(joined("held ended", held), Ok(()));
    assert_eq!(chain_state(&kernel, "tab-a").as_deref(), Some("finished"));
}

fn counting_wakes(kernel: &RuntimeKernel) -> Arc<std::sync::atomic::AtomicUsize> {
    let told = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&told);
    kernel.on_landed(Arc::new(move || {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    told
}

// A host that has not drained yet holds work it was told of: nothing is stranded without a wake, nothing is lost.
#[test]
fn work_a_host_has_not_drained_was_announced_and_runs_when_it_drains() {
    let kernel = served_here_with(boot_desk_program());
    let told = counting_wakes(&kernel);
    crate::support::door::run(&kernel.detached_turn(), "Desk", None, "GO", from_json_value(&json!({ "key": "n1" })).unwrap()).unwrap();
    let stepped = state(&kernel, None, "Line", Some("n1")) == "done";
    assert!(stepped || told.load(std::sync::atomic::Ordering::SeqCst) > 0, "a delivery is queued and the host was never told");
    quiet(&kernel);
    assert_eq!(state(&kernel, None, "Line", Some("n1")), "done");
}

// A pool job posts and returns: its answer wakes the host from the pool thread, and the rest runs on the host's drain.
#[test]
fn a_pool_answer_wakes_a_host_that_is_not_draining() {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let (kernel, probed) = probing_kernel_answering(true, move || {
        let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(10));
    });
    let told = counting_wakes(&kernel);
    let woken = || told.load(std::sync::atomic::Ordering::SeqCst);
    let viewer = {
        let kernel = Arc::clone(&kernel);
        std::thread::spawn(move || {
            crate::support::door::run(&kernel.detached_turn(), "Desk", None, "GO", from_json_value(&json!({ "key": "p1" })).unwrap()).map(|_| ()).map_err(|e| e.to_string())
        })
    };
    assert_eq!(joined("the dispatch ended before the row's answer", viewer), Ok(()));
    until("the row asked", || {
        kernel.settle_host_work();
        !probed.lock().unwrap().is_empty()
    });
    assert!(kernel.owner_work_in_flight(), "a turn parked on its ask read as quiet");
    let before = woken();
    release.send(()).unwrap();
    until("the answer woke the host with no host call", || woken() > before);
    quiet(&kernel);
}
