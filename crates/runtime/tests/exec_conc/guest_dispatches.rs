//! P-058: a guest's dispatch begun on a thread already inside a run is judged by the guest's own owners. A scheduler
//! thread running its opener's owner's turn steps in none of the guest's kernels, so the dispatch is a message to the guest's
//! mailbox and the opener's turn waits on the reply, compensated; a guest that calls back into its opener runs where it
//! is, counted, since the opener's turn would wait holding what the call back needs.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations, IsolatedFrame};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{DispatchStart, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes, IoRequest, Progress};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(30);

/// The guest's `boot` singleton `Sender` sends `TOUCH` to the keyed row `Line` its payload names; a row touched again goes
/// on to `again`.
fn guest_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "guest-dispatches", "typeContractVersion": 1, "orbitals": [
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
              { "name": "Sender", "linkedEntity": "Job",
                "emits": [{ "event": "TOUCH", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SEND_TOUCH", "effects": [["emit", "TOUCH", { "key": "@payload.key" }]] }] } },
              { "name": "Line", "linkedEntity": "Job",
                "listens": [{ "event": "TOUCH", "triggers": "TOUCH", "key": "@payload.key", "source": { "kind": "trait", "trait": "Sender" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "touched" }, { "name": "again" }], "transitions": [
                    { "from": "idle", "to": "touched", "event": "TOUCH" },
                    { "from": "touched", "to": "again", "event": "TOUCH" }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Sender" }, { "ref": "Line" }] }] }
    ] }))
    .unwrap()
}

/// `program` on a kernel whose host runs its owners.
fn served(program: OrbitalSchema) -> (Arc<RuntimeKernel>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default());
    kernel.register_schema(program).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let answer: Arc<CompletionAnswerer> = Arc::new(move |ask: &_, request: &IoRequest| native.answer(ask, request));
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        answer,
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    handles.completions.set_sink(sink.clone());
    let _ = kernel.start_owners();
    (kernel, sink, handles)
}

/// What became of the guest's `SEND_TOUCH` to `key`, handed to the guest from a turn of the opener's program mailbox.
enum FromOpener {
    Sent(Result<DispatchOutcomes, String>),
    RunHere,
}

fn touch_from_an_openers_turn(opener: &Arc<RuntimeKernel>, guest: &Arc<RuntimeKernel>, key: &str, calls_back: bool) -> FromOpener {
    let (tx, rx) = std::sync::mpsc::channel();
    let (guest, key) = (Arc::clone(guest), key.to_string());
    let start: DispatchStart = Box::new(move |opener_turn| {
        let payload: Value = from_json_value(&json!({ "key": key })).unwrap();
        let inner: DispatchStart = Box::new(move |turn| turn.start_dispatch("Sender", None, "SEND_TOUCH", payload, None, None));
        // The turn only sends; the guest's reply is waited for off the scheduler thread (G-ORBITAL-CORE-369).
        let _ = tx.send(opener_turn.carrying(guest.program_turn()).send_guest_dispatch(ViewerDispatch::new(None, None, inner), calls_back).ok());
        Ok(Progress::Done(Vec::new()))
    });
    let reply = opener.program_turn().send_program_dispatch(ViewerDispatch::new(None, None, start)).unwrap_or_else(|_| panic!("the opener's dispatch was not sent to its mailbox"));
    reply.wait().expect("the opener's turn ended");
    match rx.recv_timeout(BOUND).expect("the opener's turn handed the guest its dispatch") {
        Some(reply) => FromOpener::Sent(reply.wait().map_err(|e| e.to_string())),
        None => FromOpener::RunHere,
    }
}

fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
    outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect()
}

fn unserved(keys: &[&str]) -> Vec<Vec<(String, String, String)>> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
    kernel.register_schema(guest_program()).unwrap();
    keys.iter().map(|key| steps(&kernel.program_turn().dispatch("Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": key })).unwrap()).unwrap())).collect()
}

