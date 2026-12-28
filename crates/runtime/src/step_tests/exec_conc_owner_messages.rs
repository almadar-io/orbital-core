//! EXEC-CONC-10 owner messages, pinned to Erlang's guarantees before the message passing changes: an owner handles one
//! message at a time, messages from one sender to one receiver are handled in the order sent, and a message to an owner
//! that ended is dropped without effect. Order is decided by a controlled schedule, never by time.
use crate::support::served::served_with;
use crate::support::identity;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::{DispatchClock, KernelConfig};
use orbital_core_runtime::kernel::schedule::Schedule;
use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch};
use orbital_core_runtime::kernel::{RuntimeKernel, CROSS_TRAIT_CASCADE_CAP};
use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, DispatchScope, KernelCompletionSink, OsCompletionSink, OsSessionPending};
use orbital_core_runtime::resumable::{drive_blocking, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoRequest};
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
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
        std::thread::yield_now();
    }
}

fn detached(kernel: &RuntimeKernel, trait_name: &str, event: &str, body: serde_json::Value) {
    crate::support::door::run(&kernel.detached_turn(), trait_name, None, event, payload(body)).unwrap();
}

fn line_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.program_turn().get_state("Line", Some(row)).map(|s| s.current_state).unwrap_or_default()
}

fn label_of(point: &str) -> String {
    point.split(':').next().unwrap_or_default().to_string()
}

fn only_parked(schedule: &Schedule) -> String {
    let parked = schedule.await_parked(1);
    assert_eq!(parked.len(), 1, "one kernel was expected at a point: {parked:?}");
    parked[0].clone()
}

/// Let the parked kernels pass one point at a time until `done`, asserting that no two are ever stopped at once.
fn one_point_at_a_time(schedule: &Schedule, done: impl Fn() -> bool) {
    while !done() {
        let point = only_parked(schedule);
        let seen = schedule.passed().iter().filter(|p| **p == point).count();
        schedule.allow(&point);
        until(&format!("{point} passed"), || schedule.passed().iter().filter(|p| **p == point).count() > seen);
    }
}

/// Whether `label`'s units never overlap in `passed`: each unit-begin is followed by its unit-end before the next begins.
fn units_alternate(passed: &[String], label: &str) -> bool {
    let own: Vec<&str> = passed
        .iter()
        .filter_map(|p| p.strip_prefix(label).and_then(|rest| rest.strip_prefix(':')))
        .filter(|p| *p == "unit-begin" || *p == "unit-end")
        .collect();
    own.chunks(2).all(|pair| pair[0] == "unit-begin" && pair.get(1).is_none_or(|end| *end == "unit-end"))
}

/// A row `<prefix><n>` of `trait_name` whose place is none of `apart_from`; `None` when the pool has too few places.
fn row_apart(kernel: &Arc<RuntimeKernel>, trait_name: &str, prefix: &str, apart_from: &[Option<usize>]) -> Option<String> {
    (0..512).map(|i| format!("{prefix}{i}")).find(|row| {
        let place = kernel.place_of_site(trait_name, row);
        apart_from.iter().all(|other| *other != place)
    })
}

/// `Desk` (the program's singleton) sends `ONE` or `TWO` to the row `key` of `Line`, or wakes the row `key` of `Relay`,
/// which sends `TWO_R` to the row `target`. `Line`'s state records which arrived first. `STAMP` sends `STAMPED` with
/// `Desk`'s `@now`; `Line` goes to `same` when its own step reads that `@now`, else to `split`.
fn rows_program() -> OrbitalSchema {
    let key = json!([{ "name": "key", "type": "string" }]);
    from_json_value(&json!({ "name": "messages", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "ONE", "scope": "external", "payloadSchema": key },
                        { "event": "TWO", "scope": "external", "payloadSchema": key },
                        { "event": "WAKE", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "target", "type": "string" }] },
                        { "event": "STAMPED", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }, { "name": "at", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "SEND_ONE", "effects": [["emit", "ONE", { "key": "@payload.key" }]] },
                  { "from": "idle", "to": "idle", "event": "SEND_TWO", "effects": [["emit", "TWO", { "key": "@payload.key" }]] },
                  { "from": "idle", "to": "idle", "event": "RELAY", "effects": [["emit", "WAKE", { "key": "@payload.key", "target": "@payload.target" }]] },
                  { "from": "idle", "to": "idle", "event": "STAMP", "effects": [["emit", "STAMPED", { "key": "@payload.key", "at": "@now" }]] }] } },
            { "name": "Relay", "linkedEntity": "Job",
              "emits": [{ "event": "TWO_R", "scope": "external", "payloadSchema": key }],
              "listens": [{ "event": "WAKE", "triggers": "WAKE", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "WAKE", "effects": [["emit", "TWO_R", { "key": "@payload.target" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [
                  { "event": "ONE", "triggers": "ONE", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } },
                  { "event": "TWO", "triggers": "TWO", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } },
                  { "event": "TWO_R", "triggers": "TWO", "key": "@payload.key", "source": { "kind": "trait", "trait": "Relay" } },
                  { "event": "STAMPED", "triggers": "STAMPED", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "one" }, { "name": "two" }, { "name": "both12" }, { "name": "both21" }, { "name": "same" }, { "name": "split" }], "transitions": [
                  { "from": "idle", "to": "one", "event": "ONE" },
                  { "from": "idle", "to": "two", "event": "TWO" },
                  { "from": "one", "to": "both12", "event": "TWO" },
                  { "from": "two", "to": "both21", "event": "ONE" },
                  { "from": "idle", "to": "same", "event": "STAMPED", "guard": ["=", "@payload.at", "@now"] },
                  { "from": "idle", "to": "split", "event": "STAMPED", "guard": ["!=", "@payload.at", "@now"] }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Relay" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

// EXEC-CONC-10 (Erlang: one message at a time): deliveries to one row from two owners are stepped whole, one after the other.
#[test]
fn two_senders_messages_to_one_row_are_stepped_one_after_the_other_never_interleaved() {
    let kernel = served_with(rows_program());
    let relay = kernel.place_of_site("Relay", "r0");
    let Some(y) = row_apart(&kernel, "Line", "y", &[relay]) else {
        eprintln!("skipped: one scheduler cannot hold the relay and the row apart");
        return;
    };
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&kernel, "Desk", "RELAY", json!({ "key": "r0", "target": y }));
    let relayed = only_parked(&schedule);
    schedule.let_pass(&label_of(&relayed));
    schedule.allow(&relayed);
    until("the relay's unit began", || schedule.passed().contains(&relayed));
    // The relay's message is held inside a unit of the row's owner; the program's message is sent to that owner meanwhile.
    let held = only_parked(&schedule);
    assert_ne!(label_of(&held), label_of(&relayed), "the row's owner is not the relay's");
    detached(&kernel, "Desk", "SEND_ONE", json!({ "key": y }));
    one_point_at_a_time(&schedule, || line_state(&kernel, &y).starts_with("both"));
    schedule.run_free();
    assert_eq!(line_state(&kernel, &y), "both21", "the relay's message was stepped whole before the program's");
    assert!(units_alternate(&schedule.passed(), &label_of(&held)), "the row's units overlapped: {:?}", schedule.passed());
}

// Control: the same two deliveries to two rows on two different owners are inside a unit at once.
#[test]
fn control_two_senders_messages_to_rows_on_different_owners_overlap() {
    let kernel = served_with(rows_program());
    let relay = kernel.place_of_site("Relay", "r0");
    let Some(y1) = row_apart(&kernel, "Line", "y", &[relay]) else {
        eprintln!("skipped: too few schedulers");
        return;
    };
    let Some(y2) = row_apart(&kernel, "Line", "z", &[relay, kernel.place_of_site("Line", &y1)]) else {
        eprintln!("skipped: three owners need three schedulers");
        return;
    };
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&kernel, "Desk", "SEND_ONE", json!({ "key": y1 }));
    let first = only_parked(&schedule);
    detached(&kernel, "Desk", "RELAY", json!({ "key": "r0", "target": y2 }));
    let relayed = schedule.await_parked(2).into_iter().find(|point| *point != first).expect("the relay stopped");
    schedule.let_pass(&label_of(&relayed));
    schedule.allow(&relayed);
    until("the relay's unit began", || schedule.passed().contains(&relayed));
    let both = schedule.await_parked(2);
    assert!(both.contains(&first), "{both:?}");
    assert!(both.iter().all(|point| point.ends_with(":unit-begin")), "{both:?}");
    assert_ne!(label_of(&both[0]), label_of(&both[1]), "the two rows' units were stopped on one owner");
    schedule.run_free();
    until("both rows stepped", || line_state(&kernel, &y1) == "one" && line_state(&kernel, &y2) == "two");
}

/// `first` then `second` sent by the program's kernel to one row, the first held inside a unit while the second is sent.
fn one_sender_two_messages(first: &str, second: &str) -> String {
    let kernel = served_with(rows_program());
    let schedule = Schedule::new();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&kernel, "Desk", first, json!({ "key": "y" }));
    let held = only_parked(&schedule);
    detached(&kernel, "Desk", second, json!({ "key": "y" }));
    one_point_at_a_time(&schedule, || line_state(&kernel, "y").starts_with("both"));
    schedule.run_free();
    assert!(units_alternate(&schedule.passed(), &label_of(&held)), "the row's units overlapped: {:?}", schedule.passed());
    line_state(&kernel, "y")
}

// EXEC-CONC-11 (Erlang: FIFO per sender and receiver): one sender's two messages to one row step in the order sent.
#[test]
fn one_senders_two_messages_to_one_row_step_in_the_order_sent() {
    assert_eq!(one_sender_two_messages("SEND_ONE", "SEND_TWO"), "both12");
}

// Control: reversing the send order reverses the stepped order.
#[test]
fn control_reversing_the_send_order_reverses_the_stepped_order() {
    assert_eq!(one_sender_two_messages("SEND_TWO", "SEND_ONE"), "both21");
}

/// A program kernel served by a completion sink this test holds: every keyed, routed `os/*` ask defers and is recorded
/// with its call site, and every completion's dispatch is reported as its event and the traits it stepped.
struct Served {
    kernel: Arc<RuntimeKernel>,
    sink: Arc<KernelCompletionSink>,
    answer: Arc<dyn CompletionAnswerer>,
    asked: Arc<Mutex<Vec<(String, CallSite)>>>,
    ran: Arc<Mutex<Vec<(String, Vec<String>)>>>,
    /// Every live item the host publishes of a step it did not wait for: its event, whom it goes to, and that tab.
    published: Arc<Mutex<Vec<(String, crate::effects::LiveTarget, Option<String>)>>>,
    _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
}

fn served_deferring(schema: OrbitalSchema) -> Served {
    served_deferring_with(schema, KernelConfig::new(crate::support::THREADS), |_| {})
}

/// [`served_deferring`] under `config`, `also` run on the kernel once the program is registered, before it is served.
fn served_deferring_with(schema: OrbitalSchema, config: KernelConfig, also: impl FnOnce(&RuntimeKernel)) -> Served {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema).unwrap();
    also(&kernel);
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
    let ran: Arc<Mutex<Vec<(String, Vec<String>)>>> = Arc::default();
    let published: Arc<Mutex<Vec<(String, crate::effects::LiveTarget, Option<String>)>>> = Arc::default();
    let done: Arc<CompletionDone> = {
        let (ran, published, publishing) = (Arc::clone(&ran), Arc::clone(&published), Arc::downgrade(&kernel));
        Arc::new(move |site: &CallSite, event: &str, payload: &Value, client: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
            if let (Some(kernel), Ok(outcomes)) = (publishing.upgrade(), &result) {
                let stepped = crate::kernel::HostRan { orbital: None, trait_name: &site.trait_name, event, payload, entity_id: None };
                published.lock().unwrap().extend(kernel.completion_publish(&stepped, outcomes, client).into_iter().map(|item| (item.event.clone(), item.target, item.origin_client_id.clone())));
            }
            let stepped = result
                .map(|outcomes| outcomes.iter().filter(|(_, step)| step.executed).map(|(name, _)| name.clone()).collect::<Vec<String>>())
                .unwrap_or_default();
            ran.lock().unwrap().push((event.to_string(), stepped));
        })
    };
    let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
    handles.completions.set_sink(sink.clone());
    Served { kernel, sink, answer, asked, ran, published, _handles: handles }
}

