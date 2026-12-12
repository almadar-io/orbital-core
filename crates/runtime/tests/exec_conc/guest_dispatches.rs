//! P-058: a guest's dispatch begun on a thread already inside a run is judged by the guest's own owners. A scheduler
//! thread running its opener's owner's turn steps in none of the guest's kernels, so the dispatch is a message to the guest's
//! mailbox and the opener's turn waits on the reply, compensated; a guest that calls back into its opener runs where it
//! is, counted, since the opener's turn would wait holding what the call back needs.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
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
    let answer: Arc<CompletionAnswerer> = Arc::new(move |request: &IoRequest| native.answer(request));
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
    let start: DispatchStart = Box::new(move |_| {
        let payload: Value = from_json_value(&json!({ "key": key })).unwrap();
        let inner: DispatchStart = Box::new(move |turn| turn.start_dispatch("Sender", None, "SEND_TOUCH", payload, None, None));
        let from = match guest.program_turn().send_guest_dispatch(ViewerDispatch::new(None, None, inner), calls_back) {
            Ok(reply) => FromOpener::Sent(reply.wait().map_err(|e| e.to_string())),
            Err(_) => FromOpener::RunHere,
        };
        let _ = tx.send(from);
        Ok(Progress::Done(Vec::new()))
    });
    let reply = opener.program_turn().send_program_dispatch(ViewerDispatch::new(None, None, start)).unwrap_or_else(|_| panic!("the opener's dispatch was not sent to its mailbox"));
    reply.wait().expect("the opener's turn ended");
    rx.recv_timeout(BOUND).expect("the opener's turn handed the guest its dispatch")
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
                    { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.got", ["kernel/step", "@entity.guest", "@payload.request"]]] }] } }] }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
    kernel.register_schema(opener).unwrap();
    let opener = kernel;
    let guest = serde_json::to_value(guest_program()).unwrap();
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
