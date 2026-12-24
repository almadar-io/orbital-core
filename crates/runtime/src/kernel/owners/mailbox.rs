//! Each process's mailbox: its messages, and how one is deposited.

use super::*;

/// What a host's raw run does once its process's mailbox runs it: it is handed the turn of the mailbox message that runs
/// it, so a run it starts takes the process's hold as a host's raw start does.
pub type HostWork = Box<dyn for<'k> FnOnce(&crate::kernel::Turn<'k>) + Send>;

/// One delivery an owner sent another along a crossing edge (EXEC-CONC-11): the popped delivery, and what its sender steps
/// in, as a call carries it, so the receiver steps it for the same viewer, as the same user, at the same instant, and
/// goes on from the sender's loop counters (EXEC-QUEUE-4). The sender's own run goes on without it.
pub(crate) struct SentUnit {
    pub(in crate::kernel) item: CascadeItem,
    /// The `(trait, row)` the sender resolved the delivery's key to (P-058 L6): the instance a hold postpones it for.
    pub(in crate::kernel) at: Option<Box<(String, String)>>,
    /// The sender's visits when it sent; the receiver's run continues from them.
    pub(in crate::kernel) visited: orbital_core_eval::util::visit_key::DispatchVisits,
    /// The sender's settle-pass step count when it sent, and its dispatch's path memory (a shared prefix, never a copy of
    /// the logs): the receiver's `@prevEvents` and `@prevStates` and its delivery count go on from them (EXEC-QUEUE-5).
    pub(in crate::kernel) steps: usize,
    pub(in crate::kernel) memory: crate::dispatch_memory::DispatchMemory,
    /// What the sender steps in: its viewer, host scope, step, seam, identity, stamp and locale.
    pub(in crate::kernel) context: Arc<super::viewer_dispatch::RunContext>,
    /// The sender's delivery chain, open from the send until the receiver's run ends (EXEC-INBOUND-1).
    pub(in crate::kernel) ticket: Option<super::mount_barrier::LineageTicket>,
}

impl SentUnit {
    pub(crate) fn trait_name(&self) -> &str {
        &self.item.trait_name
    }

    pub(crate) fn event(&self) -> &str {
        &self.item.event
    }

    pub(crate) fn row(&self) -> &str {
        self.item.row.as_deref().unwrap_or_default()
    }

    /// A delivery of `event` to `trait_name`'s `row` that no run sent: what a `proc/submit` post puts in a mailbox.
    pub(crate) fn posted(trait_name: &str, row: &str, event: &str, payload: Value, delivery: Value) -> Self {
        Self::posted_to(trait_name, Some(row), event, payload, delivery, Arc::new(super::viewer_dispatch::RunContext::detached()))
    }

    /// [`Self::posted`] for a process with or without a row, run in `context`: the program's and a session's get no row.
    pub(crate) fn posted_to(trait_name: &str, row: Option<&str>, event: &str, payload: Value, delivery: Value, context: Arc<super::viewer_dispatch::RunContext>) -> Self {
        let shared = Arc::new(payload);
        let item = CascadeItem {
            trait_name: trait_name.to_string(),
            event: event.to_string(),
            payload: Arc::clone(&shared),
            payload_digest: None,
            delivery: Arc::new(delivery),
            source_payload: shared,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: None,
            row: row.map(str::to_string),
            asker: None,
            asker_row: None,
            own: false,
        };
        let at = row.map(|row| Box::new((trait_name.to_string(), row.to_string())));
        SentUnit { item, at, visited: Default::default(), steps: 0, memory: Default::default(), context, ticket: None }
    }

    /// A delivery of `trait_name` held at `row`, sent by no run, for a test of what a mailbox lets run.
    #[cfg(test)]
    pub(crate) fn resting_at(trait_name: &str, row: &str) -> Self {
        let null = Arc::new(Value::Null);
        let item = CascadeItem {
            trait_name: trait_name.to_string(),
            event: "WORK".to_string(),
            payload: Arc::clone(&null),
            payload_digest: None,
            delivery: Arc::clone(&null),
            source_payload: null,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: None,
            row: Some(row.to_string()),
            asker: None,
            asker_row: None,
            own: false,
        };
        SentUnit { item, at: Some(Box::new((trait_name.to_string(), row.to_string()))), visited: Default::default(), steps: 0, memory: Default::default(), context: Arc::default(), ticket: None }
    }
}

/// The most messages one owner's or one store call's mailbox holds waiting (owner 2026-11-30 night: a bound with a
/// refusal, never unbounded growth). A box ramp's busiest mailbox took 33,622 turns over six ramps; a mailbox this deep is
/// minutes of backlog at the measured turn cost and tens of megabytes held, a program that is no longer keeping up.
pub(crate) const MAILBOX_BOUND: usize = 65_536;

/// The failure a call's caller gets when its message is refused by a full mailbox.
pub(super) fn refused_text() -> String {
    format!("the owner's mailbox is full ({MAILBOX_BOUND} messages waiting): the call was refused")
}

