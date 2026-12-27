//! EXEC-CONC-14: a message that is part of the work its receiver waits on is refused, at every hop.

use super::*;
use crate::kernel::process::Sender;
use crate::entity_source::{EntitySource, InMemoryEntityCache};
use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart, PostTo, ViewerDispatch, ViewerReply};
use crate::resumable::{DispatchContinuation, Progress};
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use serde_json::json;

type Mailbox = Arc<MailboxTurn>;

fn bounded<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(run());
    });
    match got.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(value) => value,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("not refused: the wait cycle hung"),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("the test's thread panicked"),
    }
}

/// `Desk` sends `WORK` to the keyed row `Line`, a program-wide row a row kernel runs.
fn rows_program() -> serde_json::Value {
    json!({ "name": "rows", "typeContractVersion": 1, "orbitals": [{
        "name": "Work",
        "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "Desk", "linkedEntity": "Job",
              "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
            { "name": "Line", "linkedEntity": "Job",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "WORK" }] } },
            { "name": "Own", "linkedEntity": "Job",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "WORK" }] } }],
        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] })
}

fn keyed_rows() -> Arc<RuntimeKernel> {
    super::store_call_tests::served_on(false, rows_program())
}

/// `READ` fetches a store-bound `Ticket`, whose `Rows` driver runs in the ask's frame.
fn reading_program() -> serde_json::Value {
    json!({ "name": "reads", "typeContractVersion": 1, "orbitals": [
        { "name": "Tickets",
          "entity": { "name": "Ticket", "persistence": "persistent", "store": "Rows",
              "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
              "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
          "traits": [], "pages": [] },
        { "name": "Main",
          "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "Beat", "linkedEntity": "Item",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "READ",
                    "effects": [["fetch", "Ticket", { "id": "t1", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
                  { "from": "idle", "to": "idle", "event": "SEEN" },
                  { "from": "idle", "to": "idle", "event": "UNSEEN" }] } }],
          "pages": [] },
        { "name": "Rows",
          "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
          "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
              "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                  "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                  "transitions": [{ "from": "ready", "to": "ready", "event": "ROW_READ",
                      "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "t1", "title": "x" } }]] }] } }],
          "pages": [{ "name": "Rows", "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }
    ] })
}

fn line(row: &str) -> ProcessId {
    ProcessId::row("Line", row)
}

fn viewer() -> ProcessId {
    ProcessId::viewer("v")
}

fn frame(key: &str) -> ProcessId {
    ProcessId::store_call(key)
}

fn tick() -> (String, String) {
    ("Driver".to_string(), "t".to_string())
}

fn hold_mailbox(pool: &OwnerPool, id: &ProcessId) {
    pool.procs.with_or_new(id, |proc| proc.queued = true);
}

/// The judgment `id`'s next turn makes of its mailbox, which a held mailbox never runs.
fn judged(pool: &Arc<OwnerPool>, id: &ProcessId) {
    pool.refuse_all(pool.judge(id));
}

fn queue_len(pool: &OwnerPool, id: &ProcessId) -> usize {
    pool.procs.with(id, |proc| proc.queue.len()).unwrap_or(0)
}

fn frame_work(key: &str) -> Work {
    Work::Frame(Arc::from(key))
}

fn tick_work() -> Work {
    let (trait_name, tick) = tick();
    Work::Tick(trait_name, tick)
}

fn waits_on_frame(pool: &OwnerPool, id: &ProcessId, key: &str) {
    pool.procs.with_or_new(id, |proc| proc.waits.push((u64::MAX, vec![frame_work(key)])));
}

/// The record of a message of `process` whose work serves store call `serves` and is a chain of `firing`.
fn mailbox(pool: &OwnerPool, process: ProcessId, serves: Option<&str>, firing: Option<(String, String)>) -> Mailbox {
    let mut mailbox = pool.plain_message(process);
    let tags = Arc::get_mut(&mut mailbox).expect("unshared");
    if let Some(key) = serves {
        tags.origin = tags.origin.also(frame_work(key));
    }
    if let Some((trait_name, tick)) = firing {
        tags.origin = tags.origin.also(Work::Tick(trait_name, tick));
    }
    mailbox
}

/// The record of the turn that would run the first message of `id`'s mailbox, and that message.
fn taken(pool: &OwnerPool, id: &ProcessId) -> (Mailbox, Queued) {
    let message = pool.procs.with(id, |proc| proc.take(0)).flatten().expect("a message is queued");
    let tagged = pool.tagged_mailbox_turn(pool.place_of(id), MessageKind::Other, id.clone(), &message.message);
    (tagged, message)
}

fn refused(told: &str) -> bool {
    ["SelfWait", "EXEC-CONC-14", "NestedCrossing"].iter().any(|name| told.contains(name))
}

/// `turn`'s `WORK` on row `row`, sent as a call its dispatch parks on: the parked run, else how it ended.
fn call_row(turn: &crate::kernel::Turn<'_>, row: &str) -> Result<DispatchContinuation, String> {
    let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
    match turn.start_dispatch("Line", Some(row), "WORK", Value::Null, None, None) {
        Ok(Progress::Await { continuation, .. }) => Ok(continuation),
        Ok(Progress::Done(outcomes)) => Err(format!("{outcomes:?}")),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// The refusal the call `sent` is parked on has landed with; empty while it is unanswered.
fn call_told(sent: &Result<DispatchContinuation, String>) -> String {
    match sent {
        Err(ended) => ended.clone(),
        Ok(continuation) => match continuation.parked_on_owner_call().and_then(|slot| slot.take()) {
            Some(Ok(Err(error))) => format!("{error:?}"),
            _ => String::new(),
        },
    }
}

#[derive(Debug)]
struct Reached {
    queued: usize,
    told: String,
}

impl Reached {
    fn assert_refused(&self) {
        assert!(self.queued == 0 && refused(&self.told), "not refused as a self-wait: {self:?}");
    }

    fn assert_queued(&self) {
        assert!(self.queued == 1 && self.told.is_empty(), "not queued: {self:?}");
    }
}

/// What a call to row `k1`, set up by `wait`, meets when sent from a turn of `sender` serving `serves`.
fn call_from(sender: ProcessId, serves: Option<&'static str>, wait: impl FnOnce(&mut Proc) + Send + 'static) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &line("k1"));
        pool.procs.with(&line("k1"), wait);
        let turn = kernel.mailbox_turn(mailbox(&pool, sender, serves, None));
        let sent = call_row(&turn, "k1");
        judged(&pool, &line("k1"));
        Reached { queued: queue_len(&pool, &line("k1")), told: call_told(&sent) }
    })
}

/// What a call from work of ask `sent` meets at row `k1`, whose turn is blocked on its host's answer to ask `blocked`.
/// Nothing judges for the row: its own turn never comes back to its mailbox.
fn call_to_a_blocked_row(same_ask: bool, asking: u32) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let blocked = super::super::process_drive::AskId::of_parked(line("k1"));
        let sent = if same_ask { blocked.clone() } else { super::super::process_drive::AskId::of_parked(line("k1")) };
        hold_mailbox(&pool, &line("k1"));
        pool.procs.with(&line("k1"), move |proc| {
            proc.asking = asking as _;
            proc.answering.push(blocked);
        });
        let mut from = mailbox(&pool, viewer(), None, None);
        let tags = Arc::get_mut(&mut from).expect("unshared");
        tags.origin = tags.origin.also(Work::Ask(sent));
        let call = call_row(&kernel.mailbox_turn(from), "k1");
        Reached { queued: queue_len(&pool, &line("k1")), told: call_told(&call) }
    })
}

