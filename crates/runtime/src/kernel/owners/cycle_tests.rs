//! EXEC-CONC-14: a message that is part of the work its receiver waits on is refused, at every hop.

use super::*;
use super::store_call_tests::settled;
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
                  { "from": "idle", "to": "idle", "event": "READ_OTHER",
                    "effects": [["fetch", "Ticket", { "id": "t2", "emit": { "success": "SEEN", "failure": "UNSEEN" } }]] },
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

/// Session `v`'s `Own`, the process [`session_dispatch`] is mail for.
fn own() -> ProcessId {
    ProcessId::part("v", "Own")
}

/// Session `v`'s `Beat`, the process whose turn reads.
fn beat() -> ProcessId {
    ProcessId::part("v", "Beat")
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

/// The turn of `mailbox`'s message, in the session its process is.
fn turn_in<'k>(kernel: &'k RuntimeKernel, mailbox: Mailbox) -> crate::kernel::Turn<'k> {
    let (ProcessId::Session(session) | ProcessId::Part(session, _)) = &mailbox.process else { return kernel.mailbox_turn(mailbox) };
    let in_session = kernel.host_turn(Some(&**session));
    kernel.mailbox_turn(mailbox).carrying(in_session)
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
        Ok(Progress::Await { continuation, .. }) => {
            settled(kernel);
            continuation
        }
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
        kernel.fail_store_call(&key, crate::kernel::call::Down::NoReply);
        settled(&kernel);
        pool.drain_turn(&frame(&key), 8);
        (open, pool.procs.placed(&frame(&key)))
    })
}

// EXEC-STORE-4: the driver an entity's `store` names is one process, there while it keeps a call.
#[test]
fn a_store_driver_is_a_process_while_it_keeps_a_call() {
    bounded(|| {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        assert!(pool.driver_processes().is_empty(), "control: no driver was asked yet");
        let opened = read_from(&kernel, None);
        assert_eq!(pool.driver_processes(), [ProcessId::driver("Rows")]);
        kernel.fail_store_call(opened.parked_on_call().expect("parked on the store call").key(), crate::kernel::call::Down::NoReply);
        settled(&kernel);
        assert!(pool.driver_processes().is_empty(), "the driver's process outlived what it kept");
    });
}

/// Row `k1` waits on call C, whose work reads a ticket `other` is or is not being read already, and holds in its mailbox
/// host work of the open read's own. Whether that work is refused once the driver has judged the read.
fn work_of_the_leader_at_a_caller_of_the_follower(same_read: bool, blocked: bool) -> bool {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let lead = read_from(&kernel, None);
        let lead = lead.parked_on_call().expect("parked on the store call").key().to_string();
        let frame_call = pool.frame_call(&lead).expect("the open read's frame");
        frame_call.book("work");
        frame_call.park();
        settled(&kernel);
        let driver = ProcessId::driver("Rows");
        hold_mailbox(&pool, &driver);
        let call = Arc::new(crate::kernel::process::CallChain::of(u64::MAX, line("k1")));
        let mut asking = mailbox(&pool, beat(), None, None);
        let tags = Arc::get_mut(&mut asking).expect("unshared");
        tags.origin = tags.origin.also(Work::Call(Arc::clone(&call)));
        let follower = {
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            match turn_in(&kernel, asking).start_dispatch("Beat", None, if same_read { "READ" } else { "READ_OTHER" }, Value::Null, None, None) {
                Ok(Progress::Await { continuation, .. }) => continuation,
                other => panic!("the read did not park on its store call: {other:?}"),
            }
        };
        call.publish(1, OwnerPool::waited(&follower).into());
        // Blocked in its turn on its host's answer: the mailbox stays taken and no turn of the row's comes to judge it.
        if blocked {
            hold_mailbox(&pool, &line("k1"));
        }
        pool.procs.with_or_new(&line("k1"), |proc| {
            if blocked {
                proc.asking = 1;
                proc.answering.push(super::super::process_drive::AskId::of_parked(line("k1")));
            } else {
                proc.held = 1;
            }
            proc.waits.push((2, vec![Work::Call(call)]));
        });
        let _ = pool.mail(line("k1"), OwnerMessage::HostRun { work: Box::new(|_| {}), context: Arc::default(), kind: MessageKind::HostRun, origin: Origin::root().also(frame_work(&lead)) });
        if !blocked {
            pool.drain_turn(&line("k1"), 8);
        }
        assert_eq!(queue_len(&pool, &line("k1")), 1, "control: nothing rests on the open read before the driver judges the second one");
        pool.procs.with(&driver, |proc| proc.queued = false);
        pool.wake_process(&driver);
        settled(&kernel);
        if !blocked && pool.procs.with(&line("k1"), |proc| proc.queued).unwrap_or(false) {
            pool.drain_turn(&line("k1"), 8);
        }
        queue_len(&pool, &line("k1")) == 0
    })
}

