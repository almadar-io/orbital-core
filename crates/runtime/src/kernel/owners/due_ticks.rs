//! Due ticks sent to their owners.

use super::*;

/// What a mailed tick is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickMail {
    /// A session's interval beat: no rows, it steps every row in that session.
    Beat,
    /// A one-shot armed event already off the table, owed to the session that armed it.
    Armed,
    /// A tick on the rows named.
    Rows,
}

type Closer = Box<dyn FnOnce() + Send>;

/// What an asked pass's firing still waits for before its answer: its program-wide part and each session it mailed.
struct Join {
    left: usize,
    closers: Vec<Closer>,
}

/// Who waits on a due tick a host's own pass sent: its program session's outcomes, and the route mount it holds open.
pub(crate) struct DueWaiter {
    pub(crate) reply: super::viewer_dispatch::ViewerReplyTo,
    pub(crate) _ticket: Option<super::mount_barrier::LineageTicket>,
    /// The ask the parked turn that waits on this tick waits for ([`OwnerMessage::for_ask`]).
    pub(crate) for_ask: Option<super::process_drive::AskId>,
    /// The waiter only answers the tick: the runner still reports what it did.
    pub(crate) report: bool,
    /// The works of the turn that waits on this tick.
    pub(crate) origin: Origin,
    /// The operation of the turn that waits on this tick; `None` when a host's own pass waits.
    pub(crate) op: Option<super::viewer_scope::OpId>,
}

/// What became of a due tick a tick pass sent ([`RuntimeKernel::send_due_tick`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueTickSent {
    /// Sent to the program's mailbox as a message of its own.
    Sent,
    /// Its last firing is still queued or running: this one is not sent.
    Coalesced,
    /// The program's mailbox is full: this firing is dropped and counted.
    Refused,
    /// It crashed more than `supervise::MAX_RESTARTS` times within `supervise::RESTART_WINDOW` (EXEC-TICK-10): it is not
    /// sent again.
    GivenUp,
    /// The asking turn is part of what the tick's open firing waits on: nothing is sent (EXEC-CONC-14).
    SelfWait,
    /// A `.lolo` driver runs this host's ticks: the tick is held for it and not sent.
    Held,
}

/// The due ticks sent to the program's mailbox (P-058 L4), each from its send until its dispatch ends, and the firings
/// not sent.
#[derive(Default)]
pub(super) struct DueTicks {
    pub(super) book: orbital_core_base::sync::Mutex<DueTickBook>,
    /// Whether `book.held_back` holds any tick: read on every message's end without the book's lock.
    pub(super) any_held_back: std::sync::atomic::AtomicBool,
    coalesced: std::sync::atomic::AtomicU64,
    refused: std::sync::atomic::AtomicU64,
    ticks_given_up: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
pub(super) struct DueTickBook {
    /// Each `(trait, tick)` queued or running, with how many of its firing's program-wide chains have not ended: the
    /// program's own and one per row process it sent. A session's mail is never one (EXEC-TICK-10: per session).
    pub(super) open: std::collections::HashMap<(String, String), usize>,
    /// The tick whose dispatch a yielded or parked rest goes on, by that dispatch's id, whether it is a sent part, and
    /// the asked firing's join it belongs to.
    rests: std::collections::HashMap<u64, ((String, String), bool, Option<u64>)>,
    /// The recent crashes of each tick, oldest first (Erlang's restart intensity, [`over_intensity`]).
    crashes: std::collections::HashMap<Restarted, VecDeque<orbital_core_base::time_util::Instant>>,
    /// What crashed past the limit: never sent again.
    pub(super) given_up: std::collections::HashSet<Restarted>,
    /// The ticks a full mailbox refused: their due rows name no wake until the mailbox takes a message off.
    pub(super) held_back: std::collections::HashSet<(String, String)>,
    /// The delivery chain whose dispatch last moved each `(trait, tick)`'s trait into a state the tick waits on: its
    /// firings are that chain's work (EXEC-INBOUND-1).
    armed: std::collections::HashMap<(String, String), std::sync::Weak<super::mount_barrier::MountLineage>>,
    /// The asked passes' firings queued behind each open one, mailed one at a time as it ends.
    pub(super) next: std::collections::HashMap<(String, String), VecDeque<OwnerMessage>>,
    /// The join of each open firing an asked pass sent.
    current: std::collections::HashMap<(String, String), u64>,
    /// The asked firings not yet ended, by join.
    joins: std::collections::HashMap<u64, Join>,
    last_join: u64,
    /// The answers of ended firings, run off the book's lock.
    ready: Vec<Closer>,
    /// The asks a tick pass waits for a firing under: whose processes a longer wait of that firing reaches.
    awaited: Vec<super::process_drive::AskId>,
}

/// How a posted due tick is waited on.
struct WaitedTick {
    lineage: Option<Arc<super::mount_barrier::MountLineage>>,
    for_ask: Option<super::process_drive::AskId>,
    asked_by_host: Option<u64>,
    report: bool,
    origin: Origin,
    op: Option<super::viewer_scope::OpId>,
}

/// What a chain's end left of its tick's firing.
pub(super) enum FiringStep {
    Open,
    Done,
    /// The firing ended and this queued one is now the open one: the caller mails it, off the book's lock.
    Next(OwnerMessage),
}

impl DueTickBook {
    /// One chain of `tick`'s firing ended; with its last, a queued firing opens, else the tick may fire again.
    pub(super) fn chain_ended(&mut self, tick: &(String, String)) -> FiringStep {
        let Some(chains) = self.open.get_mut(tick) else { return FiringStep::Open };
        *chains = chains.saturating_sub(1);
        if *chains > 0 {
            return FiringStep::Open;
        }
        if let Some(join) = self.current.remove(tick) {
            self.join_ended(join);
        }
        if let Some(next) = self.next.get_mut(tick).and_then(VecDeque::pop_front) {
            self.open.insert(tick.clone(), 1);
            if let OwnerMessage::DueTick { join: Some(join), .. } = &next {
                self.opens(tick.clone(), *join);
            }
            return FiringStep::Next(next);
        }
        self.next.remove(tick);
        self.open.remove(tick);
        FiringStep::Done
    }