#[test]
fn a_call_from_an_asks_work_to_the_process_blocked_on_that_ask_is_refused_where_it_lands() {
    call_to_a_blocked_row(true, 1).assert_refused();
}

#[test]
fn control_a_call_from_another_asks_work_to_a_blocked_process_is_queued() {
    call_to_a_blocked_row(false, 1).assert_queued();
}

fn asking_on_frame(proc: &mut Proc) {
    proc.asking = 1;
    proc.waits.push((1, vec![frame_work("f")]));
}

// H1, hop 1 (call).
#[test]
fn a_call_from_a_frames_work_to_a_process_asking_on_that_frame_is_refused() {
    call_from(frame("f"), None, asking_on_frame).assert_refused();
}

// H1 control, hop 1.
#[test]
fn control_a_call_to_a_process_only_held_on_that_frame_is_queued() {
    call_from(frame("f"), None, |proc| {
        proc.held = 1;
        proc.waits.push((1, vec![frame_work("f")]));
    })
    .assert_queued();
}

// H1 control, hop 1.
#[test]
fn control_a_call_from_another_frames_work_is_queued() {
    call_from(frame("g"), None, asking_on_frame).assert_queued();
}

/// A call from frame `f`'s work, queued at row `k1` before the row starts asking on frame `waited`.
fn queued_call_then_wait(waited: &'static str) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &line("k1"));
        pool.procs.with(&line("k1"), |proc| proc.asking = 1);
        let turn = kernel.mailbox_turn(mailbox(&pool, frame("f"), None, None));
        let sent = call_row(&turn, "k1");
        assert_eq!(queue_len(&pool, &line("k1")), 1, "the call was not queued before the wait");
        pool.refuse_all(pool.wait_on(&line("k1"), 1, vec![frame_work(waited)]));
        Reached { queued: queue_len(&pool, &line("k1")), told: call_told(&sent) }
    })
}

// H1, hop 1, retroactive.
#[test]
fn a_queued_call_is_refused_when_its_target_starts_waiting_on_its_frame() {
    queued_call_then_wait("f").assert_refused();
}

// H1 control, retroactive.
#[test]
fn control_a_queued_call_stays_when_its_target_starts_waiting_on_another_frame() {
    queued_call_then_wait("g").assert_queued();
}

/// Whether the work of `from`'s message is refused a wait for tick `Driver.t`: it is part of that tick, or serves a
/// store call the wait rests on.
fn refused_the_tick(kernel: &RuntimeKernel, from: Mailbox) -> bool {
    let pool = kernel.owner_pool();
    let ask = super::super::process_drive::AskId::of_parked(ProcessId::viewer("probe"));
    let entry = pool.note_asking(&kernel.mailbox_turn(from), &ProcessId::viewer("probe"), ask.clone(), None);
    let may = pool.await_tick(&ask, &tick());
    drop(entry);
    !may
}

/// Frame `f2`'s turn, opened while serving `outer`, yields; whether its rest still counts as `f1`'s work.
fn nested_rest_is_refused_for_the_outer_frame(outer: Option<&'static str>) -> bool {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &frame("f2"));
        let turn = kernel.mailbox_turn(mailbox(&pool, frame("f2"), outer, None));
        kernel.continue_store_call_turn(&turn, "f2", parked_turn(kernel.program_turn().idle_continuation()));
        let (rest, _message) = taken(&pool, &frame("f2"));
        waits_on_frame(&pool, &ProcessId::Program, "f1");
        refused_the_tick(&kernel, rest)
    })
}