// EXEC-CONC-14: a read that follows another waits on it from the driver's turn on, after its asker parked: whoever waits
// on that asker judges its mailbox again.
#[test]
fn a_caller_judges_its_mailbox_again_once_the_read_it_waits_behind_follows_another() {
    assert!(work_of_the_leader_at_a_caller_of_the_follower(true, false), "the leader's work stays queued at a process that waits on it: a cycle nobody ends");
}

#[test]
fn control_a_read_of_another_row_leaves_the_callers_mailbox_as_it_was() {
    assert!(!work_of_the_leader_at_a_caller_of_the_follower(false, false));
}

// EXEC-CONC-14: a process blocked on its host's answer is judged when what it waits on moves, since it takes no message.
#[test]
fn a_caller_blocked_on_its_hosts_answer_is_judged_once_its_read_follows_another() {
    assert!(work_of_the_leader_at_a_caller_of_the_follower(true, true), "the leader's work stays queued at a blocked process that waits on it");
}

#[test]
fn control_a_read_of_another_row_leaves_a_blocked_callers_mailbox_as_it_was() {
    assert!(!work_of_the_leader_at_a_caller_of_the_follower(false, true));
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
        let asked = pool.frame_call(call.key()).expect("the frame holds its call");
        asked.book("work");
        asked.park();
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
        hold_mailbox(&pool, &own());
        pool.procs.with(&own(), |proc| proc.held = 1);
        waits_on_frame(&pool, &own(), "f");
        let turn = kernel.host_turn(Some("v")).in_message(Some(mailbox(&pool, frame(sender), None, None)));
        let reply = turn.post_dispatch(session_dispatch(), PostTo::Guest { calls_back: false });
        judged(&pool, &own());
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &own()), told }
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
fn route_post_from_frame(sender: &'static str, same_instance: bool) -> String {
    bounded(move || {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.serve_here();
        kernel.answer_calls_by_host();
        kernel.register_schema(from_json_value(&rows_program()).expect("the program parses")).expect("the program registers");
        let pool = Arc::clone(kernel.owner_pool());
        // Left idle: the post starts it, and the drain the poster waits in is the judgment.
        pool.procs.with_or_new(&line("k1"), |proc| proc.held = 1);
        waits_on_frame(&pool, &line("k1"), "f");
        if same_instance {
            pool.procs.with(&line("k1"), |proc| proc.instances.push(HeldInstance { trait_name: "Line".to_string(), row: "k1".to_string(), waits_on: None }));
        }
        let turn = kernel.mailbox_turn(mailbox(&pool, frame(sender), None, None));
        let answer = |_: &crate::resumable::IoRequest| -> crate::resumable::IoAnswer { unreachable!("a held row asks nothing") };
        let name = DispatchName::Event { trait_name: "Line".into(), event: "WORK".into() };
        let start = DispatchStart::new(name, |_| Err(KernelError::Internal("the row's step ran".to_string()).into()));
        let told = turn.post_answered(ViewerDispatch::new(None, None, start).addressed_to("Line", "k1"), &answer);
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

// H2, hop 4 (completion route). The work a held row waits on dispatches to that row: it is that work's call to it, so it
// runs beside the wait. A queued post would end "nothing is runnable".
#[test]
fn a_completion_route_dispatch_of_a_frames_work_carries_the_frame() {
    let told = route_post_from_frame("f", false);
    assert!(told.contains("the row's step ran"), "the row waits on this work, which waits on the row: {told}");
}

// The parked step holds the very instance the dispatch names: running it would step that instance under its own wait.
#[test]
fn a_dispatch_to_the_instance_a_parked_step_holds_is_refused_as_a_self_wait() {
    let told = route_post_from_frame("f", true);
    assert!(refused(&told) && !told.contains("nothing is runnable"), "queued or run, not refused: {told}");
}

// H2 control.
#[test]
fn control_a_completion_route_dispatch_of_another_frames_work_is_queued() {
    let told = route_post_from_frame("g", false);
    assert!(told.contains("nothing is runnable"), "not queued: {told}");
}

/// The call session `v`'s `Own` makes to row `k1`, its run parked: the kernel, the run and the record of its sender.
fn call_from_v(kernel: &RuntimeKernel) -> (crate::kernel::Turn<'_>, DispatchContinuation) {
    let pool = kernel.owner_pool();
    hold_mailbox(pool, &own());
    hold_mailbox(pool, &line("k1"));
    let turn = kernel.mailbox_turn(mailbox(pool, own(), None, None));
    let sent = call_row(&turn, "k1").expect("the call is sent and its sender parks");
    (turn, sent)
}

fn post_to_v(kernel: &RuntimeKernel, from: Mailbox, sender: Sender) -> Reached {
    let turn = kernel.host_turn(Some("v")).in_message(Some(from));
    let reply = turn.post_dispatch(session_dispatch().sent_by(sender, &Origin::root()), PostTo::Viewer);
    judged(kernel.owner_pool(), &own());
    let told = reply_told(reply);
    Reached { queued: queue_len(kernel.owner_pool(), &own()), told }
}

/// What session `v`, parked on its call, is sent by the callee's work on that call, or by an unrelated turn of the callee.
fn post_to_a_parked_caller(by_the_call: bool, sender: Sender) -> Reached {
    bounded(move || {
        let kernel = keyed_rows();
        kernel.viewer_owner("v").expect("a served program has session kernels");
        let pool = Arc::clone(kernel.owner_pool());
        let (turn, mut sent) = call_from_v(&kernel);
        let (called, _call) = taken(&pool, &line("k1"));
        sent.held = Some(Box::new(pool.hold(own())));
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
        sent.held = Some(Box::new(pool.hold(own())));
        kernel.park_turn(&turn, parked_turn(sent));
        let ask = super::super::process_drive::AskId::of_parked(ProcessId::viewer("probe"));
        let _entry = pool.note_asking(&kernel.mailbox_turn(called), &ProcessId::viewer("probe"), ask.clone(), None);
        let answering = answered(crate::kernel::Answering::of(ask, 1, Some(pool.id()), true));
        let posting = kernel.host_turn(Some("v")).answering(&answering);
        let reply = posting.post_dispatch(session_dispatch(), PostTo::Guest { calls_back: false });
        judged(&pool, &own());
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &own()), told }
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
        hold_mailbox(&pool, &own());
        pool.procs.with(&own(), |proc| proc.held = 1);
        waits_on_frame(&pool, &own(), "f");
        let turn = kernel.host_turn(Some("v")).in_message(Some(mailbox(&pool, line("k1"), None, None)));
        let dispatch = session_dispatch().sent_by(Sender::DoesNotWait, &Origin::root().also(frame_work(serves)));
        let reply = turn.post_dispatch(dispatch, PostTo::Viewer);
        judged(&pool, &own());
        let told = reply_told(reply);
        Reached { queued: queue_len(&pool, &own()), told }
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
        let session = pool.hold(own());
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
            proc.instances.push(HeldInstance { trait_name, row: "k1".to_string(), waits_on: Some(crate::kernel::store_park::StoreCall::new("f", None)) });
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

/// Whether the frame holds a record after its queued driver pass is taken, the call having ended first or not.
fn record_after_the_queued_pass(ended: bool) -> bool {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let opened = read_from(&kernel, None);
        let key = opened.parked_on_call().expect("parked on the store call").key().to_string();
        if ended {
            kernel.fail_store_call(&key, crate::kernel::call::Down::NoReply);
            settled(&kernel);
        }
        let queued = queue_len(&pool, &frame(&key));
        assert_eq!(queued, if ended { 2 } else { 1 }, "control: the pass is queued, ahead of the ended call's notice");
        pool.drain_turn(&frame(&key), 1);
        assert_eq!(queue_len(&pool, &frame(&key)), queued - 1, "control: the pass was taken");
        kernel.records.holds(crate::kernel::process::ProcessRef::StoreCall(&key))
    })
}

// EXEC-STORE-4: a pass still queued when its call has ended does not run.
#[test]
fn a_driver_pass_queued_behind_its_calls_end_does_not_run() {
    assert!(!record_after_the_queued_pass(true), "the ended call's pass opened its frame's record");
}

#[test]
fn control_a_driver_pass_of_an_open_call_opens_its_frames_record() {
    assert!(record_after_the_queued_pass(false));
}

/// Whether the frame holds a record after its queued driver pass is taken, the program registered again first or not,
/// the driver not yet told.
fn record_after_a_registration(registered: bool) -> bool {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let opened = read_from(&kernel, None);
        let key = opened.parked_on_call().expect("parked on the store call").key().to_string();
        hold_mailbox(&pool, &ProcessId::driver("Rows"));
        if registered {
            kernel.reregister_schema(orbital_core_base::json_value::from_json_value(&reading_program()).unwrap()).unwrap();
        }
        pool.drain_turn(&frame(&key), 1);
        kernel.records.holds(crate::kernel::process::ProcessRef::StoreCall(&key))
    })
}