// P-058: a guest's unkeyed dispatch begun in a turn of its opener's program mailbox, on a scheduler thread that holds
// only the opener's owners. It is the guest's program mailbox's message: its crossing into a keyed row is a call, no
// thread steps the guest's state in place, and two in sequence end as on a kernel with no owners.
#[test]
fn a_guest_dispatch_from_its_openers_owner_turn_is_a_message_to_the_guests_mailbox() {
    let (opener, _opener_sink, _opener_handles) = served(guest_program());
    let (guest, _sink, _handles) = served(guest_program());
    let ran: Vec<Vec<(String, String, String)>> = ["o1", "o1"]
        .iter()
        .map(|key| match touch_from_an_openers_turn(&opener, &guest, key, false) {
            FromOpener::Sent(outcomes) => steps(&outcomes.expect("the guest's dispatch succeeded")),
            FromOpener::RunHere => panic!("a guest's dispatch from its opener's turn was answered back to run in place"),
        })
        .collect();
    assert_eq!(guest.program_turn().get_state("Line", Some("o1")).map(|s| s.current_state).unwrap_or_default(), "again");
    assert_eq!(ran, unserved(&["o1", "o1"]), "the guest's messages differ from the same dispatches in place");
}

// Control: a guest that calls back into its opener is answered back to run where it is from the opener's turn; from a
// host's thread of its own it is still sent.
#[test]
fn control_a_guest_that_calls_back_runs_in_its_openers_turn_and_is_sent_from_a_host_thread() {
    let (opener, _opener_sink, _opener_handles) = served(guest_program());
    let (guest, _sink, _handles) = served(guest_program());
    assert!(matches!(touch_from_an_openers_turn(&opener, &guest, "c1", true), FromOpener::RunHere));
    let (tx, rx) = std::sync::mpsc::channel();
    let program = Arc::clone(&guest);
    std::thread::spawn(move || {
        let payload: Value = from_json_value(&json!({ "key": "c1" })).unwrap();
        let start: DispatchStart = Box::new(move |turn| turn.start_dispatch("Sender", None, "SEND_TOUCH", payload, None, None));
        let _ = tx.send(program.program_turn().send_guest_dispatch(ViewerDispatch::new(None, None, start), true).map(|reply| reply.wait().map(|outcomes| steps(&outcomes)).map_err(|e| e.to_string())).ok());
    });
    let sent = rx.recv_timeout(BOUND).expect("the host's dispatch ended").expect("a host's thread's guest dispatch was answered back");
    assert_eq!(sent.expect("the guest's dispatch succeeded"), unserved(&["c1"]).remove(0));
}

/// An opener whose `OPEN` opens `@payload.program` and whose `STEP` keeps `kernel/step` of `@payload.request` in `got`.
fn stepping_opener() -> (Arc<RuntimeKernel>, Arc<RuntimeKernel>) {
    stepping_opener_of(guest_program(), None)
}

/// [`stepping_opener`] over `program`, hosted by `hosting` when given.
fn stepping_opener_of(program: OrbitalSchema, hosting: Option<Arc<dyn GuestHosting>>) -> (Arc<RuntimeKernel>, Arc<RuntimeKernel>) {
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", {}, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.got", ["kernel/step", "@entity.guest", "@payload.request"]]] },
                    { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["kernel/submit", "@entity.guest", [{ "commit": { "trait": "Walker", "from": "idle", "event": "WALK", "payload": {} } }], { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "SUBMITTED", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "TELL", "effects": [["set", "@entity.told", ["program/dispatch", "Sender.SEND_TOUCH", { "key": "k" }, { "guest": "@entity.guest" }]]] }] } }] }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
    kernel.register_schema(opener).unwrap();
    if let Some(hosting) = hosting {
        kernel.set_guest_hosting(hosting);
    }
    let opener = kernel;
    let guest = serde_json::to_value(program).unwrap();
    opener.program_turn().dispatch("Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    let handle = entity["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {entity}")).to_string();
    let guest = opener.guest_kernel(&handle).expect("the guest is open");
    (opener, guest)
}

fn step_request() -> Value {
    from_json_value(&json!({ "request": { "trait": "Sender", "from": "idle", "event": "SEND_TOUCH", "payload": { "key": "k" }, "entity": {} } })).unwrap()
}

fn fired(opener: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap()["got"]["fired"].clone()
}