fn complete_on_a_thread(served: &Served, (key, site): (String, CallSite)) -> std::thread::JoinHandle<()> {
    let sink = Arc::clone(&served.sink);
    std::thread::spawn(move || sink.complete(&site, &key, Ok(payload(json!({ "code": 0 })))))
}

/// `Line`'s row asks a keyed `os/wait` on `ASK` and is poked by `POKE`; its state says which of the poke and the ask's
/// completion (`DONE`) stepped it first.
fn asking_rows_program() -> OrbitalSchema {
    let key = json!([{ "name": "key", "type": "string" }]);
    from_json_value(&json!({ "name": "asking", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": key }, { "event": "POKE", "scope": "external", "payloadSchema": key }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "SEND_ASK", "effects": [["emit", "ASK", { "key": "@payload.key" }]] },
                  { "from": "idle", "to": "idle", "event": "SEND_POKE", "effects": [["emit", "POKE", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [
                  { "event": "ASK", "triggers": "ASK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } },
                  { "event": "POKE", "triggers": "POKE", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }, { "name": "poked" }, { "name": "answered" }, { "name": "both" }, { "name": "late" }], "transitions": [
                  { "from": "idle", "to": "asked", "event": "ASK", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]] },
                  { "from": "asked", "to": "poked", "event": "POKE" },
                  { "from": "poked", "to": "both", "event": "DONE" },
                  { "from": "asked", "to": "answered", "event": "DONE" },
                  { "from": "answered", "to": "late", "event": "POKE" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// The row `y` asked its keyed ask (no schedule followed yet): the deferred key and its call site.
fn row_asked(served: &Served) -> (String, CallSite) {
    detached(&served.kernel, "Desk", "SEND_ASK", json!({ "key": "y" }));
    // The ASK's message ends only after its step is run again with the host's deferral in hand; until then the row can
    // still read `asked` from the first pass and its owner is still running the message.
    until("the row deferred its ask and its message ended", || {
        !served.kernel.owner_work_in_flight() && line_state(&served.kernel, "y") == "asked" && !served.asked.lock().unwrap().is_empty()
    });
    served.asked.lock().unwrap()[0].clone()
}

// EXEC-CONC-13 / EXEC-QUEUE-10 (Erlang: one message at a time): a completion arriving while its row's owner is inside a
// unit of another message runs only after that unit's message ends, and both effects are in the row's state.
#[test]
fn a_completion_arriving_while_its_rows_owner_is_busy_runs_after_the_message_in_hand() {
    let served = served_deferring(asking_rows_program());
    let asked = row_asked(&served);
    let row_owner = served.kernel.place_of_site("Line", "y");
    let site_entity = asked.1.entity_id.clone();
    let routed_to_row_owner = served.kernel.place_of_site(&asked.1.trait_name, &site_entity) == row_owner;
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&served.kernel, "Desk", "SEND_POKE", json!({ "key": "y" }));
    let held = only_parked(&schedule);
    // Every other owner runs free: a completion stepped anywhere but behind the row's owner finishes and shows.
    for index in 0..16 {
        let label = format!("scheduler-{index}");
        if label != label_of(&held) {
            schedule.let_pass(&label);
        }
    }
    // The host's call hands the completion to the row's owner and returns: it is in the mailbox once the call ended.
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_eq!(
        line_state(&served.kernel, "y"),
        "asked",
        "the completion stepped the row while the poke's unit was held (call site entity `{site_entity}`, routed to the row's owner: {routed_to_row_owner})"
    );
    assert!(!served.ran.lock().unwrap().iter().any(|(event, _)| event == "DONE"), "the completion ran while the poke's unit was held: {:?}", served.ran.lock().unwrap());
    assert!(served.kernel.owner_work_in_flight(), "the held poke and the queued completion are work in flight");
    assert!(routed_to_row_owner, "the completion's call site `{site_entity}` names an owner other than the row's");
    one_point_at_a_time(&schedule, || matches!(line_state(&served.kernel, "y").as_str(), "both" | "late"));
    schedule.run_free();
    until("the row's owner drained its mailbox", || !served.kernel.owner_work_in_flight());
    assert_eq!(line_state(&served.kernel, "y"), "both", "the poke stepped whole, then the completion");
    assert!(units_alternate(&schedule.passed(), &label_of(&held)), "the row's units overlapped: {:?}", schedule.passed());
}

// Control: with the row's owner idle, it runs the completion without waiting on anything the test holds or releases.
#[test]
fn control_a_completion_arriving_while_its_rows_owner_is_idle_runs_without_waiting_for_another_message() {
    let served = served_deferring(asking_rows_program());
    let (key, site) = row_asked(&served);
    served.sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))));
    until("the idle owner ran the completion", || line_state(&served.kernel, "y") == "answered");
}

/// A viewer's `View` asks a keyed `os/wait` on `ASK`; its completion `DONE` paints. `TOUCH` is a no-op step.
fn session_asking_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "viewers", "typeContractVersion": 1, "orbitals": [{
        "name": "Ui",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "mark", "type": "string", "default": "" }] },
        "traits": [{ "name": "View", "linkedEntity": "Note",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }, { "name": "answered" }], "transitions": [
                { "from": "idle", "to": "idle", "event": "TOUCH" },
                { "from": "waiting", "to": "waiting", "event": "TOUCH" },
                { "from": "idle", "to": "waiting", "event": "ASK", "effects": [["set", "@entity.mark", "asked"], ["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]] },
                { "from": "waiting", "to": "answered", "event": "DONE", "effects": [["set", "@entity.mark", "done"], ["render-ui", "main", { "type": "stack", "children": [] }]] },
                { "from": "idle", "to": "answered", "event": "DONE", "effects": [["set", "@entity.mark", "done"], ["render-ui", "main", { "type": "stack", "children": [] }]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] }] }))
    .unwrap()
}

/// `session`'s viewer sends `ASK` as a host serves it: the deferred key and its call site.
fn asked_in_session(served: &Served, session: &str) -> (String, CallSite) {
    let start: DispatchStart = event_start("View".into(), None, "ASK".into(), payload(json!({})), None, None, None);
    served
        .kernel
        .host_turn(Some(session))
        .post_dispatch(ViewerDispatch::new(Some(session.to_string()), None, start), PostTo::Viewer)
        .wait()
        .expect("ASK ran to its end");
    served.asked.lock().unwrap().last().cloned().expect("the viewer's View deferred its ask")
}

fn view_state_in(kernel: &RuntimeKernel, session: &str) -> Option<String> {
    let turn = kernel.host_turn(Some(session));
    turn.get_state("View", None).map(|s| s.current_state)
}

fn completion_stepped_view(served: &Served) -> bool {
    served.ran.lock().unwrap().iter().any(|(event, stepped)| event == "DONE" && stepped.iter().any(|name| name == "View"))
}

// EXEC-DIST-9 / EXEC-CONC-10 (Erlang: a message to a process that ended is dropped): a completion for a freed session
// steps nothing and leaves no state, frame or render of that session behind.
#[test]
fn a_completion_for_a_freed_session_creates_nothing_for_it() {
    let served = served_deferring(session_asking_program());
    let asked = asked_in_session(&served, "s1");
    assert!(served.kernel.frame_sessions().contains(&"s1".to_string()), "the viewer's ask made its frame");
    served.kernel.free_session("s1");
    until("the session's end ran", || !served.kernel.owner_work_in_flight());
    assert!(!served.kernel.frame_sessions().contains(&"s1".to_string()), "the free dropped the frame");
    complete_on_a_thread(&served, asked).join().unwrap();
    until("the session's owner drained its mailbox", || !served.kernel.owner_work_in_flight());
    assert!(!completion_stepped_view(&served), "the completion stepped the freed session's View (a render with it): {:?}", served.ran.lock().unwrap());
    assert!(!served.kernel.frame_sessions().contains(&"s1".to_string()), "the completion made the freed session's frame again");
    assert_ne!(view_state_in(&served.kernel, "s1").as_deref(), Some("answered"), "the completion made the freed session's state again");
}

// EXEC-CONC-10 (a session is freed in its process's turn): a completion already queued on the session's busy process
// when the free is asked for leaves nothing of that session behind once both have run. The session's process is busy
// with a dispatch of its own; a sibling process on its kernel is not (it runs beside), so the busy one is the session's.
#[test]
fn a_completion_waiting_on_a_busy_session_process_when_the_session_is_freed_leaves_nothing_behind() {
    let served = served_deferring(session_asking_program());
    let asked = asked_in_session(&served, "s1");
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    let busy = {
        let kernel = Arc::clone(&served.kernel);
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some("s1"));
            crate::support::door::run(&turn, "View", None, "TOUCH", payload(json!({}))).unwrap();
        })
    };
    only_parked(&schedule);
    complete_on_a_thread(&served, asked).join().unwrap();
    assert_ne!(view_state_in(&served.kernel, "s1").as_deref(), Some("answered"), "the completion ran while its process was busy");
    let freeing = {
        let kernel = Arc::clone(&served.kernel);
        std::thread::spawn(move || kernel.free_session("s1"))
    };
    schedule.run_free();
    busy.join().unwrap();
    freeing.join().unwrap();
    until("the session's process drained its mailbox", || !served.kernel.owner_work_in_flight());
    assert!(!served.kernel.frame_sessions().contains(&"s1".to_string()), "a frame of the freed session was left behind");
    assert_ne!(view_state_in(&served.kernel, "s1").as_deref(), Some("answered"), "a state of the freed session was left behind");
}