// EXEC-STORE-4: a pass released under an older registration does not run, though its driver has not heard yet.
#[test]
fn a_driver_pass_taken_after_its_program_was_registered_again_does_not_run() {
    assert!(!record_after_a_registration(true), "a pass of the old registration ran under the new program");
}

#[test]
fn control_a_driver_pass_of_the_registered_program_runs() {
    assert!(record_after_a_registration(false));
}

/// What the asker of a read hears once its driver's turn on the read's end has run, that turn panicking or not.
fn heard_after_the_drivers_turn(panics: bool) -> Option<crate::kernel::call::Down> {
    bounded(move || {
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let trips = Arc::clone(&armed);
        let config = crate::config::KernelConfig {
            clock: Some(Arc::new(move || {
                assert!(!trips.swap(false, std::sync::atomic::Ordering::SeqCst), "an injected driver turn panic");
                orbital_core_base::time_util::now_millis_f64()
            })),
            ..crate::support::config()
        };
        let kernel = super::store_call_tests::served_configured(true, reading_program(), config);
        let pool = Arc::clone(kernel.owner_pool());
        let opened = read_from(&kernel, None);
        let call = opened.parked_on_call().expect("parked on the store call");
        let driver = ProcessId::driver("Rows");
        hold_mailbox(&pool, &driver);
        kernel.fail_store_call(call.key(), crate::kernel::call::Down::NoReply);
        armed.store(panics, std::sync::atomic::Ordering::SeqCst);
        pool.drain_turn(&driver, 1);
        assert!(!armed.load(std::sync::atomic::Ordering::SeqCst), "control: the driver's turn read the clock");
        call.reply().and_then(Result::err)
    })
}