    /// The asked firing of `tick` under `join` is now the open one.
    fn opens(&mut self, tick: (String, String), join: u64) {
        self.current.insert(tick, join);
        self.joins.insert(join, Join { left: 1, closers: Vec::new() });
    }

    /// One part of the asked firing `join` ended; true with its last.
    fn join_ended(&mut self, join: u64) -> bool {
        let Some(waited) = self.joins.get_mut(&join) else { return false };
        waited.left = waited.left.saturating_sub(1);
        if waited.left > 0 {
            return false;
        }
        if let Some(waited) = self.joins.remove(&join) {
            self.ready.extend(waited.closers);
        }
        true
    }

    /// A part sent to another process ended: a session's counts on its firing's join, a row's on the open firing.
    pub(super) fn part_ended(&mut self, tick: &(String, String), join: Option<u64>) -> FiringStep {
        match join {
            Some(join) if self.join_ended(join) => FiringStep::Done,
            Some(_) => FiringStep::Open,
            None => self.chain_ended(tick),
        }
    }
}

/// One chain of a due tick's firing: the program's (`part` false) or one it sent a process.
pub(super) struct Firing {
    pub(super) tick: (String, String),
    /// The rest of the chain's dispatch this message resumes.
    pub(super) resumed: Option<u64>,
    pub(super) part: bool,
    /// The asked firing a session's part belongs to.
    pub(super) join: Option<u64>,
}

/// What a pool re-sends after a crash: a program's due tick.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum Restarted {
    Tick(String, String),
}

/// Record a crash of something a pool sends again, and answer whether it has now crashed more than
/// `supervise::MAX_RESTARTS` times within `supervise::RESTART_WINDOW`, the limit a supervised thread is given up at.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn over_intensity(crashes: &mut VecDeque<orbital_core_base::time_util::Instant>) -> bool {
    use crate::os_host::supervise::{MAX_RESTARTS, RESTART_WINDOW};
    let now = orbital_core_base::time_util::instant_now();
    crashes.push_back(now);
    while crashes.front().is_some_and(|at| now.duration_since(*at) > RESTART_WINDOW) {
        crashes.pop_front();
    }
    crashes.len() > MAX_RESTARTS
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn over_intensity(_crashes: &mut VecDeque<orbital_core_base::time_util::Instant>) -> bool {
    false
}

impl DueTicks {
    fn new_join(&self) -> u64 {
        let mut book = self.book.lock();
        book.last_join += 1;
        book.last_join
    }

    /// The join of the open firing of `tick`, when an asked pass sent it.
    fn current_join(&self, tick: &(String, String)) -> Option<u64> {
        self.book.lock().current.get(tick).copied()
    }

