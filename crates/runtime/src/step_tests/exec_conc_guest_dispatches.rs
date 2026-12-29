//! P-058: a guest's dispatch begun on a thread already inside a run is judged by the guest's own owners. A scheduler
//! thread running its opener's owner's turn steps in none of the guest's kernels, so the dispatch is a message to the guest's
//! mailbox and the opener's turn waits on the reply, compensated; a guest that calls back into its opener runs where it
//! is, counted, since the opener's turn would wait holding what the call back needs.

use orbital_core_runtime::kernel::GuestTicks;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::client::bridge::HostTopology;
use orbital_core_runtime::embed::EmbeddedKernel;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_base::bus_event::{BusEventSource, RowTag};
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::{FrameDelta, LiveBroadcastItem, LiveTarget};
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, isolated_step_start, DispatchName, DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, KernelCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, BlockingHost, CallSite, DispatchError, DispatchOutcomes, IoRequest, Progress};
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
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(program).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let answer: Arc<dyn CompletionAnswerer> = native;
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
    let start: DispatchStart = DispatchStart::new(DispatchName::Event { trait_name: "Sender".into(), event: "SEND_TOUCH".into() }, move |opener_turn| {
        let payload: Value = from_json_value(&json!({ "key": key })).unwrap();
        let inner: DispatchStart = event_start("Sender".into(), None, "SEND_TOUCH".into(), payload, None, None, None);
        // The turn only sends; the guest's reply is waited for off the scheduler thread (G-ORBITAL-CORE-369).
        let _ = tx.send(opener_turn.carrying(guest.program_turn()).send_guest_dispatch(ViewerDispatch::new(None, None, inner), calls_back).ok());
        Ok(Progress::Done(Vec::new()))
    });
    let reply = opener.program_turn().send_program_dispatch(ViewerDispatch::new(None, None, start)).unwrap_or_else(|_| panic!("the opener's dispatch was not sent to its mailbox"));
    bounded("the opener's turn", move || reply.wait().map(|_| ()).map_err(|e| e.to_string())).expect("the opener's turn ended");
    match rx.recv_timeout(BOUND).expect("the opener's turn handed the guest its dispatch") {
        Some(reply) => FromOpener::Sent(bounded("the guest's reply", move || reply.wait().map_err(|e| e.to_string()))),
        None => FromOpener::RunHere,
    }
}

fn steps(outcomes: &DispatchOutcomes) -> Vec<(String, String, String)> {
    outcomes.iter().filter(|(_, r)| r.executed).map(|(t, r)| (t.clone(), r.event.clone().unwrap_or_default(), r.new_state.clone())).collect()
}

fn unserved(keys: &[&str]) -> Vec<Vec<(String, String, String)>> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
    kernel.register_schema(guest_program()).unwrap();
    keys.iter().map(|key| steps(&crate::support::door::run(&kernel.program_turn(), "Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": key })).unwrap()).unwrap())).collect()
}

// P-058: a guest's unkeyed dispatch begun in a turn of its opener's program mailbox, on a scheduler thread that holds
// only the opener's owners. It is the guest's program mailbox's message: its crossing into a keyed row is a call, no
// thread steps the guest's state in place, and two in sequence end as on a kernel with no owners.
#[test]
fn a_guest_dispatch_from_its_openers_owner_turn_is_a_message_to_the_guests_mailbox() {
    let (opener, _opener_sink, _opener_handles) = served(guest_program());
    let (guest, _sink, _handles) = served(guest_program());
    let schedule = Schedule::new();
    schedule.run_free();
    guest.follow_schedule(schedule.clone(), "guest");
    let ran: Vec<Vec<(String, String, String)>> = ["o1", "o1"]
        .iter()
        .map(|key| match touch_from_an_openers_turn(&opener, &guest, key, false) {
            FromOpener::Sent(outcomes) => steps(&outcomes.expect("the guest's dispatch succeeded")),
            FromOpener::RunHere => panic!("a guest's dispatch from its opener's turn was answered back to run in place"),
        })
        .collect();
    let messages = schedule.passed().iter().filter(|point| *point == "guest:message:dispatch").count();
    assert_eq!(messages, 2, "each dispatch ran as a message of the guest's mailbox: {:?}", schedule.passed());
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
        let start: DispatchStart = event_start("Sender".into(), None, "SEND_TOUCH".into(), payload, None, None, None);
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
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.got", ["kernel/step", "@entity.guest", "@payload.request"]]] },
                    { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["kernel/submit", "@entity.guest", [{ "commit": { "trait": "Walker", "from": "idle", "event": "WALK", "payload": {} } }], { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "SUBMIT_LEG", "effects": [["kernel/submit", "@entity.guest", [{ "commit": { "trait": "Walker", "from": "idle", "event": "WALK", "payload": {}, "leg": "@payload.leg" } }], { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "SUBMITTED", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "TELL", "effects": [["program/dispatch", "Sender.SEND_TOUCH", { "key": "k" }, { "guest": "@entity.guest" }, { "emit": { "success": "TOLD", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "TOLD", "effects": [["set", "@entity.told", "@payload.value"]] }] } }] }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
    kernel.register_schema(opener).unwrap();
    if let Some(hosting) = hosting {
        kernel.set_guest_hosting(hosting);
    }
    let opener = kernel;
    let guest = serde_json::to_value(program).unwrap();
    crate::support::door::run(&opener.program_turn(), "Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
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
        std::thread::spawn(move || crate::support::door::run(&program.program_turn(), "Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": "first" })).unwrap()).map(|_| ()).map_err(|e| e.to_string()))
    };
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|point| point.ends_with("unit-begin")) {
            break;
        }
        let next = parked[0].clone();
        let before = schedule.passed().iter().filter(|p| **p == next).count();
        schedule.allow(&next);
        let stuck = std::time::Instant::now() + BOUND;
        while schedule.passed().iter().filter(|p| **p == next).count() <= before {
            assert!(std::time::Instant::now() < stuck, "the allowed point never passed: {next}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let queued_before = guest.queued_program_messages();
    let stepped = {
        let opener = Arc::clone(&opener);
        std::thread::spawn(move || crate::support::door::run(&opener.program_turn(), "Opener", None, "STEP", step_request()).map(|_| ()).map_err(|e| e.to_string()))
    };
    let deadline = std::time::Instant::now() + BOUND;
    while guest.queued_program_messages() <= queued_before {
        assert!(std::time::Instant::now() < deadline, "the step never reached the guest's mailbox");
        std::thread::yield_now();
    }
    let waited = !stepped.is_finished();
    schedule.run_free();
    bounded("the message in hand", move || held.join()).unwrap().expect("the message in hand ended");
    bounded("the step", move || stepped.join()).unwrap().expect("the step ended");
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
        std::thread::spawn(move || crate::support::door::run(&opener.program_turn(), "Opener", None, "STEP", step_request()).map(|_| ()).map_err(|e| e.to_string()))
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
        std::thread::spawn(move || crate::support::door::run(&program.program_turn(), "Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": "first" })).unwrap()).map(|_| ()).map_err(|e| e.to_string()))
    };
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|point| point.ends_with("unit-begin")) {
            break;
        }
        let next = parked[0].clone();
        let before = schedule.passed().iter().filter(|p| **p == next).count();
        schedule.allow(&next);
        let stuck = std::time::Instant::now() + BOUND;
        while schedule.passed().iter().filter(|p| **p == next).count() <= before {
            assert!(std::time::Instant::now() < stuck, "the allowed point never passed: {next}");
            std::thread::yield_now();
        }
    }
    let queued_before = guest.queued_program_messages();
    let steps: Vec<_> = (0..2)
        .map(|_| {
            let opener = Arc::clone(&opener);
            std::thread::spawn(move || crate::support::door::run(&opener.program_turn(), "Opener", None, "STEP", step_request()).map(|_| ()).map_err(|e| e.to_string()))
        })
        .collect();
    let deadline = std::time::Instant::now() + BOUND;
    while guest.queued_program_messages() < queued_before + 1 {
        assert!(std::time::Instant::now() < deadline, "no step reached the guest's mailbox");
        std::thread::yield_now();
    }
    let overlapped = steps.iter().any(std::thread::JoinHandle::is_finished);
    schedule.run_free();
    bounded("the message in hand", move || held.join()).unwrap().expect("the message in hand ended");
    for step in steps {
        bounded("the step", move || step.join()).unwrap().expect("the step ended");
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
fn no_leg() -> orbital_core_runtime::effects::executor::SubstrateFailure {
    orbital_core_runtime::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg")
}

struct SteppingHost {
    kernel: Arc<RuntimeKernel>,
    ran: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// Whether the leg scope of `L1` is open.
    in_scope: std::sync::atomic::AtomicBool,
    /// The leg each posted step named, and whether it was posted inside that leg's scope.
    posted: std::sync::Mutex<Vec<(Option<String>, bool)>>,
}

impl GuestHost for SteppingHost {
    fn kernel(&self) -> Arc<RuntimeKernel> {
        Arc::clone(&self.kernel)
    }
    fn environment_of(&self, _: &str) -> Option<String> {
        None
    }
    fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn deferred_denials(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
        self.kernel.reregister_schema(schema).map_err(|e| e.to_string())
    }
    fn mount_later(&self, _: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
        done(Ok(Default::default()))
    }
    fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
        (ask.done)(Ok(Default::default()))
    }
    fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Ok(Value::Null))
    }
    fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
        done(Err("this guest's host opens no .lolo leg".to_string()))
    }
    fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
    fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
        let orbital_core_runtime::kernel::guest_hosting::GuestStepLater { trait_name, row, event, payload, tick, leg, frame, done, .. } = ask;
        self.posted.lock().unwrap().push((leg.map(str::to_string), self.in_scope.load(std::sync::atomic::Ordering::SeqCst)));
        let (trait_name, row, event, tick) = (trait_name.to_string(), row.map(str::to_string), event.to_string(), tick.map(str::to_string));
        let start: DispatchStart = isolated_step_start(trait_name, row, event, payload, tick, frame);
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
    fn in_leg(&self, leg: &str, run: Box<dyn FnOnce() -> Result<(), String> + '_>) -> Result<(), String> {
        if leg != "L1" {
            return Err(format!("no open leg {leg}"));
        }
        self.in_scope.store(true, std::sync::atomic::Ordering::SeqCst);
        let ran = run();
        self.in_scope.store(false, std::sync::atomic::Ordering::SeqCst);
        ran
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
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), in_scope: Default::default(), posted: Default::default() });
    let (opener, guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(Arc::clone(&host)))));
    let held_state = |guest: &RuntimeKernel| guest.program_turn().snapshot_trait("Walker", None).state;
    let before = held_state(&guest);
    let schedule = Schedule::new();
    guest.follow_schedule(schedule.clone(), "guest");
    let held = {
        let program = Arc::clone(&guest);
        std::thread::spawn(move || crate::support::door::run(&program.program_turn(), "Holder", None, "HOLD", Value::Null).map(|_| ()).map_err(|e| e.to_string()))
    };
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|point| point.ends_with("unit-begin")) {
            break;
        }
        let next = parked[0].clone();
        let passed = schedule.passed().iter().filter(|p| **p == next).count();
        schedule.allow(&next);
        let stuck = std::time::Instant::now() + BOUND;
        while schedule.passed().iter().filter(|p| **p == next).count() <= passed {
            assert!(std::time::Instant::now() < stuck, "the allowed point never passed: {next}");
            std::thread::yield_now();
        }
    }
    let queued_before = guest.queued_program_messages();
    let step_from = |from: &str| {
        let opener = Arc::clone(&opener);
        let request = from_json_value(&json!({ "request": { "trait": "Walker", "from": from, "event": "WALK", "entity": {} } })).unwrap();
        std::thread::spawn(move || crate::support::door::run(&opener.program_turn(), "Opener", None, "STEP", request).map(|_| ()).map_err(|e| e.to_string()))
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
    bounded("the message in hand", move || held.join()).unwrap().expect("the message in hand ended");
    bounded("the first step", move || first.join()).unwrap().expect("the first step ended");
    bounded("the second step", move || second.join()).unwrap().expect("the second step ended");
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
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), in_scope: Default::default(), posted: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(host))));
    let _ = opener.start_owners();
    let before = blocked_in_place(&opener);
    let parked = parks_on_host_asks(&opener);
    let asking = Arc::clone(&opener);
    bounded("TELL", move || crate::support::door::run(&asking.program_turn(), "Opener", None, "TELL", Value::Null).map(|_| ()).map_err(|e| e.to_string())).expect("the opener's dispatch into its guest ended");
    assert!(parks_on_host_asks(&opener) > parked, "the opener's turn did not park on the guest dispatch");
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(!entity["told"].is_null(), "the guest's answer never reached the opener: {entity}");
    assert_eq!(blocked_in_place(&opener), before, "a scheduler thread waited in place on the guest's reply");
}

// G-ORBITAL-CORE-366: an opener's `kernel/step` of its hosted guest, from a turn that parks, hands the step to the host's
// later form, and the step still answers.
#[test]
fn g_orbital_core_366_a_hosted_guests_step_from_a_parking_turn_answers_later_and_no_thread_waits_on_it() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), in_scope: Default::default(), posted: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(Arc::clone(&host)))));
    let _ = opener.start_owners();
    let request = from_json_value(&json!({ "request": { "trait": "Walker", "from": "idle", "event": "WALK", "entity": {} } })).unwrap();
    let parked = parks_on_host_asks(&opener);
    let asking = Arc::clone(&opener);
    bounded("STEP", move || crate::support::door::run(&asking.program_turn(), "Opener", None, "STEP", request).map(|_| ()).map_err(|e| e.to_string())).expect("the opener's step of its guest ended");
    assert!(parks_on_host_asks(&opener) > parked, "the opener's turn did not park on the step");
    assert_eq!(fired(&opener), serde_json::json!(true), "the step answered");
}

/// A split guest's host whose events requests and dispatches answer only when the test lets them.
struct LaterHost {
    kernel: Arc<RuntimeKernel>,
    held: std::sync::Mutex<Option<orbital_core_runtime::kernel::guest_hosting::GuestLegDone>>,
    dispatched: std::sync::Mutex<Option<orbital_core_runtime::kernel::guest_hosting::DispatchDone>>,
    passes: std::sync::atomic::AtomicUsize,
    items: std::sync::Mutex<Vec<Option<LiveBroadcastItem>>>,
}