#[test]
fn a_driver_turn_that_panics_answers_the_asks_it_held() {
    assert!(matches!(heard_after_the_drivers_turn(true), Some(crate::kernel::call::Down::Ended(_))), "the ask waits for ever");
}

#[test]
fn control_a_driver_turn_that_runs_ends_the_ask_as_its_mail_says() {
    assert!(matches!(heard_after_the_drivers_turn(false), Some(crate::kernel::call::Down::NoReply)));
}

// The call's booked work is the driver's own state: a booking made off its turn reaches it as mail.
#[test]
fn a_booking_reaches_its_driver_as_mail() {
    bounded(|| {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let opened = read_from(&kernel, None);
        let key = opened.parked_on_call().expect("parked on the store call").key().to_string();
        let driver = ProcessId::driver("Rows");
        hold_mailbox(&pool, &driver);
        pool.frame_call(&key).expect("the frame holds its call").book("work");
        assert_eq!((queue_len(&pool, &driver), kernel.store_call_counts().1), (1, 0), "the booking was written past the driver");
        pool.procs.with(&driver, |proc| proc.queued = false);
        settled(&kernel);
        assert_eq!(kernel.store_call_counts().1, 1);
    });
}

/// Whether the driver pass of a read asked by a turn, measured or not, is measured.
fn pass_is_measured(measured: bool) -> bool {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let turn = kernel.mailbox_turn(mailbox(&pool, ProcessId::Program, None, None));
        // A message's turn steps in the context it entered; the run it starts takes that one's meter.
        let _entered = turn.enter_program_step(true);
        if measured {
            turn.measure();
        }
        let opened = {
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            match turn.start_dispatch("Beat", None, "READ", Value::Null, None, None) {
                Ok(Progress::Await { continuation, .. }) => continuation,
                other => panic!("the read did not park on its store call: {other:?}"),
            }
        };
        settled(&kernel);
        let key = opened.parked_on_call().expect("parked on the store call").key().to_string();
        match pass_of(&pool, &key).1.message {
            OwnerMessage::Pass(pass) => pass.context.run_scratch().cost.is_open(),
            _ => unreachable!("pass_of answers a driver pass"),
        }
    })
}