// EXEC-CONC-0/1 (owner 2026-12-02): a guest's isolated step is a message to the guest's process, ordered with its other
// messages: while one is held mid-turn the step waits in the mailbox behind it.
#[test]
fn an_isolated_step_waits_behind_a_message_of_the_stepped_process_that_is_queued_first() {
    let (opener, guest) = stepping_opener();
    let schedule = Schedule::new();
    guest.follow_schedule(schedule.clone(), "guest");
    let held = {
        let program = Arc::clone(&guest);
        std::thread::spawn(move || program.program_turn().dispatch("Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": "first" })).unwrap()).map(|_| ()).map_err(|e| e.to_string()))
    };
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|point| point.ends_with("unit-begin")) {
            break;
        }
        let next = parked[0].clone();
        let before = schedule.passed().iter().filter(|p| **p == next).count();
        schedule.allow(&next);
        while schedule.passed().iter().filter(|p| **p == next).count() <= before {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let queued_before = guest.queued_program_messages();
    let stepped = {
        let opener = Arc::clone(&opener);
        std::thread::spawn(move || opener.program_turn().dispatch("Opener", None, "STEP", step_request()).map(|_| ()).map_err(|e| e.to_string()))
    };
    let deadline = std::time::Instant::now() + BOUND;
    while guest.queued_program_messages() <= queued_before {
        assert!(std::time::Instant::now() < deadline, "the step never reached the guest's mailbox");
        std::thread::yield_now();
    }
    let waited = !stepped.is_finished();
    schedule.run_free();
    held.join().unwrap().expect("the message in hand ended");
    stepped.join().unwrap().expect("the step ended");
    assert!(waited, "the isolated step ran while an earlier message of its process was held");
    assert_eq!(fired(&opener), json!(true));
}

// Control: with nothing queued the step runs at once.
#[test]
fn control_an_isolated_step_with_nothing_queued_runs_at_once() {
    let (opener, guest) = stepping_opener();
    let schedule = Schedule::new();
    guest.follow_schedule(schedule.clone(), "guest");
    schedule.run_free();
    let stepped = {
        let opener = Arc::clone(&opener);
        std::thread::spawn(move || opener.program_turn().dispatch("Opener", None, "STEP", step_request()).map(|_| ()).map_err(|e| e.to_string()))
    };
    let deadline = std::time::Instant::now() + BOUND;
    while !stepped.is_finished() {
        assert!(std::time::Instant::now() < deadline, "the step never ended");
        std::thread::sleep(Duration::from_millis(2));
    }
    stepped.join().unwrap().expect("the step ended");
    assert_eq!(fired(&opener), json!(true));
}

// Twin (G-ORBITAL-CORE-296): isolation is the owner's mailbox, which runs one message at a time. With a message of the guest
// held mid-turn, two isolated steps sent from two threads wait (the opener's own mailbox runs them one at a time, the
// guest's holds the one in hand), and once it ends they run one after the other, each whole.
#[test]
fn two_isolated_steps_on_one_kernel_never_overlap() {
    let (opener, guest) = stepping_opener();
    let schedule = Schedule::new();
    guest.follow_schedule(schedule.clone(), "guest");
    let held = {
        let program = Arc::clone(&guest);
        std::thread::spawn(move || program.program_turn().dispatch("Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": "first" })).unwrap()).map(|_| ()).map_err(|e| e.to_string()))
    };
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|point| point.ends_with("unit-begin")) {
            break;
        }
        let next = parked[0].clone();
        let before = schedule.passed().iter().filter(|p| **p == next).count();
        schedule.allow(&next);
        while schedule.passed().iter().filter(|p| **p == next).count() <= before {
            std::thread::yield_now();
        }
    }
    let queued_before = guest.queued_program_messages();
    let steps: Vec<_> = (0..2)
        .map(|_| {
            let opener = Arc::clone(&opener);
            std::thread::spawn(move || opener.program_turn().dispatch("Opener", None, "STEP", step_request()).map(|_| ()).map_err(|e| e.to_string()))
        })
        .collect();
    let deadline = std::time::Instant::now() + BOUND;
    while guest.queued_program_messages() < queued_before + 1 {
        assert!(std::time::Instant::now() < deadline, "no step reached the guest's mailbox");
        std::thread::yield_now();
    }
    let overlapped = steps.iter().any(std::thread::JoinHandle::is_finished);
    schedule.run_free();
    held.join().unwrap().expect("the message in hand ended");
    for step in steps {
        step.join().unwrap().expect("the step ended");
    }
    assert!(!overlapped, "an isolated step ran while an earlier message of its process was held");
    assert_eq!(fired(&opener), json!(true));
}

