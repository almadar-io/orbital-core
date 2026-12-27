//! P-058 Phase 5 (P5-1): owners' mailboxes run on the process's scheduler threads, one message per turn, and a scheduler
//! thread stopped inside a message is compensated by a spare. Order is decided by a controlled schedule, never by time.
use crate::support::served::served_with;
use super::exec_conc_parked_calls::{begin_call, call_served, ended};
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

/// Wait for a state another thread is about to reach; nothing is asserted on how long it took.
fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn detached(kernel: &RuntimeKernel, event: &str, key: &str) {
    kernel.detached_turn().dispatch("Desk", None, event, payload(json!({ "key": key }))).unwrap();
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.program_turn().get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

fn label_of(point: &str) -> String {
    point.split(':').next().unwrap_or_default().to_string()
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"].as_f64().unwrap() as u64
}

/// `Desk`, the program's singleton, sends `TICKED`, `ONE`, `TWO` or `PROBED` to the row `key` of `Line`, a program-wide
/// keyed row a row kernel owns. `Line`'s state records whether `ONE` or `TWO` came first; `PROBE` asks `os/getenv PROBE`.
fn rows_program() -> OrbitalSchema {
    let key = json!([{ "name": "key", "type": "string" }]);
    let send = |event: &str, emitted: &str| json!({ "from": "idle", "to": "idle", "event": event, "effects": [["emit", emitted, { "key": "@payload.key" }]] });
    let listen = |event: &str, triggers: &str| json!({ "event": event, "triggers": triggers, "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } });
    let event = |name: &str| json!({ "key": name, "name": name });
    from_json_value(&json!({ "name": "turns", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "TICKED", "scope": "external", "payloadSchema": key }, { "event": "ONE", "scope": "external", "payloadSchema": key },
                        { "event": "TWO", "scope": "external", "payloadSchema": key }, { "event": "PROBED", "scope": "external", "payloadSchema": key }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  send("SEND_TICK", "TICKED"), send("SEND_ONE", "ONE"), send("SEND_TWO", "TWO"), send("SEND_PROBE", "PROBED")] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [listen("TICKED", "TICK"), listen("ONE", "ONE"), listen("TWO", "TWO"), listen("PROBED", "PROBE")],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "one" }, { "name": "two" }, { "name": "both12" }, { "name": "both21" }],
                  "events": [event("TICK"), event("ONE"), event("TWO"), event("PROBE"), event("ENV_OK"), event("ENV_BAD")],
                  "transitions": [
                      { "from": "idle", "to": "idle", "event": "TICK" },
                      { "from": "idle", "to": "one", "event": "ONE" },
                      { "from": "idle", "to": "two", "event": "TWO" },
                      { "from": "one", "to": "both12", "event": "TWO" },
                      { "from": "two", "to": "both21", "event": "ONE" },
                      { "from": "idle", "to": "idle", "event": "PROBE", "effects": [["os/getenv", "PROBE", { "emit": { "success": "ENV_OK", "failure": "ENV_BAD" } }]] },
                      { "from": "idle", "to": "idle", "event": "ENV_OK" },
                      { "from": "idle", "to": "idle", "event": "ENV_BAD" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// The name of each thread the host was asked `os/getenv PROBE` on; every other ask is the native host's.
type Probed = Arc<Mutex<Vec<String>>>;

/// Held shut, the host's answer to `PROBE` waits until it is opened.
type ProbeGate = Arc<(Mutex<bool>, std::sync::Condvar)>;

fn probe_answer(probed: &Probed, gate: Option<&ProbeGate>, request: &IoRequest) -> Option<IoAnswer> {
    if !format!("{request:?}").contains("PROBE") {
        return None;
    }
    probed.lock().unwrap().push(std::thread::current().name().unwrap_or("unnamed").to_string());
    if let Some((open, opened)) = gate.map(|gate| &**gate) {
        let _open = opened.wait_while(open.lock().unwrap(), |open| !*open).unwrap();
    }
    Some(IoAnswer::Os(Err(OsError::new(OsErrorKind::Io, "probed"))))
}

/// The program on a kernel whose host runs its owners, its answerer recording where `PROBE` was asked.
fn served_probing() -> (Arc<RuntimeKernel>, Probed) {
    let (kernel, probed, sink, handles) = served_parts();
    std::mem::forget(sink);
    std::mem::forget(handles);
    (kernel, probed)
}

/// [`served_probing`]'s kernel with the host parts that keep it served, for a test that drops them all.
fn served_parts() -> (Arc<RuntimeKernel>, Probed, Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    served_parts_with(None)
}

/// [`served_parts`] whose host holds its answer to `PROBE` behind `gate`.
fn served_parts_with(gate: Option<ProbeGate>) -> (Arc<RuntimeKernel>, Probed, Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(rows_program()).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let probed: Probed = Arc::default();
    let answer = {
        let probed = Arc::clone(&probed);
        crate::support::answers(move |ask: &_, request: &IoRequest| probe_answer(&probed, gate.as_ref(), request).unwrap_or_else(|| native.answer(ask, request)))
    };
    let done = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(orbital_core_runtime::os_host::completion::KernelCompletionSink::new(kernel.clone(), answer, done));
    handles.completions.set_sink(sink.clone());
    (kernel, probed, sink, handles)
}

// P5-1, S9: a row's message runs on one of the process's scheduler threads, which parks it on its probe ask (only a
// scheduler thread parks on host asks); the I/O pool answers the ask.
#[test]
fn an_owners_message_runs_on_a_scheduler_thread_and_its_ask_on_the_io_pool() {
    let (kernel, probed) = served_probing();
    let parked = table(&kernel, "parksOnHostAsks");
    detached(&kernel, "SEND_PROBE", "y");
    until("the row's message asked its probe", || !probed.lock().unwrap().is_empty());
    let thread = probed.lock().unwrap()[0].clone();
    assert_eq!(thread, "dispatch-worker", "the row's probe ask was answered on `{thread}`");
    assert!(table(&kernel, "parksOnHostAsks") > parked, "no scheduler thread parked the row's message on its ask");
}

/// Two rows of `Line` that two different row kernels own.
fn two_rows_apart(kernel: &Arc<RuntimeKernel>) -> Option<(String, String)> {
    let first = "a0".to_string();
    let owner = kernel.place_of_site("Line", &first);
    let second = (0..512).map(|i| format!("b{i}")).find(|row| kernel.place_of_site("Line", row) != owner)?;
    Some((first, second))
}

/// The owners whose deliveries ran under `schedule`, in the order they started: the program's own dispatch messages, one
/// per host entry, are another process's and are left out.
fn message_owners(schedule: &Schedule) -> Vec<String> {
    schedule.passed().iter().filter(|point| point.contains(":message:deliver:")).map(|point| label_of(point)).collect()
}

// EXEC-CONC-9 (owner 2026-11-30 night, R2): one message per turn. Two owners each hold three messages. The schedule lets
// one pick through at a time, the one waiting longest, and only once every owner with mail waits at its pick again, so
// the picks run as the one picking thread runs them. Each message is a turn of its own: the owners take turns and
// neither drains first. (Letting both waiting picks go at once would start two turns together, an order no one slot
// makes.)
#[test]
fn two_owners_with_a_backlog_each_take_turns_one_message_at_a_time() {
    let kernel = served_with(rows_program());
    let Some((a, b)) = two_rows_apart(&kernel) else {
        eprintln!("skipped: one row kernel cannot hold two rows apart");
        return;
    };
    let schedule = Schedule::new();
    schedule.pick_runnables();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    for row in [&a, &a, &a, &b, &b, &b] {
        detached(&kernel, "SEND_TICK", row);
    }
    let offered = schedule.await_parked(2);
    assert!(offered.iter().all(|point| point.starts_with("pick:")), "{offered:?}");
    for point in &offered {
        schedule.let_pass(point.strip_prefix("pick:").expect("a pick point"));
    }
    let mut picked: Vec<String> = Vec::new();
    for turn in 0..6 {
        let ran = message_owners(&schedule);
        let with_mail = offered.iter().filter(|point| ran.iter().filter(|owner| point.strip_prefix("pick:") == Some(owner.as_str())).count() < 3).count();
        let waiting = schedule.await_parked(with_mail);
        assert!(waiting.iter().all(|point| point.starts_with("pick:")), "{waiting:?}");
        schedule.allow(&waiting[0]);
        picked.push(waiting[0].strip_prefix("pick:").expect("a pick point").to_string());
        until("the picked message started", || message_owners(&schedule).len() == turn + 1);
    }
    until("both owners ran their messages", || !kernel.owner_work_in_flight());
    let owners = message_owners(&schedule);
    assert_eq!(owners, picked, "a message ran that was not picked");
    assert!(owners.windows(2).all(|pair| pair[0] != pair[1]), "an owner ran two messages in a row while the other waited: {owners:?}");
}

// Control: under the same picking schedule one owner's messages from one sender still run in the order sent.
#[test]
fn control_under_a_picking_schedule_one_owners_messages_keep_their_order() {
    let kernel = served_with(rows_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&kernel, "SEND_ONE", "y");
    detached(&kernel, "SEND_TWO", "y");
    schedule.run_free();
    until("the row stepped both", || line_state(&kernel, "y").starts_with("both") && !kernel.owner_work_in_flight());
    assert_eq!(line_state(&kernel, "y"), "both12");
}

/// The mailbox messages `schedule` recorded, in the order they started.
fn messages(schedule: &Schedule) -> Vec<String> {
    schedule.passed().into_iter().filter(|point| point.contains(":message:")).collect()
}

/// `SEND_PROBE` run to its end under `schedule`, every point passing: the program's dispatch and the delivery to a row,
/// whose host ask a scheduler thread answers in place (a host answer is a value, not a message).
fn probe_messages(schedule: &Arc<Schedule>) -> Vec<String> {
    let kernel = served_with(rows_program());
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    detached(&kernel, "SEND_PROBE", "y");
    until("the probe's delivery ran", || schedule.passed().iter().any(|point| point.contains(":message:deliver:Line:PROBE")) && !kernel.owner_work_in_flight());
    messages(schedule)
}

// A row's message parked while the I/O pool answers its ask is work in flight, though no viewer waits on it: a host
// waiting for the kernel to go quiet waits for its rest and never reads the kernel idle in between.
#[test]
fn a_message_parked_on_the_io_pools_answer_is_work_in_flight() {
    let gate: ProbeGate = Arc::default();
    let (kernel, probed, sink, handles) = served_parts_with(Some(Arc::clone(&gate)));
    let parked = table(&kernel, "parksOnHostAsks");
    detached(&kernel, "SEND_PROBE", "y");
    until("the row asked its probe", || !probed.lock().unwrap().is_empty());
    until("the row's message parked on its ask", || table(&kernel, "parksOnHostAsks") > parked);
    assert!(kernel.owner_work_in_flight(), "the kernel read idle while a row's message waited on its ask");
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    until("the row's rest ran", || !kernel.owner_work_in_flight());
    drop((kernel, sink, handles));
}

// EXEC-CONC-2, EXEC-CONC-9: a controlled schedule is the scheduler with a picker. The same program records the same
// messages on a picking schedule's one-slot scheduler (run-next and in-turn resumes on) as on the shared scheduler.
#[test]
fn a_picking_schedule_records_the_same_messages_as_the_shared_scheduler() {
    let picking = Schedule::new();
    picking.pick_runnables();
    let on_picker = probe_messages(&picking);
    let on_shared = probe_messages(&Schedule::new());
    assert!(on_picker.iter().any(|point| point.contains(":message:deliver:Line:PROBE")), "the probe never reached its row: {on_picker:?}");
    assert_eq!(on_picker, on_shared);
}

// Control: the picking schedule's mailboxes run on its own one-slot scheduler, which passes the row's delivery and parks
// it on its probe ask like the shared one; the I/O pool answers the ask.
#[test]
fn control_a_picking_schedules_messages_run_on_its_own_scheduler_and_their_asks_on_the_io_pool() {
    let schedule = Schedule::new();
    schedule.pick_runnables();
    let (kernel, probed) = served_probing();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let parked = table(&kernel, "parksOnHostAsks");
    detached(&kernel, "SEND_PROBE", "y");
    until("the row's message asked its probe", || !probed.lock().unwrap().is_empty());
    let thread = probed.lock().unwrap()[0].clone();
    assert_eq!(thread, "dispatch-worker", "the row's probe ask was answered on `{thread}`");
    let passed = schedule.passed();
    let delivery = passed.iter().find(|point| point.contains(":message:deliver:Line:PROBE")).unwrap_or_else(|| panic!("the picker never passed the row's delivery: {passed:?}"));
    let picked = format!("pick:{}", label_of(delivery));
    assert!(passed.contains(&picked), "the row's delivery ran without the schedule's picker ({picked}): {passed:?}");
    assert!(table(&kernel, "parksOnHostAsks") > parked, "no scheduler thread parked the row's message on its ask");
}

// W19b S7: more owners offered at a picking schedule's pick at once than its scheduler's one slot: each is held by the
// schedule, not on a thread, so every one of them is offered before any runs, and all run once the schedule is free.
#[test]
fn more_owners_held_at_their_pick_than_the_picking_slot_all_wait_at_once() {
    let schedule = Schedule::new();
    schedule.pick_runnables();
    let start = |schedule: &Arc<Schedule>| {
        let kernel = served_with(rows_program());
        kernel.follow_schedule(schedule.clone(), "program");
        schedule.let_pass("program");
        detached(&kernel, "SEND_TICK", "r");
        kernel
    };
    let kernels: Vec<_> = (0..3).map(|_| start(&schedule)).collect();
    let parked = schedule.await_parked(3);
    assert!(parked.iter().all(|point| point.starts_with("pick:")), "{parked:?}");
    assert!(message_owners(&schedule).is_empty(), "a row ran before its pick was let go: {:?}", schedule.passed());
    schedule.run_free();
    until("every owner ran its message", || kernels.iter().all(|kernel| !kernel.owner_work_in_flight()));
}

// The turns report carries the scheduler's rows, appended after the existing ones.
#[test]
fn the_turns_report_carries_the_schedulers_rows() {
    let kernel = served_with(rows_program());
    detached(&kernel, "SEND_TICK", "r");
    until("the row's message ran", || !kernel.owner_work_in_flight());
    let slots = table(&kernel, "schedulerSlots");
    assert!(slots >= 2 && table(&kernel, "schedulerThreads") == slots, "slots {slots}, threads {}", table(&kernel, "schedulerThreads"));
    assert!(table(&kernel, "schedulerMessagesRun") >= 1);
    for row in ["schedulerRunQueue", "schedulerStolen", "schedulerClockTimersArmed"] {
        table(&kernel, row);
    }
    let tables = value_to_json(&kernel.tables_fact());
    let names: Vec<&str> = tables.as_array().unwrap().iter().map(|t| t["table"].as_str().unwrap()).collect();
    let first_scheduler_row = names.iter().position(|name| name.starts_with("scheduler")).unwrap();
    assert!(names[..first_scheduler_row].contains(&"supervisedGivenUp"), "the scheduler's rows are not appended at the end: {names:?}");
    assert!(names[first_scheduler_row..].iter().all(|name| name.starts_with("scheduler")), "{names:?}");
}

// Kernels made and dropped start no scheduler threads of their own: every pool shares the process's threads.
#[test]
fn five_hundred_kernels_made_and_dropped_leave_no_threads_behind() {
    let first = served_with(rows_program());
    detached(&first, "SEND_TICK", "r");
    until("the first row's message ran", || !first.owner_work_in_flight());
    let slots = table(&first, "schedulerSlots");
    for _ in 0..500 {
        let (kernel, probed, sink, handles) = served_parts();
        detached(&kernel, "SEND_TICK", "r");
        until("the row's message ran", || !kernel.owner_work_in_flight());
        drop((kernel, probed, sink, handles));
    }
    let threads = table(&first, "schedulerThreads");
    assert_eq!(threads, slots, "500 kernels left {threads} scheduler threads for {slots} slots");
}

// S9 ratchet (one way to wait): no wait inside the kernel holds a scheduler thread. With no spare to stand in, a
// thread held by a wait would keep its slot; the owners' messages all end on the slots' own threads.
#[test]
fn no_in_kernel_wait_blocks_a_scheduler_thread() {
    let kernel = served_with(rows_program());
    let Some((a, b)) = two_rows_apart(&kernel) else {
        eprintln!("skipped: one row kernel cannot hold two rows apart");
        return;
    };
    let blocked = table(&kernel, "blockedInPlaceWaits");
    for (event, row) in [("SEND_ONE", &a), ("SEND_TWO", &a), ("SEND_TWO", &b), ("SEND_ONE", &b), ("SEND_TICK", &a), ("SEND_PROBE", &b)] {
        detached(&kernel, event, row);
    }
    until("every owner ran its messages", || !kernel.owner_work_in_flight());
    assert_eq!(table(&kernel, "schedulerThreads"), table(&kernel, "schedulerSlots"), "a scheduler thread was started beside the slots' own");
    assert_eq!(table(&kernel, "blockedInPlaceWaits"), blocked, "a scheduler thread blocked in a wait");
}

// Calls made at once on a one-thread scheduler all answer: a caller holding the thread for its reply would starve the
// callee's message.
#[test]
fn concurrent_calls_on_a_one_thread_scheduler_all_answer() {
    let served = call_served();
    let schedule = Schedule::new();
    schedule.pick_runnables();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.run_free();
    let blocked = table(&served.kernel, "blockedInPlaceWaits");
    let calls: Vec<_> = (0..4).map(|i| begin_call(&served.kernel, &format!("one-thread-{i}"), "HIT", json!({ "key": format!("ot{i}"), "n": i }))).collect();
    for call in &calls {
        ended(call, "a concurrent call");
    }
    assert_eq!(table(&served.kernel, "blockedInPlaceWaits"), blocked, "a scheduler thread blocked for a reply");
}

/// Records the thread each job runs on; its compile is held until the gate opens.
struct RecordingCompiler {
    gate: Mutex<std::sync::mpsc::Receiver<()>>,
    ran_on: Arc<Mutex<Vec<String>>>,
}

fn thread_name() -> String {
    std::thread::current().name().unwrap_or_default().to_string()
}

impl orbital_core_eval::evaluator::islands::TraitCompiler for RecordingCompiler {
    fn first_run(&self, _: &Arc<OrbitalSchema>, _: &Arc<orbital_core_eval::evaluator::islands::TypingFacts>, _: usize, _: usize) {
        self.gate.lock().unwrap().recv_timeout(Duration::from_secs(10)).expect("the gate opens");
        self.ran_on.lock().unwrap().push(thread_name());
    }

    fn compiled_of(&self, _: &OrbitalSchema, _: &orbital_core_eval::evaluator::islands::TypingFacts, _: usize, _: usize) -> Vec<orbital_core_base::ir::step::island::IslandSpec> {
        self.ran_on
            .lock()
            .unwrap()
            .iter()
            .map(|_| orbital_core_base::ir::step::island::IslandSpec {
                table: String::new(),
                key: "compiled".to_string(),
                head: "+".to_string(),
                arity: 2,
                inputs: Vec::new(),
                output: orbital_core_base::ir::step::island::Machine::Float,
                wasm: Vec::new(),
                calls: Vec::new(),
            })
            .collect()
    }

    fn background(&self, job: Box<dyn FnOnce() + Send>) {
        job();
    }
}

#[test]
fn compile_jobs_run_on_the_io_pool() {
    use orbital_core_eval::evaluator::islands::TraitCompiler;
    use orbital_core_runtime::kernel::trait_compiler::PooledTraitCompiler;
    let (open, gate) = std::sync::mpsc::channel();
    let ran_on = Arc::new(Mutex::new(Vec::new()));
    let pooled = PooledTraitCompiler::new(Arc::new(RecordingCompiler { gate: Mutex::new(gate), ran_on: Arc::clone(&ran_on) }));
    let schema = Arc::new(orbital_core_base::schema::parse_schema(r#"{"name":"empty","orbitals":[]}"#).unwrap());
    let facts = Arc::default();

    pooled.first_run(&schema, &facts, 0, 0);
    assert!(pooled.compiled_of(&schema, &facts, 0, 0).is_empty(), "control: neither the first run nor the ask waits for the compile");
    open.send(()).unwrap();
    until("the compile", || !pooled.compiled_of(&schema, &facts, 0, 0).is_empty());

    let background = Arc::clone(&ran_on);
    pooled.background(Box::new(move || background.lock().unwrap().push(thread_name())));
    until("the background job", || ran_on.lock().unwrap().len() == 2);
    assert_eq!(*ran_on.lock().unwrap(), ["os-worker", "os-worker"]);
}