// EXEC-COST-1: a store ask's driver pass is measured when its asker is.
#[test]
fn a_measured_askers_driver_pass_is_measured() {
    assert!(pass_is_measured(true), "the asker's cost scope was lost on the way to the driver");
}

#[test]
fn control_an_unmeasured_askers_driver_pass_is_not_measured() {
    assert!(!pass_is_measured(false));
}

/// What work serving `serves` (the leader's read, when `true`) meets at row `k1`, whose turn is parked holding its instance
/// on a read that came to follow the leader's only after the hold was taken: the refusal, empty when it is called.
fn reach_of_a_row_held_on_a_following_read(serves_leader: bool) -> String {
    bounded(move || {
        let mut program = reading_program();
        let rows = rows_program()["orbitals"][0].clone();
        program["orbitals"].as_array_mut().expect("orbitals").push(rows);
        let kernel = super::store_call_tests::served_on(true, program);
        let pool = Arc::clone(kernel.owner_pool());
        let lead = read_from(&kernel, None);
        let lead = lead.parked_on_call().expect("parked on the store call").key().to_string();
        let frame_call = pool.frame_call(&lead).expect("the open read's frame");
        frame_call.book("work");
        frame_call.park();
        settled(&kernel);
        let driver = ProcessId::driver("Rows");
        hold_mailbox(&pool, &driver);
        let follower = {
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            match turn_in(&kernel, mailbox(&pool, beat(), None, None)).start_dispatch("Beat", None, "READ", Value::Null, None, None) {
                Ok(Progress::Await { continuation, .. }) => continuation,
                other => panic!("the read did not park on its store call: {other:?}"),
            }
        };
        let call = follower.parked_on_call().expect("parked on the store call");
        assert!(!call.follows(), "control: the hold is taken before the driver judged the read");
        let row = kernel.message_turn(line("k1"));
        let _held = row.hold_parked_turn(None, Some(("Line".to_string(), "k1".to_string())), Some(call));
        pool.procs.with(&driver, |proc| proc.queued = false);
        pool.wake_process(&driver);
        settled(&kernel);
        assert!(call.follows() && call.key() == lead, "control: the second read follows the first");
        let other = "another-read".to_string();
        let serves = if serves_leader { &lead } else { &other };
        let turn = kernel.mailbox_turn(mailbox(&pool, viewer(), Some(serves), None));
        match turn.unit_owner("Line", Some("k1")) {
            Ok(UnitOwner::Call(..)) => String::new(),
            Ok(_) => panic!("the row is another process: it is called"),
            Err(error) => error.to_string(),
        }
    })
}