    /// An asked send's program run ended with `result`: everything its firing mails is mailed, so `reply` hears it once
    /// the last part of that firing ends.
    fn answer_when_closed(&self, join: u64, reply: super::viewer_dispatch::ViewerReplyTo, result: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {
        let mut book = self.book.lock();
        if let Some(waited) = book.joins.get_mut(&join) {
            waited.closers.push(Box::new(move || reply.send(result)));
            return;
        }
        drop(book);
        reply.send(result);
    }

    /// `what` crashed: `true` when that was once too often and it is given up on.
    pub(super) fn crashed(&self, what: &Restarted) -> bool {
        let mut book = self.book.lock();
        let book = &mut *book;
        if !over_intensity(book.crashes.entry(what.clone()).or_default()) {
            return false;
        }
        book.crashes.remove(what);
        book.given_up.insert(what.clone());
        self.ticks_given_up.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// The asks waiting for a firing now.
    pub(super) fn awaited(&self) -> Vec<super::process_drive::AskId> {
        self.book.lock().awaited.clone()
    }

    fn await_firing(&self, ask: &super::process_drive::AskId) {
        let mut book = self.book.lock();
        if !book.awaited.contains(ask) {
            book.awaited.push(ask.clone());
        }
    }

    /// `ask` waits for no firing any more.
    pub(super) fn unawait(&self, ask: &super::process_drive::AskId) {
        self.book.lock().awaited.retain(|waiting| waiting != ask);
    }

    fn is_given_up(&self, what: &Restarted) -> bool {
        self.book.lock().given_up.contains(what)
    }

    /// The chain of a due tick's firing `message`, about to run, starts or goes on.
    pub(super) fn of(&self, message: &OwnerMessage) -> Option<Firing> {
        match message {
            OwnerMessage::DueTick { trait_name, tick, .. } => Some(Firing { tick: (trait_name.clone(), tick.clone()), resumed: None, part: false, join: None }),
            OwnerMessage::Tick { trait_name, tick, due: true, join, .. } => Some(Firing { tick: (trait_name.clone(), tick.clone()), resumed: None, part: true, join: *join }),
            OwnerMessage::Continue(turn, _) => {
                let id = turn.continuation.dispatch_id();
                self.book.lock().rests.get(&id).map(|(tick, part, join)| Firing { tick: tick.clone(), resumed: Some(id), part: *part, join: *join })
            }
            _ => None,
        }
    }

    /// A chain of `firing` was sent to another process.
    fn part_sent(&self, tick: &(String, String), join: Option<u64>) {
        let mut book = self.book.lock();
        match join {
            Some(join) => {
                if let Some(waited) = book.joins.get_mut(&join) {
                    waited.left += 1;
                }
            }
            None => *book.open.entry(tick.clone()).or_default() += 1,
        }
    }

    /// Book `tick` open for a host that hands it to another kernel to run: false while its last firing is still open.
    fn hand_out(&self, tick: (String, String)) -> bool {
        let mut book = self.book.lock();
        if book.open.contains_key(&tick) {
            return false;
        }
        book.open.insert(tick, 1);
        true
    }

    /// The firing [`Self::hand_out`] booked has ended.
    fn handed_back(&self, tick: &(String, String)) -> FiringStep {
        let mut book = self.book.lock();
        if let Some(chains) = book.open.get_mut(tick) {
            *chains = 1;
        }
        book.chain_ended(tick)
    }

    /// A chain of `firing`'s message ended: it goes on as the rest `rest` names, or it ended, and with its last chain the
    /// tick may be sent again.
    pub(super) fn ended(&self, firing: Option<Firing>, rest: Option<u64>) -> FiringStep {
        let Some(Firing { tick, resumed, part, join }) = firing else { return FiringStep::Open };
        let mut book = self.book.lock();
        if let Some(id) = resumed {
            book.rests.remove(&id);
        }
        match rest {
            Some(id) => {
                book.rests.insert(id, (tick, part, join));
                FiringStep::Open
            }
            None => book.part_ended(&tick, join),
        }
    }

    /// Whether `tick` fires now: not while a firing of it is open, after it was given up, or while a full mailbox holds it back.
    fn is_held(&self, tick: &(String, String)) -> bool {
        let book = self.book.lock();
        book.open.contains_key(tick) || book.given_up.contains(&Restarted::Tick(tick.0.clone(), tick.1.clone())) || book.held_back.contains(tick)
    }

    /// The mailbox took a message off: a tick it held back may fire again. Answers whether one was held back.
    pub(super) fn release_held_back(&self) -> bool {
        if !self.any_held_back.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return false;
        }
        self.book.lock().held_back.clear();
        true
    }

    fn tables(&self) -> Vec<(&'static str, usize)> {
        let count = |counter: &std::sync::atomic::AtomicU64| usize::try_from(counter.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX);
        vec![("dueTicksOpen", self.book.lock().open.len()), ("dueTicksCoalesced", count(&self.coalesced)), ("dueTicksRefused", count(&self.refused))]
    }
}

impl OwnerPool {
    /// Whether `proc` holds back a queued part of `tick`'s firing.
    fn holds_part_of(&self, proc: &Proc, tick: &(String, String)) -> bool {
        proc.messages().any(|message| matches!(message, OwnerMessage::Tick { trait_name, tick: name, due: true, .. } if *trait_name == tick.0 && *name == tick.1) && !self.admits_under_hold(proc, message))
    }