impl OwnerMessage {
    /// Whether this message is a store ask's own work (G-ORBITAL-CORE-339): its driver pass, or the rest of a turn whose
    /// cascade ends in a frame. The rule follows the message, whatever process holds it.
    pub(super) fn runs_frame(&self) -> bool {
        match self {
            OwnerMessage::Pass(_) => true,
            OwnerMessage::Continue(turn, _) => turn.held.as_ref().is_some_and(super::process_drive::Held::runs_frame),
            _ => false,
        }
    }

    /// The viewer this message works for (G-CROSS-1074), as its session or its asker, whatever process holds it: that
    /// session is not freed while the message waits or runs. `None` for the program's own and for messages that carry no
    /// sender context.
    pub(super) fn requesting_session(&self) -> Option<&Arc<str>> {
        match self {
            OwnerMessage::Deliver(unit) => unit.context.step_viewer(),
            OwnerMessage::Tick { context, .. } | OwnerMessage::DueTick { context, .. } | OwnerMessage::HostRun { context, .. } | OwnerMessage::Answer { context, .. } => context.step_viewer(),
            OwnerMessage::Completion(completion) => completion.context.step_viewer(),
            OwnerMessage::Continue(turn, _) => turn.continuation.run.step_viewer(),
            OwnerMessage::Dispatch(message) => message.thread.context.step_viewer(),
            _ => None,
        }
    }

    /// The schedule point that records this message's start on the process `id` (P-058 recorded schedule).
    pub(super) fn point_in(&self, id: &ProcessId) -> String {
        self.recorded(id, true).point()
    }

    /// This message as the process `id` records it (G-CROSS-993): the one source of its schedule point.
    pub(super) fn recorded(&self, id: &ProcessId, recording: bool) -> super::process::RecordedEntry {
        use super::process::{DispatchTarget, RecordedWhat as What};
        let what = match self {
            OwnerMessage::Deliver(sent) => What::Deliver { trait_name: sent.trait_name().to_string(), event: sent.event().to_string() },
            OwnerMessage::Tick { trait_name, tick, .. } => What::Tick { trait_name: trait_name.to_string(), tick: tick.to_string() },
            OwnerMessage::Completion(completion) => What::Completion { key: completion.key.to_string(), kind: Some(completion.kind.as_str()) },
            OwnerMessage::Call(unit, _) => What::Call { trait_name: unit.trait_name().to_string(), event: unit.event().to_string() },
            OwnerMessage::DueTick { trait_name, tick, .. } => What::DueTick { trait_name: trait_name.to_string(), tick: tick.to_string() },
            OwnerMessage::Continue(turn, _) => What::Continue { key: turn.what.to_string() },
            OwnerMessage::EndSession { session, .. } => What::EndSession { key: session.to_string() },
            OwnerMessage::Dispatch(message) => {
                use super::viewer_dispatch::DispatchNameRef as Name;
                // A dispatch's point names no trait or event: with nothing recording, its names are not copied out.
                What::Dispatch(if recording {
                    match message.dispatch.start.name() {
                        Name::Event { trait_name, event } => DispatchTarget::Event { trait_name: trait_name.to_string(), event: event.to_string() },
                        Name::Tick { trait_name, tick } => DispatchTarget::Event { trait_name: trait_name.to_string(), event: orbital_core_base::bus_event::tick_event_key(tick) },
                        Name::Each { event } => DispatchTarget::Each { event: event.to_string() },
                        Name::Announce { route } => DispatchTarget::Announce { route: route.to_string() },
                        Name::Mount { route } => DispatchTarget::Mount { route: route.to_string() },
                        Name::Seeds => DispatchTarget::Kernel { key: "seeds".to_string() },
                        Name::Kernel(entry) => DispatchTarget::Kernel { key: entry.as_str().to_string() },
                    }
                } else {
                    DispatchTarget::Unnamed
                })
            }
            OwnerMessage::Pass(pass) => What::Pass { key: pass.call.key().to_string() },
            OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } => What::HostRun,
            OwnerMessage::Drop { id: dropped, .. } => What::Drop { key: dropped.spelled() },
        };
        super::process::RecordedEntry::of(id.spelled(), what)
    }

    /// Whether running this message records an entry: the kernel's own rest of a recorded one does not, a replay makes its own.
    pub(super) fn records(&self) -> bool {
        !matches!(self, OwnerMessage::Answer { .. } | OwnerMessage::HostRun { kind: MessageKind::Resume, .. })
    }

    /// The host ask that waits on this message, when it was sent by the thread answering one (EXEC-CONC-1).
    pub(super) fn for_ask(&self) -> Option<super::process_drive::AskId> {
        match self {
            OwnerMessage::Dispatch(message) => message.dispatch.for_ask,
            OwnerMessage::Answer { answer, .. } => answer.for_ask,
            OwnerMessage::Continue(_, for_ask) => *for_ask,
            OwnerMessage::DueTick { waiter: Some(waiter), .. } => waiter.for_ask,
            _ => None,
        }
    }

    /// The works this message is part of (EXEC-CONC-14). A frame's completion gets its works from the store call.
    pub(super) fn origin(&self) -> Origin {
        match self {
            OwnerMessage::Call(_, call) => call.from.clone(),
            OwnerMessage::Dispatch(message) => message.dispatch.origin.clone(),
            OwnerMessage::Continue(turn, _) => turn.origin.clone(),
            OwnerMessage::DueTick { trait_name, tick, waiter, .. } => waiter.as_ref().map_or_else(Origin::root, |waiter| waiter.origin.clone()).also(Work::Tick(trait_name.clone(), tick.clone())),
            OwnerMessage::Tick { trait_name, tick, due: true, .. } => Origin::root().also(Work::Tick(trait_name.clone(), tick.clone())),
            OwnerMessage::Tick { trait_name, tick, mail: TickMail::Beat, .. } => Origin::root().also(Work::Tick(trait_name.clone(), tick.clone())),
            OwnerMessage::Pass(pass) => pass.origin.clone(),
            OwnerMessage::Answer { answer, .. } => answer.origin.clone(),
            OwnerMessage::HostRun { origin, .. } => origin.clone(),
            OwnerMessage::Tick { due: false, .. } | OwnerMessage::Completion(_) | OwnerMessage::Deliver(_) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. } => Origin::root(),
        }
    }

    /// Whether a wait cycle can refuse this message: the others are waited on by nobody, or are their process's own.
    pub(super) fn refusable(&self) -> bool {
        match self {
            OwnerMessage::Dispatch(_) | OwnerMessage::Call(..) | OwnerMessage::Pass(_) | OwnerMessage::Completion(_) | OwnerMessage::Answer { .. } | OwnerMessage::HostRun { .. } => true,
            OwnerMessage::DueTick { waiter, .. } => waiter.is_some(),
            OwnerMessage::Tick { due, .. } => *due,
            OwnerMessage::Deliver(_) | OwnerMessage::Continue(..) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. } => false,
        }
    }

    /// The session whose state this message steps (EXEC-DIST-9): a message of an ended session is dropped unrun; a host
    /// waiting on a viewer's dispatch hears `SESSION_ENDED` (EXEC-DIST-19), any other waiter `Down::Ended`. A host's answer's route runs whole whatever became of its session, so
    /// a completion and its rest name none. A viewer's dispatch still queued when its session's end is asked is dropped
    /// with the rest of the session's queue (owner 2026-12-01); a mount revives the session when it is admitted, before it
    /// is sent.
    pub(super) fn session(&self) -> Option<&str> {
        match self {
            OwnerMessage::Tick { context, .. } => context.session(),
            OwnerMessage::Call(unit, _) => unit.session(),
            OwnerMessage::Deliver(sent) => sent.context.session(),
            OwnerMessage::Continue(turn, _) if !turn.completion => turn.continuation.run.session(),
            OwnerMessage::Dispatch(message) => message.thread.context.session(),
            OwnerMessage::Answer { context, .. } => context.session(),
            OwnerMessage::Continue(..) | OwnerMessage::Completion(_) | OwnerMessage::EndSession { .. } | OwnerMessage::DueTick { .. } | OwnerMessage::Pass(_) | OwnerMessage::HostRun { .. } | OwnerMessage::Drop { .. } => None,
        }
    }
}