// P-058 L2: a row held on a read that follows another waits on the leader's call, whenever the follow happened.
#[test]
fn work_of_the_leaders_read_is_refused_at_a_row_held_on_its_follower() {
    let told = reach_of_a_row_held_on_a_following_read(true);
    assert!(told.contains("a unit parked on store ask"), "not refused: {told:?}");
}

#[test]
fn control_work_of_another_read_calls_a_row_held_on_a_follower() {
    assert_eq!(reach_of_a_row_held_on_a_following_read(false), "");
}

/// Whether a read follows the open read of the same row, whose call waits on the asker's own work (`own`) or on other work.
fn follows_a_read_that_waits(own: bool) -> bool {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let lead = read_from(&kernel, None);
        let lead = lead.parked_on_call().expect("parked on the store call").key().to_string();
        let frame_call = pool.frame_call(&lead).expect("the open read's frame");
        frame_call.book("work");
        frame_call.park();
        settled(&kernel);
        let waited = if own { "outer" } else { "another" };
        frame_call.chain().expect("the read is open").publish(u64::MAX, vec![frame_work(waited)].into());
        let second = {
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            match turn_in(&kernel, mailbox(&pool, beat(), Some("outer"), None)).start_dispatch("Beat", None, "READ", Value::Null, None, None) {
                Ok(Progress::Await { continuation, .. }) => continuation,
                other => panic!("the read did not park on its store call: {other:?}"),
            }
        };
        settled(&kernel);
        second.parked_on_call().expect("parked on the store call").follows()
    })
}

// EXEC-CONC-14: the driver declines a join that would close a wait cycle, judged by the pool.
#[test]
fn a_read_does_not_follow_a_call_that_waits_on_its_own_work() {
    assert!(!follows_a_read_that_waits(true), "the asker waits on a call that waits on it");
}

#[test]
fn control_a_read_follows_a_call_that_waits_on_other_work() {
    assert!(follows_a_read_that_waits(false));
}

// EXEC-STORE-4: a registration stamps the orbital a store driver is declared in.
#[test]
fn a_registration_stamps_its_store_driver() {
    bounded(|| {
        let kernel = reading();
        assert!(kernel.program().driver_registration("Rows").driver > 0);
    });
}

#[test]
fn control_a_name_no_registration_declares_has_no_stamp() {
    bounded(|| {
        let kernel = reading();
        assert_eq!(kernel.program().driver_registration("Other").driver, 0);
    });
}

