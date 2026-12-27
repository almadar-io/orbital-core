//! EXEC-SEED-7 / EXEC-CONC-12: an ask made under a route mount's lineage completes as a message to its owner, as any
//! other ask does: the host's call hands it over and returns, and the mount's ticket stays open until it has run.
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::mount_barrier::MountLineage;
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{PostTo, RouteMount};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(30);

/// `Waiter` asks a keyed `os/wait` on `WAIT`; `Outer` does nothing on `TOUCH`.
fn program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "mount-calls", "typeContractVersion": 1, "orbitals": [
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
            { "name": "Waiter", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                  "events": [{ "key": "WAIT", "name": "WAIT" }, { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                  "transitions": [
                      { "from": "idle", "to": "idle", "event": "WAIT", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]] },
                      { "from": "idle", "to": "idle", "event": "WAITED" },
                      { "from": "idle", "to": "idle", "event": "WAIT_FAILED" }] } },
            { "name": "Outer", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "TOUCH" }] } }],
          "pages": [] }
    ] }))
    .unwrap()
}

struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    ran: Arc<Mutex<Vec<String>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

/// The program on a kernel whose host runs its owners: every keyed, routed `os/*` ask defers and is recorded with its
/// call site, and every completion's dispatch is reported by its event.
fn served() -> Served {
    served_on(program())
}

fn served_on(schema: OrbitalSchema) -> Served {
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
    kernel.register_schema(schema).unwrap();
    let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
    let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
        store,
        Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
        orbital_core_runtime::os_host::OsGrants::default(),
        handles.clone(),
    ));
    let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
    let answer: Arc<dyn CompletionAnswerer> = {
        let asked = Arc::clone(&asked);
        crate::support::answers(move |ask: &_, request: &IoRequest| match request {
            IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                asked.lock().unwrap().push((key.clone(), site.clone()));
                IoAnswer::ServiceDeferred
            }
            other => native.answer(ask, other),
        })
    };
    let ran: Arc<Mutex<Vec<String>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let ran = Arc::clone(&ran);
        Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {
            ran.lock().unwrap().push(event.to_string());
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, ran, _handles: handles }
}

fn within_bound(ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + BOUND;
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn until(what: &str, ready: impl Fn() -> bool) {
    assert!(within_bound(ready), "never reached: {what}");
}

fn joined<T>(what: &str, handle: std::thread::JoinHandle<T>) -> T {
    until(what, || handle.is_finished());
    handle.join().unwrap()
}

fn passes(schedule: &Schedule, point: &str) -> usize {
    schedule.passed().iter().filter(|p| p.as_str() == point).count()
}

/// Let each kernel stopped at a point pass, one at a time, until one is stopped at `point` (left stopped there).
fn step_until_parked_at(schedule: &Schedule, point: &str) {
    loop {
        let parked = schedule.await_parked(1);
        if parked.iter().any(|p| p == point) {
            return;
        }
        let next = parked[0].clone();
        let before = passes(schedule, &next);
        schedule.allow(&next);
        until(&format!("{next} passed"), || passes(schedule, &next) > before);
    }
}

/// `Waiter`'s `WAIT` run to its end in `lineage`, as a route mount's `$MOUNT` work runs: its deferred ask.
fn wait_in(served: &Served, lineage: &Arc<MountLineage>) -> (String, CallSite) {
    let scope = served.sink.begin_dispatch_in(None, Some(Arc::clone(lineage)));
    let answer = Arc::clone(&served.answer);
    let ask = |request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request);
    served
        .kernel
        .program_turn().start_dispatch("Waiter", None, "WAIT", Value::Null, None, None)
        .and_then(|progress| drive_blocking(&served.kernel, progress, &ask))
        .expect("WAIT ran to its end");
    drop(scope);
    until("the wait was deferred", || !served.asked.lock().unwrap().is_empty());
    served.asked.lock().unwrap()[0].clone()
}

fn complete_on_a_thread(served: &Served, (key, site): (String, CallSite)) -> std::thread::JoinHandle<()> {
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap())))
}

fn waited(served: &Served) -> bool {
    served.ran.lock().unwrap().iter().any(|event| event == "WAITED")
}