    /// Whether `session`'s own process still has work of `tick` queued or parked.
    fn session_tick_open(&self, session: &str, tick: &(String, String)) -> bool {
        let process = self.owner_in(session, &tick.0, crate::process_result::RUNTIME_SINGLETON);
        let work = Work::Tick(tick.0.clone(), tick.1.clone());
        self.procs.with(&process, |proc| proc.messages().any(|message| message.origin().part_of(&work)) || proc.parked.iter().any(|parked| !parked.turn.abandoned && parked.turn.origin.part_of(&work))).unwrap_or(false)
    }

    /// Everything `tick`'s firing rests on: what the program's process, the parked chains of the firing and the processes
    /// holding a queued part of it wait on, and what that work waits on in turn.
    /// The wait `own` is the asker's and is left out.
    fn behind(&self, tick: &(String, String), own: u64) -> Vec<Work> {
        let tick_work = Work::Tick(tick.0.clone(), tick.1.clone());
        let mut works: Vec<Work> = Vec::new();
        self.procs.each(|process, proc| {
            if matches!(process, ProcessId::Program) {
                works.extend(proc.waits.iter().filter(|(wait, _)| *wait != own).flat_map(|(_, on)| on.iter().cloned()));
            }
            works.extend(proc.waited_by_turns_of(&tick_work));
            if self.holds_part_of(proc, tick) {
                works.extend(proc.waits.iter().filter(|(wait, _)| *wait != own).flat_map(|(_, on)| on.iter().cloned()));
            }
        });
        self.resting_on(works)
    }

    /// The tick pass asking `ask` waits for `tick`'s next run: record what that wait rests on. `false`, recording nothing
    /// new, when the asking turn is itself part of it.
    /// Its wait is published before anything is read, so of two asks that each wait for the firing the other is part of,
    /// at least one reads the other's wait and is refused (EXEC-CONC-14).
    pub(super) fn await_tick(self: &Arc<Self>, ask: &super::process_drive::AskId, tick: &(String, String)) -> bool {
        let Some(process) = ask.asker() else { return true };
        let tick_work = Work::Tick(tick.0.clone(), tick.1.clone());
        let id = self.next_wait();
        let mut replaced = None;
        let published = self.procs.with(process, |proc| {
            let at = proc.host_parks.iter().position(|park| park.ask == *ask)?;
            let before = proc.host_parks[at].wait.replace((id, tick.clone()));
            if let Some((before, _)) = before {
                proc.waits.retain(|(wait, _)| *wait != before);
                replaced = Some(before);
            }
            let origin = proc.host_parks[at].origin.clone();
            // Part of the firing itself: refused before anything is published.
            if origin.part_of(&tick_work) {
                proc.host_parks[at].wait = None;
                self.due_ticks.unawait(ask);
                return Some(None);
            }
            let mut on = vec![tick_work.clone()];
            if *process != ProcessId::Program {
                on.push(Work::Program);
            }
            proc.waits.push((id, on));
            // Listed in the same critical section, so an answer that ends the park also ends its place in the list.
            self.due_ticks.await_firing(ask);
            Some(Some(origin))
        });
        if let Some(before) = replaced {
            self.retract_frame_wait(process, before);
        }
        let Some(Some(asked)) = published else { return true };
        let Some(origin) = asked else { return false };
        // A frame's waits are read off its chain alone, so the chain says it before anything is read.
        self.publish_frame_wait(process, id, &[tick_work.clone(), Work::Program]);
        let behind = self.behind(tick, id);
        if behind.iter().any(|work| origin.part_of(work)) {
            self.end_tick_wait(process, ask, id);
            return false;
        }
        if self.procs.with(process, |proc| proc.extend_tick_wait(ask, id, &behind)) == Some(true) {
            let mut on = behind;
            on.extend([tick_work, Work::Program]);
            self.publish_frame_wait(process, id, &on);
        }
        self.wake_process(process);
        true
    }

    /// Wait `id` of `ask`'s turn for a firing is over: it holds back nothing of its process any more. A later wait of
    /// the same ask stays.
    fn end_tick_wait(&self, process: &ProcessId, ask: &super::process_drive::AskId, id: u64) {
        self.retract_frame_wait(process, id);
        self.procs.with(process, |proc| {
            proc.waits.retain(|(wait, _)| *wait != id);
            let ended = proc.host_parks.iter_mut().find(|park| park.ask == *ask && park.wait.as_ref().is_some_and(|(wait, _)| *wait == id));
            if let Some(park) = ended {
                park.wait = None;
                self.due_ticks.unawait(ask);
            }
        });
    }