// Control: without the free, the completion steps the session's own instance and paints it.
#[test]
fn control_a_completion_for_a_live_session_steps_its_instance() {
    let served = served_deferring(session_asking_program());
    let asked = asked_in_session(&served, "s1");
    complete_on_a_thread(&served, asked).join().unwrap();
    until("the session's owner ran the completion", || completion_stepped_view(&served));
    assert!(served.kernel.frame_sessions().contains(&"s1".to_string()));
    assert_eq!(view_state_in(&served.kernel, "s1").as_deref(), Some("answered"));
}

/// The row `y` asks its keyed ask in a dispatch the test keeps open: the deferred key, its call site and the open
/// dispatch, whose end is the ask's asking dispatch ending.
fn row_asked_held_open(served: &Served) -> ((String, CallSite), DispatchScope) {
    let scope = served.sink.begin_dispatch();
    {
        let inner = Arc::clone(&served.answer);
        let answer = |request: &IoRequest| scope.answer(&|r| inner.answer(&orbital_core_runtime::kernel::Answering::outside(), r), request);
        let started = scope.turn(&served.kernel, None).start_dispatch("Desk", None, "SEND_ASK", payload(json!({ "key": "y" })), None, None).expect("SEND_ASK started");
        drive_blocking(&served.kernel, started, &answer).expect("SEND_ASK ran to its end");
    }
    assert_eq!(line_state(&served.kernel, "y"), "asked");
    let asked = served.asked.lock().unwrap().last().cloned().expect("the row deferred its ask");
    (asked, scope)
}

fn ran_events(served: &Served) -> Vec<String> {
    served.ran.lock().unwrap().iter().map(|(event, _)| event.clone()).collect()
}

/// Whether `ready` holds within a short bound; a negative is reported, never waited out.
fn within(ready: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::yield_now();
    }
    true
}

// EXEC-CONC-1 / EXEC-CONC-10 / EXEC-QUEUE-14 (Erlang: selective receive): a completion whose asking dispatch is still open is postponed
// in its owner's mailbox; a later message to that owner runs meanwhile, and the completion runs once the dispatch ends.
#[test]
fn a_completion_postponed_for_its_open_asking_dispatch_lets_a_later_message_to_its_owner_run() {
    let served = served_deferring(asking_rows_program());
    let (asked, scope) = row_asked_held_open(&served);
    complete_on_a_thread(&served, asked).join().unwrap();
    detached(&served.kernel, "Desk", "SEND_POKE", json!({ "key": "y" }));
    let poked = within(|| line_state(&served.kernel, "y") == "poked");
    let state = line_state(&served.kernel, "y");
    drop(scope);
    assert!(poked, "the poke waited behind a completion blocked on its asking dispatch: the row is `{state}`");
    until("the woken completion ran", || line_state(&served.kernel, "y") == "both" && !served.kernel.owner_work_in_flight());
    assert_eq!(ran_events(&served), ["POKE", "DONE"]);
}