fn parked_turn(continuation: DispatchContinuation) -> YieldedTurn {
    YieldedTurn { continuation, held: None, what: "parked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: Origin::root() }
}

// H3, hop 10 (a nested frame's rest).
#[test]
fn a_nested_frames_dispatch_still_carries_the_outer_frame() {
    assert!(nested_rest_is_refused_for_the_outer_frame(Some("f1")), "the outer frame was forgotten: not refused as a self-wait");
}

// H3 control.
#[test]
fn control_a_frames_rest_with_no_outer_frame_carries_none() {
    assert!(!nested_rest_is_refused_for_the_outer_frame(None));
}

fn reading() -> Arc<RuntimeKernel> {
    super::store_call_tests::served_on(true, reading_program())
}

/// `Beat`'s `READ` run by a program turn that is a chain of `firing`, parked on its store call.
fn read_from(kernel: &RuntimeKernel, firing: Option<(String, String)>) -> DispatchContinuation {
    let turn = kernel.mailbox_turn(mailbox(kernel.owner_pool(), ProcessId::Program, None, firing));
    let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
    match turn.start_dispatch("Beat", None, "READ", Value::Null, None, None) {
        Ok(Progress::Await { continuation, .. }) => continuation,
        other => panic!("the read did not park on its store call: {other:?}"),
    }
}

fn pass_of(pool: &OwnerPool, key: &str) -> (Mailbox, Queued) {
    let (tagged, message) = taken(pool, &frame(key));
    assert!(matches!(message.message, OwnerMessage::Pass(_)), "the frame's first message is not its driver pass");
    (tagged, message)
}

/// Whether the driver pass, then a completion, of a read opened by a turn of `firing` are part of that tick.
fn pass_and_completion_carry(firing: Option<(String, String)>) -> (bool, bool) {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let opened = read_from(&kernel, firing);
        let key = opened.parked_on_call().expect("parked on the store call").key().to_string();
        let (pass, _pass_message) = pass_of(&pool, &key);
        let completion = OwnerMessage::Completion(OwnerCompletion { site: crate::resumable::CallSite { orbital: None, trait_name: "RowsDriver".into(), follow_on: true, entity_id: key.clone(), emit: Default::default() }, key: "k".into(), kind: CompletionKind::Ended, receipt: None, receiver: frame(&key), context: Arc::default() });
        let completed = pool.tagged_mailbox_turn(pool.place_of(&frame(&key)), MessageKind::Completion, frame(&key), &completion);
        (refused_the_tick(&kernel, pass), refused_the_tick(&kernel, completed))
    })
}

// H4 and H5, hops 13 and 14.
#[test]
fn a_driver_pass_and_its_completion_carry_the_openers_works() {
    assert_eq!(pass_and_completion_carry(Some(tick())), (true, true), "(pass, completion) lost the opener's tick: not refused as a self-wait");
}

/// Whether the frame's process of a parked read is there once its mailbox rested with its call open, and once the call
/// landed.
fn frame_process_after_rest_and_after_landing() -> (bool, bool) {
    bounded(|| {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let opened = read_from(&kernel, None);
        let key = opened.parked_on_call().expect("parked on the store call").key().to_string();
        let _pass = pass_of(&pool, &key);
        pool.procs.with(&frame(&key), |proc| proc.queued = false);
        pool.rest(&frame(&key));
        let open = pool.procs.has(&frame(&key));
        kernel.store_calls.land(&key, &Default::default());
        (open, pool.procs.placed(&frame(&key)))
    })
}

// The frame's own process holds its call's chain, works and askers, so it lives as long as the call.
#[test]
fn a_store_calls_frame_process_lives_while_its_call_is_open() {
    assert!(frame_process_after_rest_and_after_landing().0, "the frame's process left with its call open");
}

#[test]
fn control_a_store_calls_frame_process_leaves_when_its_call_lands() {
    assert!(!frame_process_after_rest_and_after_landing().1, "the frame's process outlived its call");
}

// H4 and H5 control.
#[test]
fn control_an_untagged_openers_pass_and_completion_carry_no_tick() {
    assert_eq!(pass_and_completion_carry(None), (false, false));
}

/// Whether the shared read's pass is part of the tick a follower of it was asked by.
fn shared_pass_carries_the_followers(firing: Option<(String, String)>) -> bool {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let leader = read_from(&kernel, None);
        let call = leader.parked_on_call().expect("parked on the store call");
        // The driver's run has parked on its own work: an identical read may now follow it.
        kernel.store_calls.book(call.key(), "work");
        kernel.store_calls.park(call);
        let follower = read_from(&kernel, firing);
        let followed = follower.parked_on_call().expect("parked on the store call");
        assert!(followed.follows() && followed.key() == call.key(), "the second read did not follow the first");
        let (pass, _message) = pass_of(&pool, call.key());
        refused_the_tick(&kernel, pass)
    })
}

// H4, `call_for`'s follower.
#[test]
fn a_follower_of_a_store_call_adds_its_works_to_the_frame() {
    assert!(shared_pass_carries_the_followers(Some(tick())), "the follower's tick never reached the frame: not refused as a self-wait");
}