/// Whether a process held on a read that follows another refuses work of `brought`, when the leader's frame waits on
/// `upstream`: a wait the follower reaches only through the leader's chain.
fn work_upstream_of_the_leader_is_refused_at_a_holder_of_its_follower(brought: &'static str) -> bool {
    bounded(move || {
        let kernel = reading();
        let pool = Arc::clone(kernel.owner_pool());
        let lead = read_from(&kernel, None);
        let lead = lead.parked_on_call().expect("parked on the store call").key().to_string();
        let frame_call = pool.frame_call(&lead).expect("the open read's frame");
        frame_call.book("work");
        frame_call.park();
        settled(&kernel);
        frame_call.chain().expect("the read is open").publish(u64::MAX, vec![frame_work("upstream")].into());
        let follower = {
            let _parking = super::super::scheduler::TurnBudget::arm_parking(8);
            match turn_in(&kernel, mailbox(&pool, beat(), None, None)).start_dispatch("Beat", None, "READ", Value::Null, None, None) {
                Ok(Progress::Await { continuation, .. }) => continuation,
                other => panic!("the read did not park on its store call: {other:?}"),
            }
        };
        settled(&kernel);
        assert!(follower.parked_on_call().expect("parked on the store call").follows(), "control: the second read follows the first");
        let on = OwnerPool::waited(&follower);
        hold_mailbox(&pool, &line("k1"));
        pool.procs.with_or_new(&line("k1"), |proc| {
            proc.held = 1;
            proc.waits.push((2, on));
        });
        let _ = pool.mail(line("k1"), OwnerMessage::HostRun { work: Box::new(|_| {}), context: Arc::default(), kind: MessageKind::HostRun, origin: Origin::root().also(frame_work(brought)) });
        judged(&pool, &line("k1"));
        queue_len(&pool, &line("k1")) == 0
    })
}

// EXEC-CONC-14: a follower waits on what its leader waits on, read off the chains alone.
#[test]
fn what_the_leaders_read_waits_on_is_refused_at_a_holder_of_its_follower() {
    assert!(work_upstream_of_the_leader_is_refused_at_a_holder_of_its_follower("upstream"), "a cycle through the leader's wait stays queued: nobody ends it");
}

#[test]
fn control_work_the_leaders_read_does_not_wait_on_stays_queued_at_a_holder_of_its_follower() {
    assert!(!work_upstream_of_the_leader_is_refused_at_a_holder_of_its_follower("unrelated"));
}

/// What a turn of `process`, serving `serves`, is told when it reaches the frame `store-own`, whose instance a called
/// unit holds while it waits on store call `f`.
fn reach_of_a_held_frame(process: ProcessId, serves: Option<&'static str>) -> String {
    bounded(move || {
        let kernel = keyed_rows();
        let pool = Arc::clone(kernel.owner_pool());
        kernel.open_store_call_for_test("store-own");
        hold_mailbox(&pool, &frame("store-own"));
        let trait_name = pool.row_owner("Line").to_string();
        pool.procs.with(&frame("store-own"), |proc| {
            proc.instances.push(HeldInstance { trait_name, row: "store-own".to_string(), waits_on: Some(crate::kernel::store_park::StoreCall::new("f", None)) });
        });
        let turn = kernel.mailbox_turn(mailbox(&pool, process, serves, None));
        match turn.unit_owner("Line", Some("store-own")) {
            Ok(UnitOwner::Call(_, to)) if to == frame("store-own") => "called".to_string(),
            Ok(UnitOwner::Here) => "here".to_string(),
            Ok(_) => "other".to_string(),
            Err(error) => error.to_string(),
        }
    })
}

// Red without the edit: the shortcut answered Here.
#[test]
fn a_call_back_into_a_frame_from_its_own_chain_is_refused() {
    let told = reach_of_a_held_frame(viewer(), Some("f"));
    assert!(told.contains("a unit parked on store ask f"), "not refused: {told:?}");
}

// Red without the edit: another process calls the frame instead of stepping it.
#[test]
fn control_another_process_calls_a_store_calls_frame() {
    assert_eq!(reach_of_a_held_frame(viewer(), None), "called");
}

#[test]
fn control_a_store_calls_frame_steps_its_own_row_in_place() {
    assert_eq!(reach_of_a_held_frame(frame("store-own"), None), "here");
}