    /// Whether a firing ended with none queued behind it; a queued one goes to the program's mailbox.
    pub(super) fn firing_moved(self: &Arc<Self>, step: FiringStep) -> bool {
        if !matches!(step, FiringStep::Open) {
            let ready = std::mem::take(&mut self.due_ticks.book.lock().ready);
            for answer in ready {
                answer();
            }
        }
        match step {
            FiringStep::Open => false,
            FiringStep::Done => true,
            FiringStep::Next(message) => {
                let to = self.process_of(None, &message);
                // A refusal has already been answered ([`Self::turn_away`]).
                let _ = self.mail_as(to, message, Deposit::PastBound);
                false
            }
        }
    }

    /// Mail a tick's firing on rows `id` owns; one a due tick's firing sends is a chain of that firing until it ends.
    fn mail_tick(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) {
        let part = match &message {
            OwnerMessage::Tick { trait_name, tick, due: true, join, .. } => Some(((trait_name.clone(), tick.clone()), *join)),
            _ => None,
        };
        if let Some((tick, join)) = &part {
            self.due_ticks.part_sent(tick, *join);
        }
        // An armed event is off the table already, so its mail is kernel-owed: never refused by the bound.
        let how = match &message {
            OwnerMessage::Tick { mail: TickMail::Armed, .. } => Deposit::PastBound,
            _ => Deposit::Bounded,
        };
        // A part refused as a wait cycle has already had its chain ended ([`Self::refuse_all`]).
        if let Err(Turned::Full) = self.mail_as(id, message, how) {
            if let Some((tick, join)) = part {
                let step = self.due_ticks.book.lock().part_ended(&tick, join);
                self.firing_moved(step);
            }
        }
    }
}

impl RuntimeKernel {
    /// A tick pass found `tick` of `trait_name` due (P-058 L4): it is sent to the program's mailbox as a message of its
    /// own, in the order the pass found it, and fires there in the program session. A tick whose last firing is still
    /// queued or running is not sent again, and one a full mailbox refuses is dropped and counted; neither waits.
    pub fn send_due_tick(&self, trait_name: &str, tick: &str) -> DueTickSent {
        self.send_due_tick_waited(trait_name, tick, None)
    }

    /// [`Self::send_due_tick`] for a host's own pass that wants what the tick moved: the same message, its program
    /// session's outcomes answered once that dispatch ends, and the whole firing ended before this returns on the
    /// calling-thread scheduler. `lineage` is the route mount the asking work holds open while the tick runs.
    pub fn fire_due_tick(&self, trait_name: &str, tick: &str, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> (DueTickSent, Option<Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>>) {
        let (sent, reply) = self.post_fired_tick(trait_name, tick, lineage);
        (sent, reply.map(super::viewer_dispatch::ViewerReply::wait))
    }

    /// Hand the due `tick` of `trait_name` to another kernel that runs it (a `.lolo` kernel): booked open as a firing is,
    /// so it is handed once until [`Self::tick_handed_back`]; false while its last firing is still open.
    pub fn hand_tick_out(&self, trait_name: &str, tick: &str) -> bool {
        self.owners.due_ticks.hand_out((trait_name.to_string(), tick.to_string()))
    }

    /// The firing of a tick [`Self::hand_tick_out`] handed out has ended, whether it ran or failed.
    pub fn tick_handed_back(&self, trait_name: &str, tick: &str) {
        let pool = self.owner_pool();
        let step = pool.due_ticks.handed_back(&(trait_name.to_string(), tick.to_string()));
        if pool.firing_moved(step) {
            self.wake_moved();
        }
    }

    /// [`Self::fire_due_tick`] posted, not waited for: a host fires every due tick, then waits on their replies.
    pub fn post_fired_tick(&self, trait_name: &str, tick: &str, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        self.post_waited_tick(trait_name, tick, WaitedTick { lineage, for_ask: None, asked_by_host: None, report: false, origin: Origin::root(), op: None })
    }

    fn post_waited_tick(&self, trait_name: &str, tick: &str, waited: WaitedTick) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        let WaitedTick { lineage, for_ask, asked_by_host, report, origin, op } = waited;
        let pool = self.owner_pool();
        let (reply, run_ended) = pool.viewer_dispatches_reply_to();
        let (answer, waiting) = pool.viewer_dispatches_reply_to();
        let join = pool.due_ticks.new_join();
        let held = Arc::downgrade(pool);
        run_ended.when_ready(move |result| match held.upgrade() {
            Some(pool) => pool.due_ticks.answer_when_closed(join, answer, result),
            None => answer.send(result),
        });
        let waiter = Box::new(DueWaiter { reply, _ticket: lineage.as_ref().map(|lineage| lineage.ticket()), for_ask, report, origin, op });
        match self.send_due_tick_asked(trait_name, tick, Some(waiter), asked_by_host, Deposit::Bounded, Some(join)) {
            DueTickSent::Sent => (DueTickSent::Sent, Some(waiting)),
            sent => (sent, None),
        }
    }