// EXEC-CONC-12: a completion of an ask a mount's work made is a message to its owner, never run on the host's thread:
// while that owner is inside another unit the host's call returns, the completion waits, and the mount's ticket stays
// open until it has run.
#[test]
fn a_completion_made_under_a_mount_lineage_waits_in_its_owners_mailbox_while_that_owner_is_inside_another_unit() {
    let served = served();
    let lineage = Arc::new(MountLineage::default());
    let asked = wait_in(&served, &lineage);
    assert_eq!(lineage.open_tickets(), 1, "the mount's deferred ask holds a ticket");
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    for index in 0..16 {
        schedule.let_pass(&format!("scheduler-{index}"));
    }
    let touch = {
        let kernel = Arc::clone(&served.kernel);
        std::thread::spawn(move || crate::support::door::run(&kernel.program_turn(), "Outer", None, "TOUCH", Value::Null).map(|_| ()).map_err(|e| e.to_string()))
    };
    step_until_parked_at(&schedule, "program:unit-begin");
    let completer = complete_on_a_thread(&served, asked);
    let returned = within_bound(|| completer.is_finished());
    if !returned {
        schedule.run_free();
    }
    assert!(returned, "the host's completion call ran the mount's completion on its own thread, behind the owner's held unit");
    assert!(!waited(&served), "the completion stepped while its owner was inside another unit");
    assert!(lineage.open_tickets() > 0, "the mount settled before its completion ran");
    schedule.run_free();
    assert_eq!(joined("the held dispatch ended", touch), Ok(()));
    until("the completion ran and closed the mount's ticket", || lineage.open_tickets() == 0);
    assert!(waited(&served));
}

// Control: with the owner idle, the completion runs and the mount's ticket closes.
#[test]
fn control_a_completion_made_under_a_mount_lineage_with_its_owner_idle_runs_and_settles_the_mount() {
    let served = served();
    let lineage = Arc::new(MountLineage::default());
    let asked = wait_in(&served, &lineage);
    joined("the completion call returned", complete_on_a_thread(&served, asked));
    until("the completion ran and closed the mount's ticket", || lineage.open_tickets() == 0);
    assert!(waited(&served));
}

fn wait_from_another_thread(served: &Served, lineage: Option<&Arc<MountLineage>>) {
    let scope = served.sink.begin_dispatch_in(None, lineage.cloned());
    let answer = Arc::clone(&served.answer);
    let (kernel, scope) = (&served.kernel, &scope);
    let parked = kernel.program_turn().start_dispatch("Waiter", None, "WAIT", Value::Null, None, None).expect("WAIT started");
    std::thread::scope(|threads| {
        threads
            .spawn(move || drive_blocking(kernel, parked, &|request: &IoRequest| scope.answer(&|inner| answer.answer(&orbital_core_runtime::kernel::Answering::outside(), inner), request)).expect("WAIT ran to its end"))
            .join()
            .unwrap();
    });
}

// EXEC-SEED-7: the mount a dispatch is begun in is the dispatch's, not its thread's: an ask its run makes after it was
// handed to another thread still holds the mount's ticket, and the mount settles only once that ask's completion has run.
#[test]
fn an_ask_made_by_a_mounts_dispatch_driven_on_another_thread_still_holds_the_mount_until_its_completion_runs() {
    let served = served();
    let lineage = Arc::new(MountLineage::default());
    wait_from_another_thread(&served, Some(&lineage));
    until("the wait was deferred", || !served.asked.lock().unwrap().is_empty());
    assert_eq!(lineage.open_tickets(), 1, "the ask made on another thread does not count on its dispatch's mount");
    let asked = served.asked.lock().unwrap()[0].clone();
    joined("the completion call returned", complete_on_a_thread(&served, asked));
    until("the completion ran and closed the mount's ticket", || lineage.open_tickets() == 0);
    assert!(waited(&served));
}

// Control: a dispatch begun in no mount holds no mount's ticket, whichever thread drives it: a mount open beside it counts
// nothing for its ask, and its completion still runs.
#[test]
fn control_an_ask_made_outside_any_mount_counts_on_none() {
    let served = served();
    let beside = Arc::new(MountLineage::default());
    let _open = served.sink.begin_dispatch_in(None, Some(Arc::clone(&beside)));
    wait_from_another_thread(&served, None);
    until("the wait was deferred", || !served.asked.lock().unwrap().is_empty());
    assert_eq!(beside.open_tickets(), 0, "an ask made outside any mount counted on one");
    let asked = served.asked.lock().unwrap()[0].clone();
    joined("the completion call returned", complete_on_a_thread(&served, asked));
    until("the completion ran", || waited(&served));
}