/// A guest whose `Walker` moves one state per `WALK`, beside a `Holder` whose message a test holds mid-turn.
fn walking_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "walking", "typeContractVersion": 1, "orbitals": [
        { "name": "Back",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
              { "name": "Walker", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "touched" }, { "name": "again" }], "transitions": [
                    { "from": "idle", "to": "touched", "event": "WALK" },
                    { "from": "touched", "to": "again", "event": "WALK" }] } },
              { "name": "Holder", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "HOLD" }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Walker" }, { "ref": "Holder" }] }] }
    ] }))
    .unwrap()
}

/// A guest host on an owner-served kernel whose isolated steps are messages of the guest's mailbox, as the shell's are; it
/// records the states each step went between.
struct SteppingHost {
    kernel: Arc<RuntimeKernel>,
    ran: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// A thread ran a step with the blocking form.
    blocked: std::sync::atomic::AtomicBool,
}

impl GuestHost for SteppingHost {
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
    fn mount(&self, _: Option<&str>, _: Option<&str>, _: &[orbital_core_runtime::effects::response::MountSeed], _: Value) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
    fn dispatch(&self, _: &str, _: Option<&str>, _: &str, _: Value, _: Option<&orbital_core_runtime::kernel::HostViewer>, _: bool) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
    fn request(&self, _: &Value, _: &orbital_core_base::value::ValueMap) -> Result<Value, orbital_core_runtime::effects::executor::SubstrateFailure> {
        Ok(Value::Null)
    }
    fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
    fn step(&self, trait_name: &str, row: Option<&str>, event: &str, payload: Value, tick: Option<&str>, _leg: Option<&str>, _held: Option<&str>, frame: Option<IsolatedFrame>) -> Result<DispatchOutcomes, String> {
        let (trait_name, row, event, tick) = (trait_name.to_string(), row.map(str::to_string), event.to_string(), tick.map(str::to_string));
        let start: DispatchStart = Box::new(move |turn| turn.start_isolated_step(&trait_name, row.as_deref(), &event, payload, tick.as_deref(), frame));
        self.blocked.store(true, std::sync::atomic::Ordering::SeqCst);
        let reply = self.kernel.program_turn().send_guest_dispatch(ViewerDispatch::new(None, None, start), false).map_err(|_| "the step was not sent".to_string())?;
        let outcomes = reply.wait().map_err(|e| e.to_string())?;
        self.ran.lock().unwrap().extend(outcomes.iter().map(|(_, r)| (r.previous_state.to_string(), r.new_state.to_string())));
        Ok(outcomes)
    }
    fn step_later(&self, trait_name: &str, row: Option<&str>, event: &str, payload: Value, tick: Option<&str>, frame: Option<IsolatedFrame>, done: orbital_core_runtime::kernel::guest_hosting::StepDone) {
        let (trait_name, row, event, tick) = (trait_name.to_string(), row.map(str::to_string), event.to_string(), tick.map(str::to_string));
        let start: DispatchStart = Box::new(move |turn| turn.start_isolated_step(&trait_name, row.as_deref(), &event, payload, tick.as_deref(), frame));
        let ran = Arc::clone(&self.ran);
        match self.kernel.program_turn().send_guest_dispatch(ViewerDispatch::new(None, None, start), false) {
            Ok(reply) => reply.when_ready(move |landed| {
                if let Ok(outcomes) = &landed {
                    ran.lock().unwrap().extend(outcomes.iter().map(|(_, r)| (r.previous_state.to_string(), r.new_state.to_string())));
                }
                done(landed.map_err(|e| e.to_string()))
            }),
            Err(_) => done(Err("the step was not sent".to_string())),
        }
    }
}

struct SteppingHosting(Arc<SteppingHost>);

impl GuestHosting for SteppingHosting {
    fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
        Arc::clone(&self.0) as Arc<dyn GuestHost>
    }
}