impl GuestHost for LaterHost {
    fn kernel(&self) -> Arc<RuntimeKernel> {
        Arc::clone(&self.kernel)
    }
    fn environment_of(&self, _: &str) -> Option<String> {
        None
    }
    fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn deferred_denials(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
        self.kernel.reregister_schema(schema).map_err(|e| e.to_string())
    }
    fn mount_later(&self, _: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
        done(Ok(Default::default()))
    }
    fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
        *self.dispatched.lock().unwrap() = Some(ask.done);
    }
    fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        *self.held.lock().unwrap() = Some(done);
    }
    fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
        done(Err("this guest's host opens no .lolo leg".to_string()))
    }
    fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
        (ask.done)(Err("this guest's host runs no single step".to_string()))
    }
    fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
        self.passes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Default::default())
    }
    fn take_host_dispatches(&self) -> Vec<Option<LiveBroadcastItem>> {
        std::mem::take(&mut *self.items.lock().unwrap())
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
    let host = Arc::new(LaterHost { kernel, held: Default::default(), dispatched: Default::default(), passes: Default::default(), items: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "LEG", "effects": [["program/dispatch", "Back.Walker.WALK", {}, { "guest": "@entity.guest", "orbital": "Back" }, { "emit": { "success": "LANDED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "LANDED", "effects": [["set", "@entity.leg", "@payload.value"]] }] } }] }]
    }))
    .unwrap();
    let (opener_kernel, _opener_sink, _opener_handles) = served(opener);
    opener_kernel.set_guest_hosting(Arc::new(LaterHosting(Arc::clone(&host))));
    let guest = serde_json::to_value(walking_program()).unwrap();
    crate::support::door::run(&opener_kernel.program_turn(), "Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    let entity = |kernel: &RuntimeKernel| serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(entity(&opener_kernel)["guest"].is_string(), "the split guest opened: {}", entity(&opener_kernel));
    let parked = parks_on_host_asks(&opener_kernel);
    let asking = {
        let opener = Arc::clone(&opener_kernel);
        std::thread::spawn(move || {
            let start: DispatchStart = event_start("Opener".into(), None, "LEG".into(), Value::Null, None, None, None);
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
    bounded("the answered leg", move || asking.join()).unwrap().expect("the opener's dispatch ended");
    assert_eq!(entity(&opener_kernel)["leg"]["answered"], "later", "the turn resumed with the guest's answer: {}", entity(&opener_kernel));
    assert!(parks_on_host_asks(&opener_kernel) > parked, "the opener's turn parked on the leg as a host ask");
}

// P-097 (EXEC-CONC-9a): an opener's dispatch into its hosted guest ends when the host's later dispatch answers, not before.
#[test]
fn a_hosted_guests_dispatch_answers_when_its_host_lands_it() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(LaterHost { kernel, held: Default::default(), dispatched: Default::default(), passes: Default::default(), items: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(LaterHosting(Arc::clone(&host)))));
    let _ = opener.start_owners();
    let (tx, rx) = std::sync::mpsc::channel();
    let asking = Arc::clone(&opener);
    std::thread::spawn(move || {
        let _ = tx.send(crate::support::door::run(&asking.program_turn(), "Opener", None, "TELL", Value::Null).map(|_| ()).map_err(|e| e.to_string()));
    });
    let deadline = std::time::Instant::now() + BOUND;
    let done = loop {
        if let Some(done) = host.dispatched.lock().unwrap().take() {
            break done;
        }
        assert!(std::time::Instant::now() < deadline, "the dispatch never reached the guest's host");
        std::thread::yield_now();
    };
    assert!(rx.try_recv().is_err(), "the opener's dispatch ended before the guest answered");
    done(Ok(Default::default()));
    rx.recv_timeout(BOUND).expect("the parked turn resumed").expect("the opener's dispatch ended");
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(!entity["told"].is_null(), "the guest's answer never reached the opener: {entity}");
}

/// A guest host whose mount lands only when the test lets it.
struct MountLaterHost {
    kernel: Arc<RuntimeKernel>,
    held: std::sync::Mutex<Option<orbital_core_runtime::kernel::guest_hosting::MountDone>>,
}

impl GuestHost for MountLaterHost {
    fn kernel(&self) -> Arc<RuntimeKernel> {
        Arc::clone(&self.kernel)
    }
    fn environment_of(&self, _: &str) -> Option<String> {
        None
    }
    fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn deferred_denials(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
        self.kernel.reregister_schema(schema).map_err(|e| e.to_string())
    }
    fn mount_later(&self, _: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
        *self.held.lock().unwrap() = Some(done);
    }
    fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
        (ask.done)(Ok(Default::default()))
    }
    fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Ok(Value::Null))
    }
    fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
        done(Err("this guest's host opens no .lolo leg".to_string()))
    }
    fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
        (ask.done)(Err("this guest's host runs no single step".to_string()))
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
    let host = Arc::new(MountLaterHost { kernel, held: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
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
            let start: DispatchStart = event_start("Opener".into(), None, "OPEN".into(), payload, None, None, None);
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
    bounded("the mounted open", move || asking.join()).unwrap().expect("the opener's dispatch ended");
    assert!(entity(&opener_kernel)["guest"].is_string(), "the open answered once its mount landed: {}", entity(&opener_kernel));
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
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "TELL", "effects": [["program/dispatch", "Back.Walker.WALK", {}, { "guest": "@entity.guest" }, { "emit": { "success": "TOLD", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "TOLD", "effects": [["set", "@entity.told", true]] }] } }] }]
    }))
    .unwrap();
    let (opener, _sink, _handles) = served(opener);
    let guest = serde_json::to_value(walking_program()).unwrap();
    crate::support::door::run(&opener.program_turn(), "Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    let entity = |kernel: &RuntimeKernel| serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    let handle = entity(&opener)["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {}", entity(&opener))).to_string();
    let parked = parks_on_host_asks(&opener);
    let told = {
        let opener = Arc::clone(&opener);
        std::thread::spawn(move || {
            let start: DispatchStart = event_start("Opener".into(), None, "TELL".into(), Value::Null, None, None, None);
            opener.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), orbital_core_runtime::kernel::viewer_dispatch::PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string())
        })
    };
    let deadline = std::time::Instant::now() + BOUND;
    while !told.is_finished() {
        assert!(std::time::Instant::now() < deadline, "the opener's dispatch into its guest never ended");
        std::thread::sleep(Duration::from_millis(2));
    }
    told.join().unwrap().expect("the opener's dispatch ended");
    assert!(parks_on_host_asks(&opener) > parked, "the opener's turn did not park on a message to the guest");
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
    let host = Arc::new(MountLaterHost { kernel, held: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }] } }] }]
    }))
    .unwrap();
    let opener_kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
    opener_kernel.register_schema(opener).unwrap();
    opener_kernel.set_guest_hosting(Arc::new(MountLaterHosting(Arc::clone(&host))));
    let payload: Value = from_json_value(&json!({ "program": serde_json::to_value(walking_program()).unwrap() })).unwrap();
    let asking = {
        let opener = Arc::clone(&opener_kernel);
        std::thread::spawn(move || crate::support::door::run(&opener.program_turn(), "Opener", None, "OPEN", payload).map(|_| ()).map_err(|e| e.to_string()))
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

// Control: a commit into a hosted guest is the guest's message, so the opener's turn parks on it (EXEC-CONC-9a); the
// dispatch that asked still answers with the step's outcome.
#[test]
fn control_a_now_form_guest_work_is_answered_in_the_turn() {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), in_scope: Default::default(), posted: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(Arc::clone(&host)))));
    let parked = parks_on_host_asks(&opener);
    let asking = Arc::clone(&opener);
    bounded("SUBMIT", move || crate::support::door::run(&asking.program_turn(), "Opener", None, "SUBMIT", Value::Null).map(|_| ()).map_err(|e| e.to_string())).expect("the opener's submit ended");
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(entity["got"]["failed"].is_null() && entity["got"]["answers"][0]["step"].is_object(), "the commit answered: {entity}");
    assert_eq!(*host.ran.lock().unwrap(), vec![("idle".to_string(), "touched".to_string())]);
    assert!(parks_on_host_asks(&opener) > parked, "the commit waited on the guest in place");
}

/// An opener whose `SUBMIT_LEG` of `leg` into its hosted guest has ended.
fn submitted_into_leg(leg: &str) -> (Arc<RuntimeKernel>, Arc<SteppingHost>, u64) {
    let (kernel, _sink, _handles) = served(walking_program());
    let host = Arc::new(SteppingHost { kernel, ran: Default::default(), in_scope: Default::default(), posted: Default::default() });
    let (opener, _guest) = stepping_opener_of(walking_program(), Some(Arc::new(SteppingHosting(Arc::clone(&host)))));
    let parked = parks_on_host_asks(&opener);
    let asking = Arc::clone(&opener);
    let payload: Value = from_json_value(&json!({ "leg": leg })).unwrap();
    bounded("SUBMIT_LEG", move || asking.program_turn().dispatch("Opener", None, "SUBMIT_LEG", payload).map(|_| ()).map_err(|e| e.to_string())).expect("the opener's submit ended");
    (opener, host, parked)
}

// EXEC-CONC-9a: a leg's commit into a hosted guest is posted inside the leg's scope and the opener's turn parks on it.
#[test]
fn a_leg_commit_into_a_hosted_guest_parks_and_lands_in_its_leg() {
    let (opener, host, parked) = submitted_into_leg("L1");
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert!(entity["got"]["failed"].is_null() && entity["got"]["answers"][0]["step"].is_object(), "the commit answered: {entity}");
    assert_eq!(*host.posted.lock().unwrap(), vec![(Some("L1".to_string()), true)]);
    assert!(parks_on_host_asks(&opener) > parked, "the commit waited on the guest in place");
}

#[test]
fn control_a_commit_into_an_unopened_leg_answers_the_failure_and_posts_nothing() {
    let (opener, host, _) = submitted_into_leg("L2");
    let entity = serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap();
    assert_eq!(entity["got"]["failed"].as_f64(), Some(0.0), "the refused leg is the command's failure: {entity}");
    assert!(host.posted.lock().unwrap().is_empty() && host.ran.lock().unwrap().is_empty(), "a step ran outside its leg");
}

// P-097 B-iii/B-iv (EXEC-CONC-7, -9a): a guest with no host of its own is served by its opener's scheduler. Its work is
// an ask the opener's turn parks on; nothing waits in place and it has no queue of its own.

/// `result` of `run`, made on a thread of its own: a deadlock fails the test instead of hanging it.
fn bounded<T: Send + 'static>(what: &str, run: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run());
    });
    rx.recv_timeout(BOUND).unwrap_or_else(|why| panic!("{what} did not end: {why}"))
}