/// `Page` seeds on `/desk` and `Seeder` hears the route's `$MOUNT`, running `heard`.
fn desk(heard: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({ "name": "desk", "typeContractVersion": 1, "orbitals": [{
        "name": "Desk",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Page", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }],
                "transitions": [{ "from": "idle", "to": "ready", "event": "INIT" }] } },
            { "name": "Seeder", "linkedEntity": "Note", "listens": [{ "event": "$MOUNT", "triggers": "SEED_PAGE" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waited" }],
                "events": [{ "key": "SEED_PAGE", "name": "Seed page", "payloadSchema": [{ "name": "route", "type": "string", "required": true }] },
                           { "key": "WAITED", "name": "WAITED" }, { "key": "WAIT_FAILED", "name": "WAIT_FAILED" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "SEED_PAGE", "effects": heard },
                    { "from": "idle", "to": "waited", "event": "WAITED" },
                    { "from": "idle", "to": "idle", "event": "WAIT_FAILED" }] } },
            { "name": "Outer", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "TOUCH" }] } }],
        "pages": [{ "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Page" }] }] }] }))
    .unwrap()
}

fn asking_desk() -> Served {
    served_on(desk(json!([["os/wait", 7, { "key": "w", "emit": { "success": "WAITED", "failure": "WAIT_FAILED" } }]])))
}

/// `Outer`'s `TOUCH` from a thread of its own: it ends only if the program's mailbox is free.
fn touch_outer(served: &Served) {
    let kernel = Arc::clone(&served.kernel);
    let touch = std::thread::spawn(move || crate::support::door::run(&kernel.program_turn(), "Outer", None, "TOUCH", Value::Null).map(|_| ()).map_err(|e| e.to_string()));
    assert_eq!(joined("the program's next message ran while the mount waits", touch), Ok(()), "the mailbox is free");
}

type Mounted = Result<DispatchOutcomes, DispatchError>;

/// `/desk` posted to the program's mailbox; its one reply arrives on the channel.
fn mount_desk(served: &Served) -> std::sync::mpsc::Receiver<Mounted> {
    let seed = MountSeed { r#trait: "Page".to_string(), event: LifecycleEvent::Init };
    let mount = RouteMount { owed: Default::default(), route: Some("/desk".to_string()), crumb: None, seeds: vec![seed], entity_id: None, payload: Value::Null, locale: None, viewer: None };
    let (sent, reply) = std::sync::mpsc::channel();
    served.kernel.post_route_mount(&served.kernel.program_turn(), mount, None, None, PostTo::Program).when_ready(move |mounted| {
        let _ = sent.send(mounted);
    });
    reply
}

fn state_of(served: &Served, name: &str) -> String {
    served.kernel.program_turn().get_state(name, None).map_or_else(|| "idle".to_string(), |state| state.current_state)
}

// EXEC-SEED-7, EXEC-CONC-9a: a route mount whose `$MOUNT` work has an ask open holds no thread and no mailbox: the post
// returns, the program's next message runs, and the reply lands only after the ask's completion has run.
#[test]
fn a_route_mount_parks_until_its_lineage_settles() {
    let served = asking_desk();
    let reply = mount_desk(&served);
    until("the wait was deferred", || !served.asked.lock().unwrap().is_empty());
    touch_outer(&served);
    assert!(reply.try_recv().is_err(), "the mount answered with its ask still open");
    let asked = served.asked.lock().unwrap()[0].clone();
    joined("the completion call returned", complete_on_a_thread(&served, asked));
    reply.recv_timeout(BOUND).expect("the mount answered").expect("the mount ran");
}

// Control: a mount that leaves no ask open answers with no completion from anyone.
#[test]
fn control_a_mount_with_no_open_lineage_runs_straight_through() {
    let served = served_on(desk(json!([["log", "heard"]])));
    let reply = mount_desk(&served);
    reply.recv_timeout(BOUND).expect("the mount answered").expect("the mount ran");
    assert!(served.asked.lock().unwrap().is_empty());
    assert_eq!(state_of(&served, "Page"), "ready");
}

// EXEC-SEED-7: the seeds run once the lineage has settled, after the completion of the `$MOUNT` work's ask.
#[test]
fn seeds_run_after_the_lineage_settles() {
    let served = asking_desk();
    let reply = mount_desk(&served);
    until("the wait was deferred", || !served.asked.lock().unwrap().is_empty());
    touch_outer(&served);
    assert_eq!(state_of(&served, "Page"), "idle", "the seeds ran with the mount's ask open");
    let asked = served.asked.lock().unwrap()[0].clone();
    joined("the completion call returned", complete_on_a_thread(&served, asked));
    let outcomes = reply.recv_timeout(BOUND).expect("the mount answered").expect("the mount ran");
    let order: Vec<&str> = outcomes.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!((order.first(), order.last()), (Some(&"Seeder"), Some(&"Page")), "{order:?}");
    assert_eq!((state_of(&served, "Seeder"), state_of(&served, "Page")), ("waited".to_string(), "ready".to_string()));
}