// H4 control.
#[test]
fn control_an_untagged_follower_adds_nothing_to_the_frame() {
    assert!(!shared_pass_carries_the_followers(None));
}

fn never_run() -> ViewerDispatch {
    never_run_of("Line")
}

/// A dispatch to `Own`, on no boot page: the session's own instance, so its mailbox takes it.
fn session_dispatch() -> ViewerDispatch {
    never_run_of("Own")
}

fn never_run_of(trait_name: &str) -> ViewerDispatch {
    let name = DispatchName::Event { trait_name: trait_name.into(), event: "WORK".into() };
    let start = DispatchStart::new(name, |_| unreachable!("a held mailbox runs nothing"));
    ViewerDispatch::new(None, None, start)
}

/// The refusal `reply` has landed with; empty while it is out.
fn reply_told(reply: ViewerReply) -> String {
    let (told, heard) = std::sync::mpsc::channel();
    reply.when_ready(move |result| {
        let _ = told.send(result.err().map(|error| format!("{error:?}")).unwrap_or_default());
    });
    heard.try_recv().unwrap_or_default()
}

/// A guest dispatch posted to session `v`, held and waiting on store call `f`, by the work of frame `sender`.
fn guest_dispatch_from_frame(sender: &'static str) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        kernel.viewer_owner("v").expect("a served program has session kernels");
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &viewer());
        pool.procs.with(&viewer(), |proc| proc.held = 1);
        waits_on_frame(&pool, &viewer(), "f");
        let turn = kernel.host_turn(Some("v")).in_message(Some(mailbox(&pool, frame(sender), None, None)));
        let reply = turn.post_dispatch(session_dispatch(), PostTo::Guest { calls_back: false });
        judged(&pool, &viewer());
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &viewer()), told }
    })
}

// H2, hop 4 (guest dispatch).
#[test]
fn a_guest_dispatch_made_while_serving_a_store_call_is_refused_where_it_is_waited_on() {
    guest_dispatch_from_frame("f").assert_refused();
}

// H2 control.
#[test]
fn control_a_guest_dispatch_serving_another_store_call_is_queued() {
    guest_dispatch_from_frame("g").assert_queued();
}

/// A completion route's post (`post_answered`) by the work of frame `sender`, to row `k1` held and waiting on `f`:
/// what its poster is told.
fn route_post_from_frame(sender: &'static str) -> String {
    bounded(move || {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default());
        kernel.serve_here();
        kernel.answer_calls_by_host();
        kernel.register_schema(from_json_value(&rows_program()).expect("the program parses")).expect("the program registers");
        let pool = Arc::clone(kernel.owner_pool());
        // Left idle: the post starts it, and the drain the poster waits in is the judgment.
        pool.procs.with_or_new(&line("k1"), |proc| proc.held = 1);
        waits_on_frame(&pool, &line("k1"), "f");
        let turn = kernel.mailbox_turn(mailbox(&pool, frame(sender), None, None));
        let answer = |_: &crate::resumable::IoRequest| -> crate::resumable::IoAnswer { unreachable!("a held row asks nothing") };
        let told = turn.post_answered(never_run().addressed_to("Line", "k1"), &answer);
        format!("{:?}", told.map(|_| ()))
    })
}

/// A viewer's dispatch to the boot-page trait `Line`, by the work of frame `sender`, the program held and waiting on `f`.
fn boot_page_dispatch_from_frame(sender: &'static str) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        kernel.viewer_owner("v").expect("a served program has session kernels");
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &ProcessId::Program);
        pool.procs.with(&ProcessId::Program, |proc| proc.held = 1);
        waits_on_frame(&pool, &ProcessId::Program, "f");
        let before = queue_len(&pool, &ProcessId::Program);
        let turn = kernel.host_turn(Some("v")).in_message(Some(mailbox(&pool, frame(sender), None, None)));
        let reply = turn.post_dispatch(never_run(), PostTo::Viewer);
        judged(&pool, &ProcessId::Program);
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &ProcessId::Program) - before, told }
    })
}

#[test]
fn a_viewers_dispatch_to_a_boot_page_trait_is_refused_where_the_program_waits_on_its_frame() {
    boot_page_dispatch_from_frame("f").assert_refused();
}

#[test]
fn control_a_viewers_dispatch_to_a_boot_page_trait_is_queued_at_the_program() {
    boot_page_dispatch_from_frame("g").assert_queued();
}

// H2, hop 4 (completion route). A queued post ends "nothing is runnable"; a refused one never enters the mailbox.
#[test]
fn a_completion_route_dispatch_of_a_frames_work_carries_the_frame() {
    let told = route_post_from_frame("f");
    assert!(refused(&told) && !told.contains("nothing is runnable"), "queued, not refused as a self-wait: {told}");
}

// H2 control.
#[test]
fn control_a_completion_route_dispatch_of_another_frames_work_is_queued() {
    let told = route_post_from_frame("g");
    assert!(told.contains("nothing is runnable"), "not queued: {told}");
}

/// Session `v`'s call to row `k1`, its run parked: the kernel, the run and the record of its sender.
fn call_from_v(kernel: &RuntimeKernel) -> (crate::kernel::Turn<'_>, DispatchContinuation) {
    let pool = kernel.owner_pool();
    hold_mailbox(pool, &viewer());
    hold_mailbox(pool, &line("k1"));
    let turn = kernel.mailbox_turn(mailbox(pool, viewer(), None, None));
    let sent = call_row(&turn, "k1").expect("the call is sent and its sender parks");
    (turn, sent)
}