/// [`walking_program`] with a routed page `/home` and a frame-ticked `Ticker` on the boot page.
fn acting_program() -> serde_json::Value {
    let mut program = serde_json::to_value(walking_program()).unwrap();
    let orbital = &mut program["orbitals"][0];
    orbital["entity"]["fields"].as_array_mut().unwrap().push(json!({ "name": "n", "type": "number", "default": 0 }));
    let traits = orbital["traits"].as_array_mut().unwrap();
    traits.push(json!({ "name": "Ticker", "linkedEntity": "Job",
        "ticks": [{ "name": "bump", "interval": "frame", "background": true, "effects": [["set", "@entity.n", ["+", "@entity.n", 1]]] }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }));
    traits.push(json!({ "name": "Shown", "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }));
    let pages = orbital["pages"].as_array_mut().unwrap();
    pages[0]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Ticker" }));
    pages.push(json!({ "name": "Home", "path": "/home", "traits": [{ "ref": "Shown" }] }));
    program
}

/// An opener that opens, tells, ticks, steps, ends a session of and reads the queues of the guest it keeps.
fn acting_opener() -> OrbitalSchema {
    let routes = |success: &str| json!({ "emit": { "success": success, "failure": "REFUSED" } });
    let on = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }], "sched": [{ "target": "introspect", "kinds": ["read"] }] },
        "orbitals": [{ "name": "Main",
            "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    on("OPEN", json!([["program/open", "@payload.program", { "integrations": "live" },routes("OPENED")]])),
                    on("OPENED", json!([["set", "@entity.guest", "@payload.value.guest"]])),
                    on("REFUSED", json!([["set", "@entity.refused", "@payload"]])),
                    on("TELL", json!([["program/dispatch", "Back.Walker.WALK", {}, { "guest": "@entity.guest" }, routes("TOLD")]])),
                    on("TOLD", json!([["set", "@entity.told", true]])),
                    on("TICK", json!([["program/tick", { "guest": "@entity.guest", "emit": { "success": "TICKED", "failure": "REFUSED" } }]])),
                    on("TICKED", json!([["set", "@entity.ran", "@payload.value.ran"]])),
                    on("STEP", json!([["set", "@entity.got", ["kernel/step", "@entity.guest", "@payload.request"]]])),
                    on("MOUNT", json!([["program/dispatch", "", {}, { "guest": "@entity.guest", "session": "s1", "request": true, "mount": [], "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
                    on("MOUNT_HOME", json!([["program/dispatch", "", {}, { "guest": "@entity.guest", "session": "s1", "request": true, "mount": [], "route": "/home", "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
                    on("MOUNT_VAULT", json!([["program/dispatch", "", {}, { "guest": "@entity.guest", "session": "s1", "request": true, "mount": [{ "trait": "Vault", "event": "INIT" }], "route": "/vault", "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
                    on("MOUNT_NUMBERED", json!([["program/dispatch", "", {}, { "guest": "@entity.guest", "session": "s1", "request": true, "mount": [], "order": { "by": "k", "number": 1, "floor": 1 }, "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
                    on("END", json!([["program/dispatch", "", {}, { "guest": "@entity.guest", "session": "s1", "end": true, "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
                    on("DONE", json!([["set", "@entity.done", true]])),
                    on("QUEUES", json!([["set", "@entity.own", ["sched/queues"]], ["set", "@entity.theirs", ["sched/queues", { "guest": "@entity.guest" }]]])),
                    on("OPEN_CLIENT", json!([["program/open", "@payload.program", { "role": "client", "mount": false, "clientId": "client" }, routes("OPENED")]])),
                    on("TELL_CLIENT", json!([["program/dispatch", "Walker.WALK", {}, { "guest": "@entity.guest", "emit": { "success": "CLIENT_TOLD", "failure": "REFUSED" } }]])),
                    on("CLIENT_TOLD", json!([["set", "@entity.answer", "@payload.value"]])),
                    on("NOOP", json!([]))
                ] } }] }]
    }))
    .unwrap()
}

/// [`acting_opener`] on a kernel with no scheduler thread.
fn calling_opener() -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
    kernel.register_schema(acting_opener()).unwrap();
    kernel
}

fn opener_entity(opener: &RuntimeKernel) -> serde_json::Value {
    serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).unwrap()
}

fn open_payload() -> Value {
    from_json_value(&json!({ "program": acting_program() })).unwrap()
}

fn walker_request() -> Value {
    from_json_value(&json!({ "request": { "trait": "Walker", "from": "idle", "event": "WALK", "entity": {} } })).unwrap()
}

/// `opener`'s `event`, dispatched on a thread of its own.
fn act(opener: &Arc<RuntimeKernel>, event: &'static str, payload: Value) {
    let entity = answered(opener, event, payload);
    assert!(entity["refused"].is_null(), "{event}: {entity}");
}

/// [`act`], answering the opener's entity whether or not the ask was refused.
fn answered(opener: &Arc<RuntimeKernel>, event: &'static str, payload: Value) -> serde_json::Value {
    let kernel = Arc::clone(opener);
    bounded(event, move || crate::support::door::run(&kernel.program_turn(), "Opener", None, event, payload).map(|_| ()).map_err(|e| e.to_string()))
        .unwrap_or_else(|why| panic!("{event}: {why}"));
    opener_entity(opener)
}

fn opened_guest(opener: &Arc<RuntimeKernel>) -> Arc<RuntimeKernel> {
    act(opener, "OPEN", open_payload());
    let entity = opener_entity(opener);
    let handle = entity["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {entity}")).to_string();
    opener.guest_kernel(&handle).expect("the guest is open")
}

fn walker_state(guest: &RuntimeKernel) -> String {
    guest.program_turn().snapshot_trait("Walker", None).state.to_string()
}

#[test]
fn a_host_less_guest_open_parks_its_openers_turn() {
    let opener = calling_opener();
    let parked = parks_on_host_asks(&opener);
    act(&opener, "OPEN", open_payload());
    let entity = opener_entity(&opener);
    assert!(entity["guest"].is_string(), "the guest opened: {entity}");
    assert_eq!(parks_on_host_asks(&opener), parked + 1, "the open did not park its opener's turn");
}

#[test]
fn a_host_less_guest_dispatch_parks_its_openers_turn() {
    let opener = calling_opener();
    let guest = opened_guest(&opener);
    let parked = parks_on_host_asks(&opener);
    act(&opener, "TELL", Value::Null);
    assert_eq!(opener_entity(&opener)["told"], true, "{}", opener_entity(&opener));
    assert_eq!(walker_state(&guest), "touched");
    assert_eq!(parks_on_host_asks(&opener), parked + 1, "the dispatch did not park its opener's turn");
}

#[test]
fn a_host_less_guest_tick_parks_its_openers_turn() {
    let opener = calling_opener();
    let _guest = opened_guest(&opener);
    let mut ran = Vec::new();
    for _ in 0..2 {
        let parked = parks_on_host_asks(&opener);
        act(&opener, "TICK", Value::Null);
        assert_eq!(parks_on_host_asks(&opener), parked + 1, "the tick did not park its opener's turn");
        ran.push(opener_entity(&opener)["ran"].clone());
    }
    assert!(ran.iter().any(|ran| ran == &json!([{ "trait": "Ticker", "tick": "bump", "rows": [""] }])), "no pass ran the due tick: {ran:?}");
}

#[test]
fn no_in_kernel_wait_blocks_a_scheduler_thread_for_a_host_less_guest() {
    let (opener, _sink, _handles) = served(acting_opener());
    let before = blocked_in_place(&opener);
    let parked = parks_on_host_asks(&opener);
    for (event, payload) in [("OPEN", open_payload()), ("TELL", Value::Null), ("TICK", Value::Null), ("STEP", walker_request())] {
        let kernel = Arc::clone(&opener);
        bounded(event, move || {
            let start: DispatchStart = event_start("Opener".into(), None, event.into(), payload, None, None, None);
            kernel.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string())
        })
        .unwrap_or_else(|why| panic!("{event}: {why}"));
        let entity = opener_entity(&opener);
        assert!(entity["refused"].is_null(), "{event}: {entity}");
    }
    let entity = opener_entity(&opener);
    assert!(entity["told"] == true && entity["ran"].is_array() && entity["got"]["fired"] == true, "an ask went unanswered: {entity}");
    assert_eq!(blocked_in_place(&opener), before, "a scheduler thread waited in place on the guest");
    assert!(parks_on_host_asks(&opener) >= parked + 4, "a turn asking guest work did not park");
}

#[test]
fn a_zero_thread_opener_serves_its_guest_on_the_one_queue() {
    let opener = calling_opener();
    let asking = Arc::clone(&opener);
    bounded("OPEN, TELL, TICK, STEP from one thread", move || {
        for (event, payload) in [("OPEN", open_payload()), ("TELL", Value::Null), ("TICK", Value::Null), ("STEP", walker_request())] {
            crate::support::door::run(&asking.program_turn(), "Opener", None, event, payload).unwrap_or_else(|why| panic!("{event}: {why}"));
        }
    });
    let entity = opener_entity(&opener);
    assert!(entity["refused"].is_null(), "{entity}");
    assert!(entity["told"] == true && entity["ran"].is_array() && entity["got"]["fired"] == true, "an ask went unanswered: {entity}");
}

// The guest's message is only sent, and only the opener is drained: it runs because both are on the one queue.
#[test]
fn a_guests_turns_run_on_its_openers_queue() {
    let opener = calling_opener();
    let guest = opened_guest(&opener);
    let landed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let start: DispatchStart = event_start("Walker".into(), None, "WALK".into(), Value::Null, None, None, None);
    let flag = Arc::clone(&landed);
    guest
        .host_turn(None)
        .post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program)
        .when_ready(move |_| flag.store(true, std::sync::atomic::Ordering::SeqCst));
    assert!(!landed.load(std::sync::atomic::Ordering::SeqCst), "control: a send only enqueues");
    act(&opener, "NOOP", Value::Null);
    assert!(landed.load(std::sync::atomic::Ordering::SeqCst), "the opener's drain did not run the guest's message");
}

#[test]
fn a_route_only_leg_into_a_guest_records_its_mount() {
    let opener = calling_opener();
    let guest = opened_guest(&opener);
    guest.view_program_page(Default::default());
    assert!(!guest.trait_mounted("Shown"), "only the leg's session may hold the page");
    act(&opener, "MOUNT_HOME", Value::Null);
    assert_eq!(opener_entity(&opener)["done"], true, "{}", opener_entity(&opener));
    assert!(guest.trait_mounted("Shown"), "the routed page's traits are mounted for the session");
}

/// Whether a mount of `/vault`, a page only a signed-in viewer may open, was refused and recorded in the guest, for its
/// session `s1` signed in or not.
fn vault_mounted_by(signed_in: bool) -> (bool, bool) {
    let mut program = acting_program();
    let orbital = &mut program["orbitals"][0];
    orbital["traits"].as_array_mut().unwrap().push(json!({ "name": "Vault", "linkedEntity": "Job",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }));
    orbital["pages"].as_array_mut().unwrap().push(json!({ "name": "Vaults", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "Vault" }] }));
    let opener = calling_opener();
    act(&opener, "OPEN", from_json_value(&json!({ "program": program })).unwrap());
    let handle = opener_entity(&opener)["guest"].as_str().expect("the guest opened").to_string();
    let guest = opener.guest_kernel(&handle).expect("the guest is open");
    guest.view_program_page(Default::default());
    act(&opener, "MOUNT", Value::Null);
    if signed_in {
        guest.host_turn(Some("s1")).bind_test_identity(from_json_value(&json!({ "id": "ana" })).unwrap());
    }
    let entity = answered(&opener, "MOUNT_VAULT", Value::Null);
    (!entity["refused"].is_null(), guest.trait_mounted("Vault"))
}

#[test]
fn a_guest_mount_of_a_page_its_viewer_may_not_open_is_refused_and_records_nothing() {
    assert_eq!(vault_mounted_by(false), (true, false));
}

#[test]
fn control_a_signed_in_viewers_guest_mount_records_its_page() {
    assert_eq!(vault_mounted_by(true), (false, true));
}

#[test]
fn a_dispatch_naming_a_guest_session_refuses_an_order() {
    let opener = calling_opener();
    opened_guest(&opener);
    let entity = answered(&opener, "MOUNT_NUMBERED", Value::Null);
    assert!(entity["refused"].to_string().contains("`order`"), "{entity}");
}

#[test]
fn control_a_mount_leg_naming_no_route_records_no_page() {
    let opener = calling_opener();
    let guest = opened_guest(&opener);
    guest.view_program_page(Default::default());
    act(&opener, "MOUNT", Value::Null);
    assert_eq!(opener_entity(&opener)["done"], true, "{}", opener_entity(&opener));
    assert!(!guest.trait_mounted("Shown"), "no route, so no routed page is mounted");
}

/// The processes `rows` (a `sched/queues` answer) lists on the calling-thread queue.
fn here_processes(rows: &serde_json::Value) -> Vec<String> {
    rows.as_array()
        .into_iter()
        .flatten()
        .filter(|queue| queue["queue"] == "here")
        .flat_map(|queue| queue["entries"].as_array().cloned().unwrap_or_default())
        .map(|entry| entry["process"].as_str().unwrap_or_else(|| panic!("an entry names its process: {entry}")).to_string())
        .collect()
}

// The queues are read while a message of a guest session and one of an opener session are both waiting.
#[test]
fn a_guests_sched_queues_never_lists_its_openers_processes() {
    let opener = calling_opener();
    let guest = opened_guest(&opener);
    let (asking, asked) = (Arc::clone(&opener), Arc::clone(&guest));
    bounded("QUEUES", move || {
        let read: DispatchStart = event_start("Opener".into(), None, "QUEUES".into(), Value::Null, None, None, None);
        let reading = asking.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, read), PostTo::Program);
        let walk: DispatchStart = event_start("Walker".into(), None, "WALK".into(), Value::Null, None, None, None);
        let _guests = asked.host_turn(Some("guest-viewer")).post_dispatch(ViewerDispatch::new(Some("guest-viewer".to_string()), None, walk), PostTo::Viewer);
        let noop: DispatchStart = event_start("Opener".into(), None, "NOOP".into(), Value::Null, None, None, None);
        let _openers = asking.host_turn(Some("opener-viewer")).post_dispatch(ViewerDispatch::new(Some("opener-viewer".to_string()), None, noop), PostTo::Viewer);
        reading.wait().map(|_| ()).map_err(|e| e.to_string())
    })
    .expect("the queues were read");
    let entity = opener_entity(&opener);
    let (own, theirs) = (here_processes(&entity["own"]), here_processes(&entity["theirs"]));
    // `Walker` is a boot trait, so its owner, the guest's program, holds the viewer's message.
    assert_eq!(theirs, ["program"], "the guest's queues list its own waiting message and nothing of its opener: {entity}");
    assert_eq!(own, ["session-trait:Opener@opener-viewer"], "control: the opener's queues list its own waiting message and nothing of its guest: {entity}");
}

#[test]
fn a_guest_session_end_from_a_dispatch_parks_and_answers() {
    let opener = calling_opener();
    let _guest = opened_guest(&opener);
    act(&opener, "MOUNT", Value::Null);
    let parked = parks_on_host_asks(&opener);
    act(&opener, "END", Value::Null);
    assert_eq!(opener_entity(&opener)["done"], true, "{}", opener_entity(&opener));
    assert!(parks_on_host_asks(&opener) > parked, "the session's end did not park its opener's turn");
}

#[test]
fn a_later_guest_work_met_by_a_blocking_driver_is_answered_without_a_channel() {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let opener = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
    opener.register_schema(acting_opener()).unwrap();
    let guest = opened_guest(&opener);
    let kernel = Arc::clone(&opener);
    bounded("TELL under drive_blocking", move || {
        let answer = |request: &IoRequest| BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(request);
        let started = kernel.program_turn().start_dispatch("Opener", None, "TELL", Value::Null, None, None).map_err(|e| e.to_string())?;
        drive_blocking(&kernel, started, &answer).map(|_| ()).map_err(|e| e.to_string())
    })
    .expect("the dispatch ended");
    assert_eq!(opener_entity(&opener)["told"], true, "{}", opener_entity(&opener));
    assert_eq!(walker_state(&guest), "touched");
}

#[test]
fn a_flight_host_is_never_handed_later_guest_work() {
    let entity = bounded("OPEN and TELL on an embedded server", move || {
        // The kernel answers the opener's own rows, so every ask the host is handed is a failure.
        let rows = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let server = EmbeddedServer::with_source(acting_opener(), rows, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
        // A named session: a request naming none keeps nothing for the next one.
        crate::support::mount_session(&server, "Main", "tab");
        for (event, payload) in [("OPEN", open_payload()), ("TELL", Value::Null)] {
            let request = EventRequest { event: event.to_string(), target_trait: Some("Opener".to_string()), payload: Some(payload), client_id: Some("tab".to_string()), ..Default::default() };
            match server.start("Main", request).unwrap_or_else(|why| panic!("{event}: {why:?}")) {
                ServerProgress::Done(_) => {}
                ServerProgress::Await { requests, .. } => panic!("{event} handed its host asks: {requests:?}"),
                ServerProgress::Queued { ticket } => panic!("{event} queued behind nothing (ticket {ticket})"),
            }
        }
        serde_json::to_value(&server.kernel().host_turn(Some("tab")).snapshot_trait("Opener", None).entity).unwrap()
    });
    assert!(entity["guest"].is_string() && entity["told"] == true, "{entity}");
}

fn client_open_payload() -> Value {
    from_json_value(&json!({ "program": walking_program() })).unwrap()
}

#[test]
fn a_client_role_guest_open_parks_its_openers_turn() {
    let opener = calling_opener();
    let parked = parks_on_host_asks(&opener);
    act(&opener, "OPEN_CLIENT", client_open_payload());
    let entity = opener_entity(&opener);
    assert!(entity["guest"].is_string(), "the guest opened: {entity}");
    assert_eq!(parks_on_host_asks(&opener), parked + 1, "the open did not park its opener's turn");
}

#[test]
fn a_client_role_guest_dispatch_parks_its_openers_turn() {
    let opener = calling_opener();
    act(&opener, "OPEN_CLIENT", client_open_payload());
    let parked = parks_on_host_asks(&opener);
    act(&opener, "TELL_CLIENT", Value::Null);
    let entity = opener_entity(&opener);
    assert!(entity["answer"]["states"]["Walker"].is_string(), "{entity}");
    assert_eq!(parks_on_host_asks(&opener), parked + 1, "the dispatch did not park its opener's turn");
}

#[test]
fn control_a_client_role_guest_dispatch_answers_as_the_in_place_form_does() {
    let opener = calling_opener();
    act(&opener, "OPEN_CLIENT", client_open_payload());
    act(&opener, "TELL_CLIENT", Value::Null);
    let answer = opener_entity(&opener)["answer"].clone();
    let (legs, walker) = bounded("the in-place dispatch", || {
        let embedded = EmbeddedKernel::new(walking_program(), "client", crate::support::SCHEDULER).unwrap();
        let wire = embedded.dispatch("Walker", None, "WALK", Value::Null).unwrap();
        let legs = HostTopology::CarriesCircuitState.dispatch_legs(&wire).legs.len();
        (legs, embedded.get_state("Walker", None))
    });
    assert_eq!(answer["states"]["Walker"], walker.as_str(), "{answer}");
    assert_eq!(answer["legs"].as_array().map(Vec::len), Some(legs), "{answer}");
}

/// The mailbox of `session` (the program when none) of `guest`, held by a message that ends once the sender is used.
fn hold_mailbox(guest: &RuntimeKernel, session: Option<&str>) -> std::sync::mpsc::Sender<()> {
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    guest.post_host_run(session, false, Box::new(move |_| {
        let _ = entered_tx.send(());
        let _ = released.recv_timeout(BOUND);
    }));
    entered.recv_timeout(Duration::from_secs(5)).expect("the holding message never ran");
    release
}

/// `opener`'s `event`, sent from a thread of its own; the receiver hears how it ended.
fn sent(opener: &Arc<RuntimeKernel>, event: &'static str) -> std::sync::mpsc::Receiver<Result<(), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let opener = Arc::clone(opener);
    std::thread::spawn(move || {
        let start: DispatchStart = event_start("Opener".into(), None, event.into(), Value::Null, None, None, None);
        let _ = tx.send(opener.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string()));
    });
    rx
}

/// How long a step that must be waiting is given to end anyway.
const STILL: Duration = Duration::from_millis(500);

// P-097 (EXEC-CONC-0, -9a): a guest dispatch's admission is a message of the viewer session's own process.
#[test]
fn a_guest_dispatch_admits_its_viewers_session_in_that_sessions_turn() {
    for (held, waits) in [("s1", true), ("s2", false)] {
        let (opener, _sink, _handles) = served(acting_opener());
        let guest = opened_guest(&opener);
        let release = hold_mailbox(&guest, Some(held));
        let mounted = sent(&opener, "MOUNT");
        let early = mounted.recv_timeout(if waits { STILL } else { Duration::from_secs(5) });
        assert_eq!(early.is_err(), waits, "holding {held}: {early:?}");
        let _ = release.send(());
        if waits {
            mounted.recv_timeout(Duration::from_secs(5)).expect("the mount ended").expect("the mount succeeded");
        }
        assert_eq!(opener_entity(&opener)["done"], true, "{}", opener_entity(&opener));
    }
}

/// An opener of a hosted guest that opens, navigates and tells it a bare event.
fn hosted_opener(hosting: Arc<dyn GuestHosting>) -> (Arc<RuntimeKernel>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let routes = |success: &str| json!({ "emit": { "success": success, "failure": "REFUSED" } });
    let on = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let program: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    on("OPEN", json!([["program/open", "@payload.program", { "integrations": "live" },routes("OPENED")]])),
                    on("OPENED", json!([["set", "@entity.guest", "@payload.value.guest"]])),
                    on("REFUSED", json!([["set", "@entity.refused", "@payload"]])),
                    on("NAVIGATE", json!([["program/navigate", { "guest": "@entity.guest", "route": "/home", "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
                    on("TELL_ALL", json!([["program/dispatch", "WALK", {}, { "guest": "@entity.guest" }, routes("DONE")]])),
                    on("DONE", json!([["set", "@entity.done", true]])),
                    on("TREE", json!([["program/self", { "mounted": true, "guest": "@entity.guest", "emit": { "success": "DONE", "failure": "REFUSED" } }]]))
                ] } }] }]
    }))
    .unwrap();
    let (opener, sink, handles) = served(program);
    opener.set_guest_hosting(hosting);
    (opener, sink, handles)
}

/// A guest asked of `taken` within 5 s.
fn taken_within<T>(held: &std::sync::Mutex<Option<T>>, wait: Duration) -> Option<T> {
    let until = std::time::Instant::now() + wait;
    loop {
        if let Some(done) = held.lock().unwrap().take() {
            return Some(done);
        }
        if std::time::Instant::now() >= until {
            return None;
        }
        std::thread::yield_now();
    }
}

fn mount_later_host() -> (Arc<MountLaterHost>, Arc<RuntimeKernel>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let (kernel, sink, handles) = served(walking_program());
    (Arc::new(MountLaterHost { kernel: Arc::clone(&kernel), held: Default::default() }), kernel, sink, handles)
}

fn acting_payload_dispatch(opener: &Arc<RuntimeKernel>) -> std::sync::mpsc::Receiver<Result<(), String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let opener = Arc::clone(opener);
    let payload = open_payload();
    std::thread::spawn(move || {
        let start: DispatchStart = event_start("Opener".into(), None, "OPEN".into(), payload, None, None, None);
        let _ = tx.send(opener.host_turn(None).post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program).wait().map(|_| ()).map_err(|e| e.to_string()));
    });
    rx
}

// P-097: a hosted guest whose kernel is live mounts its open in a turn of its own process.
#[test]
fn a_hosted_guests_open_reads_and_mounts_it_in_the_guests_turn() {
    for held in [true, false] {
        let (host, kernel, _guest_sink, _guest_handles) = mount_later_host();
        let (opener, _sink, _handles) = hosted_opener(Arc::new(MountLaterHosting(Arc::clone(&host))));
        let release = held.then(|| hold_mailbox(&kernel, None));
        let opened = acting_payload_dispatch(&opener);
        let early = taken_within(&host.held, if held { STILL } else { Duration::from_secs(5) });
        assert_eq!(early.is_none(), held, "the mount reached the host while the guest was held: {held}");
        drop(release);
        let done = early.or_else(|| taken_within(&host.held, Duration::from_secs(5))).expect("the mount reached the host");
        done(Ok(Default::default()));
        opened.recv_timeout(Duration::from_secs(5)).expect("the open ended").expect("the open succeeded");
    }
}

// P-097 (EXEC-CONC-0): a hosted guest's navigation restores and mounts it in a turn of its own process.
#[test]
fn a_hosted_guests_navigation_restores_its_state_in_the_guests_turn() {
    for held in [true, false] {
        let (host, kernel, _guest_sink, _guest_handles) = mount_later_host();
        let (opener, _sink, _handles) = hosted_opener(Arc::new(MountLaterHosting(Arc::clone(&host))));
        let opened = acting_payload_dispatch(&opener);
        taken_within(&host.held, Duration::from_secs(5)).expect("the open's mount")(Ok(Default::default()));
        opened.recv_timeout(Duration::from_secs(5)).expect("the open ended").expect("the open succeeded");
        let release = held.then(|| hold_mailbox(&kernel, None));
        let navigated = sent(&opener, "NAVIGATE");
        let early = taken_within(&host.held, if held { STILL } else { Duration::from_secs(5) });
        assert_eq!(early.is_none(), held, "the navigation reached the host while the guest was held: {held}");
        drop(release);
        let done = early.or_else(|| taken_within(&host.held, Duration::from_secs(5))).expect("the navigation mounted");
        done(Ok(Default::default()));
        navigated.recv_timeout(Duration::from_secs(5)).expect("the navigation ended").expect("the navigation succeeded");
        assert_eq!(opener_entity(&opener)["done"], true, "{}", opener_entity(&opener));
    }
}

// P-097: a bare event's targets are the traits the guest's own turn finds handling it.
#[test]
fn dispatch_targets_of_a_guest_are_resolved_in_the_guests_turn() {
    for held in [true, false] {
        let (kernel, _guest_sink, _guest_handles) = served(walking_program());
        let host = Arc::new(LaterHost { kernel: Arc::clone(&kernel), held: Default::default(), dispatched: Default::default(), passes: Default::default(), items: Default::default() });
        let (opener, _sink, _handles) = hosted_opener(Arc::new(LaterHosting(Arc::clone(&host))));
        acting_payload_dispatch(&opener).recv_timeout(Duration::from_secs(5)).expect("the open ended").expect("the open succeeded");
        let release = held.then(|| hold_mailbox(&kernel, None));
        let told = sent(&opener, "TELL_ALL");
        let early = taken_within(&host.dispatched, if held { STILL } else { Duration::from_secs(5) });
        assert_eq!(early.is_none(), held, "the dispatch reached the host while the guest was held: {held}");
        drop(release);
        let done = early.or_else(|| taken_within(&host.dispatched, Duration::from_secs(5))).expect("the dispatch reached the host");
        done(Ok(Default::default()));
        told.recv_timeout(Duration::from_secs(5)).expect("the dispatch ended").expect("the dispatch succeeded");
        assert_eq!(opener_entity(&opener)["done"], true, "{}", opener_entity(&opener));
    }
}

// P-097: `program/self { mounted: true, guest }` reads the guest's page in the guest's own turn.
#[test]
fn a_guests_mounted_tree_is_read_in_the_guests_turn() {
    for held in [true, false] {
        let (kernel, _guest_sink, _guest_handles) = served(walking_program());
        let host = Arc::new(LaterHost { kernel: Arc::clone(&kernel), held: Default::default(), dispatched: Default::default(), passes: Default::default(), items: Default::default() });
        let (opener, _sink, _handles) = hosted_opener(Arc::new(LaterHosting(host)));
        acting_payload_dispatch(&opener).recv_timeout(Duration::from_secs(5)).expect("the open ended").expect("the open succeeded");
        let release = held.then(|| hold_mailbox(&kernel, None));
        let read = sent(&opener, "TREE");
        let early = read.recv_timeout(if held { STILL } else { Duration::from_secs(5) });
        assert_eq!(early.is_err(), held, "the read ended while the guest was held: {early:?}");
        drop(release);
        early.or_else(|_| read.recv_timeout(Duration::from_secs(5))).expect("the read ended").expect("the read's dispatch succeeded");
    }
}

// P-097 (EXEC-CONC-0): a hosted guest's tick pass runs and paints in the guest's own turn; the poll that sent it answers
// idle and a later one takes what it painted.
#[test]
fn a_guests_tick_pass_paints_in_the_guests_turn() {
    for held in [true, false] {
        let (kernel, _guest_sink, _guest_handles) = served(walking_program());
        let host = Arc::new(LaterHost { kernel: Arc::clone(&kernel), held: Default::default(), dispatched: Default::default(), passes: Default::default(), items: Default::default() });
        let (opener, _sink, _handles) = hosted_opener(Arc::new(LaterHosting(Arc::clone(&host))));
        acting_payload_dispatch(&opener).recv_timeout(Duration::from_secs(5)).expect("the open ended").expect("the open succeeded");
        let handle = opener_entity(&opener)["guest"].as_str().expect("the guest opened").to_string();
        let release = held.then(|| hold_mailbox(&kernel, None));
        host.items.lock().unwrap().push(None);
        let poll = || opener.guest_live_pass(&handle).expect("the poll was answered");
        assert!(matches!(poll(), GuestTicks::Idle), "the poll that sends a pass painted the guest itself");
        if held {
            let until = std::time::Instant::now() + STILL;
            while std::time::Instant::now() < until {
                assert_eq!(host.passes.load(std::sync::atomic::Ordering::SeqCst), 0, "the pass ran while the guest was held");
                std::thread::yield_now();
            }
        }
        drop(release);
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let painted = loop {
            if let GuestTicks::Painted(answer) = poll() {
                break orbital_core_base::json_value::value_to_json(&answer);
            }
            assert!(std::time::Instant::now() < until, "no poll took what the pass painted");
            std::thread::yield_now();
        };
        assert_eq!(painted["dispatches"], json!([{ "kind": "resync", "type": "resync" }]), "{painted}");
    }
}

/// A guest whose `Note` rows are read by their owner or when `open`, and whose `Odd` rows cannot be judged.
fn owned_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "owned", "typeContractVersion": 1, "orbitals": [
        { "name": "Back",
          "entity": { "name": "Note", "persistence": "runtime",
                      "read_policy": ["or", ["=", "@entity.ownerId", "@user.id"], ["=", "@entity.open", true]],
                      "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }, { "name": "open", "type": "boolean" }] },
          "auxiliaryEntities": [
              { "name": "Odd", "persistence": "runtime", "read_policy": ["+", 1, 1], "fields": [{ "name": "id", "type": "string" }] }
          ],
          "traits": [
              { "name": "Walker", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "WALK" }] } },
              { "name": "Screen", "linkedEntity": "Note", "dispatch": "client",
                "listens": [{ "event": "SAVED", "source": { "kind": "trait", "trait": "Walker" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Walker" }] },
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Screen" }] }] }
    ] }))
    .unwrap()
}

/// A split guest of [`owned_program`] and its opener; with `viewer`, that client has mounted the page whose `Screen`
/// listens for `SAVED` and one wire leg of it has been asked.
fn split_guest(viewer: Option<&'static str>) -> (Arc<LaterHost>, Arc<RuntimeKernel>, String, Vec<Arc<orbital_core_runtime::os_host::OsHandles>>) {
    let (kernel, _guest_sink, guest_handles) = served(owned_program());
    let host = Arc::new(LaterHost { kernel, held: Default::default(), dispatched: Default::default(), passes: Default::default(), items: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "split": true, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "LEG", "effects": [["program/dispatch", "Back.Walker.WALK", {}, { "guest": "@entity.guest", "orbital": "Back", "clientId": "@payload.client" }, { "emit": { "success": "LANDED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "LANDED", "effects": [["set", "@entity.leg", "@payload.value"]] }] } }] }]
    }))
    .unwrap();
    let (opener, _sink, opener_handles) = served(opener);
    opener.set_guest_hosting(Arc::new(LaterHosting(Arc::clone(&host))));
    let guest = serde_json::to_value(owned_program()).unwrap();
    crate::support::door::run(&opener.program_turn(), "Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    let handle = opener_entity(&opener)["guest"].as_str().unwrap_or_else(|| panic!("the split guest opened: {}", opener_entity(&opener))).to_string();
    if let Some(viewer) = viewer {
        host.kernel.host_turn(Some(viewer)).bind_test_identity(from_json_value(&json!({ "id": viewer })).unwrap());
        host.kernel.mount_client(viewer, "Back", ["Screen"]);
        let asking = Arc::clone(&opener);
        let asked = std::thread::spawn(move || crate::support::door::run(&asking.program_turn(), "Opener", None, "LEG", from_json_value(&json!({ "client": viewer })).unwrap()).map(|_| ()).map_err(|e| e.to_string()));
        taken_within(&host.held, Duration::from_secs(5)).expect("the leg reached the guest's host")(Ok(Value::Null));
        bounded("the leg", move || asked.join()).unwrap().expect("the leg's dispatch ended");
    }
    (host, opener, handle, vec![guest_handles, opener_handles])
}

fn row_item(entity: &str, row: serde_json::Value, target: LiveTarget, origin: &str) -> LiveBroadcastItem {
    LiveBroadcastItem {
        event: "SAVED".to_string(),
        payload: Some(from_json_value(&row).unwrap()),
        source: BusEventSource { orbital: Some("Back".to_string()), rows: Some(RowTag::Entity(entity.to_string())), ..BusEventSource::from_trait("Walker") },
        origin_client_id: Some(origin.to_string()),
        target,
        dispatch: None,
        ran_as_ref: None,
        op: None,
    }
}

fn note(owner: &str) -> serde_json::Value {
    json!({ "id": owner, "ownerId": owner })
}

/// The next pass's answer to a poll: its items, or the fault it reports.
fn next_pass(opener: &RuntimeKernel, handle: &str) -> Result<serde_json::Value, String> {
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match opener.guest_live_pass(handle)? {
            GuestTicks::Painted(answer) => return Ok(orbital_core_base::json_value::value_to_json(&answer)["dispatches"].clone()),
            _ => assert!(std::time::Instant::now() < until, "no poll took what the pass painted"),
        }
        std::thread::yield_now();
    }
}

fn pushed_rows(dispatches: &serde_json::Value) -> Vec<serde_json::Value> {
    dispatches.as_array().unwrap().iter().map(|item| item["emitted"]["payload"].clone()).collect()
}

// G-ORBITAL-CORE-544: a split guest's viewer receives another client's write without a row it may not read.
#[test]
fn a_split_guests_viewer_receives_a_live_item_without_a_row_it_may_not_read() {
    let (host, opener, handle, _handles) = split_guest(Some("ana"));
    *host.items.lock().unwrap() = vec![
        Some(row_item("Note", note("bo"), LiveTarget::Peers, "bo")),
        Some(row_item("Note", note("ana"), LiveTarget::Peers, "bo")),
    ];
    let dispatches = next_pass(&opener, &handle).expect("the pass painted");
    assert_eq!(pushed_rows(&dispatches), vec![serde_json::Value::Null, note("ana")], "{dispatches}");
}

#[test]
fn an_origin_item_leaves_only_for_the_split_guests_viewer() {
    let (host, opener, handle, _handles) = split_guest(Some("ana"));
    *host.items.lock().unwrap() = vec![
        Some(row_item("Note", note("bo"), LiveTarget::Origin, "bo")),
        None,
        Some(row_item("Note", note("ana"), LiveTarget::Origin, "ana")),
    ];
    let dispatches = next_pass(&opener, &handle).expect("the pass painted");
    let entries = dispatches.as_array().unwrap();
    assert_eq!(entries.len(), 2, "{dispatches}");
    assert_eq!(entries[0]["kind"], "resync", "{dispatches}");
    assert_eq!(entries[1]["emitted"]["payload"], note("ana"), "{dispatches}");
}

#[test]
fn with_no_leg_yet_a_split_guests_stream_receives_no_pushed_item() {
    let (host, opener, handle, _handles) = split_guest(None);
    let open = json!({ "id": "o", "ownerId": "bo", "open": true });
    *host.items.lock().unwrap() = vec![
        Some(row_item("Note", note("ana"), LiveTarget::Peers, "bo")),
        Some(row_item("Note", open.clone(), LiveTarget::Peers, "bo")),
        Some(row_item("Note", open, LiveTarget::Origin, "ana")),
        None,
    ];
    let dispatches = next_pass(&opener, &handle).expect("the pass painted");
    let entries = dispatches.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{dispatches}");
    assert_eq!(entries[0]["kind"], "resync", "control: the resync still arrives: {dispatches}");
}

#[test]
fn control_a_mounted_signed_out_viewers_items_carry_only_what_anyone_reads() {
    let (host, opener, handle, _handles) = split_guest(Some("ana"));
    host.kernel.host_turn(Some("ana")).mirror_identity(&orbital_core_runtime::effects::frame_delta::FrameIdentity::default());
    let open = json!({ "id": "o", "ownerId": "bo", "open": true });
    *host.items.lock().unwrap() = vec![
        Some(row_item("Note", note("ana"), LiveTarget::Peers, "bo")),
        Some(row_item("Note", open.clone(), LiveTarget::Peers, "bo")),
        Some(row_item("Note", open.clone(), LiveTarget::Origin, "bo")),
    ];
    let dispatches = next_pass(&opener, &handle).expect("the pass painted");
    assert_eq!(pushed_rows(&dispatches), vec![serde_json::Value::Null, open], "{dispatches}");
}

/// What the split guest's opener receives of a dispatch `ana` ran on the guest's host, `change`d there before the pass.
fn hosted_dispatch_of_ana(change: impl FnOnce(&RuntimeKernel)) -> serde_json::Value {
    let (host, opener, handle, _handles) = split_guest(Some("ana"));
    let outcomes = host.kernel.host_turn(Some("ana")).dispatch("Walker", None, "WALK", Value::Null).unwrap();
    let rows = vec![from_json_value(&note("bo")).unwrap(), from_json_value(&note("ana")).unwrap()];
    let response = EventResponse {
        data: Some(std::collections::HashMap::from([("Note".to_string(), rows)])),
        frames: Some(FrameDelta { from: 3, to: 4, ..Default::default() }),
        ran_as_ref: host.kernel.run_ref(&outcomes[0].1.ran_as).map(Into::into),
        ..Default::default()
    };
    change(&host.kernel);
    *host.items.lock().unwrap() = vec![Some(LiveBroadcastItem::dispatched("Back".to_string(), "Walker", "WALK", &Value::Null, "", response, "ana"))];
    next_pass(&opener, &handle).expect("the pass painted")
}

#[test]
fn a_split_guests_dispatch_item_for_a_signed_out_viewer_holds_no_row_of_the_old_one() {
    let dispatches = hosted_dispatch_of_ana(|host| {
        host.host_turn(Some("ana")).mirror_identity(&orbital_core_runtime::effects::frame_delta::FrameIdentity::default());
    });
    let response = &dispatches[0]["response"];
    assert!(response["data"]["Note"].as_array().is_none_or(Vec::is_empty), "{dispatches}");
    assert_eq!((&response["frames"]["from"], &response["frames"]["to"]), (&json!(3), &json!(4)), "{dispatches}");
}

#[test]
fn a_split_guests_dispatch_item_loses_the_rows_its_viewer_may_not_read_and_keeps_its_frame_span() {
    let dispatches = hosted_dispatch_of_ana(|_| {});
    let response = &dispatches[0]["response"];
    assert_eq!(response["data"]["Note"], json!([note("ana")]), "{dispatches}");
    assert_eq!((&response["frames"]["from"], &response["frames"]["to"]), (&json!(3), &json!(4)), "{dispatches}");
}

#[test]
fn an_unjudgeable_guest_item_stays_behind_and_the_poll_reports_the_fault() {
    let (host, opener, handle, _handles) = split_guest(Some("ana"));
    *host.items.lock().unwrap() = vec![
        Some(row_item("Odd", json!({ "id": "x" }), LiveTarget::Peers, "bo")),
        Some(row_item("Note", note("ana"), LiveTarget::Peers, "bo")),
    ];
    let dispatches = next_pass(&opener, &handle).expect("the pass painted");
    assert_eq!(pushed_rows(&dispatches), vec![note("ana")], "{dispatches}");
    let fault = next_pass(&opener, &handle).expect_err("the poll reports the unjudged item");
    assert!(fault.contains("could not be judged"), "{fault}");
}

/// [`owned_program`]'s shape with `Note` read through `@held` membership of a store-bound entity, so its judgement must
/// wait for the `Rows` driver.
fn member_read_program() -> OrbitalSchema {
    let text = |names: &[&str]| names.iter().map(|n| json!({ "name": n, "type": "string" })).collect::<Vec<_>>();
    let call = |method: &str, args: serde_json::Value, then: &str| json!(["call-service", "svc", method, args, { "emit": { "success": then } }]);
    let keep = json!(["set", "@entity.key", "@payload.key"]);
    let on = |event: &str, effects: serde_json::Value| json!({ "from": "ready", "to": "ready", "event": event, "effects": effects });
    from_json_value(&json!({ "name": "member-read", "typeContractVersion": 1, "orbitals": [
        { "name": "Back",
          "entity": { "name": "Note", "persistence": "runtime",
                      "read_policy": ["array/includes", "@held.Member.channel", ["object/get", "@entity", "channel"]],
                      "fields": text(&["id", "channel"]) },
          "auxiliaryEntities": [
              { "name": "Member", "persistence": "persistent", "store": "Rows", "collection": "members",
                "read_policy": ["=", ["object/get", "@entity", "member"], "@user.id"],
                "create_policy": false, "update_policy": false, "delete_policy": false, "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                           { "name": "member", "type": "relation", "relation": { "entity": "Person", "cardinality": "one" } }] },
              { "name": "Person", "identity": true, "persistence": "runtime", "read_policy": true,
                "access_waivers": { "create_anyone": true }, "update_policy": true, "delete_policy": true, "fields": text(&["id"]) }
          ],
          "traits": [
              { "name": "Walker", "linkedEntity": "Note",
                "emits": [{ "event": "SAID", "scope": "external", "payloadSchema": [{ "name": "row", "type": "object", "entity": "Note" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "WALK", "effects": [["emit", "SAID", { "row": { "id": "n1", "channel": "c1" } }]] }] } },
              { "name": "Screen", "linkedEntity": "Note", "dispatch": "client",
                "listens": [{ "event": "SAVED", "source": { "kind": "trait", "trait": "Walker" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Walker" }] },
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Screen" }] }] },
        { "name": "Rows",
          "entity": { "name": "Flight", "persistence": "runtime", "read_policy": true,
              "access_waivers": { "create_anyone": true }, "update_policy": true, "delete_policy": true, "fields": text(&["id", "key"]) },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Flight",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_LIST", "name": "ROW_LIST" }, { "key": "ROW_READ", "name": "ROW_READ" }, { "key": "LISTED", "name": "LISTED" }, { "key": "FOUND", "name": "FOUND" }],
                  "transitions": [
                      on("ROW_LIST", json!([keep, call("list", json!({ "collection": "@payload.collection" }), "LISTED")])),
                      on("LISTED", json!([["emit", "ROWS_LISTED", { "key": "@entity.key", "rows": "@payload.value.rows" }]])),
                      on("ROW_READ", json!([keep, call("read", json!({ "collection": "@payload.collection", "id": "@payload.id" }), "FOUND")])),
                      on("FOUND", json!([["emit", "ROW_FOUND", { "key": "@entity.key", "row": "@payload.value.row" }]]))
                  ] } }],
          "pages": [{ "name": "RowsBoot", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] }))
    .unwrap()
}

/// The guest's host over [`member_read_program`], its store holding one `Member` row of `c1` for `member`, and an opener
/// that opened it with `options`, its program session signed in as `signed_in` when one is named.
fn member_guest(member: &'static str, options: serde_json::Value, signed_in: Option<&str>) -> (Arc<LaterHost>, Arc<RuntimeKernel>, Vec<Arc<orbital_core_runtime::os_host::OsHandles>>) {
    let config = orbital_core_runtime::config::KernelConfig {
        service_handler: Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
        ..crate::support::threads_config()
    };
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(member_read_program()).unwrap();
    let guest_handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        guest_handles.clone(),
    ));
    let answer: Arc<dyn CompletionAnswerer> = crate::support::answers(move |ask: &_, request: &IoRequest| match request {
        IoRequest::CallService { method, .. } => {
            let row = json!({ "id": "m1", "channel": "c1", "member": member });
            let out = if method.as_str() == "list" { json!({ "rows": [row] }) } else { json!({ "row": row }) };
            orbital_core_runtime::resumable::IoAnswer::Service(Ok(from_json_value::<Value>(&out).unwrap()))
        }
        other => native.answer(ask, other),
    });
    let sink = Arc::new(KernelCompletionSink::new(
        kernel.clone(),
        answer,
        Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {}),
    ));
    guest_handles.completions.set_sink(sink);
    let _ = kernel.start_owners();
    let host = Arc::new(LaterHost { kernel, held: Default::default(), dispatched: Default::default(), passes: Default::default(), items: Default::default() });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn"] }] },
        "orbitals": [{ "name": "Main",
            "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", options, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "LEG", "effects": [["program/dispatch", "Back.Walker.WALK", {}, { "guest": "@entity.guest", "orbital": "Back", "clientId": "@payload.client" }, { "emit": { "success": "LANDED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "TELL", "effects": [["program/dispatch", "WALK", {}, { "guest": "@entity.guest" }, { "emit": { "success": "LANDED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "LANDED", "effects": [["set", "@entity.leg", "@payload.value"]] }] } }] }]
    }))
    .unwrap();
    let (opener, _sink, opener_handles) = served(opener);
    opener.set_guest_hosting(Arc::new(LaterHosting(Arc::clone(&host))));
    let guest = serde_json::to_value(member_read_program()).unwrap();
    if let Some(id) = signed_in {
        opener.host_turn(None).bind_test_identity(from_json_value(&json!({ "id": id })).unwrap());
    }
    crate::support::door::run(&opener.program_turn(), "Opener", None, "OPEN", from_json_value(&json!({ "program": guest })).unwrap()).unwrap();
    (host, opener, vec![guest_handles, opener_handles])
}

/// What a viewer `ana` of a split guest receives of a pushed `Note` of `c1`, `c1`'s one member being `member`.
fn member_pushed_rows(member: &'static str) -> Vec<serde_json::Value> {
    let (host, opener, _handles) = member_guest(member, json!({ "split": true, "integrations": "live" }), None);
    let handle = opener_entity(&opener)["guest"].as_str().expect("the split guest opened").to_string();
    host.kernel.host_turn(Some("ana")).bind_test_identity(from_json_value(&json!({ "id": "ana" })).unwrap());
    host.kernel.mount_client("ana", "Back", ["Screen"]);
    let asking = Arc::clone(&opener);
    let asked = std::thread::spawn(move || crate::support::door::run(&asking.program_turn(), "Opener", None, "LEG", from_json_value(&json!({ "client": "ana" })).unwrap()).map(|_| ()).map_err(|e| e.to_string()));
    taken_within(&host.held, Duration::from_secs(5)).expect("the leg reached the guest's host")(Ok(Value::Null));
    bounded("the leg", move || asked.join()).unwrap().expect("the leg's dispatch ended");
    *host.items.lock().unwrap() = vec![Some(row_item("Note", json!({ "id": "n1", "channel": "c1" }), LiveTarget::Peers, "bo"))];
    pushed_rows(&next_pass(&opener, &handle).expect("the pass painted"))
}

// G-ORBITAL-CORE-761: EXEC-STORE, a membership read the store must answer is waited for on a guest's live items.
#[test]
fn a_split_guests_member_receives_a_live_row_read_through_store_held_membership() {
    assert_eq!(member_pushed_rows("ana"), vec![json!({ "id": "n1", "channel": "c1" })]);
}

#[test]
fn control_a_split_guests_non_member_receives_the_live_item_without_the_row() {
    assert_eq!(member_pushed_rows("cy"), vec![serde_json::Value::Null]);
}

/// The `emitted` a hosted guest's answer tells its opener, `c1`'s one member being `member`.
fn member_answer_emitted(member: &'static str) -> String {
    let (host, opener, _handles) = member_guest(member, json!({ "integrations": "live" }), Some("ana"));
    let asking = Arc::clone(&opener);
    let asked = std::thread::spawn(move || crate::support::door::run(&asking.program_turn(), "Opener", None, "TELL", Value::Null).map(|_| ()).map_err(|e| e.to_string()));
    let done = taken_within(&host.dispatched, Duration::from_secs(5)).expect("the dispatch reached the guest's host");
    done(Ok(host.kernel.program_turn().dispatch("Walker", None, "WALK", Value::Null).unwrap()));
    bounded("the dispatch", move || asked.join()).unwrap().expect("the opener's step ended");
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let entity = opener_entity(&opener);
        if !entity["leg"].is_null() {
            return entity["leg"]["emitted"].to_string();
        }
        assert!(std::time::Instant::now() < until, "the answer never landed: {entity}");
        std::thread::yield_now();
    }
}

// G-ORBITAL-CORE-761: the guest answer exit waits for the same read. The opener's program session is signed in as `ana`, so the
// guest's step runs as her (`guest_run_viewer`); an anonymous viewer holds no membership (EXEC-FIELD-5).
#[test]
fn a_hosted_guests_answer_keeps_an_emitted_row_a_store_held_membership_admits() {
    let emitted = member_answer_emitted("ana");
    assert!(emitted.contains("SAID") && emitted.contains("n1"), "{emitted}");
}

#[test]
fn control_a_hosted_guests_answer_drops_an_emitted_row_of_a_non_member() {
    let emitted = member_answer_emitted("cy");
    assert!(emitted.contains("SAID") && !emitted.contains("n1"), "{emitted}");
}

/// Notes read by their owner or when open; `Signer` signs the guest in from a dev token and out, and `Teller` emits one
/// row of each owner, a row-less `PING`, and the `@user` its step reads.
fn telling_program() -> OrbitalSchema {
    let verify = |allow: bool| json!(["jws/verify", "@payload.token", [], { "issuer": "unsigned-issuer@example.com", "audience": "test", "allowUnsigned": allow }]);
    let sign = |event: &str, allow: bool| json!({ "from": "idle", "to": "idle", "event": event,
        "effects": [["let", [["v", verify(allow)]], ["identity/sign-in", "@v", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]]] });
    let told = |id: &str, owner: &str, open: bool| json!(["emit", "TOLD", { "row": { "id": id, "ownerId": owner, "open": open } }]);
    from_json_value(&json!({ "name": "telling", "typeContractVersion": 1, "orbitals": [
        { "name": "Back",
          "entity": { "name": "Note", "persistence": "runtime",
                      "read_policy": ["or", ["=", "@entity.ownerId", "@user.id"], ["=", "@entity.open", true]],
                      "create_policy": ["or", ["=", "@user.program", true], ["!=", "@user.id", "anonymous"]],
                      "fields": [{ "name": "id", "type": "string" }, { "name": "ownerId", "type": "string" }, { "name": "open", "type": "boolean" }] },
          "auxiliaryEntities": [{ "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
          "traits": [
              { "name": "Writer", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "wrote" }, { "name": "denied" }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "WRITE", "effects": [["persist", "create", "Note", { "id": "w", "ownerId": "@user.id", "open": true }, { "emit": { "success": "WROTE", "failure": "DENIED" } }]] },
                    { "from": "idle", "to": "wrote", "event": "WROTE", "effects": [] },
                    { "from": "idle", "to": "denied", "event": "DENIED", "effects": [] }] } },
              { "name": "Signer", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    sign("SIGN", true), sign("SIGN_STRICT", false),
                    { "from": "idle", "to": "idle", "event": "OUT", "effects": [["identity/sign-out", { "emit": { "success": "OUT_OK" } }]] }] } },
              { "name": "Teller", "linkedEntity": "Note",
                "emits": [
                    { "event": "TOLD", "scope": "external", "payloadSchema": [{ "name": "row", "type": "Note" }] },
                    { "event": "PING", "scope": "external", "payloadSchema": [{ "name": "text", "type": "string" }] },
                    { "event": "WHO", "scope": "external", "payloadSchema": [{ "name": "id", "type": "string" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "TELL", "effects": [
                        told("a", "ana", false), told("b", "bo", false), told("o", "cy", true),
                        ["emit", "PING", { "text": "hi" }], ["emit", "WHO", { "id": "@user.id" }]] },
                    { "from": "idle", "to": "idle", "event": "TELL_OUT", "effects": [
                        ["identity/sign-out", { "emit": { "success": "OUT_OK" } }],
                        told("a", "ana", false), told("b", "bo", false), told("o", "cy", true),
                        ["emit", "PING", { "text": "hi" }], ["emit", "WHO", { "id": "@user.id" }]] }] } }],
          "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Signer" }, { "ref": "Teller" }, { "ref": "Writer" }] }] }
    ] }))
    .unwrap()
}