// Control: with the asking dispatch ended, the completion runs at once.
#[test]
fn control_a_completion_whose_asking_dispatch_ended_runs_at_once() {
    let served = served_deferring(asking_rows_program());
    let (asked, scope) = row_asked_held_open(&served);
    drop(scope);
    complete_on_a_thread(&served, asked).join().unwrap();
    until("the completion ran", || line_state(&served.kernel, "y") == "answered" && !served.kernel.owner_work_in_flight());
}

// Selective receive: a woken completion keeps its place in the mailbox, ahead of a message that arrived after it and is
// still queued when the owner next picks.
#[test]
fn a_woken_completion_runs_ahead_of_a_message_that_arrived_after_it() {
    let served = served_deferring(asking_rows_program());
    let (asked, scope) = row_asked_held_open(&served);
    complete_on_a_thread(&served, asked).join().unwrap();
    let schedule = Schedule::new();
    served.kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&served.kernel, "Desk", "SEND_POKE", json!({ "key": "y" }));
    let held = only_parked(&schedule);
    for index in 0..16 {
        let label = format!("scheduler-{index}");
        if label != label_of(&held) {
            schedule.let_pass(&label);
        }
    }
    drop(scope);
    detached(&served.kernel, "Desk", "SEND_POKE", json!({ "key": "y" }));
    schedule.run_free();
    until("the owner drained its mailbox", || ran_events(&served).len() == 3 && !served.kernel.owner_work_in_flight());
    assert_eq!(ran_events(&served), ["POKE", "DONE", "POKE"]);
    assert_eq!(line_state(&served.kernel, "y"), "both");
}

// EXEC-DIST-9: a completion postponed for its open asking dispatch, whose session is freed meanwhile, creates nothing for
// that session once it runs.
#[test]
fn a_postponed_completion_for_a_session_freed_meanwhile_creates_nothing() {
    let served = served_deferring(session_asking_program());
    let (asked, scope) = {
        let turn = served.kernel.host_turn(Some("s1"));
        let scope = served.sink.begin_dispatch_for(Some("s1"));
        {
            let inner = Arc::clone(&served.answer);
            let answer = |request: &IoRequest| scope.answer(&|r| inner.answer(&orbital_core_runtime::kernel::Answering::outside(), r), request);
            let started = turn.start_dispatch("View", None, "ASK", payload(json!({})), None, None).expect("ASK started");
            drive_blocking(&served.kernel, started, &answer).expect("ASK ran to its end");
        }
        (served.asked.lock().unwrap().last().cloned().expect("the viewer deferred its ask"), scope)
    };
    complete_on_a_thread(&served, asked).join().unwrap();
    served.kernel.free_session("s1");
    drop(scope);
    until("the session's owner drained its mailbox", || !served.kernel.owner_work_in_flight());
    assert!(!completion_stepped_view(&served), "the completion stepped the freed session's View: {:?}", served.ran.lock().unwrap());
    assert!(!served.kernel.frame_sessions().contains(&"s1".to_string()), "the completion made the freed session's frame again");
    assert_ne!(view_state_in(&served.kernel, "s1").as_deref(), Some("answered"));
}

fn table(kernel: &RuntimeKernel, name: &str) -> u64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no table {name}: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

// A key cancelled while its completion is postponed: the completion still runs as its asker once woken, and leaves no
// requester or held key behind.
#[test]
fn a_cancelled_key_whose_completion_is_postponed_leaves_no_requester_once_it_runs() {
    let served = served_deferring(asking_rows_program());
    served.kernel.set_session_pending(Arc::new(OsSessionPending::new(Arc::clone(&served._handles.completions), Arc::clone(&served.sink))));
    let (requesters, owners) = (table(&served.kernel, "completionRequesters"), table(&served.kernel, "keyedParks"));
    let (asked, scope) = row_asked_held_open(&served);
    let key = asked.0.clone();
    complete_on_a_thread(&served, asked).join().unwrap();
    served.sink.cancelled(&key);
    drop(scope);
    until("the woken completion ran", || line_state(&served.kernel, "y") == "answered" && !served.kernel.owner_work_in_flight());
    assert_eq!(table(&served.kernel, "completionRequesters"), requesters, "the cancelled key's requester was kept");
    assert_eq!(table(&served.kernel, "keyedParks"), owners, "the ended dispatch's keys stayed held");
}

/// The mailbox messages each owner started, in order, for one row: the program's two host entries, two deliveries and the completion of its ask.
fn recorded_messages() -> Vec<String> {
    let served = served_deferring(asking_rows_program());
    let schedule = Schedule::new();
    schedule.run_free();
    served.kernel.follow_schedule(schedule.clone(), "program");
    let asked = row_asked(&served);
    complete_on_a_thread(&served, asked).join().unwrap();
    until("the completion ran", || line_state(&served.kernel, "y") == "answered" && !served.kernel.owner_work_in_flight());
    detached(&served.kernel, "Desk", "SEND_POKE", json!({ "key": "y" }));
    until("the poke ran", || line_state(&served.kernel, "y") == "late" && !served.kernel.owner_work_in_flight());
    schedule.passed().into_iter().filter(|point| point.contains(":message:")).collect()
}

// P-058 recorded schedule: every mailbox message an owner starts is a point naming the owner, the kind and, for a
// completion, its key; every host entry is a Program message (`dispatch`); the same program under the same schedule
// records the same sequence.
#[test]
fn a_recorded_sequence_of_mailbox_messages_is_the_same_on_a_second_run() {
    let first = recorded_messages();
    let kinds: Vec<&str> = first.iter().map(|point| point.split(':').nth(2).unwrap_or_default()).collect();
    assert_eq!(kinds, ["dispatch", "deliver", "completion", "dispatch", "deliver"], "{first:?}");
    assert!(first[0].starts_with("program:"), "{first:?}");
    assert!(first[1].ends_with(":message:deliver:Line:ASK"), "{first:?}");
    assert!(first[2].contains(":message:completion:complete:"), "{first:?}");
    assert!(first[3].starts_with("program:"), "{first:?}");
    assert!(first[4].ends_with(":message:deliver:Line:POKE"), "{first:?}");
    assert_eq!(recorded_messages(), first);
}

/// A config whose dispatch clock reads one more every time it is read, so two stamps taken apart are never equal.
fn counting_clock() -> KernelConfig {
    let reads = Arc::new(AtomicU64::new(1_000));
    let clock: DispatchClock = Arc::new(move || reads.fetch_add(1, Ordering::SeqCst) as f64);
    KernelConfig { clock: Some(clock), ..crate::support::threads_config() }
}

/// `Desk`'s `STAMP` to the row `y`, from a detached run (sent to the row's owner) or from a dispatch the host waits on
/// (stepped in place): `Line`'s state once the row stepped it.
fn stamped_row(sent: bool) -> String {
    let served = served_deferring_with(rows_program(), counting_clock(), |_| {});
    if sent {
        detached(&served.kernel, "Desk", "STAMP", json!({ "key": "y" }));
    } else {
        crate::support::door::run(&served.kernel.program_turn(), "Desk", None, "STAMP", payload(json!({ "key": "y" }))).unwrap();
    }
    until("the row stepped the stamped delivery", || matches!(line_state(&served.kernel, "y").as_str(), "same" | "split") && !served.kernel.owner_work_in_flight());
    line_state(&served.kernel, "y")
}

/// EXEC-SEED-1 (survey D2): a delivery sent to another owner steps with its emitter's stamp, so both read one `@now`.
#[test]
fn a_delivery_sent_to_another_owner_steps_with_the_senders_stamp() {
    assert_eq!(stamped_row(true), "same", "the row's step read a stamp of its own, not its emitter's");
}