fn post_to_v(kernel: &RuntimeKernel, from: Mailbox, sender: Sender) -> Reached {
    let turn = kernel.host_turn(Some("v")).in_message(Some(from));
    let reply = turn.post_dispatch(session_dispatch().sent_by(sender, &Origin::root()), PostTo::Viewer);
    judged(kernel.owner_pool(), &viewer());
    let told = reply_told(reply);
    Reached { queued: queue_len(kernel.owner_pool(), &viewer()), told }
}

/// What session `v`, parked on its call, is sent by the callee's work on that call, or by an unrelated turn of the callee.
fn post_to_a_parked_caller(by_the_call: bool, sender: Sender) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        kernel.viewer_owner("v").expect("a served program has session kernels");
        let pool = Arc::clone(kernel.owner_pool());
        let (turn, mut sent) = call_from_v(&kernel);
        let (called, _call) = taken(&pool, &line("k1"));
        sent.held = Some(Box::new(pool.hold(viewer())));
        kernel.park_turn(&turn, parked_turn(sent));
        assert_eq!(kernel.parked_call_count(), 1, "the caller did not park");
        let from = if by_the_call { called } else { mailbox(&pool, line("k1"), None, None) };
        post_to_v(&kernel, from, sender)
    })
}

/// What session `v`, parked on its call, is sent by guest work of an ask the callee's turn on that call makes, the ask
/// answered as `answered` says.
fn guest_work_post_to_a_parked_caller(answered: fn(crate::kernel::Answering) -> crate::kernel::Answering) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        kernel.viewer_owner("v").expect("a served program has session kernels");
        let pool = Arc::clone(kernel.owner_pool());
        let (turn, mut sent) = call_from_v(&kernel);
        let (called, _call) = taken(&pool, &line("k1"));
        sent.held = Some(Box::new(pool.hold(viewer())));
        kernel.park_turn(&turn, parked_turn(sent));
        let ask = super::super::process_drive::AskId::of_parked(ProcessId::viewer("probe"));
        let _entry = pool.note_asking(&kernel.mailbox_turn(called), &ProcessId::viewer("probe"), ask.clone(), None);
        let answering = answered(crate::kernel::Answering::of(ask, 1, Some(pool.id()), true));
        let posting = kernel.host_turn(Some("v")).answering(&answering);
        let reply = posting.post_dispatch(session_dispatch(), PostTo::Guest { calls_back: false });
        judged(&pool, &viewer());
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &viewer()), told }
    })
}

#[test]
fn a_keyed_guest_dispatch_into_its_askers_pool_waits_in_the_mailbox() {
    guest_work_post_to_a_parked_caller(|answering| answering.unwaited()).assert_queued();
}

#[test]
fn control_an_unkeyed_guest_dispatch_into_its_askers_pool_is_refused() {
    guest_work_post_to_a_parked_caller(|answering| answering).assert_refused();
}

// H9, hop 7 (park on an owner call).
#[test]
fn a_dispatch_from_work_of_a_call_its_target_waits_on_is_refused() {
    post_to_a_parked_caller(true, Sender::Waits).assert_refused();
}

// H9 control.
#[test]
fn control_a_dispatch_from_the_callees_unrelated_turn_waits_in_the_mailbox() {
    post_to_a_parked_caller(false, Sender::Waits).assert_queued();
}

#[test]
fn a_dispatch_nobody_waits_on_from_work_of_a_call_its_target_waits_on_waits_in_the_mailbox() {
    post_to_a_parked_caller(true, Sender::DoesNotWait).assert_queued();
}

/// A send nobody waits on, by a step serving store call `serves`, to session `v`, held and waiting on store call `f`.
fn unwaited_post_serving(serves: &'static str) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        kernel.viewer_owner("v").expect("a served program has session kernels");
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &viewer());
        pool.procs.with(&viewer(), |proc| proc.held = 1);
        waits_on_frame(&pool, &viewer(), "f");
        let turn = kernel.host_turn(Some("v")).in_message(Some(mailbox(&pool, line("k1"), None, None)));
        let dispatch = session_dispatch().sent_by(Sender::DoesNotWait, &Origin::root().also(frame_work(serves)));
        let reply = turn.post_dispatch(dispatch, PostTo::Viewer);
        judged(&pool, &viewer());
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &viewer()), told }
    })
}

#[test]
fn a_dispatch_nobody_waits_on_stays_part_of_the_store_frame_it_serves() {
    unwaited_post_serving("f").assert_refused();
}

#[test]
fn control_a_dispatch_nobody_waits_on_serving_another_frame_is_queued() {
    unwaited_post_serving("g").assert_queued();
}

/// The same post while a host thread waits in place for the call.
fn post_to_a_host_waiting_caller(by_the_call: bool) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        kernel.viewer_owner("v").expect("a served program has session kernels");
        let pool = Arc::clone(kernel.owner_pool());
        let (_turn, sent) = call_from_v(&kernel);
        let (called, _call) = taken(&pool, &line("k1"));
        let session = pool.hold(viewer());
        let _wait = pool.wait_holding(&sent, Some(&session), &Origin::root());
        let from = if by_the_call { called } else { mailbox(&pool, line("k1"), None, None) };
        post_to_v(&kernel, from, Sender::Waits)
    })
}