/// Runs a dispatch on the guest's kernel as the Rust shell's guest host does.
struct RunningHost {
    kernel: Arc<RuntimeKernel>,
    /// Answers outcomes whose emitting trait is registered nowhere.
    ghost: bool,
    legs: Legs,
}

/// Each open plain leg's outcomes, as its steps made them.
type Legs = Arc<std::sync::Mutex<std::collections::HashMap<String, DispatchOutcomes>>>;

impl GuestHost for RunningHost {
    fn kernel(&self) -> Arc<RuntimeKernel> {
        Arc::clone(&self.kernel)
    }
    fn environment_of(&self, _: &str) -> Option<String> {
        None
    }
    fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn deferred_denials(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    fn register(&self, schema: OrbitalSchema) -> Result<(), String> {
        self.kernel.reregister_schema(schema).map_err(|e| e.to_string())
    }
    fn mount_later(&self, _: orbital_core_runtime::kernel::guest_hosting::GuestMount<'_>, done: orbital_core_runtime::kernel::guest_hosting::MountDone) {
        done(Ok(Default::default()))
    }
    fn dispatch_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestDispatch<'_>) {
        let orbital_core_runtime::kernel::guest_hosting::GuestDispatch { trait_name, row, event, payload, viewer, done, .. } = ask;
        let start = event_start(trait_name.to_string(), row.map(str::to_string), event.to_string(), payload, None, None, viewer.cloned());
        let ghost = self.ghost;
        match self.kernel.program_turn().send_guest_dispatch(ViewerDispatch::new(None, None, start), false) {
            Ok(reply) => reply.when_ready(move |landed| done(landed.map_err(|e| e.to_string()).map(|mut outcomes| {
                if ghost {
                    for (_, result) in &mut outcomes {
                        result.emit_source = orbital_core_base::bus_event::BusEventSource::from_trait("Ghost");
                    }
                }
                outcomes
            }))),
            Err(_) => done(Err("the dispatch was not sent".to_string())),
        }
    }
    fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<orbital_core_runtime::kernel::OpId>, done: orbital_core_runtime::kernel::guest_hosting::GuestLegDone) {
        done(Err(no_leg()))
    }
    fn settle_leg_later(&self, _: &str, done: orbital_core_runtime::kernel::guest_hosting::SettleDone) {
        done(Err("this guest's host opens no .lolo leg".to_string()))
    }
    fn step_later(&self, ask: orbital_core_runtime::kernel::guest_hosting::GuestStepLater<'_>) {
        let leg = ask.leg.map(str::to_string);
        let legs = Arc::clone(&self.legs);
        let (start, done) = ask.into_start();
        match self.kernel.program_turn().send_guest_dispatch(ViewerDispatch::new(None, None, start), false) {
            Ok(reply) => reply.when_ready(move |landed| done(landed.map_err(|e| e.to_string()).inspect(|outcomes| {
                let Some(leg) = leg else { return };
                if let Some(open) = legs.lock().unwrap().get_mut(&leg) {
                    open.extend(outcomes.iter().cloned());
                }
            }))),
            Err(_) => done(Err("the step was not sent".to_string())),
        }
    }
    fn begin_plain(&self, _: &[String], _: &str, _: Value, row: &str, _: Option<orbital_core_runtime::kernel::OpId>) -> Result<Value, orbital_core_runtime::effects::executor::SubstrateFailure> {
        assert_eq!(row, orbital_core_runtime::process_result::RUNTIME_SINGLETON, "the kernel names the row of an address with none");
        self.legs.lock().unwrap().insert("leg-0".to_string(), Default::default());
        Ok(from_json_value(&json!({ "leg": "leg-0" })).unwrap())
    }
    fn in_leg(&self, _: &str, run: Box<dyn FnOnce() -> Result<(), String> + '_>) -> Result<(), String> {
        run()
    }
    fn finish_plain(&self, leg: &str) -> Result<(DispatchOutcomes, Vec<String>, String), String> {
        let outcomes = self.legs.lock().unwrap().remove(leg).ok_or("no such leg")?;
        Ok((outcomes, vec!["Writer".to_string()], "WRITE".to_string()))
    }
    fn tick_pass(&self) -> Result<DispatchOutcomes, String> {
        Ok(Default::default())
    }
}