    /// [`Self::fire_due_tick`] for a host that answers the tick's asks itself (the embedded server): its turn parks on them
    /// under `token`, and the reply lands once the firing ends; `None` when the tick was not sent.
    pub(crate) fn post_due_tick(&self, trait_name: &str, tick: &str, token: u64, from: Option<&crate::kernel::Turn<'_>>) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        let pool = self.owner_pool();
        let (reply, waiting) = pool.viewer_dispatches_reply_to();
        let waiter = Box::new(DueWaiter { reply, _ticket: None, for_ask: None, report: false, origin: from.map_or_else(Origin::root, |turn| turn.origin().for_unwaited_send()), op: from.and_then(|turn| turn.thread_op()) });
        let how = from.map_or(Deposit::Bounded, |turn| turn.deposit_for(pool, &ProcessId::Program));
        match self.send_due_tick_asked(trait_name, tick, Some(waiter), Some(token), how, None) {
            DueTickSent::Sent => (DueTickSent::Sent, Some(waiting)),
            sent => (sent, None),
        }
    }

    fn send_due_tick_waited(&self, trait_name: &str, tick: &str, waiter: Option<Box<DueWaiter>>) -> DueTickSent {
        self.send_due_tick_asked(trait_name, tick, waiter, None, Deposit::Bounded, None)
    }