// H13, hop 16 (host run waiting in place).
#[test]
fn a_host_runs_wait_on_a_call_refuses_a_dispatch_from_that_call() {
    post_to_a_host_waiting_caller(true).assert_refused();
}

// H13 control.
#[test]
fn control_a_host_runs_wait_on_a_call_queues_an_unrelated_dispatch() {
    post_to_a_host_waiting_caller(false).assert_queued();
}

fn call_to_a_held_instance(serves: Option<&'static str>) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let trait_name = pool.row_owner("Line").to_string();
        hold_mailbox(&pool, &line("k1"));
        pool.procs.with(&line("k1"), |proc| {
            proc.held = 1;
            proc.instances.push(HeldInstance { trait_name, row: "k1".to_string(), waits_on: Some("f".to_string()) });
        });
        let turn = kernel.mailbox_turn(mailbox(&pool, viewer(), serves, None));
        let sent = call_row(&turn, "k1");
        judged(&pool, &line("k1"));
        Reached { queued: queue_len(&pool, &line("k1")), told: call_told(&sent) }
    })
}

// H11, hop 1 (call to a held instance).
#[test]
fn a_call_to_a_held_instance_from_work_serving_its_store_call_is_refused() {
    call_to_a_held_instance(Some("f")).assert_refused();
}

// H11 control.
#[test]
fn control_a_call_to_a_held_instance_from_unrelated_work_is_queued() {
    call_to_a_held_instance(None).assert_queued();
}

/// A dispatch to row `k1`, which waits for a tick the program runs, by the callee (row `k2`) of a call `origin` sent.
fn dispatch_one_hop_from(origin: ProcessId) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &line("k1"));
        hold_mailbox(&pool, &line("k2"));
        pool.procs.with(&line("k1"), |proc| {
            proc.asking = 1;
            proc.waits.push((1, vec![tick_work(), Work::Program]));
        });
        let turn = kernel.mailbox_turn(mailbox(&pool, origin, None, None));
        let _sent = call_row(&turn, "k2").expect("the call is sent and its sender parks");
        let (called, _call) = taken(&pool, &line("k2"));
        let reply = kernel.mailbox_turn(called).post_dispatch(never_run().addressed_to("Line", "k1"), PostTo::Program);
        judged(&pool, &line("k1"));
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &line("k1")), told }
    })
}

// H10, hop 4 (program work, one call away).
#[test]
fn a_dispatch_from_the_programs_work_to_a_row_waiting_for_a_tick_is_refused() {
    dispatch_one_hop_from(ProcessId::Program).assert_refused();
}

// H10 control.
#[test]
fn control_a_dispatch_from_a_sessions_work_to_a_row_waiting_for_a_tick_is_queued() {
    dispatch_one_hop_from(viewer()).assert_queued();
}

/// Whether the tick an asker serving `serves` asks for is run as that store call's work.
fn asked_tick_serves_f(serves: Option<&'static str>) -> bool {
    bounded(move || {
        let kernel = super::store_call_tests::served_on(true, rows_program());
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &ProcessId::Program);
        let asking = mailbox(&pool, viewer(), serves, None);
        let ask = super::super::process_drive::AskId::of_parked(viewer());
        let _entry = pool.note_asking(&kernel.mailbox_turn(Arc::clone(&asking)), &viewer(), ask.clone(), None);
        let answering = crate::kernel::Answering::of(ask, 1, Some(pool.id()), true);
        let (sent, _reply) = kernel.mailbox_turn(asking).answering(&answering).post_asked_tick("Driver", "t", None);
        assert_eq!(sent, DueTickSent::Sent, "the tick was not sent");
        let message = pool.procs.with(&ProcessId::Program, |proc| proc.take(0)).flatten().expect("the tick is queued");
        let ticking = pool.tagged_mailbox_turn(None, MessageKind::DueTick, ProcessId::Program, &message.message);
        waits_on_frame(&pool, &ProcessId::Program, "f");
        let probe = super::super::process_drive::AskId::of_parked(ProcessId::viewer("probe"));
        let _probe = pool.note_asking(&kernel.mailbox_turn(ticking), &ProcessId::viewer("probe"), probe.clone(), None);
        !pool.await_tick(&probe, &("Other".to_string(), "u".to_string()))
    })
}

// H6, hops 11 and 12 (asked tick firing).
#[test]
fn an_asked_tick_carries_the_askers_frame() {
    assert!(asked_tick_serves_f(Some("f")), "the tick lost the asker's store call: not refused as a self-wait");
}

// H6 control.
#[test]
fn control_an_asked_tick_of_an_asker_serving_nothing_carries_no_frame() {
    assert!(!asked_tick_serves_f(None));
}

/// Whether frame `f`'s work may wait for `Driver.t` while row `k1`, waiting on `f`, holds a queued tick message.
fn may_await_with_a_queued_tick(due: bool) -> bool {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &line("k1"));
        waits_on_frame(&pool, &line("k1"), "f");
        pool.procs.with(&line("k1"), |proc| {
            proc.held = 1;
            proc.queue.push_back(Queued { message: OwnerMessage::Tick { trait_name: "Driver".to_string(), tick: "t".to_string(), rows: Vec::new(), due, mail: TickMail::Rows, join: None, context: Arc::default() }, owed: None, put_ns: 0 });
        });
        let ask = super::super::process_drive::AskId::of_parked(viewer());
        let _entry = pool.note_asking(&kernel.mailbox_turn(mailbox(&pool, frame("f"), None, None)), &viewer(), ask.clone(), None);
        pool.await_tick(&ask, &tick())
    })
}