struct RunningHosting(Arc<RunningHost>);

impl GuestHosting for RunningHosting {
    fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
        Arc::clone(&self.0) as Arc<dyn GuestHost>
    }
}

/// An opener of [`telling_program`] signed in as `viewer`, its guest open: hosted or run by the opener's kernel.
fn telling_opener(viewer: Option<&str>, hosted: bool) -> (Arc<RuntimeKernel>, Vec<Arc<orbital_core_runtime::os_host::OsHandles>>) {
    telling_opener_in(None, viewer, hosted)
}

/// [`telling_opener`] whose guest is opened by `session` (`None`: by the program).
fn telling_opener_in(session: Option<&'static str>, viewer: Option<&str>, hosted: bool) -> (Arc<RuntimeKernel>, Vec<Arc<orbital_core_runtime::os_host::OsHandles>>) {
    let (opener, handles, _) = telling_opener_with(session, viewer, hosted, false);
    (opener, handles)
}

fn telling_opener_with(session: Option<&'static str>, viewer: Option<&str>, hosted: bool, ghost: bool) -> (Arc<RuntimeKernel>, Vec<Arc<orbital_core_runtime::os_host::OsHandles>>, Option<Arc<RunningHost>>) {
    telling_opener_of(telling_program(), false, session, viewer, hosted, ghost)
}