// G-ORBITAL-CORE-296: a hosted guest's dry step carries its `from` and entity into the guest's own message. While another
// message of the guest is in hand, the asking thread has set nothing up in the guest; each step then answers from its own
// `from` and the trait holds afterwards what it held before.
#[test]
fn a_hosted_guests_dry_steps_frame_and_restore_inside_their_own_messages() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), blocked: Default::default() });
    let (opener, guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(Arc::clone(&host)))));
    let held_state = |guest: &RuntimeKernel| guest.program_turn().snapshot_trait("Walker", None).state;
    let before = held_state(&guest);
    let schedule = Schedule::new();
    guest.follow_schedule(schedule.clone(), "guest");
    let held = {
        let program = Arc::clone(&guest);
        std::thread::spawn(move || program.program_turn().dispatch("Holder", None, "HOLD", Value::Null).map(|_| ()).map_err(|e| e.to_string()))
    };
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|point| point.ends_with("unit-begin")) {
            break;
        }
        let next = parked[0].clone();
        let passed = schedule.passed().iter().filter(|p| **p == next).count();
        schedule.allow(&next);
        while schedule.passed().iter().filter(|p| **p == next).count() <= passed {
            std::thread::yield_now();
        }
    }
    let queued_before = guest.queued_program_messages();
    let step_from = |from: &str| {
        let opener = Arc::clone(&opener);
        let request = from_json_value(&json!({ "request": { "trait": "Walker", "from": from, "event": "WALK", "entity": {} } })).unwrap();
        std::thread::spawn(move || opener.program_turn().dispatch("Opener", None, "STEP", request).map(|_| ()).map_err(|e| e.to_string()))
    };
    let first = step_from("touched");
    let deadline = std::time::Instant::now() + BOUND;
    while guest.queued_program_messages() < queued_before + 1 {
        assert!(std::time::Instant::now() < deadline, "no step reached the guest's mailbox");
        std::thread::yield_now();
    }
    let second = step_from("idle");
    let framed_early = held_state(&guest);
    schedule.run_free();
    held.join().unwrap().expect("the message in hand ended");
    first.join().unwrap().expect("the first step ended");
    second.join().unwrap().expect("the second step ended");
    assert_eq!(framed_early, before, "the asking thread set the step up in the guest before the step's message ran");
    let mut ran = host.ran.lock().unwrap().clone();
    ran.sort();
    let pair = |from: &str, to: &str| (from.to_string(), to.to_string());
    assert_eq!(ran, vec![pair("idle", "touched"), pair("touched", "again")]);
    assert_eq!(held_state(&guest), before, "a dry step left the trait moved");
}

fn blocked_in_place(kernel: &RuntimeKernel) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == "blockedInPlaceWaits").map_or(0, |t| t["entries"].as_f64().unwrap() as u64)
}

// G-ORBITAL-CORE-369: an opener's unkeyed `program/dispatch` into its hosted guest, from a turn that parks, is a host ask the
// turn parks on; no scheduler thread waits in place on the guest's reply, and the dispatch still answers.
#[test]
fn an_unkeyed_hosted_guest_dispatch_from_a_parking_turn_blocks_no_scheduler_thread() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), blocked: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(host))));
    let _ = opener.start_owners();
    let before = blocked_in_place(&opener);
    opener.program_turn().dispatch("Opener", None, "TELL", Value::Null).expect("the opener's dispatch into its guest ended");
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(!entity["told"].is_null(), "the guest's answer never reached the opener: {entity}");
    assert_eq!(blocked_in_place(&opener), before, "a scheduler thread waited in place on the guest's reply");
}

// G-ORBITAL-CORE-366: an opener's `kernel/step` of its hosted guest, from a turn that parks, hands the step to the host's
// later form: no thread runs it with the blocking form, and the step still answers.
#[test]
fn g_orbital_core_366_a_hosted_guests_step_from_a_parking_turn_answers_later_and_no_thread_waits_on_it() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), blocked: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(Arc::clone(&host)))));
    let _ = opener.start_owners();
    let request = from_json_value(&json!({ "request": { "trait": "Walker", "from": "idle", "event": "WALK", "entity": {} } })).unwrap();
    opener.program_turn().dispatch("Opener", None, "STEP", request).expect("the opener's step of its guest ended");
    assert_eq!(fired(&opener), serde_json::json!(true), "the step answered");
    assert!(!host.blocked.load(std::sync::atomic::Ordering::SeqCst), "a thread ran the guest's step with the blocking form");
}