// H12, the tick's queued part.
#[test]
fn a_tick_part_queued_at_a_process_holding_the_askers_frame_refuses_the_await() {
    assert!(!may_await_with_a_queued_tick(true), "the await was not refused as a self-wait");
}

// H12 control.
#[test]
fn control_a_queued_tick_that_is_no_part_of_the_firing_refuses_nothing() {
    assert!(may_await_with_a_queued_tick(false));
}

/// `Page` seeds on `/desk`; `Seeder` hears the route's `$MOUNT`.
fn desk_program() -> serde_json::Value {
    json!({ "name": "desk", "typeContractVersion": 1, "orbitals": [{
        "name": "Desk",
        "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "string", "default": "" }] },
        "traits": [
            { "name": "Page", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } },
            { "name": "Seeder", "linkedEntity": "Note", "listens": [{ "event": "$MOUNT", "triggers": "SEED_PAGE" }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "SEED_PAGE", "name": "Seed page", "payloadSchema": [{ "name": "route", "type": "string", "required": true }] }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SEED_PAGE", "effects": [["set", "@entity.got", "@payload.route"]] }] } }],
        "pages": [{ "name": "DeskPage", "path": "/desk", "traits": [{ "ref": "Page" }] }] }] })
}

/// A route mount posted by frame `sender`'s work; once its seeding resend is queued the program starts waiting on
/// store call `f`. Answers how many seeding dispatches stay queued.
fn seeding_left_queued(sender: &'static str) -> usize {
    bounded(move || {
        let kernel = super::store_call_tests::served_on(true, desk_program());
        let pool = Arc::clone(kernel.owner_pool());
        let seed = crate::effects::MountSeed { r#trait: "Page".to_string(), event: crate::effects::LifecycleEvent::Init };
        let mount = crate::kernel::viewer_dispatch::RouteMount { owed: Default::default(), route: Some("/desk".to_string()), crumb: None, seeds: vec![seed], entity_id: None, payload: Value::Null, locale: None, viewer: None };
        let turn = kernel.mailbox_turn(mailbox(&pool, frame(sender), None, None));
        let _reply = kernel.post_route_mount(&turn, mount, None, None, PostTo::Program);
        let (done, got) = std::sync::mpsc::channel();
        let probed = Arc::clone(&pool);
        // Posted behind the announce, so it runs after the resend was sent and before the seeding does.
        kernel.post_host_run(None, false, Box::new(move |_| {
            let seedings = |proc: &mut Proc| proc.messages().filter(|message| matches!(message, OwnerMessage::Dispatch(_))).count();
            let before = probed.procs.with(&ProcessId::Program, seedings).unwrap_or(0);
            probed.procs.with(&ProcessId::Program, |proc| proc.held += 1);
            probed.refuse_all(probed.wait_on(&ProcessId::Program, u64::MAX, vec![frame_work("f")]));
            let after = probed.procs.with(&ProcessId::Program, seedings).unwrap_or(0);
            probed.procs.with(&ProcessId::Program, |proc| {
                proc.held -= 1;
                proc.waits.retain(|(wait, _)| *wait != u64::MAX);
            });
            let _ = done.send((before, after));
        }));
        kernel.settle_host_work();
        let (before, after) = got.try_recv().expect("the probe ran");
        assert_eq!(before, 1, "the seeding resend was not queued when the probe ran");
        after
    })
}

// H7, hop 19 (the mount's seeding resend).
#[test]
fn a_mounts_seeding_resend_keeps_the_posting_turns_works() {
    assert_eq!(seeding_left_queued("f"), 0, "the seeding resend was not refused as a self-wait");
}

// H7 control.
#[test]
fn control_a_mounts_seeding_resend_of_another_frames_post_is_queued() {
    assert_eq!(seeding_left_queued("g"), 1);
}

/// The asks listed as waiting for a firing, and the waits of `viewer()`, after its ask awaited `Driver.t` and, when
/// `answered`, after its park ended too.
fn left_by_an_await(firing: Option<(String, String)>, answered: bool) -> (bool, usize, usize) {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let ask = super::super::process_drive::AskId::of_parked(viewer());
        let entry = pool.note_asking(&kernel.mailbox_turn(mailbox(&pool, viewer(), None, firing)), &viewer(), ask.clone(), None);
        let may = pool.await_tick(&ask, &tick());
        let entry = (!answered).then_some(entry);
        let left = (may, pool.due_ticks.awaited().len(), pool.procs.with(&viewer(), |proc| proc.waits.len()).unwrap_or(0));
        drop(entry);
        left
    })
}

#[test]
fn an_answered_ask_leaves_no_tick_wait_behind() {
    assert_eq!(left_by_an_await(None, true), (true, 0, 0));
}

#[test]
fn control_an_open_ask_waits_for_the_tick_it_asked_for() {
    assert_eq!(left_by_an_await(None, false), (true, 1, 1));
}

#[test]
fn an_ask_of_the_firing_itself_is_refused_and_publishes_no_wait() {
    assert_eq!(left_by_an_await(Some(tick()), false), (false, 0, 0));
}