fn stated_program(trait_def: &mut serde_json::Value) {
    trait_def["config"] = json!({ "stepOwner": { "type": "string", "default": "program" } });
}

/// [`telling_opener_with`] over `guest`, its opener stating `stepOwner: program` with `program_opener`.
fn telling_opener_of(guest: OrbitalSchema, program_opener: bool, session: Option<&'static str>, viewer: Option<&str>, hosted: bool, ghost: bool) -> (Arc<RuntimeKernel>, Vec<Arc<orbital_core_runtime::os_host::OsHandles>>, Option<Arc<RunningHost>>) {
    let on= |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let into = |address: &str, payload: serde_json::Value, success: &str| {
        json!([["program/dispatch", address, payload, { "guest": "@entity.guest" }, { "emit": { "success": success, "failure": "REFUSED" } }]])
    };
    let mut program = json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }] },
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    on("OPEN", json!([["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]])),
                    on("OPENED", json!([["set", "@entity.guest", "@payload.value.guest"]])),
                    on("REFUSED", json!([["set", "@entity.refused", "@payload"]])),
                    on("SIGN", into("Back.Signer.SIGN", json!({ "token": "@payload.token" }), "DONE")),
                    on("SIGN_STRICT", into("Back.Signer.SIGN_STRICT", json!({ "token": "@payload.token" }), "DONE")),
                    on("OUT", into("Back.Signer.OUT", json!({}), "DONE")),
                    on("TELL", into("Back.Teller.TELL", json!({}), "TOLD")),
                    on("WRITE", into("Back.Writer.WRITE", json!({}), "TOLD")),
                    on("TELL_OUT", into("Back.Teller.TELL_OUT", json!({}), "TOLD")),
                    on("BEGIN", json!([["program/dispatch", "Back.Writer.WRITE", {}, { "guest": "@entity.guest", "lolo": "begin", "plain": true }, { "emit": { "success": "BEGUN", "failure": "REFUSED" } }]])),
                    on("BEGUN", json!([["set", "@entity.leg", "@payload.value.leg"]])),
                    on("STEP_BARE", json!([["kernel/submit", "@entity.guest", [{ "commit": { "trait": "Writer", "from": "idle", "event": "WRITE", "payload": {} } }], { "key": "step-bare", "emit": { "success": "TOLD", "failure": "REFUSED" } }]])),
                    on("FINISH", json!([["program/dispatch", "Back.Writer.WRITE", {}, { "guest": "@entity.guest", "lolo": "finish", "plain": true, "leg": "@entity.leg" }, { "emit": { "success": "TOLD", "failure": "REFUSED" } }]])),
                    on("TELL_BARE", json!([["kernel/submit", "@entity.guest", [{ "commit": { "trait": "Teller", "from": "idle", "event": "TELL", "payload": {} } }], { "key": "tell-bare", "emit": { "success": "TOLD", "failure": "REFUSED" } }]])),
                    on("STEP", json!([["kernel/submit", "@entity.guest", [{ "commit": { "trait": "Writer", "from": "idle", "event": "WRITE", "payload": {}, "leg": "@entity.leg" } }], { "key": "step", "emit": { "success": "DONE", "failure": "REFUSED" } }]])),
                    on("STEP_NAMING", json!([["kernel/submit", "@entity.guest", [{ "commit": { "trait": "Writer", "from": "idle", "event": "WRITE", "payload": {}, "leg": "@payload.leg" } }], { "key": "step-naming", "emit": { "success": "TOLD", "failure": "REFUSED" } }]])),
                    on("FINISH_NAMING",json!([["program/dispatch", "Back.Writer.WRITE", {}, { "guest": "@entity.guest", "lolo": "finish", "plain": true, "leg": "@payload.leg" }, { "emit": { "success": "TOLD", "failure": "REFUSED" } }]])),
                    on("TELL_NAMING",into("Back.Teller.TELL", json!({ "user": { "id": "bo" }, "viewer": "bo" }), "TOLD")),
                    on("DONE", json!([["set", "@entity.done", true]])),
                    on("TOLD", json!([["set", "@entity.got", "@payload.value"]]))
                ] } }] }]
    });
    if program_opener {
        stated_program(&mut program["orbitals"][0]["traits"][0]);
    }
    let program: OrbitalSchema = from_json_value(&program).unwrap();
    let (opener, _sink, opener_handles) = served(program);
    let mut handles = vec![opener_handles];
    let mut host = None;
    let guest_payload = serde_json::to_value(&guest).unwrap();
    if hosted {
        let (kernel, _guest_sink, guest_handles) = served(guest);
        handles.push(guest_handles);
        let running = Arc::new(RunningHost { kernel, ghost, legs: Default::default() });
        host = Some(Arc::clone(&running));
        opener.set_guest_hosting(Arc::new(RunningHosting(running)));
    }
    if let Some(id) = viewer {
        opener.host_turn(session).bind_test_identity(from_json_value(&json!({ "id": id })).unwrap());
    }
    act_from(&opener, Caller::session(session), "OPEN", from_json_value(&json!({ "program": guest_payload })).unwrap());
    (opener, handles, host)
}

/// Where an opener's event comes from: a viewer's session, or a program-session step working for an asker.
#[derive(Clone, Copy, Default)]
struct Caller {
    session: Option<&'static str>,
    asker: Option<&'static str>,
}

impl Caller {
    fn session(session: Option<&'static str>) -> Self {
        Self { session, asker: None }
    }

    fn asker(asker: &'static str) -> Self {
        Self { session: None, asker: Some(asker) }
    }
}

fn act_from(opener: &Arc<RuntimeKernel>, caller: Caller, event: &'static str, payload: Value) {
    let kernel = Arc::clone(opener);
    bounded(event, move || {
        let turn = kernel.host_turn(caller.session);
        let _asker = turn.enter_asker(caller.asker.map(Arc::from));
        crate::support::door::run(&turn, "Opener", None, event, payload).map(|_| ()).map_err(|e| e.to_string())
    })
    .unwrap_or_else(|why| panic!("{event}: {why}"));
    let entity = answered_entity(opener, caller);
    assert!(entity["refused"].is_null(), "{event}: {entity}");
}

/// [`act`] that may end in the opener's `REFUSED`.
fn act_refusable(opener: &Arc<RuntimeKernel>, event: &'static str) {
    let kernel = Arc::clone(opener);
    bounded(event, move || crate::support::door::run(&kernel.program_turn(), "Opener", None, event, Value::Null).map(|_| ()).map_err(|e| e.to_string()))
        .unwrap_or_else(|why| panic!("{event}: {why}"));
}

/// The opener instance `caller`'s completions step: its session's, else its asker's (EXEC-DIST-9).
fn answered_entity(opener: &RuntimeKernel, caller: Caller) -> serde_json::Value {
    serde_json::to_value(&opener.host_turn(caller.session.or(caller.asker)).snapshot_trait("Opener", None).entity).unwrap()
}

fn persona_from(opener: &Arc<RuntimeKernel>, caller: Caller, event: &'static str, id: &str) {
    act_from(opener, caller, event, from_json_value(&json!({ "token": crate::support::identity::token(id, json!({})) })).unwrap());
}

/// What `event` answered the opener: the owners of the rows that arrived, the `@user` the step read, the `PING` text and
/// how many `TOLD` items arrived.
fn told(opener: &Arc<RuntimeKernel>, event: &'static str) -> (Vec<String>, String, String, usize) {
    told_from(opener, Caller::default(), event)
}

fn told_from(opener: &Arc<RuntimeKernel>, caller: Caller, event: &'static str) -> (Vec<String>, String, String, usize) {
    act_from(opener, caller, event, Value::Null);
    let entity = answered_entity(opener, caller);
    let emitted = entity["got"]["emitted"].as_array().unwrap_or_else(|| panic!("the guest answered: {entity}")).clone();
    let of = |name: &str| emitted.iter().filter(|e| e["event"] == name).map(|e| e["payload"].clone()).collect::<Vec<_>>();
    let rows = of("TOLD");
    let owners = rows.iter().filter_map(|p| p["row"]["ownerId"].as_str().map(str::to_string)).collect();
    let text = |name: &str, field: &str| of(name).first().and_then(|p| p[field].as_str().map(str::to_string)).unwrap_or_else(|| panic!("{name} arrived: {entity}"));
    (owners, text("WHO", "id"), text("PING", "text"), rows.len())
}

#[test]
fn a_guest_answer_reaches_its_opener_without_a_row_its_step_may_not_read() {
    let (opener, _handles) = telling_opener(Some("ana"), true);
    let (owners, who, ping, items) = told(&opener, "TELL");
    assert_eq!((owners, who.as_str()), (vec!["ana".to_string(), "cy".to_string()], "ana"));
    assert_eq!((ping.as_str(), items), ("hi", 3), "control: the row-less event and the refused items still arrive");
}

#[test]
fn a_guest_signed_in_as_a_persona_steps_and_is_judged_as_it_although_its_opener_is_bound() {
    let (opener, _handles) = telling_opener_in(Some("tab"), Some("ana"), true);
    let tab = Caller::session(Some("tab"));
    persona_from(&opener, tab, "SIGN", "bo");
    let (owners, who, ..) = told_from(&opener, tab, "TELL");
    assert_eq!((owners, who.as_str()), (vec!["bo".to_string(), "cy".to_string()], "bo"));
}

#[test]
fn control_a_persona_that_signed_out_leaves_the_openers_viewer() {
    let (opener, _handles) = telling_opener_in(Some("tab"), Some("ana"), true);
    let tab = Caller::session(Some("tab"));
    persona_from(&opener, tab, "SIGN", "bo");
    act_from(&opener, tab, "OUT", Value::Null);
    let (owners, who, ..) = told_from(&opener, tab, "TELL");
    assert_eq!((owners, who.as_str()), (vec!["ana".to_string(), "cy".to_string()], "ana"));
}

#[test]
fn control_an_unsigned_token_without_allow_unsigned_binds_no_persona() {
    let (opener, _handles) = telling_opener_in(Some("tab"), Some("ana"), true);
    let tab = Caller::session(Some("tab"));
    persona_from(&opener, tab, "SIGN_STRICT", "bo");
    let (owners, who, ..) = told_from(&opener, tab, "TELL");
    assert_eq!((owners, who.as_str()), (vec!["ana".to_string(), "cy".to_string()], "ana"));
}

#[test]
fn a_persona_one_asker_signed_in_is_no_other_askers_in_a_program_owned_guest() {
    let (opener, _handles) = telling_opener(Some("ana"), true);
    opener.host_turn(Some("bo")).bind_test_identity(from_json_value(&json!({ "id": "bo" })).unwrap());
    persona_from(&opener, Caller::asker("ana"), "SIGN", "dee");
    let (owners, who, ..) = told_from(&opener, Caller::asker("bo"), "TELL");
    assert_eq!((owners, who.as_str()), (vec!["bo".to_string(), "cy".to_string()], "bo"));
    let (owners, who, ..) = told_from(&opener, Caller::asker("nobody"), "TELL");
    assert_eq!((owners, who.as_str()), (vec!["cy".to_string()], "anonymous"));
}

/// An opener of [`telling_program`] whose steps work for `visitor`, signed in as `viewer` when one is named.
fn visitors_opener(viewer: Option<&str>, hosted: bool) -> (Arc<RuntimeKernel>, Vec<Arc<orbital_core_runtime::os_host::OsHandles>>, Caller) {
    let (opener, handles) = telling_opener(None, hosted);
    if let Some(id) = viewer {
        opener.host_turn(Some("visitor")).bind_test_identity(from_json_value(&json!({ "id": id })).unwrap());
    }
    (opener, handles, Caller::asker("visitor"))
}

/// The guest's `Writer` state after the opener's `WRITE`: whether the `@create` rule let the step write its note.
fn writer_after_write(viewer: Option<&str>, hosted: bool) -> serde_json::Value {
    let (opener, _handles, visitor) = visitors_opener(viewer, hosted);
    act_from(&opener, visitor, "WRITE", Value::Null);
    let entity = answered_entity(&opener, visitor);
    entity["got"]["states"]["Writer"].clone()
}

#[test]
fn a_signed_out_visitors_hosted_step_is_refused_a_write_its_rule_denies_the_anonymous_viewer() {
    assert_eq!(writer_after_write(None, true), json!("denied"));
}

#[test]
fn control_a_signed_in_visitors_hosted_step_writes() {
    assert_eq!(writer_after_write(Some("ana"), true), json!("wrote"));
}

#[test]
fn a_signed_out_visitors_host_less_step_is_refused_the_write_too() {
    assert_eq!(writer_after_write(None, false), json!("denied"));
}

#[test]
fn control_a_signed_in_visitors_host_less_step_writes() {
    assert_eq!(writer_after_write(Some("ana"), false), json!("wrote"));
}