    fn send_due_tick_asked(&self, trait_name: &str, tick: &str, waiter: Option<Box<DueWaiter>>, asked_by_host: Option<u64>, how: Deposit, join: Option<u64>) -> DueTickSent {
        let pool = self.owner_pool();
        if self.hold_due_tick_for_driver(trait_name, tick) {
            return DueTickSent::Held;
        }
        let key = (trait_name.to_string(), tick.to_string());
        if pool.due_ticks.is_given_up(&Restarted::Tick(key.0.clone(), key.1.clone())) {
            return DueTickSent::GivenUp;
        }
        // No instant here: the tick's run reads the host's clock inside its own turn, where a crash of that read is contained.
        let armed = pool.due_ticks.book.lock().armed.get(&key).and_then(std::sync::Weak::upgrade);
        // A tick a turn waits on is work of that turn's operation; any other begins one.
        let op = waiter.as_ref().and_then(|waiter| waiter.op).or_else(|| self.root_op());
        let context = Arc::new(super::viewer_dispatch::RunContext::default().in_lineage(armed).with_op(op));
        let born = Arc::clone(&context);
        // Only an asked pass's waiter reports: its tick runs after an open firing instead of being coalesced into it.
        let follows = waiter.as_ref().is_some_and(|waiter| waiter.report);
        let message = OwnerMessage::DueTick { trait_name: key.0.clone(), tick: key.1.clone(), waiter, asked_by_host, context, join };
        // An open firing keeps its chain count: only a tick with none open is booked.
        {
            let mut book = pool.due_ticks.book.lock();
            if book.open.contains_key(&key) {
                if follows {
                    book.next.entry(key).or_default().push_back(message);
                    return DueTickSent::Sent;
                }
                drop(book);
                pool.due_ticks.coalesced.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return DueTickSent::Coalesced;
            }
            book.open.insert(key.clone(), 1);
            if let Some(join) = join {
                book.opens(key.clone(), join);
            }
        }
        // A host-asked tick's reply ends its drive, so its program run stays between: the drive runs the queued work.
        if let Some(sessions) = asked_by_host.is_none().then(|| self.beat_sessions(trait_name, tick)).flatten() {
            let turn = self.turn(born);
            for session in sessions.iter().filter_map(|session| session.viewer_arc()) {
                turn.send_tick_rows(trait_name, tick, Some(Arc::clone(session)), Vec::new(), true);
            }
            if let OwnerMessage::DueTick { waiter: Some(waiter), .. } = message {
                waiter.reply.send(Ok(Vec::new()));
            }
            let step = pool.due_ticks.book.lock().chain_ended(&key);
            pool.firing_moved(step);
            // The firing may already be closed: the runnable beats themselves are what this drain owes.
            let work = Work::Tick(key.0.clone(), key.1.clone());
            let runnable = |session: &str| pool.procs.with(&pool.owner_in(session, trait_name, crate::process_result::RUNTIME_SINGLETON), |proc| proc.parked.is_empty() && proc.messages().any(|message| message.origin().part_of(&work))).unwrap_or(false);
            super::scheduler::drain_if_outside_turn(pool, || {
                !sessions.iter().filter_map(|session| session.viewer_id()).any(runnable) && {
                    let book = pool.due_ticks.book.lock();
                    !book.open.contains_key(&key) && !join.is_some_and(|join| book.joins.contains_key(&join))
                }
            });
            return DueTickSent::Sent;
        }
        let sent = pool.mail_as(pool.process_of(None, &message), message, how);
        if sent.is_ok() {
            // A host holding a token serves through its own drive.
            if asked_by_host.is_none() {
                // The tick was sent whether or not the drain ran it: `Sent` is all this answers.
                super::scheduler::drain_if_outside_turn(pool, || {
                    let book = pool.due_ticks.book.lock();
                    !book.open.contains_key(&key) && !join.is_some_and(|join| book.joins.contains_key(&join))
                });
            }
            return DueTickSent::Sent;
        }
        let (followers, _unheard) = {
            let mut book = pool.due_ticks.book.lock();
            book.open.remove(&key);
            book.current.remove(&key);
            let unheard = join.and_then(|join| book.joins.remove(&join));
            book.held_back.insert(key.clone());
            (book.next.remove(&key).unwrap_or_default(), unheard)
        };
        // Queued behind the refused firing meanwhile: they hear the refusal too.
        for message in followers {
            if let OwnerMessage::DueTick { waiter: Some(waiter), .. } = message {
                waiter.reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Refused(refused_text()))));
            }
        }
        pool.due_ticks.any_held_back.store(true, std::sync::atomic::Ordering::Release);
        pool.due_ticks.refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name, tick, bound = MAILBOX_BOUND, "the program's mailbox is full: a due tick is dropped");
        DueTickSent::Refused
    }

    /// The sessions an interval `tick` belongs to when the program's process holds no instance of it: each is mailed its
    /// beat by the send itself. `None` for every other tick.
    fn beat_sessions(&self, trait_name: &str, tick: &str) -> Option<Vec<crate::kernel::SessionKey>> {
        let interval = !self.is_armed_tick(tick)
            && self.program().trait_definitions.get(trait_name).and_then(|declared| declared.ticks.iter().flatten().find(|declared| declared.name == tick)).is_some_and(|declared| !declared.is_deadline());
        if !interval {
            return None;
        }
        // A guest's page is mounted by the program's own session, whose instance only the program's process steps.
        self.tick_sessions(trait_name).filter(|sessions| sessions.iter().all(|session| session.viewer_id().is_some()))
    }

    /// Whether the host's `.lolo` driver runs the due `tick` of `trait_name`, and now holds it ([`OwnerRunner::hold_due_tick_for_driver`]).
    pub(crate) fn hold_due_tick_for_driver(&self, trait_name: &str, tick: &str) -> bool {
        self.owners.runner().is_some_and(|runner| runner.hold_due_tick_for_driver(trait_name, tick))
    }

    /// Whether a due tick sent to the program's mailbox has not ended yet.
    pub fn due_ticks_open(&self) -> bool {
        !self.owners.due_ticks.book.lock().open.is_empty()
    }

    /// Whether `(trait_name, tick)` fires now: not while a firing of it is open, after it was given up, or while the
    /// program's full mailbox holds it back.
    pub(crate) fn due_tick_held(&self, trait_name: &str, tick: &str) -> bool {
        self.owners.due_ticks.is_held(&(trait_name.to_string(), tick.to_string()))
    }

    /// The due ticks sent and not yet ended, the firings coalesced or refused (P-058 L4), and the deliveries and ticks a full
    /// mailbox refused (`sendsRefused`).
    pub(crate) fn due_tick_tables(&self) -> Vec<(&'static str, usize)> {
        let pool = &self.owners;
        let (mut tables, refused, given_up) = (pool.due_ticks.tables(), pool.sends_refused.load(std::sync::atomic::Ordering::Relaxed), pool.due_ticks.ticks_given_up.load(std::sync::atomic::Ordering::Relaxed));
        tables.push(("sendsRefused", usize::try_from(refused).unwrap_or(usize::MAX)));
        tables.push(("ticksGivenUp", usize::try_from(given_up).unwrap_or(usize::MAX)));
        tables.extend(self.postponed_tables());
        tables
    }

    /// A dispatch of `lineage` (none for work of no delivery) moved `trait_name` into a state its `[background]` ticks
    /// `ticks` wait on: their firings are that chain's work until another dispatch moves the trait into one again.
    pub(in crate::kernel) fn note_ticks_armed(&self, trait_name: &str, ticks: &[String], lineage: Option<&Arc<super::mount_barrier::MountLineage>>) {
        let mut book = self.owner_pool().due_ticks.book.lock();
        for tick in ticks {
            let key = (trait_name.to_string(), tick.clone());
            match lineage {
                Some(lineage) => book.armed.insert(key, Arc::downgrade(lineage)),
                None => book.armed.remove(&key),
            };
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// Hand the rows of a tick this kernel does not own to their schedulers; answers the rows it keeps. A viewer's rows
    /// are always sent to that viewer's own process, which steps them in its session.
    pub(in crate::kernel) fn send_tick_rows(&self, trait_name: &str, tick: &str, session: Option<Arc<str>>, rows: Vec<(String, String)>, due: bool) -> Vec<(String, String)> {
        let armed = self.kernel().is_armed_tick(tick);
        if let Some(session) = session {
            let pool = self.kernel().owner_pool();
            let key = (trait_name.to_string(), tick.to_string());
            let mail = if armed {
                TickMail::Armed
            } else if rows.is_empty() {
                TickMail::Beat
            } else {
                TickMail::Rows
            };
            // A session's beat whose last one is still queued or parked there is coalesced, for that session alone; a
            // session that only waits to end is owed no new beat (EXEC-DIST-9).
            if mail == TickMail::Beat && (pool.session_tick_open(&session, &key) || self.kernel().session_lives.waits_to_end(&session)) {
                pool.due_ticks.coalesced.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Vec::new();
            }
            // A session's mail is part of its firing only for the answer of the asked pass that sent it; it never holds
            // the tick for another session or the program (EXEC-TICK-10).
            let join = if due { pool.due_ticks.current_join(&key) } else { None };
            // EXEC-DIST-9: a session's tick steps as that session's viewer, never with its sender's program authority.
            let _viewer = self.enter_program_step(false);
            // Mail an asked pass sends and answers for is work of that pass's operation; any other is its session's own.
            let context = match join {
                Some(_) => self.envelope_in(Some(Arc::clone(&session))),
                None => self.root_envelope_in(Some(Arc::clone(&session))),
            };
            pool.mail_tick(pool.owner_in(&session, trait_name, rows.first().map_or(crate::process_result::RUNTIME_SINGLETON, |(_, row)| row.as_str())), OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), rows, due: join.is_some(), mail, join, context });
            return Vec::new();
        }
        if !self.kernel().scheduled_rows(trait_name) {
            return rows;
        }
        let pool = self.kernel().owner_pool();
        let mut kept = Vec::new();
        let mut sent: BTreeMap<usize, Vec<(String, String)>> = BTreeMap::new();
        for (state_entity, row) in rows {
            let owner = pool.scheduler_of(trait_name, &row);
            if Some(owner) == self.owner_index() {
                kept.push((state_entity, row));
            } else {
                sent.entry(owner).or_default().push((state_entity, row));
            }
        }
        let mail = if armed { TickMail::Armed } else { TickMail::Rows };
        for rows in sent.into_values() {
            for row in rows {
                let process = pool.row_id(trait_name, &row.1);
                pool.mail_tick(process, OwnerMessage::Tick { trait_name: trait_name.to_string(), tick: tick.to_string(), rows: vec![row], due, mail, join: None, context: self.envelope_in(None) });
            }
        }
        kept
    }

    /// Send the due `tick` of `trait_name` that this turn's ask waits on; `None` when it was coalesced, refused or given up.
    pub(crate) fn post_asked_tick(&self, trait_name: &str, tick: &str, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> (DueTickSent, Option<super::viewer_dispatch::ViewerReply>) {
        let for_ask = self.answers_a_parked_ask().or_else(|| self.answering_for(self.kernel().owner_pool(), &ProcessId::Program));
        if let Some(answering) = self.answered() {
            if !self.kernel().owner_pool().await_tick(&answering.ask(), &(trait_name.to_string(), tick.to_string())) {
                return (DueTickSent::SelfWait, None);
            }
        }
        let mut origin = self.origin();
        if let Some(asker) = for_ask.as_ref().and_then(|ask| self.kernel().owner_pool().asker_origin(ask)) {
            origin.join(&asker);
        }
        self.kernel().post_waited_tick(trait_name, tick, WaitedTick { lineage, for_ask, asked_by_host: self.parked_asker_host(), report: true, origin, op: self.thread_op() })
    }
}