/// How a host answered a keyed ask.
pub enum CompletionKind {
    Complete(Result<Value, OsError>),
    Settle(Result<Value, Value>),
    Ended,
}

impl CompletionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            CompletionKind::Complete(_) => "complete",
            CompletionKind::Settle(_) => "settle",
            CompletionKind::Ended => "ended",
        }
    }
}

/// A host's answer to the keyed ask `key` made at `site`, as an owner's or a store call's mailbox holds it.
pub struct OwnerCompletion {
    pub site: CallSite,
    pub key: String,
    pub kind: CompletionKind,
    /// What the sender holds until the completion has run or is dropped unrun.
    pub receipt: Option<Receipt>,
    /// The process whose mailbox takes it, as the ask booked it (`RuntimeKernel::completion_receiver_for`).
    pub(crate) receiver: ProcessId,
    /// What the answered ask's step stepped in, held for it when the wait began.
    pub(crate) context: Arc<super::viewer_dispatch::RunContext>,
}

/// A value held by a mailed completion and dropped with it.
pub struct Receipt {
    _held: Box<dyn Send>,
}

impl Receipt {
    pub fn new(held: impl Send + 'static) -> Self {
        Receipt { _held: Box::new(held) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageKind {
    Completion,
    DueTick,
    /// A host's raw start that waited in its process's mailbox: what it starts takes its process's hold as a host's does.
    HostRun,
    /// A [`MessageKind::HostRun`] that is the kernel's own rest of a recorded message: it is not recorded.
    Resume,
    /// A [`MessageKind::HostRun`] that is a queued start ([`RuntimeKernel::host_run_or_post`]): what it posts to its own
    /// process is the rest of it, so it runs before the next start opens (EXEC-CONC-2).
    QueuedStart,
    Other,
}

impl MessageKind {
    pub(super) fn is_host_run(self) -> bool {
        matches!(self, MessageKind::HostRun | MessageKind::Resume | MessageKind::QueuedStart)
    }
}

/// How a message goes into a mailbox.
#[derive(Clone, Copy)]
pub(super) enum Deposit {
    /// Last, refused once the mailbox holds [`MAILBOX_BOUND`].
    Bounded,
    /// Last, never refused.
    PastBound,
    /// Ahead of ordinary mail, behind what is already there, so it runs in arrival order: a resumed turn, a
    /// continuation, the rest of a queued start. Never refused.
    Front,
    /// Ahead of everything, never refused: the rest of the running turn, its process's next turn (EXEC-CONC-9).
    Next,
}

/// The pick rank of a mailbox holding a call or a resume (0), and of any other (1): [`Runnable::rank`].
const RANK_FIRST: u8 = 0;

pub(super) const RANK_LAST: u8 = 1;

/// One process's mailbox: its messages in arrival order, whether it is on a run queue or in a turn (it is on at most one,
/// so one thread runs its messages at a time), what its parked turns hold of it, and the kernel it is placed on.
pub(super) struct Proc {
    pub(super) queue: VecDeque<OwnerMessage>,
    /// How many messages at the head of `queue` were deposited ahead of ordinary mail.
    ahead: usize,
    /// Mail posted in a pool held for its opener: it waits for the opener's take and is never run or started.
    pub(super) opener_mail: VecDeque<OwnerMessage>,
    pub(super) queued: bool,
    /// When a frame's driver pass was sent, until the pass starts.
    pub(super) pass_sent_ns: Option<u64>,
    /// The pick rank of the queue as it stands, read by the schedulers without taking the processes' lock.
    pub(super) rank: Arc<std::sync::atomic::AtomicU8>,
    /// The turns of this process parked on a call: no message of it but a call and a parked turn's rest runs meanwhile.
    pub(super) held: usize,
    /// The mailboxes whose queued completion waits for `held` to reach zero: each read "held" under this lock and listed
    /// itself in the same critical section, so the release that empties `held` wakes exactly these. None until one reads.
    pub(super) hold_waiters: Option<Box<hashbrown::HashSet<ProcessId>>>,
    /// Set under the process's lock before it leaves the table: a finder holding it looks again.
    pub(super) dead: bool,
    /// The instances parked called units hold (P-058 L2): no call to one runs until its unit's rest has run.
    pub(super) instances: Vec<HeldInstance>,
    /// What each parked turn, host wait or asking turn holding this process waits on, by the wait's number.
    pub(super) waits: Vec<(u64, Vec<Work>)>,
    /// When its queue last went from empty to holding mail, for waking mailboxes in arrival order.
    pub(super) seq: u64,
    /// The host answers now given to an ask of this process's message synchronously: a host that waits on this process from
    /// inside one would wait on the answer it is itself keeping this process from getting.
    pub(super) answering: Vec<super::process_drive::AskId>,
    /// Its turns parked on host asks the I/O pool answers: nothing but their rest runs meanwhile.
    pub(super) asking: usize,
    /// The viewer the message running on this process works for, when the process is not that viewer's own.
    pub(super) serving: Option<Arc<str>>,
    /// Host starts that found the process free and have not yet parked their dispatch on it: a start arriving meanwhile waits.
    pub(super) starting: usize,
    /// Made by a `proc/submit` create: the process stays until a drop, though nothing is queued.
    pub(super) created: bool,
    /// The processes a `proc/submit` monitor registered to hear of this one ending.
    pub(super) monitors: Vec<ProcessId>,
    /// The holds of `held` that a `proc/submit` hold took and its release has not given back.
    pub(super) holds_made: usize,
    /// How many times a wake has visited this mailbox, running or not: facts read off its lock are stale once it moves.
    pub(super) wakes: u64,
}

/// Every process's mailbox of a pool, each behind its own lock. Lock order: the map lock (briefly, to find, insert or
/// remove), then at most one process's lock; the map lock is never held while a closure runs, and no two process locks
/// are held at once.
#[derive(Default)]
pub(super) struct Procs {
    pub(super) map: orbital_core_base::sync::RwLock<hashbrown::HashMap<ProcessId, Arc<Slot>>>,
    next_seq: std::sync::atomic::AtomicU64,
}

/// A process's mailbox.
pub(super) struct Slot {
    pub(super) proc: orbital_core_base::sync::Mutex<Proc>,
}

impl Proc {
    fn new() -> Self {
        Proc { queue: VecDeque::new(), ahead: 0, opener_mail: VecDeque::new(), queued: false, pass_sent_ns: None, rank: Arc::new(std::sync::atomic::AtomicU8::new(RANK_LAST)), held: 0, hold_waiters: None, dead: false, instances: Vec::new(), waits: Vec::new(), seq: 0, answering: Vec::new(), asking: 0, serving: None, starting: 0, created: false, monitors: Vec::new(), holds_made: 0, wakes: 0 }
    }

    /// Put `message` in the mailbox where `how` says.
    pub(super) fn put(&mut self, message: OwnerMessage, how: Deposit) {
        if Self::ranks_first(&message) {
            self.rank.store(RANK_FIRST, std::sync::atomic::Ordering::Release);
        }
        let at = match how {
            Deposit::Bounded | Deposit::PastBound => return self.queue.push_back(message),
            Deposit::Front => self.ahead,
            Deposit::Next => 0,
        };
        self.queue.insert(at, message);
        self.ahead += 1;
    }

    /// Take every dispatch that answers `reply` out of the mailbox into `taken`, which the caller drops off the lock
    /// (EXEC-CONC-15).
    fn retract(&mut self, reply: &super::viewer_dispatch::ViewerReply, taken: &mut Vec<OwnerMessage>) {
        let mut at = 0;
        while at < self.queue.len() {
            if matches!(&self.queue[at], OwnerMessage::Dispatch(sent) if sent.reply.answers(reply)) {
                taken.extend(self.take(at));
            } else {
                at += 1;
            }
        }
    }

    /// Whether work of `origin` is something this process waits on, or an answer it gives synchronously.
    pub(super) fn waits_on(&self, origin: &Origin) -> bool {
        self.waits.iter().flat_map(|(_, on)| on).any(|work| origin.part_of(work)) || self.answering.iter().any(|ask| origin.part_of(&Work::Ask(*ask)))
    }

    pub(super) fn waits_for_tick(&self, tick: &(String, String)) -> bool {
        self.waits.iter().flat_map(|(_, on)| on).any(|on| matches!(on, Work::Tick(trait_name, name) if *trait_name == tick.0 && *name == tick.1))
    }

    /// Whether a turn of this process is parked or asking: the one hold fact, for every kind of process.
    pub(super) fn occupied(&self) -> bool {
        self.held > 0 || self.asking > 0
    }

    /// Whether a host start arriving now must wait behind what holds the process or what it already has waiting.
    pub(super) fn host_start_waits(&self) -> bool {
        self.occupied() || self.starting > 0 || self.queue.iter().any(|message| matches!(message, OwnerMessage::HostRun { .. }))
    }

    /// Take the message at `at` out of the mailbox.
    pub(super) fn take(&mut self, at: usize) -> Option<OwnerMessage> {
        let message = self.queue.remove(at);
        if message.is_some() && at < self.ahead {
            self.ahead -= 1;
        }
        // The rank can only fall when a first-rank message leaves.
        if message.as_ref().is_some_and(Self::ranks_first) {
            self.refresh_rank();
        }
        message
    }

    fn ranks_first(message: &OwnerMessage) -> bool {
        matches!(message, OwnerMessage::Call(..)) || YieldedTurn::resumes(message)
    }

    pub(super) fn refresh_rank(&self) {
        let first = self.queue.iter().any(Self::ranks_first);
        self.rank.store(if first { RANK_FIRST } else { RANK_LAST }, std::sync::atomic::Ordering::Release);
    }

    /// Whether the mailbox is idle and holds mail a worker may run.
    pub(super) fn wakeable(&self) -> bool {
        !self.queued && !self.queue.is_empty()
    }
}

impl Slot {
    fn new() -> Arc<Slot> {
        Arc::new(Slot { proc: orbital_core_base::sync::Mutex::new(Proc::new()) })
    }
}

impl Proc {
    pub(super) fn hold_up(&mut self) {
        self.held += 1;
    }

    /// One hold less; answers the mailboxes to wake once none is left, for the caller to wake off this lock.
    #[must_use = "the waiters are woken by the caller once this lock is dropped"]
    pub(super) fn hold_down(&mut self) -> Vec<ProcessId> {
        self.held = self.held.saturating_sub(1);
        match self.held {
            0 => self.hold_waiters.take().map(|waiters| waiters.into_iter().collect()).unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Whether a turn of this process is parked on a call; `reader`, when it is, is woken once none is.
    pub(super) fn held_for(&mut self, reader: &ProcessId) -> bool {
        if self.held == 0 {
            return false;
        }
        let waiters = self.hold_waiters.get_or_insert_with(Default::default);
        if !waiters.contains(reader) {
            waiters.insert(reader.clone());
        }
        true
    }

    fn idle(&self) -> bool {
        self.queue.is_empty() && self.opener_mail.is_empty() && !self.queued && self.held == 0 && self.asking == 0 && self.starting == 0 && self.instances.is_empty() && !self.created && self.monitors.is_empty()
    }
}

impl Procs {
    pub(super) fn slot(&self, id: &ProcessId) -> Option<Arc<Slot>> {
        self.map.read().get(id).cloned()
    }

    #[cfg(test)]
    pub(super) fn has(&self, id: &ProcessId) -> bool {
        self.map.read().contains_key(id)
    }

    /// Run `f` on `id`'s process under its own lock; `None` when it has none.
    pub(super) fn with<R>(&self, id: &ProcessId, f: impl FnOnce(&mut Proc) -> R) -> Option<R> {
        let slot = self.slot(id)?;
        let mut proc = slot.proc.lock();
        if proc.dead {
            return None;
        }
        Some(f(&mut proc))
    }

    /// Run `f` on `id`'s process, made first when it has none.
    pub(super) fn with_or_new<R>(&self, id: &ProcessId, f: impl FnOnce(&mut Proc) -> R) -> R {
        let mut f = Some(f);
        loop {
            let found = self.slot(id);
            let slot = match found {
                Some(slot) => slot,
                None => Arc::clone(self.map.write().entry(id.clone()).or_insert_with(Slot::new)),
            };
            let mut proc = slot.proc.lock();
            if !proc.dead {
                return (f.take().expect("run once"))(&mut proc);
            }
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// Every process, found under the read lock and then locked one at a time.
    pub(super) fn each(&self, mut f: impl FnMut(&ProcessId, &mut Proc)) {
        let slots: Vec<(ProcessId, Arc<Slot>)> = self.map.read().iter().map(|(id, slot)| (id.clone(), Arc::clone(slot))).collect();
        for (id, slot) in slots {
            let mut proc = slot.proc.lock();
            if !proc.dead {
                f(&id, &mut proc);
            }
        }
    }

    /// Forget `id` once it holds nothing and runs nothing.
    pub(super) fn retire(&self, id: &ProcessId) {
        // The program's process lives as long as the program: its idle mailbox is kept, not re-made per dispatch.
        if matches!(id, ProcessId::Program) {
            return;
        }
        let Some(slot) = self.slot(id) else { return };
        let mut proc = slot.proc.lock();
        if !proc.dead && proc.idle() {
            proc.dead = true;
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// Take the dead `slot` out of the table, unless a new process of `id` already has its place.
    fn forget(&self, id: &ProcessId, slot: &Arc<Slot>) {
        let mut map = self.map.write();
        if map.get(id).is_some_and(|held| Arc::ptr_eq(held, slot)) {
            map.remove(id);
        }
    }
}

/// Why a mailbox turned a message away.
#[derive(Clone, Copy)]
pub(super) enum Turned {
    Full,
    /// It is part of the work its receiver waits on (EXEC-CONC-14).
    Cycle,
}

/// An instance a called unit parked on its process holds, and the store call it waits on.
pub(super) struct HeldInstance {
    pub(super) trait_name: String,
    pub(super) row: String,
    pub(super) waits_on: Option<String>,
}

impl OwnerPool {
    /// What a message of `process` is part of by being its own.
    pub(super) fn process_origin(&self, process: &ProcessId) -> Origin {
        match process {
            ProcessId::Program => self.program_work.clone(),
            ProcessId::StoreCall(frame) => Origin::root().also(Work::Frame(Arc::clone(frame))),
            ProcessId::Session(_) | ProcessId::Row(..) => Origin::root(),
        }
    }

    /// The mailbox message `process` runs, of no particular kind.
    #[cfg(test)]
    pub(crate) fn plain_message(&self, process: ProcessId) -> Arc<MailboxTurn> {
        self.mailbox_turn_for(self.place_of(&process), MessageKind::Other, process, None)
    }

    /// The scheduler kernel `id`'s mailbox runs on: the process alone says (P-058 W16 slice 1); the program's is its own.
    pub(super) fn place_of(&self, id: &ProcessId) -> Option<usize> {
        use std::hash::{Hash, Hasher};
        match id {
            ProcessId::Program => None,
            ProcessId::Session(session) => Some(self.session_scheduler(session)),
            ProcessId::StoreCall(frame) => Some(self.store_call_scheduler(frame)),
            ProcessId::Row(owner, row) => {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                owner.hash(&mut hasher);
                row.hash(&mut hasher);
                Some(self.sessions + (hasher.finish() % (self.place_ids.len() - self.sessions) as u64) as usize)
            }
        }
    }

    pub(super) fn session_scheduler(&self, session: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "session".hash(&mut hasher);
        session.hash(&mut hasher);
        (hasher.finish() % self.sessions as u64) as usize
    }

    /// What names the mailbox of `trait_name`'s keyed row: the one process id its record key shares (`row_owner`).
    pub(super) fn row_owner(&self, trait_name: &str) -> std::sync::Arc<str> {
        self.program.upgrade().map_or_else(|| trait_name.into(), |program| program.row_owner(trait_name))
    }

    pub(super) fn row_id(&self, trait_name: &str, row: &str) -> ProcessId {
        ProcessId::Row(self.row_owner(trait_name), row.into())
    }

    pub(super) fn scheduler_of(&self, trait_name: &str, row: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.row_owner(trait_name).hash(&mut hasher);
        row.hash(&mut hasher);
        self.sessions + (hasher.finish() % (self.place_ids.len() - self.sessions) as u64) as usize
    }

    /// The row kernel a store call's messages step on: its key hashed onto the row kernels, so independent asks
    /// run in parallel and none waits on the program's kernel.
    pub(super) fn store_call_scheduler(&self, frame: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        "frame".hash(&mut hasher);
        frame.hash(&mut hasher);
        self.sessions + (hasher.finish() % (self.place_ids.len() - self.sessions) as u64) as usize
    }

    /// The process `message`, sent to the kernel `to`, is mail for.
    pub(super) fn process_of(&self, to: Option<usize>, message: &OwnerMessage) -> ProcessId {
        let row = |trait_name: &str, row: &str| self.row_id(trait_name, row);
        if let OwnerMessage::Pass(pass) = message {
            return ProcessId::store_call(pass.call.key());
        }
        let Some(index) = to else { return ProcessId::Program };
        let on_session = index < self.sessions;
        match message {
            OwnerMessage::Pass(_) => ProcessId::Program,
            OwnerMessage::EndSession { session, .. } => ProcessId::viewer(session),
            OwnerMessage::Tick { trait_name, rows, context, .. } => match context.session() {
                Some(session) => ProcessId::viewer(session),
                None => row(trait_name, rows.first().map_or("", |(_, row)| row.as_str())),
            },
            OwnerMessage::Deliver(sent) => match (sent.context.session_held(), on_session) {
                (Some(session), true) => ProcessId::viewer(session),
                _ => match &sent.at {
                    Some(at) => row(&at.0, &at.1),
                    None => row(sent.trait_name(), sent.row()),
                },
            },
            OwnerMessage::Completion(completion) => completion.receiver.clone(),
            OwnerMessage::Call(unit, _) => row(unit.trait_name(), unit.row()),
            OwnerMessage::Dispatch(dispatch) if on_session => ProcessId::viewer(&dispatch.viewer),
            OwnerMessage::Dispatch(dispatch) => match &dispatch.dispatch.target {
                Some((trait_name, at)) => row(trait_name, at),
                None => row("", &dispatch.viewer),
            },
            OwnerMessage::Drop { id, .. } => id.clone(),
            OwnerMessage::DueTick { .. } | OwnerMessage::Continue(..) | OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } => ProcessId::Program,
        }
    }

    /// Send `dispatch` to the mailbox `to` names, run as `to`'s context says: no thread is read, so any thread may send it.
    pub(crate) fn resend(self: &Arc<Self>, to: &super::viewer_dispatch::Resend, dispatch: super::viewer_dispatch::ViewerDispatch) -> super::viewer_dispatch::ViewerReply {
        self.send_dispatch(to, dispatch, Deposit::Bounded)
    }

    pub(super) fn send_dispatch(self: &Arc<Self>, to: &super::viewer_dispatch::Resend, dispatch: super::viewer_dispatch::ViewerDispatch, how: Deposit) -> super::viewer_dispatch::ViewerReply {
        let mut dispatch = dispatch;
        if let Some(asker) = dispatch.for_ask.and_then(|ask| self.asker_origin(ask)) {
            dispatch.join_waited(&asker);
        }
        let (reply, mut waiting) = self.viewer_dispatches_reply_to();
        waiting.resend = Some(to.clone());
        waiting.for_ask = dispatch.for_ask;
        waiting.origin = dispatch.origin.clone();
        let message = Box::new(super::viewer_dispatch::ViewerMessage { dispatch, thread: to.thread.clone(), viewer: to.viewer.clone(), reply });
        let id = to.to.clone();
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?id, "owner message");
        match self.deposit(&id, OwnerMessage::Dispatch(message), how) {
            Ok(true) => self.start(id),
            Ok(false) => {}
            Err(turned) => {
                let (message, why) = *turned;
                self.turn_away(&id, message, why);
            }
        }
        waiting
    }

    /// Answer a message `id`'s mailbox turned away. Called off every lock.
    pub(super) fn turn_away(self: &Arc<Self>, id: &ProcessId, message: OwnerMessage, why: Turned) {
        match why {
            Turned::Full => self.end_unrun(None, id, message, Unrun::Refused),
            Turned::Cycle => self.refuse_all(vec![(id.clone(), message)]),
        }
    }

    /// Take a viewer's dispatch whose waiter was refused back out of every mailbox: its poster has its refusal, so it never
    /// runs (EXEC-CONC-2).
    pub(crate) fn withdraw(&self, reply: &super::viewer_dispatch::ViewerReply) {
        let mut taken = Vec::new();
        self.procs.each(|_, proc| proc.retract(reply, &mut taken));
        drop(taken);
    }

    /// Put `message` in the mailbox of process `id`; `false` when the mailbox turned it away ([`Self::turn_away`]).
    pub(crate) fn mail(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) -> bool {
        self.mail_as(id, message, Deposit::Bounded).is_ok()
    }

    pub(super) fn mail_as(self: &Arc<Self>, id: ProcessId, message: OwnerMessage, how: Deposit) -> Result<(), Turned> {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?id, "owner message");
        match self.deposit(&id, message, how) {
            Ok(start) => {
                if start {
                    self.start(id);
                }
                Ok(())
            }
            Err(turned) => {
                let (message, why) = *turned;
                self.turn_away(&id, message, why);
                Err(why)
            }
        }
    }

    /// [`Self::mail`] for a `proc/submit` post: in a pool that holds posted mail for its opener it waits to be taken.
    pub(crate) fn post(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) -> bool {
        if !self.held_for_opener.load(std::sync::atomic::Ordering::Acquire) {
            return self.mail(id, message);
        }
        let held = self.procs.with_or_new(&id, |proc| {
            if proc.opener_mail.len() >= MAILBOX_BOUND {
                return Err(message);
            }
            if proc.queue.is_empty() && proc.opener_mail.is_empty() {
                proc.seq = self.procs.next_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            proc.opener_mail.push_back(message);
            Ok(())
        });
        match held {
            Ok(()) => true,
            Err(message) => {
                self.end_unrun(None, &id, message, Unrun::Refused);
                false
            }
        }
    }

    /// Put `message` in `id`'s mailbox as `how` says; answers whether the mailbox needs starting on a run queue, or the
    /// message back when it closes a wait cycle or the full mailbox refuses it. Judged and put under one lock, what the waits
    /// rest on walked off it: a park that starts waiting sees the message or refuses it here.
    pub(super) fn deposit(self: &Arc<Self>, id: &ProcessId, message: OwnerMessage, how: Deposit) -> Result<bool, Box<(OwnerMessage, Turned)>> {
        let mut behind = super::admission::Behind::default();
        let mut message = message;
        loop {
            let judged = self.procs.with_or_new(id, |proc| {
                if let Some(from) = self.to_walk(proc, &message, &behind) {
                    return Err((message, from));
                }
                Ok(if self.closes_cycle(proc, &message, behind.of(proc)) {
                    Err(Box::new((message, Turned::Cycle)))
                } else if matches!(how, Deposit::Bounded) && proc.queue.len() >= MAILBOX_BOUND {
                    Err(Box::new((message, Turned::Full)))
                } else {
                    Ok(self.put_in(proc, message, how))
                })
            });
            match judged {
                Ok(put) => {
                    // A wait further along the walk may have begun before the message was in the mailbox.
                    if put.is_ok() && behind.taken() {
                        let refused = self.sweep_resting(id);
                        if !refused.is_empty() {
                            self.refuse_all(refused);
                        }
                    }
                    return put;
                }
                Err((back, from)) => {
                    message = back;
                    behind = self.walk(from);
                }
            }
        }
    }

    /// [`Self::deposit`] under `proc`'s lock, past the bound's check; answers whether the mailbox needs starting.
    pub(super) fn put_in(&self, proc: &mut Proc, message: OwnerMessage, how: Deposit) -> bool {
        if proc.queue.is_empty() {
            proc.seq = self.procs.next_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if matches!(message, OwnerMessage::Pass(_)) {
            proc.pass_sent_ns = Some(super::scheduler::clock_ns());
        }
        proc.put(message, how);
        !std::mem::replace(&mut proc.queued, true)
    }

    /// Take the first event delivery out of `id`'s mailbox: its event and payload. An event named in `except` is skipped and stays. Calls, resumes and the rest stay.
    pub(crate) fn take_event(&self, id: &ProcessId, except: &[String]) -> Option<(String, Value)> {
        let opener = self.held_for_opener.load(std::sync::atomic::Ordering::Acquire);
        let delivery = |message: &OwnerMessage| matches!(message, OwnerMessage::Deliver(sent) if !except.contains(&sent.item.event));
        let taken = self.procs.with(id, |proc| {
            if opener {
                let at = proc.opener_mail.iter().position(delivery)?;
                proc.opener_mail.remove(at)
            } else {
                let at = proc.queue.iter().position(delivery)?;
                proc.take(at)
            }
        })??;
        match taken {
            OwnerMessage::Deliver(sent) => Some((sent.item.event, (*sent.item.payload).clone())),
            _ => None,
        }
    }

    /// [`Self::mail`] past the bound: an end, or a delivery its instance had already taken and postponed, is never refused.
    pub(in crate::kernel) fn send_past_bound(self: &Arc<Self>, to: Option<usize>, message: OwnerMessage) {
        let id = self.process_of(to, &message);
        if let Ok(true) = self.deposit(&id, message, Deposit::PastBound) {
            self.start(id);
        }
    }

    /// Put `turn` ahead of `who`'s ordinary mail, past its bound, as `how` says: it is not new mail.
    pub(super) fn send_front(self: &Arc<Self>, who: ProcessId, turn: Box<YieldedTurn>, for_ask: Option<super::process_drive::AskId>, how: Deposit) {
        let resumes = turn.resume.is_some();
        let start = self.deposit(&who, OwnerMessage::Continue(turn, for_ask), how).unwrap_or(false);
        match (start, resumes) {
            (true, true) => self.start_next(who),
            (true, false) => self.start(who),
            _ => {}
        }
    }
}