/// The events a leg-less `kernel/commit` of `Writer.WRITE` into a hosted guest emitted for `caller`, the viewer signed out.
fn bare_commit(caller: Caller) -> Vec<serde_json::Value> {
    bare_commit_into(telling_program(), caller)
}

/// [`telling_program`] whose `Writer` states `stepOwner: program`.
fn program_writer() -> OrbitalSchema {
    let mut guest = serde_json::to_value(telling_program()).unwrap();
    stated_program(&mut guest["orbitals"][0]["traits"][0]);
    from_json_value(&guest).unwrap()
}

fn bare_commit_into(guest: OrbitalSchema, caller: Caller) -> Vec<serde_json::Value> {
    let (opener, _handles, _) = telling_opener_of(guest, false, caller.session, None, true, false);
    act_from(&opener, caller, "STEP_BARE", Value::Null);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let entity = answered_entity(&opener, caller);
        assert!(entity["refused"].is_null() && std::time::Instant::now() < until, "the step did not land: {entity}");
        if !entity["got"].is_null() {
            let emits = entity["got"]["answers"][0]["step"]["emits"].as_array();
            return emits.unwrap_or_else(|| panic!("the commit answered its step: {entity}")).iter().map(|emit| emit["event"].clone()).collect();
        }
        std::thread::yield_now();
    }
}

// EXEC-FIELD-3: a visitor's step into a guest is a viewer step, signed in or not.
#[test]
fn a_signed_out_visitors_leg_less_commit_into_a_hosted_guest_is_refused_the_write() {
    assert_eq!(bare_commit(Caller::session(Some("visitor"))), [json!("DENIED")]);
}

#[test]
fn control_the_guest_programs_own_leg_less_commit_still_writes() {
    assert_eq!(bare_commit_into(program_writer(), Caller::default()), [json!("WROTE")]);
}

/// The `TOLD` rows' owners a leg-less `kernel/commit` of `Teller.TELL` answers in `seen` and in `payload`, the
/// opener's session bound to `viewer`.
fn bare_told(viewer: Option<&str>) -> (Vec<String>, Vec<String>) {
    let (opener, _handles, _) = telling_opener_of(telling_program(), false, Some("visitor"), viewer, true, false);
    let caller = Caller::session(Some("visitor"));
    act_from(&opener, caller, "TELL_BARE", Value::Null);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let entity = answered_entity(&opener, caller);
        assert!(entity["refused"].is_null() && std::time::Instant::now() < until, "the step did not land: {entity}");
        if !entity["got"].is_null() {
            let emits = entity["got"]["answers"][0]["step"]["emits"].as_array().unwrap_or_else(|| panic!("the commit answered its step: {entity}")).clone();
            let owners = |key: &str| -> Vec<String> { emits.iter().filter(|e| e["event"] == "TOLD").filter_map(|e| e[key]["row"]["ownerId"].as_str().map(str::to_string)).collect() };
            return (owners("seen"), owners("payload"));
        }
        std::thread::yield_now();
    }
}

// G-CROSS-1321: `seen` is what the .lolo kernel answers as the run's emits.
#[test]
fn a_bare_commits_emit_is_seen_without_a_row_the_visitor_may_not_read() {
    let (seen, payload) = bare_told(None);
    assert_eq!(seen, ["cy"], "only the open row");
    assert_eq!(payload, ["ana", "bo", "cy"], "the payload the next step reads keeps every row");
}

#[test]
fn control_a_bare_commits_emit_is_seen_with_the_rows_its_viewer_reads() {
    assert_eq!(bare_told(Some("ana")).0, ["ana", "cy"]);
}

/// The write's completion the guest answers when its `.lolo` kernel runs `WRITE` as one plain leg.
fn lolo_write(viewer: Option<&str>) -> Vec<String> {
    // A visitor's own session, so the leg `BEGUN` records is in the instance `FINISH` steps.
    let (opener, _handles) = telling_opener_in(Some("visitor"), viewer, true);
    let visitor = Caller::session(Some("visitor"));
    act_from(&opener, visitor, "BEGIN", Value::Null);
    act_from(&opener, visitor, "STEP", Value::Null);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while answered_entity(&opener, visitor)["done"] != json!(true) {
        let entity = answered_entity(&opener, visitor);
        assert!(entity["refused"].is_null() && std::time::Instant::now() < until, "the step did not land: {entity}");
        std::thread::yield_now();
    }
    act_from(&opener, visitor, "FINISH", Value::Null);
    let entity = answered_entity(&opener, visitor);
    let emitted = entity["got"]["emitted"].as_array().unwrap_or_else(|| panic!("the guest answered: {entity}")).clone();
    emitted.iter().filter_map(|e| e["event"].as_str().map(str::to_string)).collect()
}

#[test]
fn a_signed_out_visitors_lolo_leg_step_is_refused_the_write_the_native_dispatch_refuses() {
    let emitted = lolo_write(None);
    assert!(emitted.contains(&"DENIED".to_string()) && !emitted.contains(&"WROTE".to_string()), "{emitted:?}");
}

#[test]
fn control_a_signed_in_visitors_lolo_leg_step_writes() {
    let emitted = lolo_write(Some("ana"));
    assert!(emitted.contains(&"WROTE".to_string()) && !emitted.contains(&"DENIED".to_string()), "{emitted:?}");
}

/// What `asker`'s `event` naming the leg `leg-0` answered its opener instance: `refused` or `got`.
fn leg_named_by(opener: &Arc<RuntimeKernel>, asker: &'static str, event: &'static str) -> serde_json::Value {
    let kernel = Arc::clone(opener);
    bounded(event, move || {
        let turn = kernel.host_turn(None);
        let _asker = turn.enter_asker(Some(Arc::from(asker)));
        crate::support::door::run(&turn, "Opener", None, event, from_json_value(&json!({ "leg": "leg-0" })).unwrap()).map(|_| ()).map_err(|e| e.to_string())
    })
    .unwrap_or_else(|why| panic!("{event}: {why}"));
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let entity = answered_entity(opener, Caller::asker(asker));
        if !entity["got"].is_null() || !entity["refused"].is_null() {
            return entity;
        }
        assert!(std::time::Instant::now() < until, "{event} was not answered: {entity}");
        std::thread::yield_now();
    }
}

fn finished_by(opener: &Arc<RuntimeKernel>, asker: &'static str) -> serde_json::Value {
    leg_named_by(opener, asker, "FINISH_NAMING")
}

#[test]
fn a_plain_legs_kernel_step_is_refused_to_an_asker_that_did_not_begin_it() {
    let (opener, _handles) = telling_opener(None, true);
    act_from(&opener, Caller::asker("ana"), "BEGIN", Value::Null);
    let other = leg_named_by(&opener, "bo", "STEP_NAMING");
    assert!(other.to_string().contains("belongs to the asker"), "{other}");
    let own = leg_named_by(&opener, "ana", "STEP_NAMING");
    assert!(!own.to_string().contains("belongs to the asker"), "control: the beginner steps its leg: {own}");
}

#[test]
fn a_plain_leg_is_finished_only_by_the_asker_that_began_it() {
    let (opener, _handles) = telling_opener(None, true);
    act_from(&opener, Caller::asker("ana"), "BEGIN", Value::Null);
    let other = finished_by(&opener, "bo");
    assert!(other["refused"].to_string().contains("belongs to the asker"), "{other}");
    let own = finished_by(&opener, "ana");
    assert!(own["refused"].is_null() && !own["got"].is_null(), "control: the leg is still its beginner's to finish: {own}");
}

#[test]
fn a_plain_leg_the_kernel_never_began_is_refused_and_not_consumed() {
    let (opener, _handles, host) = telling_opener_with(None, None, true, false);
    let host = host.expect("a hosted guest");
    host.begin_plain(&[], "WRITE", Value::Null, orbital_core_runtime::process_result::RUNTIME_SINGLETON, None).expect("the host opens a leg");
    let answered = finished_by(&opener, "ana");
    assert!(answered["refused"].to_string().contains("no open plain leg"), "{answered}");
    assert!(host.legs.lock().unwrap().contains_key("leg-0"), "the host's leg was consumed");
}

fn rows_told_by_a_step_that_signs_out(hosted: bool) -> Vec<String> {
    let (opener, _handles) = telling_opener_in(Some("tab"), Some("ana"), hosted);
    let tab = Caller::session(Some("tab"));
    persona_from(&opener, tab, "SIGN", "bo");
    told_from(&opener, tab, "TELL_OUT").0
}

#[test]
fn a_hosted_step_that_signs_out_is_judged_as_the_identity_it_started_with() {
    assert_eq!(rows_told_by_a_step_that_signs_out(true), ["bo", "cy"]);
}

#[test]
fn a_host_less_step_that_signs_out_is_judged_as_the_identity_it_started_with() {
    assert_eq!(rows_told_by_a_step_that_signs_out(false), ["bo", "cy"]);
}

// The plain-leg door of EXEC-FIELD-1: a leg a host program step begins itself runs as the guest's program.
#[test]
fn a_signed_out_host_programs_plain_leg_into_its_guest_is_a_program_step() {
    let (opener, _handles, _) = telling_opener_of(telling_program(), true, None, None, true, false);
    act(&opener, "BEGIN", Value::Null);
    act(&opener, "STEP", Value::Null);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while opener_entity(&opener)["done"] != json!(true) {
        let entity = opener_entity(&opener);
        assert!(entity["refused"].is_null() && std::time::Instant::now() < until, "the step did not land: {entity}");
        std::thread::yield_now();
    }
    act(&opener, "FINISH", Value::Null);
    let emitted = opener_entity(&opener)["got"]["emitted"].to_string();
    assert!(emitted.contains("WROTE") && !emitted.contains("DENIED"), "{emitted}");
}

#[test]
fn a_guest_answer_whose_emitting_trait_does_not_resolve_is_not_delivered_and_reports_the_fault() {
    let (opener, _handles, _) = telling_opener_with(None, Some("ana"), true, true);
    act_refusable(&opener, "TELL");
    let entity = opener_entity(&opener);
    assert!(entity["got"].is_null() && entity["refused"].to_string().contains("does not resolve"), "{entity}");
}

#[test]
fn control_the_guest_programs_own_step_still_acts_as_the_program() {
    let (guest, _sink, _handles) = served(program_writer());
    let outcomes = crate::support::door::run(&guest.program_turn(), "Writer", None, "WRITE", Value::Null).unwrap();
    let last = outcomes.iter().rev().find(|(name, _)| name == "Writer").map(|(_, result)| result.new_state.to_string());
    assert_eq!(last.as_deref(), Some("wrote"));
}

#[test]
fn control_an_identity_an_opener_puts_in_its_payload_changes_no_judge() {
    let (opener, _handles) = telling_opener(Some("ana"), true);
    let (owners, who, ..) = told(&opener, "TELL_NAMING");
    assert_eq!((owners, who.as_str()), (vec!["ana".to_string(), "cy".to_string()], "ana"));
}

#[test]
fn with_no_viewer_a_guest_answers_only_what_anyone_reads() {
    let (opener, _handles) = telling_opener(None, true);
    let (owners, ..) = told(&opener, "TELL");
    assert_eq!(owners, vec!["cy".to_string()]);
}

#[test]
fn a_host_less_guest_step_and_answer_are_the_askers_viewer_as_a_hosted_guests_are() {
    let (opener, _handles) = telling_opener(Some("ana"), false);
    let (owners, who, ..) = told(&opener, "TELL");
    assert_eq!((owners, who.as_str()), (vec!["ana".to_string(), "cy".to_string()], "ana"));
}

#[test]
fn a_host_less_guests_persona_is_the_session_that_opened_it_alone() {
    let (opener, _handles) = telling_opener_in(Some("tab"), Some("ana"), false);
    let tab = Caller::session(Some("tab"));
    persona_from(&opener, tab, "SIGN", "bo");
    let (owners, who, ..) = told_from(&opener, tab, "TELL");
    assert_eq!((owners, who.as_str()), (vec!["bo".to_string(), "cy".to_string()], "bo"));
}

#[test]
fn a_persona_one_asker_signed_in_is_no_other_askers_in_a_host_less_program_owned_guest() {
    let (opener, _handles) = telling_opener(Some("ana"), false);
    opener.host_turn(Some("bo")).bind_test_identity(from_json_value(&json!({ "id": "bo" })).unwrap());
    persona_from(&opener, Caller::asker("ana"), "SIGN", "dee");
    let (owners, who, ..) = told_from(&opener, Caller::asker("bo"), "TELL");
    assert_eq!((owners, who.as_str()), (vec!["bo".to_string(), "cy".to_string()], "bo"));
    let (owners, who, ..) = told_from(&opener, Caller::asker("nobody"), "TELL");
    assert_eq!((owners, who.as_str()), (vec!["cy".to_string()], "anonymous"));
}

#[test]
fn control_an_identity_in_the_payload_changes_no_judge_of_a_host_less_guest() {
    let (opener, _handles) = telling_opener(Some("ana"), false);
    let (owners, who, ..) = told(&opener, "TELL_NAMING");
    assert_eq!((owners, who.as_str()), (vec!["ana".to_string(), "cy".to_string()], "ana"));
}

/// A guest whose `Walker` runs `walk` on `WALK`, opens `@payload.program` on `OPEN_INNER` and keeps what it hears.
fn asking_walker(walk: serde_json::Value) -> serde_json::Value {
    json!({ "name": "asking", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }] },
        "orbitals": [{ "name": "Back",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Walker", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN_INNER", "effects": [["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.inner", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "WALK", "effects": [walk] },
                    { "from": "idle", "to": "idle", "event": "SUBMITTED", "effects": [["set", "@entity.heard", "@payload.value"], ["set", "@entity.seen", "@user.id"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }] } }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Walker" }] }] }] })
}

fn submit_into_inner() -> serde_json::Value {
    // A step reads the stored row, not what a dispatch set in the frame, so the handle travels in its payload.
    json!(["kernel/submit", "@payload.inner", [{ "commit": { "trait": "Walker", "from": "idle", "event": "WALK", "payload": {} } }], { "key": "inner", "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }])
}

/// A host-served opener holding the host-less guest `program`.
fn opener_of_host_less(program: serde_json::Value) -> (Arc<RuntimeKernel>, Arc<RuntimeKernel>) {
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "osGrants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }] },
        "orbitals": [{ "name": "Main",
            "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/open", "@payload.program", { "grants": { "kernel": [{ "target": "guest", "kinds": ["spawn", "step"] }] }, "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.got", ["kernel/step", "@entity.guest", "@payload.request"]]] },
                    { "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["kernel/submit", "@entity.guest", [{ "commit": "@payload.commit" }], { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "SUBMITTED", "effects": [["set", "@entity.got", "@payload.value"]] }] } }] }]
    }))
    .unwrap();
    let (opener, sink, handles) = served(opener);
    std::mem::forget((sink, handles));
    let open = from_json_value(&json!({ "program": program })).unwrap();
    crate::support::door::run(&opener.program_turn(), "Opener", None, "OPEN", open).unwrap();
    let entity = opener_entity(&opener);
    let handle = entity["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {entity}"));
    let guest = opener.guest_kernel(handle).expect("the guest is open");
    (opener, guest)
}

/// The guest `Walker`'s `field` once it is set, the guest's queue served until then.
fn walker_hears(guest: &RuntimeKernel, session: Option<&str>, field: &str) -> serde_json::Value {
    let until = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        guest.settle_host_work();
        let held = serde_json::to_value(&guest.host_turn(session).snapshot_trait("Walker", None).entity).unwrap()[field].clone();
        if !held.is_null() {
            return held;
        }
        if std::time::Instant::now() >= until {
            let walker = guest.host_turn(session).snapshot_trait("Walker", None);
            panic!("the guest never heard `{field}`: Walker state {}, row {}", walker.state, serde_json::to_value(&walker.entity).unwrap());
        }
        std::thread::yield_now();
    }
}

/// `body` bounded to 5 s: a regression fails, never hangs.
fn within_five_seconds(body: impl FnOnce() + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        body();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(5)).expect("the body hung or failed");
}