/// A split guest's host whose events requests answer only when the test lets them; `request`, the blocking form, records
/// that it ran.
struct LaterHost {
    kernel: Arc<RuntimeKernel>,
    held: std::sync::Mutex<Option<orbital_core_runtime::kernel::guest_hosting::GuestLegDone>>,
    blocked: std::sync::atomic::AtomicBool,
}

impl GuestHost for LaterHost {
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
    fn mount(&self, _: Option<&str>, _: Option<&str>, _: &[orbital_core_runtime::effects::response::MountSeed], _: Value) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
    fn dispatch(&self, _: &str, _: Option<&str>, _: &str, _: Value, _: Option<&orbital_core_runtime::kernel::HostViewer>, _: bool) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
    fn request(&self, _: &Value, _: &orbital_core_base::value::ValueMap) -> Result<Value, orbital_core_runtime::effects::executor::SubstrateFailure> {
        self.blocked.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(Value::Null)
    }
    fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        *self.held.lock().unwrap() = Some(done);
    }
    fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
}

struct LaterHosting(Arc<LaterHost>);

impl GuestHosting for LaterHosting {
    fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
        Arc::clone(&self.0) as Arc<dyn GuestHost>
    }
}

fn parks_on_host_asks(kernel: &RuntimeKernel) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == "parksOnHostAsks").map_or(0, |t| t["entries"].as_f64().unwrap() as u64)
}

// G-ORBITAL-CORE-366: a split guest's server leg asked from a turn that parks is guest work answered later: the I/O pool
// starts it and returns, nothing waits on the guest's dispatch in the blocking form, and the turn resumes with the answer
// once it lands.
#[test]
fn g_orbital_core_366_a_parked_turns_guest_leg_answers_later_and_no_thread_waits_on_it() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(LaterHost { kernel, held: Default::default(), blocked: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "split": true }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "LEG", "effects": [["program/dispatch", "Back.Walker.WALK", {}, { "guest": "@entity.guest", "orbital": "Back" }, { "emit": { "success": "LANDED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "LANDED", "effects": [["set", "@entity.leg", "@payload.value"]] }] } }] }]
    }))
    .unwrap();
    let (opener_kernel, _opener_sink, _opener_handles) = served(opener);
    opener_kernel.set_guest_hosting(Arc::new(LaterHosting(Arc::clone(&host))));
    let guest = serde_json::to_value(walking_program()).unwrap();
    opener_kernel.program_turn().dispatch("Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    let entity = |kernel: &RuntimeKernel| serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(entity(&opener_kernel)["guest"].is_string(), "the split guest opened: {}", entity(&opener_kernel));
    let parked = parks_on_host_asks(&opener_kernel);
    let asking = {
        let opener = Arc::clone(&opener_kernel);
        std::thread::spawn(move || {
            let start: DispatchStart = Box::new(|turn| turn.start_dispatch("Opener", None, "LEG", Value::Null, None, None));
            opener.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), orbital_core_runtime::kernel::viewer_dispatch::PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string())
        })
    };
    let deadline = std::time::Instant::now() + BOUND;
    let done = loop {
        if let Some(done) = host.held.lock().unwrap().take() {
            break done;
        }
        if asking.is_finished() {
            panic!("the opener's dispatch ended before the leg reached the guest's host: {:?} {}", asking.join().unwrap(), entity(&opener_kernel));
        }
        assert!(std::time::Instant::now() < deadline, "the leg never reached the guest's host");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(!asking.is_finished(), "the opener's dispatch ended before the guest answered");
    done(Ok(from_json_value(&json!({ "answered": "later" })).unwrap()));
    asking.join().unwrap().expect("the opener's dispatch ended");
    assert_eq!(entity(&opener_kernel)["leg"]["answered"], "later", "the turn resumed with the guest's answer: {}", entity(&opener_kernel));
    assert!(parks_on_host_asks(&opener_kernel) > parked, "the opener's turn parked on the leg as a host ask");
    assert!(!host.blocked.load(std::sync::atomic::Ordering::SeqCst), "a thread waited on the guest's dispatch with the blocking form");
}

/// A guest host whose mount lands only when the test lets it; `mount`, the blocking form, records that it ran.
struct MountLaterHost {
    kernel: Arc<RuntimeKernel>,
    held: std::sync::Mutex<Option<orbital_core_runtime::kernel::guest_hosting::MountDone>>,
    blocked: std::sync::atomic::AtomicBool,
}

impl GuestHost for MountLaterHost {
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
    fn mount(&self, _: Option<&str>, _: Option<&str>, _: &[orbital_core_runtime::effects::response::MountSeed], _: Value) -> Result<DispatchOutcomes, String> {
        self.blocked.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(Default::default())
    }
    fn mount_later(&self, _: Option<&str>, _: Option<&str>, _: &[orbital_core_runtime::effects::response::MountSeed], _: Value, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
        *self.held.lock().unwrap() = Some(done);
    }
    fn dispatch(&self, _: &str, _: Option<&str>, _: &str, _: Value, _: Option<&orbital_core_runtime::kernel::HostViewer>, _: bool) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
    fn request(&self, _: &Value, _: &orbital_core_base::value::ValueMap) -> Result<Value, orbital_core_runtime::effects::executor::SubstrateFailure> {
        Ok(Value::Null)
    }
    fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
}

struct MountLaterHosting(Arc<MountLaterHost>);

impl GuestHosting for MountLaterHosting {
    fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
        Arc::clone(&self.0) as Arc<dyn GuestHost>
    }
}