/// Control: the same delivery stepped in place by the dispatch that emitted it reads the emitter's `@now`.
#[test]
fn control_a_delivery_stepped_in_place_reads_the_senders_stamp() {
    assert_eq!(stamped_row(false), "same");
}

/// `View`, a viewer's trait, sends `HIT` to the row `key` of `Line`, a program-wide keyed row; the row goes to `alice`
/// when its step reads the viewer `alice` as `@user`, else to `other`.
fn asker_rows_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "askers", "typeContractVersion": 1, "orbitals": [
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "HIT", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "PUSH", "effects": [["emit", "HIT", { "key": "@payload.key" }]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Line", "linkedEntity": "Job",
              "listens": [{ "event": "HIT", "triggers": "HIT", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "alice" }, { "name": "other" }], "transitions": [
                  { "from": "idle", "to": "alice", "event": "HIT", "guard": ["=", "@user.id", "alice"] },
                  { "from": "idle", "to": "other", "event": "HIT", "guard": ["!=", "@user.id", "alice"] }] } }],
          "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }] }] }))
    .unwrap()
}

/// The viewer `s1`, signed in as `alice`, pushes to `Line`'s row `a` from a run of its session that is detached (an owner
/// message's or a session tick's run: the row is sent to) or that the host waits on (the row is called): the row's state.
fn asked_row(sent: bool) -> String {
    let served = served_deferring_with(asker_rows_program(), KernelConfig::new(crate::support::THREADS), |kernel| {
        identity::enable(kernel, &[]);
        identity::sign_in_as(kernel, "s1", "alice", json!({}));
    });
    {
        let turn = if sent { served.kernel.host_turn(Some("s1")).detached() } else { served.kernel.host_turn(Some("s1")) };
        crate::support::door::run(&turn, "View", None, "PUSH", payload(json!({ "key": "a" }))).unwrap();
    }
    let state = || served.kernel.program_turn().get_state("Line", Some("a")).map(|s| s.current_state).unwrap_or_default();
    until("the row stepped the viewer's delivery", || matches!(state().as_str(), "alice" | "other") && !served.kernel.owner_work_in_flight());
    state()
}

/// EXEC-FIELD-3 / EXEC-DIST-9 (survey D2): a viewer's delivery sent to a program-wide row's owner steps for that viewer:
/// the row's step reads who asked.
#[test]
fn a_delivery_sent_to_another_owner_steps_for_the_senders_asker() {
    assert_eq!(asked_row(true), "alice", "the sent delivery's step did not read the viewer who asked");
}

/// Control: the same delivery called on the row's owner from a dispatch the host waits on steps as the viewer.
#[test]
fn control_a_delivery_called_on_another_owner_steps_for_the_callers_asker() {
    assert_eq!(asked_row(false), "alice");
}

/// The hops a rally runs before `Ping` stops it at `ran_out`: past one pass's cap, far below the mailbox bound.
const RALLY: usize = 2 * CROSS_TRAIT_CASCADE_CAP + 1_000;