/// An answer posted while its asker (a chain of `firing`) is registered, tagged after the entry dropped.
fn late_tagged_answer_is_part_of_the_tick(firing: Option<(String, String)>) -> bool {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        hold_mailbox(&pool, &ProcessId::Program);
        let ask = super::super::process_drive::AskId::of_parked(viewer());
        let entry = pool.note_asking(&kernel.mailbox_turn(mailbox(&pool, viewer(), None, firing)), &viewer(), ask.clone(), None);
        let mut reply = ViewerReply::answered(Ok(Vec::new()));
        reply.for_ask = Some(ask);
        reply.then_posted(Arc::clone(&kernel), None, Box::new(|_| {}));
        drop(entry);
        let (answer, _message) = taken(&pool, &ProcessId::Program);
        refused_the_tick(&kernel, answer)
    })
}

// H8, hop 18 (answer).
#[test]
fn an_answer_keeps_its_works_after_the_asker_entry_drops() {
    assert!(late_tagged_answer_is_part_of_the_tick(Some(tick())), "the answer lost its asker's tick: not refused as a self-wait");
}

// H8 control.
#[test]
fn control_an_answer_to_an_untagged_asker_carries_no_tick() {
    assert!(!late_tagged_answer_is_part_of_the_tick(None));
}

/// `message`'s works are exactly `works`.
fn assert_origin(message: &OwnerMessage, works: &[Work]) {
    let expected = works.iter().fold(Origin::root(), |origin, work| origin.also(work.clone()));
    assert_eq!(message.origin(), expected);
}

#[test]
fn every_message_kind_has_one_origin() {
    bounded(|| {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        let sent_by = frame_work("f");
        let carried = Origin::root().also(sent_by.clone());
        let waiter = |origin: Origin| {
            let (reply, _waiting) = pool.viewer_dispatches_reply_to();
            Box::new(DueWaiter { reply, _ticket: None, for_ask: None, report: false, origin, op: None })
        };
        let tick_message = |due: bool| OwnerMessage::Tick { trait_name: "Driver".to_string(), tick: "t".to_string(), rows: Vec::new(), due, mail: TickMail::Rows, join: None, context: Arc::default() };
        let due_tick = |waiter| OwnerMessage::DueTick { trait_name: "Driver".to_string(), tick: "t".to_string(), waiter, asked_by_host: None, context: Arc::default(), join: None };

        assert_origin(&OwnerMessage::Deliver(Box::new(SentUnit::resting_at("Line", "k1"))), &[]);
        assert_origin(&tick_message(true), &[tick_work()]);
        assert_origin(&tick_message(false), &[]);
        assert_origin(&due_tick(None), &[tick_work()]);
        assert_origin(&due_tick(Some(waiter(carried.clone()))), &[sent_by.clone(), tick_work()]);
        let completion = OwnerCompletion { site: crate::resumable::CallSite { orbital: None, trait_name: "RowsDriver".into(), follow_on: true, entity_id: "f".into(), emit: Default::default() }, key: "k".into(), kind: CompletionKind::Ended, receipt: None, receiver: frame("f"), context: Arc::default() };
        assert_origin(&OwnerMessage::Completion(completion), &[]);
        assert_origin(&OwnerMessage::EndSession { session: "v".to_string(), ended: None, if_quiet: false, context: Arc::default() }, &[]);
        assert_origin(&OwnerMessage::Drop { id: line("k1"), done: Box::new(|_| {}) }, &[]);
        assert_origin(&OwnerMessage::HostRun { work: Box::new(|_| {}), context: Arc::default(), kind: MessageKind::HostRun, origin: carried.clone() }, &[sent_by.clone()]);

        let mut rest = parked_turn(kernel.program_turn().idle_continuation());
        rest.origin = carried.clone();
        assert_origin(&OwnerMessage::Continue(Box::new(rest), None), &[sent_by.clone()]);

        let mut dispatch = never_run();
        dispatch.origin = carried.clone();
        let (reply, _waiting) = pool.viewer_dispatches_reply_to();
        let thread = crate::kernel::viewer_dispatch::ViewerThread { context: Arc::default() };
        let message = crate::kernel::viewer_dispatch::ViewerMessage { dispatch, thread, viewer: "v".to_string(), reply };
        assert_origin(&OwnerMessage::Dispatch(Box::new(message)), &[sent_by.clone()]);

        hold_mailbox(&pool, &line("k1"));
        let turn = kernel.mailbox_turn(mailbox(&pool, viewer(), Some("f"), None));
        let sent = call_row(&turn, "k1").expect("the call is sent and its sender parks");
        let call = sent.parked_on_owner_call().expect("parked on the call").work().expect("a call between owners");
        let (_tagged, called) = taken(&pool, &line("k1"));
        assert!(matches!(called.message, OwnerMessage::Call(..)), "the row was not sent a call");
        assert_origin(&called.message, &[sent_by.clone(), call]);

        hold_mailbox(&pool, &ProcessId::Program);
        let mut answered = ViewerReply::answered(Ok(Vec::new()));
        answered.origin = carried.clone();
        answered.then_posted(Arc::clone(&kernel), None, Box::new(|_| {}));
        let (_tagged, answer) = taken(&pool, &ProcessId::Program);
        assert!(matches!(answer.message, OwnerMessage::Answer { .. }), "the program was not sent the answer");
        assert_origin(&answer.message, &[sent_by.clone()]);

        let kernel = reading();
        let opened = read_from(&kernel, Some(tick()));
        let key = opened.parked_on_call().expect("parked on the store call").key().to_string();
        let (_tagged, pass) = pass_of(kernel.owner_pool(), &key);
        assert_origin(&pass.message, &[Work::Program, tick_work()]);
    });
}