// G-ORBITAL-CORE-366 (P-084 P12): opening a hosted guest answers when its host's mount lands: the opener's turn parks on
// the open, no thread waits on the mount in the blocking form, and the open answers once the host lets the mount land.
#[test]
fn g_orbital_core_366_a_hosted_guests_open_answers_when_its_mount_lands_and_no_thread_waits_on_it() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(MountLaterHost { kernel, held: Default::default(), blocked: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", {}, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }] } }] }]
    }))
    .unwrap();
    let (opener_kernel, _opener_sink, _opener_handles) = served(opener);
    opener_kernel.set_guest_hosting(Arc::new(MountLaterHosting(Arc::clone(&host))));
    let guest = serde_json::to_value(walking_program()).unwrap();
    let entity = |kernel: &RuntimeKernel| serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    let asking = {
        let opener = Arc::clone(&opener_kernel);
        let payload: Value = from_json_value(&json!({ "program": guest })).unwrap();
        std::thread::spawn(move || {
            let start: DispatchStart = Box::new(move |turn| turn.start_dispatch("Opener", None, "OPEN", payload, None, None));
            opener.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), orbital_core_runtime::kernel::viewer_dispatch::PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string())
        })
    };
    let deadline = std::time::Instant::now() + BOUND;
    let done = loop {
        if let Some(done) = host.held.lock().unwrap().take() {
            break done;
        }
        if asking.is_finished() {
            panic!("the open ended before the guest's mount was asked: {:?} {}", asking.join().unwrap(), entity(&opener_kernel));
        }
        assert!(std::time::Instant::now() < deadline, "the guest's mount was never asked of its host");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(!asking.is_finished(), "the open answered before its mount landed");
    done(Ok(Default::default()));
    asking.join().unwrap().expect("the opener's dispatch ended");
    assert!(entity(&opener_kernel)["guest"].is_string(), "the open answered once its mount landed: {}", entity(&opener_kernel));
    assert!(!host.blocked.load(std::sync::atomic::Ordering::SeqCst), "a thread mounted the guest with the blocking form");
}