/// `Desk` serves `BALL` to the row `ping` of `Ping`; `Ping` and `Pong` hit it back and forth between their rows `ping`
/// and `pong`, counting each hop, until `Ping` holds it at [`RALLY`] and goes to `ran_out`. Each row keeps the count in
/// `hits`, so it is never quiet and never dropped and recreated between hops (EXEC-STEP-1b).
fn rally_program() -> OrbitalSchema {
    let ball = json!([{ "name": "ping", "type": "string" }, { "name": "pong", "type": "string" }, { "name": "n", "type": "number" }]);
    let next = |event: &str| json!(["emit", event, { "ping": "@payload.ping", "pong": "@payload.pong", "n": ["+", "@payload.n", 1] }]);
    let hit = json!(["set", "@entity.hits", "@payload.n"]);
    from_json_value(&json!({ "name": "rally", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "hits", "type": "number", "default": -1 }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "SERVE", "scope": "external", "payloadSchema": ball }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "SERVE_BALL", "effects": [["emit", "SERVE", { "ping": "@payload.ping", "pong": "@payload.pong", "n": 0 }]] }] } },
            { "name": "Ping", "linkedEntity": "Job",
              "emits": [{ "event": "HIT", "scope": "external", "payloadSchema": ball }],
              "listens": [
                  { "event": "SERVE", "triggers": "BALL", "key": "@payload.ping", "source": { "kind": "trait", "trait": "Desk" } },
                  { "event": "BACK", "triggers": "BALL", "key": "@payload.ping", "source": { "kind": "trait", "trait": "Pong" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "ran_out" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "BALL", "guard": ["<", "@payload.n", RALLY], "effects": [hit, next("HIT")] },
                  { "from": "idle", "to": "ran_out", "event": "BALL", "guard": [">=", "@payload.n", RALLY], "effects": [hit] }] } },
            { "name": "Pong", "linkedEntity": "Job",
              "emits": [{ "event": "BACK", "scope": "external", "payloadSchema": ball }],
              "listens": [{ "event": "HIT", "triggers": "BALL", "key": "@payload.pong", "source": { "kind": "trait", "trait": "Ping" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "BALL", "effects": [hit, next("BACK")] }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Ping" }, { "ref": "Pong" }] }] }] }))
    .unwrap()
}

/// The rally served, its `Ping` row `p` and a `Pong` row on another row kernel; `None` when no row kernel is apart.
fn rally_served() -> Option<(Arc<RuntimeKernel>, serde_json::Value)> {
    let kernel = served_with(rally_program());
    let pong = row_apart(&kernel, "Pong", "q", &[kernel.place_of_site("Ping", "p")])?;
    Some((kernel, json!({ "ping": "p", "pong": pong })))
}

fn ping_state(kernel: &RuntimeKernel) -> String {
    kernel.program_turn().get_state("Ping", Some("p")).map(|s| s.current_state).unwrap_or_default()
}

/// EXEC-QUEUE-4 (survey D2, D9): a cycle A→B→A of deliveries sent between two owners is one dispatch's cascade, so the
/// cap stops it; it never runs all [`RALLY`] hops.
#[test]
fn a_cycle_of_sent_deliveries_between_two_owners_is_bounded_by_the_dispatch_caps() {
    let Some((kernel, serve)) = rally_served() else {
        eprintln!("skipped: one row kernel cannot hold the two rows apart");
        return;
    };
    detached(&kernel, "Desk", "SERVE_BALL", serve);
    until("the rally ended", || !kernel.owner_work_in_flight());
    assert_ne!(ping_state(&kernel), "ran_out", "the rally ran all {RALLY} hops through sends, past the cap of {CROSS_TRAIT_CASCADE_CAP}");
}

/// Control: the same cycle stepped in place by the dispatch the host waits on is cut at the cap.
#[test]
fn control_a_cycle_stepped_in_place_is_cut_at_the_cap() {
    let Some((kernel, serve)) = rally_served() else {
        eprintln!("skipped: one row kernel cannot hold the two rows apart");
        return;
    };
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Desk", None, "SERVE_BALL", payload(serve)).unwrap();
    assert!(outcomes.iter().any(|(_, step)| step.cascade_cut.is_some()), "the in-place rally was not cut");
    assert_ne!(ping_state(&kernel), "ran_out");
}

/// A detached run's `ONE` to the row `y` waits in the row's mailbox (its owner not yet picked); then a dispatch the host
/// waits on sends `TWO`, which reaches the row as a call queued behind `ONE`. `run_sent_first` lets the row's owner run
/// its mailbox before `TWO` is sent. `Line`'s state once both stepped.
fn sent_then_stepped_in_place(run_sent_first: bool) -> String {
    let kernel = served_with(rows_program());
    let schedule = Schedule::new();
    schedule.pick_runnables();
    kernel.follow_schedule(schedule.clone(), "program");
    schedule.let_pass("program");
    detached(&kernel, "Desk", "SEND_ONE", json!({ "key": "y" }));
    let pick = only_parked(&schedule);
    let owner = pick.strip_prefix("pick:").unwrap_or_else(|| panic!("the row's owner was not offered to the pick: {pick}")).to_string();
    if run_sent_first {
        schedule.let_pass(&owner);
        schedule.allow(&pick);
        until("the sent ONE stepped the row", || line_state(&kernel, "y") == "one");
        schedule.run_free();
        crate::support::door::run(&kernel.program_turn(), "Desk", None, "SEND_TWO", payload(json!({ "key": "y" }))).unwrap();
    } else {
        let two = {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || crate::support::door::run(&kernel.program_turn(), "Desk", None, "SEND_TWO", payload(json!({ "key": "y" }))).unwrap())
        };
        until("the dispatch's call to the row is parked behind the waiting send", || kernel.parked_call_count() >= 1);
        schedule.run_free();
        two.join().unwrap();
    }
    schedule.run_free();
    until("both stepped the row", || line_state(&kernel, "y").starts_with("both") && !kernel.owner_work_in_flight());
    line_state(&kernel, "y")
}

/// EXEC-QUEUE-2 / EXEC-CONC-10 (survey D5): a message sent to a row and still in its mailbox is stepped before a later
/// unit of the same program session that reaches the row by a call.
#[test]
fn a_later_step_in_place_does_not_overtake_an_earlier_send_waiting_in_the_rows_mailbox() {
    assert_eq!(sent_then_stepped_in_place(false), "both12", "the later in-place step overtook the message waiting in the row's mailbox");
}

/// Control: once the row's owner has run the sent message, the later in-place step comes after it.
#[test]
fn control_a_send_the_rows_owner_ran_first_is_stepped_first() {
    assert_eq!(sent_then_stepped_in_place(true), "both12");
}

/// `Desk` sends `WORK` and `OPEN` to the row `key` of `Line`. `Line` handles `WORK` only once `OPEN` took it to `ready`.
fn postponing_program() -> OrbitalSchema {
    from_json_value(&postponing_json()).unwrap()
}

/// [`postponing_program`] with `Watch` hearing the refusal of a `WORK` that `Desk` sent and no one will step.
fn watched_postponing_program() -> OrbitalSchema {
    let mut program = postponing_json();
    let orbital = &mut program["orbitals"][0];
    orbital["traits"].as_array_mut().unwrap().push(json!({
        "name": "Watch", "linkedEntity": "Job",
        "listens": [{ "event": "DELIVERY_REJECTED", "triggers": "REFUSED", "source": { "kind": "trait", "trait": "Desk" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }, { "name": "twice" }], "transitions": [
            { "from": "idle", "to": "heard", "event": "REFUSED", "guard": ["and", ["=", "@payload.reason", "mailbox-full"], ["=", "@payload.event", "WORK"]] },
            { "from": "heard", "to": "twice", "event": "REFUSED" }] } }));
    orbital["pages"][0]["traits"].as_array_mut().unwrap().push(json!({ "ref": "Watch" }));
    from_json_value(&program).unwrap()
}

fn postponing_json() -> serde_json::Value {
    let key = json!([{ "name": "key", "type": "string" }]);
    let listen = |event: &str| json!({ "event": event, "triggers": event, "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } });
    json!({ "name": "postponing", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": key }, { "event": "OPEN", "scope": "external", "payloadSchema": key }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "SEND_WORK", "effects": [["emit", "WORK", { "key": "@payload.key" }]] },
                  { "from": "idle", "to": "idle", "event": "SEND_OPEN", "effects": [["emit", "OPEN", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [listen("WORK"), listen("OPEN")],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }, { "name": "done" }], "transitions": [
                  { "from": "idle", "to": "ready", "event": "OPEN" },
                  { "from": "ready", "to": "done", "event": "WORK" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] })
}

fn settled(kernel: &RuntimeKernel) {
    until("no owner work in flight", || !kernel.owner_work_in_flight());
}

// EXEC-QUEUE-12: a delivery that reaches an instance with no transition for its event waits, and is stepped once the
// instance changes state to one that handles it.
#[test]
fn a_delivery_arriving_before_its_receiver_handles_it_is_stepped_once_the_receiver_gets_there() {
    let kernel = served_with(postponing_program());
    detached(&kernel, "Desk", "SEND_WORK", json!({ "key": "y" }));
    settled(&kernel);
    assert_ne!(line_state(&kernel, "y"), "done", "the delivery stepped a state with no transition for it");
    assert_eq!(table(&kernel, "messagesPostponed"), 1);
    detached(&kernel, "Desk", "SEND_OPEN", json!({ "key": "y" }));
    until("the postponed delivery stepped", || line_state(&kernel, "y") == "done");
    settled(&kernel);
    assert_eq!(table(&kernel, "messagesPostponed"), 1, "the delivery was postponed again");
}

// Control: a delivery the receiver handles on arrival steps at once and is never postponed.
#[test]
fn control_a_delivery_the_receiver_handles_steps_at_once() {
    let kernel = served_with(postponing_program());
    detached(&kernel, "Desk", "SEND_OPEN", json!({ "key": "y" }));
    detached(&kernel, "Desk", "SEND_WORK", json!({ "key": "y" }));
    until("the delivery stepped", || line_state(&kernel, "y") == "done");
    settled(&kernel);
    assert_eq!(table(&kernel, "messagesPostponed"), 0);
}

/// `Line` (route page) hears the browser's `Page`: `idle` -OPEN-> `ready` -WORK-> `done`. `OPEN` shuts `mode`; with
/// `guarded` the listen admits only while `mode` is what the payload wants.
fn browser_posting_program(guarded: bool) -> OrbitalSchema {
    let mut listen = json!({ "event": "WORK", "triggers": "WORK", "source": { "kind": "trait", "trait": "Page" } });
    if guarded {
        listen["guard"] = json!(["=", "@entity.mode", "@payload.want"]);
    }
    from_json_value(&json!({ "name": "posting", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "mode", "type": "string" }] },
        "traits": [
            { "name": "Page", "linkedEntity": "Job", "dispatch": "client",
              "emits": [{ "event": "WORK", "scope": "external" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "PRESS", "effects": [["emit", "WORK", {}]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [listen],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }, { "name": "done" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "ARM", "effects": [["set", "@entity.mode", "open"]] },
                  { "from": "idle", "to": "ready", "event": "OPEN", "effects": [["set", "@entity.mode", "shut"]] },
                  { "from": "ready", "to": "done", "event": "WORK" },
                  { "from": "idle", "to": "half", "event": "HALF" },
                  { "from": "half", "to": "ready", "event": "GO" },
                  { "from": "half", "to": "ready", "event": "OPEN", "effects": [["set", "@entity.mode", "shut"]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Page" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn line_of_s1(kernel: &RuntimeKernel) -> String {
    kernel.host_turn(Some("s1")).get_state("Line", None).map(|s| s.current_state).unwrap_or_default()
}

fn post_work_from_s1(kernel: &Arc<RuntimeKernel>) -> std::thread::JoinHandle<()> {
    let poster = Arc::clone(kernel);
    std::thread::spawn(move || {
        let record: orbital_core_runtime::effects::response::DeliveryRecord =
            from_json_value(&json!({ "event": "WORK", "payload": { "want": "open" }, "source": { "orbital": "Work", "trait": "Page" } })).unwrap();
        let start = event_start("Line".to_string(), None, "WORK".to_string(), payload(json!({ "want": "open" })), Some(record), None, None);
        crate::support::door::run_start(&poster.host_turn(Some("s1")), Some("s1"), start).unwrap();
    })
}

// EXEC-QUEUE-14: the delivery a browser posts for a `listens` waits like any other.
#[test]
fn a_posted_browser_delivery_its_receiver_cannot_take_yet_is_held_and_then_stepped() {
    let kernel = served_with(browser_posting_program(false));
    let posted = post_work_from_s1(&kernel);
    until("the posted delivery is held", || table(&kernel, "messagesPostponed") == 1);
    crate::support::door::run_as(&kernel.host_turn(Some("s1")), Some("s1"), "Line", None, "OPEN", Value::Null).unwrap();
    until("the held delivery stepped", || line_of_s1(&kernel) == "done");
    posted.join().unwrap();
}

// EXEC-QUEUE-3: the held delivery's `when` is judged when it is processed, not when it arrived.
#[test]
fn a_held_browser_delivery_is_judged_by_its_listens_when_again_as_it_is_processed() {
    let kernel = served_with(browser_posting_program(true));
    crate::support::door::run_as(&kernel.host_turn(Some("s1")), Some("s1"), "Line", None, "ARM", Value::Null).unwrap();
    let posted = post_work_from_s1(&kernel);
    until("the posted delivery is held", || table(&kernel, "messagesPostponed") == 1);
    crate::support::door::run_as(&kernel.host_turn(Some("s1")), Some("s1"), "Line", None, "OPEN", Value::Null).unwrap();
    posted.join().unwrap();
    settled(&kernel);
    assert_eq!(line_of_s1(&kernel), "ready");
}

/// The guarded delivery held in `idle`, then held a second time in `half`, then released by `then`.
fn held_twice_then(then: &str) -> String {
    let kernel = served_with(browser_posting_program(true));
    let send = |event: &str| crate::support::door::run_as(&kernel.host_turn(Some("s1")), Some("s1"), "Line", None, event, Value::Null).unwrap();
    send("ARM");
    let posted = post_work_from_s1(&kernel);
    until("the posted delivery is held", || table(&kernel, "messagesPostponed") == 1);
    send("HALF");
    until("the delivery is held again", || table(&kernel, "messagesPostponed") == 2);
    send(then);
    posted.join().unwrap();
    settled(&kernel);
    line_of_s1(&kernel)
}

#[test]
fn a_browser_delivery_held_twice_is_still_judged_by_its_listens_when() {
    assert_eq!(held_twice_then("OPEN"), "ready");
}

#[test]
fn control_a_browser_delivery_held_twice_steps_while_its_when_still_holds() {
    assert_eq!(held_twice_then("GO"), "done");
}

// Control: the same event with no delivery is the viewer's own call, answered at once and never held.
#[test]
fn control_a_viewers_own_call_its_receiver_cannot_take_is_not_held() {
    let kernel = served_with(browser_posting_program(false));
    crate::support::door::run_as(&kernel.host_turn(Some("s1")), Some("s1"), "Line", None, "WORK", Value::Null).unwrap();
    settled(&kernel);
    assert_eq!(table(&kernel, "messagesPostponed"), 0);
    crate::support::door::run_as(&kernel.host_turn(Some("s1")), Some("s1"), "Line", None, "OPEN", Value::Null).unwrap();
    settled(&kernel);
    assert_eq!(line_of_s1(&kernel), "ready");
}

// A direct dispatch (a viewer's or host's own event) is a call: no transition answers "not processed" at once and nothing
// waits for a later state.
#[test]
fn a_direct_dispatch_with_no_transition_is_answered_not_processed_and_never_postponed() {
    let kernel = served_with(postponing_program());
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Line", Some("y"), "WORK", payload(json!({ "key": "y" }))).unwrap();
    assert!(outcomes.iter().all(|(_, step)| !step.executed), "the direct dispatch was processed");
    settled(&kernel);
    assert_eq!(table(&kernel, "messagesPostponed"), 0);
    detached(&kernel, "Desk", "SEND_OPEN", json!({ "key": "y" }));
    until("the row opened", || line_state(&kernel, "y") == "ready");
    settled(&kernel);
    assert_eq!(line_state(&kernel, "y"), "ready", "the direct dispatch waited for the state that handles it");
}

// Past 64 postponed messages for one instance the oldest is dropped and counted.
#[test]
fn the_sixty_fifth_postponed_message_drops_the_oldest_and_counts_it() {
    let kernel = served_with(postponing_program());
    for _ in 0..65 {
        detached(&kernel, "Desk", "SEND_WORK", json!({ "key": "y" }));
    }
    settled(&kernel);
    assert_eq!(table(&kernel, "messagesPostponed"), 65);
    assert_eq!(table(&kernel, "messagesPostponedDropped"), 1);
}

/// `Watch`'s state after `Desk` sent `count` `WORK`s that `Line` holds.
fn watch_after_held(count: usize) -> String {
    let kernel = served_with(watched_postponing_program());
    for _ in 0..count {
        detached(&kernel, "Desk", "SEND_WORK", json!({ "key": "y" }));
    }
    settled(&kernel);
    kernel.program_turn().snapshot_trait("Watch", None).state.to_string()
}

// EXEC-QUEUE-14: the sender of the dropped message hears it, once, as `DELIVERY_REJECTED` `mailbox-full`.
#[test]
fn the_sender_of_a_message_dropped_at_the_bound_hears_mailbox_full() {
    assert_eq!(watch_after_held(65), "heard");
}

// Control: at the bound nothing is dropped and nothing is refused.
#[test]
fn control_sixty_four_held_messages_refuse_nothing() {
    let watch = watch_after_held(64);
    assert!(watch != "heard" && watch != "twice", "{watch}");
}

/// [`asker_rows_program`] with a second hop: `Line` answers `HIT` by emitting `NEXT` to `Then`'s row, which goes to
/// `alice` when its step reads the viewer `alice` as `@user`, else to `other`.
fn asker_chain_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "askers", "typeContractVersion": 1, "orbitals": [
        { "name": "Ui",
          "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "View", "linkedEntity": "Note",
              "emits": [{ "event": "HIT", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "PUSH", "effects": [["emit", "HIT", { "key": "@payload.key" }]] }] } }],
          "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] },
        { "name": "Work",
          "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [
            { "name": "Line", "linkedEntity": "Job",
              "emits": [{ "event": "NEXT", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "listens": [{ "event": "HIT", "triggers": "HIT", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "passed" }], "transitions": [
                  { "from": "idle", "to": "passed", "event": "HIT", "effects": [["emit", "NEXT", { "key": "@payload.key" }]] }] } },
            { "name": "Then", "linkedEntity": "Job",
              "listens": [{ "event": "NEXT", "triggers": "NEXT", "key": "@payload.key", "source": { "kind": "trait", "trait": "Line" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "alice" }, { "name": "other" }], "transitions": [
                  { "from": "idle", "to": "alice", "event": "NEXT", "guard": ["=", "@user.id", "alice"] },
                  { "from": "idle", "to": "other", "event": "NEXT", "guard": ["!=", "@user.id", "alice"] }] } }],
          "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }, { "ref": "Then" }] }] }] }))
    .unwrap()
}

/// The viewer `s1`, signed in as `alice`, pushes `HIT` to `Line`'s row `a`, whose step emits on to `Then`'s row `a`:
/// that row's state.
fn chained_row() -> String {
    let served = served_deferring_with(asker_chain_program(), KernelConfig::new(crate::support::THREADS), |kernel| {
        identity::enable(kernel, &[]);
        identity::sign_in_as(kernel, "s1", "alice", json!({}));
    });
    crate::support::door::run(&served.kernel.host_turn(Some("s1")).detached(), "View", None, "PUSH", payload(json!({ "key": "a" }))).unwrap();
    let state = || served.kernel.program_turn().get_state("Then", Some("a")).map(|s| s.current_state).unwrap_or_default();
    until("the second row stepped the viewer's delivery", || matches!(state().as_str(), "alice" | "other") && !served.kernel.owner_work_in_flight());
    state()
}

/// EXEC-FIELD-3 / EXEC-DIST-9: a program-wide run that continues on behalf of a viewer keeps who asked across its
/// units, so a row reached by a second hop still reads that viewer.
#[test]
fn a_program_wide_run_continued_for_a_viewer_keeps_its_asker_on_the_second_hop() {
    assert_eq!(chained_row(), "alice", "the second hop lost the viewer who asked");
}

/// Control: the first hop of the same run reads the viewer.
#[test]
fn control_the_first_hop_of_a_program_wide_run_reads_its_asker() {
    assert_eq!(asked_row(true), "alice");
}

// EXEC-QUEUE-14: a held message replays as its own run, under the requester that sent it, whoever's step released it.

/// `Line` (boot page) goes `idle` -ASK-> `asked` (a deferred ask) -DONE-> `ready` -PING-> `one`, where it writes who it
/// works for. `PING` is the server trait `Desk`'s.
fn releasing_program() -> OrbitalSchema {
    from_json_value(&json!({ "name": "waiting", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "who", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "ASK", "scope": "external" }, { "event": "PING", "scope": "external" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "SEND_ASK", "effects": [["emit", "ASK", {}]] },
                  { "from": "idle", "to": "idle", "event": "SEND_PING", "effects": [["emit", "PING", {}]] }] } },
            { "name": "Page", "linkedEntity": "Job", "dispatch": "client",
              "listens": [{ "event": "TOLD", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Line" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "HEARD" }] } },
            { "name": "Line", "linkedEntity": "Job",
              "emits": [{ "event": "TOLD", "scope": "external", "payloadSchema": [{ "name": "who", "type": "string" }] }],
              "listens": [
                  { "event": "ASK", "triggers": "ASK", "source": { "kind": "trait", "trait": "Desk" } },
                  { "event": "PING", "triggers": "PING", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }, { "name": "ready" }, { "name": "one" }], "transitions": [
                  { "from": "idle", "to": "asked", "event": "ASK", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]] },
                  { "from": "asked", "to": "ready", "event": "DONE" },
                  { "from": "ready", "to": "one", "event": "PING", "effects": [["set", "@entity.who", "@user.id"], ["emit", "TOLD", { "who": "@user.id" }]] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Page" }] }, { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// Who `Line` works for in the message `sender` sent while it waited for the answer to the ask alice caused.
fn held_message_of(sender: &str) -> String {
    held_message_after(sender, |_| ())
}

/// [`held_message_of`], with `between` run after the ask and before the message.
fn held_message_after(sender: &str, between: impl FnOnce(&RuntimeKernel)) -> String {
    held_message_told(sender, between).0
}

/// Who the held message ran as, and the tab each `TOLD` it answered with went to.
fn held_message_told(sender: &str, between: impl FnOnce(&RuntimeKernel)) -> (String, Vec<(crate::effects::LiveTarget, Option<String>)>) {
    held_message_among(sender, between, |kernel| {
        identity::sign_in_as(kernel, "s1", "alice", json!({}));
        identity::sign_in_as(kernel, "s2", "bob", json!({}));
    })
}

/// [`held_message_told`] with whoever `visitors` signs in.
fn held_message_among(sender: &str, between: impl FnOnce(&RuntimeKernel), visitors: impl FnOnce(&RuntimeKernel)) -> (String, Vec<(crate::effects::LiveTarget, Option<String>)>) {
    let served = served_deferring_with(releasing_program(), KernelConfig::new(crate::support::THREADS), |kernel| {
        identity::enable(kernel, &[]);
        visitors(kernel);
    });
    let send = |session: &str, event: &str| {
        crate::support::door::run_as(&served.kernel.host_turn(Some(session)), Some(session), "Desk", None, event, Value::Null).unwrap();
    };
    let line = || served.kernel.program_turn().snapshot_trait("Line", None);
    send("s1", "SEND_ASK");
    until("the line waits for its answer", || !served.kernel.owner_work_in_flight() && line().state == "asked" && !served.asked.lock().unwrap().is_empty());
    between(&served.kernel);
    send(sender, "SEND_PING");
    settled(&served.kernel);
    assert_eq!((line().state.as_str(), table(&served.kernel, "messagesPostponed")), ("asked", 1));
    let (key, site) = served.asked.lock().unwrap()[0].clone();
    served.sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))));
    until("the held message stepped", || !served.kernel.owner_work_in_flight() && line().state == "one");
    settled(&served.kernel);
    let told = served.published.lock().unwrap().iter().filter(|(event, ..)| event == "TOLD").map(|(_, target, tab)| (*target, tab.clone())).collect();
    (serde_json::to_value(&line().entity).unwrap()["who"].as_str().unwrap_or("nobody").to_string(), told)
}

#[test]
fn a_held_message_runs_as_the_person_who_sent_it_not_the_one_whose_answer_released_it() {
    assert_eq!(held_message_of("s2"), "bob");
}

#[test]
fn control_a_held_message_of_the_person_whose_answer_released_it_runs_as_them() {
    assert_eq!(held_message_of("s1"), "alice");
}

/// The tab that asked is another person's by the time it sends the message that waits.
#[test]
fn a_held_message_of_a_tab_another_person_signed_in_on_runs_as_the_new_person() {
    let ran_as = held_message_after("s1", |kernel| identity::sign_in_as(kernel, "s1", "bob", json!({})));
    assert_eq!(ran_as, "bob");
}

/// What the held message answers goes to the tab that sent it, never to the one whose answer released it.
#[test]
fn a_held_messages_answer_reaches_the_tab_that_sent_it_alone() {
    let (_, told) = held_message_told("s2", |_| ());
    assert_eq!(told, [(crate::effects::LiveTarget::Origin, Some("s2".to_string()))]);
}

#[test]
fn control_a_held_messages_answer_to_the_releasing_tab_reaches_that_tab() {
    let (_, told) = held_message_told("s1", |_| ());
    assert_eq!(told, [(crate::effects::LiveTarget::Origin, Some("s1".to_string()))]);
}

/// `Line` takes `PING` once ready, then `LATE` before `NEXT`; its state says in which order the two stepped it.
fn ordering_program() -> OrbitalSchema {
    let from_desk = |event: &str| json!({ "event": event, "triggers": event, "source": { "kind": "trait", "trait": "Desk" } });
    let send = |event: &str| json!({ "from": "idle", "to": "idle", "event": format!("SEND_{event}"), "effects": [["emit", event, {}]] });
    let events = ["ASK", "LATE", "PING", "NEXT"];
    let (emits, sends, listens) = (events.map(|event| json!({ "event": event, "scope": "external" })), events.map(send), events.map(from_desk));
    from_json_value(&json!({ "name": "ordering", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": emits,
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": sends } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": listens,
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }, { "name": "ready" }, { "name": "one" }, { "name": "late" }, { "name": "in_order" }, { "name": "overtaken" }], "transitions": [
                  { "from": "idle", "to": "asked", "event": "ASK", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]] },
                  { "from": "asked", "to": "ready", "event": "DONE" },
                  { "from": "ready", "to": "one", "event": "PING" },
                  { "from": "one", "to": "late", "event": "LATE" },
                  { "from": "one", "to": "overtaken", "event": "NEXT" },
                  { "from": "late", "to": "in_order", "event": "NEXT" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

/// A message held a second time keeps its place before the ones that arrived after it (EXEC-QUEUE-14).
#[test]
fn a_message_held_twice_steps_before_the_ones_that_came_after_it() {
    let served = served_deferring_with(ordering_program(), KernelConfig::new(crate::support::THREADS), |kernel| {
        identity::enable(kernel, &[]);
        identity::sign_in_as(kernel, "s1", "alice", json!({}));
        identity::sign_in_as(kernel, "s2", "bob", json!({}));
    });
    let send = |session: &str, event: &str| {
        crate::support::door::run_as(&served.kernel.host_turn(Some(session)), Some(session), "Desk", None, event, Value::Null).unwrap();
        settled(&served.kernel);
    };
    let state = || served.kernel.program_turn().snapshot_trait("Line", None).state;
    send("s1", "SEND_ASK");
    until("the line waits for its answer", || state() == "asked" && !served.asked.lock().unwrap().is_empty());
    for event in ["SEND_LATE", "SEND_PING", "SEND_NEXT"] {
        send("s2", event);
    }
    assert_eq!(table(&served.kernel, "messagesPostponed"), 3);
    let (key, site) = served.asked.lock().unwrap()[0].clone();
    served.sink.complete(&site, &key, Ok(payload(json!({ "code": 0 }))));
    until("every held message stepped", || !served.kernel.owner_work_in_flight() && ["in_order", "overtaken"].contains(&state().as_str()));
    assert_eq!(state(), "in_order");
}

/// Two signed-out visitors, each in a session of their own: the answer to the held message is its sender's alone.
#[test]
fn a_held_message_of_one_signed_out_visitor_answers_that_visitor_alone() {
    let (_, told) = held_message_among("s2", |_| (), |_| ());
    assert_eq!(told, [(crate::effects::LiveTarget::Origin, Some("s2".to_string()))]);
}