/// The host-less guest holding its own guest [`walking_program`], and that inner guest.
fn guest_with_inner() -> (Arc<RuntimeKernel>, Arc<RuntimeKernel>, Arc<RuntimeKernel>, serde_json::Value) {
    let (opener, guest) = opener_of_host_less(asking_walker(submit_into_inner()));
    let program = from_json_value(&json!({ "program": serde_json::to_value(walking_program()).unwrap() })).unwrap();
    crate::support::door::run(&guest.program_turn(), "Walker", None, "OPEN_INNER", program).unwrap();
    let handle = walker_hears(&guest, None, "inner");
    let inner = guest.guest_kernel(handle.as_str().expect("a handle")).expect("the inner guest is open");
    let handle = json!(handle.as_str());
    (opener, guest, inner, handle)
}

fn walk_commit(inner: &serde_json::Value, session: Option<&str>) -> Value {
    let mut commit = json!({ "trait": "Walker", "from": "idle", "event": "WALK", "payload": { "inner": inner } });
    if let Some(session) = session {
        commit["session"] = json!(session);
    }
    from_json_value(&json!({ "commit": commit })).unwrap()
}

// EXEC-CONC-1: a host-less guest's keyed work is answered later, as a message to the row that asked.
#[test]
fn a_host_less_guests_keyed_commit_into_its_own_guest_lands_and_its_completion_is_heard() {
    within_five_seconds(|| {
        let (opener, guest, inner, handle) = guest_with_inner();
        crate::support::door::run(&opener.program_turn(), "Opener", None, "SUBMIT", walk_commit(&handle, None)).unwrap();
        let heard = walker_hears(&guest, None, "heard");
        assert!(heard["answers"][0]["step"].is_object(), "the inner commit answered: {heard}");
        assert_eq!(inner.program_turn().snapshot_trait("Walker", None).state, "touched");
    });
}

/// What the boot `Walker` heard of the row its keyed commit's completion creates (`@create server`), the commit
/// submitted by an opener run in `session` (`None`: its signed-out program session).
fn created_by_a_host_less_keyed_completion(session: Option<&'static str>) -> serde_json::Value {
    let mut program = asking_walker(submit_into_inner());
    let orbital = &mut program["orbitals"][0];
    orbital["auxiliaryEntities"] = json!([
        { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        { "name": "Note", "persistence": "persistent", "collection": "notes", "read_policy": true, "update_policy": true, "delete_policy": true,
          "access_waivers": { "create_server": "the program's own rows" }, "fields": [{ "name": "id", "type": "string" }, { "name": "body", "type": "string" }] }
    ]);
    for transition in orbital["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap() {
        if transition["event"] == "SUBMITTED" {
            transition["effects"] = json!([["persist", "create", "Note", { "body": "hi" }, { "emit": { "success": "WROTE", "failure": "NOT_WRITTEN" } }]]);
        }
    }
    orbital["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().extend([
        json!({ "from": "idle", "to": "idle", "event": "WROTE", "effects": [["set", "@entity.heard", "wrote"]] }),
        json!({ "from": "idle", "to": "idle", "event": "NOT_WRITTEN", "effects": [["set", "@entity.heard", "refused"]] }),
    ]);
    // With no viewer's session the guest's asking trait states it is the program.
    if session.is_none() {
        stated_program(&mut program["orbitals"][0]["traits"][0]);
    }
    let (opener, mut guest) = opener_of_host_less(program.clone());
    let turn = || match session {
        Some(session) => opener.host_turn(Some(session)),
        None => opener.program_turn(),
    };
    let asking = || serde_json::to_value(&turn().snapshot_trait("Opener", None).entity).unwrap();
    if session.is_some() {
        // The asking session holds its own opener row, so it opens its own guest of the same program.
        crate::support::door::run(&turn(), "Opener", None, "OPEN", from_json_value(&json!({ "program": program })).unwrap()).unwrap();
        let entity = asking();
        let handle = entity["guest"].as_str().unwrap_or_else(|| panic!("the visitor's guest opened: {entity}"));
        guest = opener.guest_kernel(handle).expect("the visitor's guest is open");
    }
    let inner_program = from_json_value(&json!({ "program": serde_json::to_value(walking_program()).unwrap() })).unwrap();
    crate::support::door::run(&guest.program_turn(), "Walker", None, "OPEN_INNER", inner_program).unwrap();
    let handle = walker_hears(&guest, None, "inner");
    let inner = guest.guest_kernel(handle.as_str().expect("a handle")).expect("the inner guest is open");
    crate::support::door::run(&turn(), "Opener", None, "SUBMIT", walk_commit(&json!(handle.as_str()), None)).unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(4);
    loop {
        guest.settle_host_work();
        let walker = guest.program_turn().snapshot_trait("Walker", None);
        let row = serde_json::to_value(&walker.entity).unwrap();
        if !row["heard"].is_null() {
            return row["heard"].clone();
        }
        if std::time::Instant::now() >= until {
            let asked = inner.program_turn().snapshot_trait("Walker", None);
            panic!(
                "the completion never landed: the asking step answered {}; Walker {} {row}; inner Walker {} {}",
                asking(), walker.state, asked.state, serde_json::to_value(&asked.entity).unwrap()
            );
        }
        std::thread::yield_now();
    }
}

// G-ORBITAL-CORE-611
#[test]
fn a_signed_out_visitors_host_less_keyed_completion_on_a_guest_boot_trait_creates_nothing() {
    within_five_seconds(|| assert_eq!(created_by_a_host_less_keyed_completion(Some("visitor")), json!("refused")));
}

#[test]
fn control_a_program_steps_host_less_keyed_completion_on_a_guest_boot_trait_creates_the_row() {
    within_five_seconds(|| assert_eq!(created_by_a_host_less_keyed_completion(None), json!("wrote")));
}

// A contained step's `os/` ask is refused, never handed to a driver that could run it.
#[test]
fn a_contained_steps_unkeyed_os_wait_is_refused() {
    within_five_seconds(|| {
        let wait = json!(["os/wait", 7, { "emit": { "success": "SUBMITTED", "failure": "REFUSED" } }]);
        let (opener, _guest) = opener_of_host_less(asking_walker(wait));
        let commit = from_json_value(&json!({ "commit": { "trait": "Walker", "from": "idle", "event": "WALK", "payload": {} } })).unwrap();
        crate::support::door::run(&opener.program_turn(), "Opener", None, "SUBMIT", commit).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(4);
        while opener_entity(&opener)["got"].is_null() {
            assert!(std::time::Instant::now() < until, "the opener never heard its commit");
            std::thread::yield_now();
        }
        let got = opener_entity(&opener)["got"].clone();
        let emits = got["answers"][0]["step"]["emits"].as_array().cloned().unwrap_or_default();
        assert!(emits.iter().any(|emit| emit["event"] == "REFUSED") && !emits.iter().any(|emit| emit["event"] == "SUBMITTED"), "{got}");
    });
}

#[test]
fn a_stepped_guest_atom_that_opens_its_own_guest_gets_it() {
    within_five_seconds(|| {
        let walk = json!(["program/open", "@payload.program", { "integrations": "live" },{ "emit": { "success": "OPENED", "failure": "REFUSED" } }]);
        let (opener, _guest) = opener_of_host_less(asking_walker(walk));
        let commit = from_json_value(&json!({ "commit": { "trait": "Walker", "from": "idle", "event": "WALK", "payload": { "program": serde_json::to_value(walking_program()).unwrap() } } })).unwrap();
        crate::support::door::run(&opener.program_turn(), "Opener", None, "SUBMIT", commit).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(4);
        while opener_entity(&opener)["got"].is_null() {
            assert!(std::time::Instant::now() < until, "the opener never heard its commit");
            std::thread::yield_now();
        }
        let got = opener_entity(&opener)["got"].clone();
        let emits = got["answers"][0]["step"]["emits"].as_array().cloned().unwrap_or_default();
        assert!(emits.iter().any(|emit| emit["event"] == "OPENED"), "the stepped guest's open answered: {got}");
    });
}

// Control: a dry step keeps nothing, so it cannot wait for a later completion.
#[test]
fn a_frame_that_cannot_park_is_still_refused_guest_work_naming_its_op() {
    within_five_seconds(|| {
        let (opener, _guest, inner, handle) = guest_with_inner();
        let request = from_json_value(&json!({ "request": { "trait": "Walker", "from": "idle", "event": "WALK", "payload": { "inner": handle } } })).unwrap();
        crate::support::door::run(&opener.program_turn(), "Opener", None, "STEP", request).unwrap();
        let got = opener_entity(&opener)["got"].clone();
        assert!(got.to_string().contains("kernel/submit: this host starts no guest kernels"), "{got}");
        assert_ne!(inner.program_turn().snapshot_trait("Walker", None).state, "touched", "{got}");
    });
}

type TracedOpener = (Arc<RuntimeKernel>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>, String);

/// A served opener that asked to open `program` with `program/open`'s `trace` as given (`None`: no such option).
fn opening_with_trace(program: serde_json::Value, trace: Option<serde_json::Value>) -> (Arc<RuntimeKernel>, Arc<KernelCompletionSink>, Arc<orbital_core_runtime::os_host::OsHandles>) {
    let mut options = json!({ "integrations": "live" });
    if let Some(trace) = trace {
        options["trace"] = trace;
    }
    let on = |event: &str, effects: serde_json::Value| json!({ "from": "idle", "to": "idle", "event": event, "effects": effects });
    let routes = |success: &str| json!({ "emit": { "success": success, "failure": "REFUSED" } });
    let opener: OrbitalSchema = from_json_value(&json!({
        "name": "Opener", "typeContractVersion": 1,
        "orbitals": [{ "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Opener", "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    on("OPEN", json!([["program/open", "@payload.program", options, routes("OPENED")]])),
                    on("OPENED", json!([["set", "@entity.guest", "@payload.value.guest"]])),
                    on("REFUSED", json!([["set", "@entity.refused", "@payload"]])),
                    on("TELL", json!([["program/dispatch", "Sender.SEND_TOUCH", { "key": "k" }, { "guest": "@entity.guest" }, routes("TOLD")]])),
                    on("TOLD", json!([["set", "@entity.told", true]]))
                ] } }] }]
    }))
    .unwrap();
    let (opener, sink, handles) = served(opener);
    answered(&opener, "OPEN", from_json_value(&json!({ "program": program })).unwrap());
    (opener, sink, handles)
}

/// [`opening_with_trace`] for an open that succeeds, and the guest's handle.
fn traced_opener(program: serde_json::Value, trace: Option<serde_json::Value>) -> TracedOpener {
    let (opener, sink, handles) = opening_with_trace(program, trace);
    let entity = opener_entity(&opener);
    let handle = entity["guest"].as_str().unwrap_or_else(|| panic!("the guest opened: {entity}")).to_string();
    (opener, sink, handles, handle)
}

fn plain_guest() -> serde_json::Value {
    serde_json::to_value(guest_program()).unwrap()
}

fn traced() -> Option<serde_json::Value> {
    Some(json!({ "capacity": 64, "everyMs": 1000 }))
}

// The opener reads its guest's hops: a dispatch it sends keeps the opener's operation, and one begun in the guest is
// numbered by the guest's kernel.
#[test]
fn an_opener_reads_the_hops_of_the_guest_it_opened_with_trace() {
    within_five_seconds(|| {
        let (opener, _sink, _handles, handle) = traced_opener(plain_guest(), traced());
        let hops = opener.program_turn().guest_trace_source(&handle).unwrap();
        // What the open itself wrote.
        hops.take_all();
        // The opener's work is numbered only while its own hops are read.
        let opener_reader = opener.hop_feed().subscribe(std::num::NonZeroUsize::new(64).unwrap(), Box::new(|| {}));
        act(&opener, "TELL", Value::Null);
        let told = hops.take_all().expect("the guest's dispatch wrote hops").hops;
        let opener_ops: Vec<_> = opener_reader.take_all().into_iter().flat_map(|batch| batch.hops).filter_map(|hop| hop.op).collect();
        assert!(!told.is_empty(), "the guest's dispatch wrote hops");
        assert!(told.iter().all(|hop| hop.op.is_some_and(|op| op.kernel() == 0 && opener_ops.contains(&op))), "{told:?} opener: {opener_ops:?}");

        let guest = opener.guest_kernel(&handle).expect("the guest is open");
        crate::support::door::run(&guest.program_turn(), "Sender", None, "SEND_TOUCH", from_json_value(&json!({ "key": "own" })).unwrap()).unwrap();
        let own = hops.take_all().expect("the guest's own dispatch wrote hops").hops;
        assert!(own.iter().all(|hop| hop.op.is_some_and(|op| op.kernel() == 1)), "{own:?}");
    });
}

#[test]
fn a_reader_that_subscribes_after_the_open_reads_the_hops_of_the_boot_mount() {
    within_five_seconds(|| {
        let mut program = plain_guest();
        program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "from": "idle", "to": "idle", "event": "INIT" }));
        let (opener, _sink, _handles, handle) = traced_opener(program, traced());
        let hops = opener.program_turn().guest_trace_source(&handle).unwrap();
        let opened = hops.take_all().expect("the open wrote hops").hops;
        assert!(opened.iter().any(|hop| hop.trait_name.as_deref() == Some("Sender") && hop.event.as_deref() == Some("INIT")), "{opened:?}");
    });
}

/// EXEC-TRACE-6: a guest's hops go to its opener alone, one reader at a time.
#[test]
fn a_guests_hops_are_refused_to_another_session_a_second_reader_and_without_trace() {
    within_five_seconds(|| {
        let (opener, _sink, _handles, handle) = traced_opener(plain_guest(), traced());
        let Err(refused) = opener.host_turn(Some("other")).guest_trace_source(&handle) else {
            panic!("another session read the guest's hops");
        };
        assert!(refused.contains("belongs to the session that opened it"), "{refused}");
        let reader = opener.program_turn().guest_trace_source(&handle).unwrap();
        let Err(refused) = opener.program_turn().guest_trace_source(&handle) else {
            panic!("two readers took the guest's hops");
        };
        assert!(refused.contains("already has a reader"), "{refused}");
        drop(reader);
        assert!(opener.program_turn().guest_trace_source(&handle).is_ok());

        let (opener, _sink, _handles, handle) = traced_opener(plain_guest(), None);
        let Err(refused) = opener.program_turn().guest_trace_source(&handle) else {
            panic!("a guest opened without trace gave its hops");
        };
        assert!(refused.contains("not opened with `trace: { capacity, everyMs }`"), "{refused}");
    });
}

#[test]
fn a_trace_option_without_a_positive_capacity_opens_no_guest() {
    within_five_seconds(|| {
        let bad = [
            json!({ "capacity": 0 }),
            json!({ "capacity": -1 }),
            json!({ "capacity": 1.5 }),
            json!({}),
            json!({ "capacity": 64 }),
            json!({ "capacity": 64, "everyMs": 0 }),
            json!({ "capacity": 0, "everyMs": 1 }),
            json!({ "capacity": 64, "everyMs": 1, "extra": 1 }),
            json!(true),
        ];
        for trace in bad {
            let (opener, _sink, _handles) = opening_with_trace(plain_guest(), Some(trace.clone()));
            let entity = opener_entity(&opener);
            assert_eq!(entity["refused"]["kind"], "invalid", "{trace}: {entity}");
            assert!(entity["refused"].to_string().contains("`trace` is `{ capacity, everyMs }`"), "{trace}: {entity}");
            assert!(entity["guest"].is_null(), "{trace}: {entity}");
        }
    });
}

// EXEC-FIELD-3: the completion runs as the run that asked, not as a fresh program session.
#[test]
fn a_parked_guest_commits_completion_runs_as_the_asking_runs_viewer() {
    within_five_seconds(|| {
        let (opener, guest, _inner, handle) = guest_with_inner();
        guest.host_turn(Some("visitor")).bind_test_identity(from_json_value(&json!({ "id": "ana" })).unwrap());
        crate::support::door::run(&opener.program_turn(), "Opener", None, "SUBMIT", walk_commit(&handle, Some("visitor"))).unwrap();
        assert_eq!(walker_hears(&guest, None, "seen"), json!("ana"));
    });
}