// G-ORBITAL-CORE-371 (owner 2026-12-15, P-084): an unkeyed `program/dispatch` into a guest without a host of its own, made
// from a scheduler turn of its opener, is a message to the guest's process: it runs there and the opener's step answers
// with its outcome, never refused.
#[test]
fn g_orbital_core_371_an_unkeyed_guest_dispatch_from_an_openers_turn_is_a_message_and_answers() {
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", {}, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "TELL", "effects": [["program/dispatch", "Back.Walker.WALK", {}, { "guest": "@entity.guest" }, { "emit": { "success": "TOLD", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "TOLD", "effects": [["set", "@entity.told", true]] }] } }] }]
    }))
    .unwrap();
    let (opener, _sink, _handles) = served(opener);
    let guest = serde_json::to_value(walking_program()).unwrap();
    opener.program_turn().dispatch("Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    let entity = |kernel: &RuntimeKernel| serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    let handle = entity(&opener)["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {}", entity(&opener))).to_string();
    let told = {
        let opener = Arc::clone(&opener);
        std::thread::spawn(move || {
            let start: DispatchStart = Box::new(|turn| turn.start_dispatch("Opener", None, "TELL", Value::Null, None, None));
            opener.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), orbital_core_runtime::kernel::viewer_dispatch::PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string())
        })
    };
    let deadline = std::time::Instant::now() + BOUND;
    while !told.is_finished() {
        assert!(std::time::Instant::now() < deadline, "the opener's dispatch into its guest never ended");
        std::thread::sleep(Duration::from_millis(2));
    }
    told.join().unwrap().expect("the opener's dispatch ended");
    assert_eq!(entity(&opener)["told"], true, "the dispatch into the guest answered its success route: {}", entity(&opener));
    let guest = opener.guest_kernel(&handle).expect("the guest is open");
    assert_eq!(guest.program_turn().snapshot_trait("Walker", None).state.to_string(), "touched", "the guest's process ran the dispatch");
}

// G-CROSS-1270 (EXEC-CONC-9a): a turn on a calling-thread kernel that asks guest work answering later parks. The park is
// counted while the guest's mount is still held, so the turn's thread is not inside the work's wait, and the thread that
// drains the dispatch waits for the answer another thread lands.
#[test]
fn a_calling_thread_turn_parks_on_later_guest_work() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(MountLaterHost { kernel, held: Default::default(), blocked: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", {}, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }] } }] }]
    }))
    .unwrap();
    let opener_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
    opener_kernel.register_schema(opener).unwrap();
    opener_kernel.set_guest_hosting(Arc::new(MountLaterHosting(Arc::clone(&host))));
    let payload: Value = from_json_value(&json!({ "program": serde_json::to_value(walking_program()).unwrap() })).unwrap();
    let asking = {
        let opener = Arc::clone(&opener_kernel);
        std::thread::spawn(move || opener.program_turn().dispatch("Opener", None, "OPEN", payload).map(|_| ()).map_err(|e| e.to_string()))
    };
    let entity = |kernel: &RuntimeKernel| serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    let deadline = std::time::Instant::now() + BOUND;
    let done = loop {
        if let Some(done) = host.held.lock().unwrap().take() {
            break done;
        }
        assert!(std::time::Instant::now() < deadline, "the guest's mount was never asked of its host");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(parks_on_host_asks(&opener_kernel), 1, "the turn waited on the guest work in place");
    std::thread::sleep(Duration::from_millis(20));
    assert!(!asking.is_finished(), "the dispatch ended before the guest work answered");
    done(Ok(Default::default()));
    while !asking.is_finished() {
        assert!(std::time::Instant::now() < deadline, "the parked turn never resumed");
        std::thread::sleep(Duration::from_millis(2));
    }
    asking.join().unwrap().expect("the opener's dispatch ended");
    assert!(entity(&opener_kernel)["guest"].is_string(), "the turn resumed with the guest work's answer: {}", entity(&opener_kernel));
}

// Control: guest work that answers now (a commit into a hosted guest) is answered inside the calling-thread turn.
#[test]
fn control_a_now_form_guest_work_is_answered_in_the_turn() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), blocked: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(Arc::clone(&host)))));
    let parked = parks_on_host_asks(&opener);
    opener.program_turn().dispatch("Opener", None, "SUBMIT", Value::Null).expect("the opener's submit ended");
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(entity["got"]["failed"].is_null() && entity["got"]["answers"][0]["step"].is_object(), "the commit answered: {entity}");
    assert_eq!(*host.ran.lock().unwrap(), vec![("idle".to_string(), "touched".to_string())]);
    assert_eq!(parks_on_host_asks(&opener), parked, "a now-form ask parked the turn");
}
