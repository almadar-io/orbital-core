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
    /// The sender's settle-pass step count when it sent, and its dispatch's path memory (a shared prefix, never a copy of
    /// the logs): the receiver's `@prevEvents` and `@prevStates` and its delivery count go on from them (EXEC-QUEUE-5).
    pub(in crate::kernel) steps: usize,
    pub(in crate::kernel) memory: crate::dispatch_memory::DispatchMemory,
    /// What the sender steps in: its viewer, host scope, step, seam, identity, stamp and locale.
    pub(in crate::kernel) context: Arc<super::viewer_dispatch::RunContext>,
    /// The sender's delivery chain, open from the send until the receiver's run ends (EXEC-INBOUND-1).
    pub(in crate::kernel) ticket: Option<super::mount_barrier::LineageTicket>,
    /// A message of its own, no part of the dispatch that sent it: a `proc/submit` post or a notice of the kernel's.
    pub(in crate::kernel) posted: bool,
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

    /// A delivery of `event` to `trait_name` that no run sent, run in `context`: the program's and a session's get no row.
    pub(crate) fn posted_to(trait_name: &str, row: Option<&str>, event: &str, payload: Value, delivery: Value, context: Arc<super::viewer_dispatch::RunContext>) -> Self {
        let shared = Arc::new(payload);
        let item = CascadeItem {
            trait_name: trait_name.to_string(),
            event: event.to_string(),
            payload: Arc::clone(&shared),
            delivery: Arc::new(delivery),
            source_payload: shared,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: None,
            row: row.map(str::to_string),
            on_one_state: false,
            asker: None,
            asker_row: None,
            own: false,
            seeded: None,
            mapping_failed: None,
        };
        let at = row.map(|row| Box::new((trait_name.to_string(), row.to_string())));
        SentUnit { item, at, steps: 0, memory: Default::default(), context, ticket: None, posted: true }
    }

    /// A delivery of `trait_name` held at `row`, sent by no run, for a test of what a mailbox lets run.
    #[cfg(test)]
    pub(crate) fn resting_at(trait_name: &str, row: &str) -> Self {
        let null = Arc::new(Value::Null);
        let item = CascadeItem {
            trait_name: trait_name.to_string(),
            event: "WORK".to_string(),
            payload: Arc::clone(&null),
            delivery: Arc::clone(&null),
            source_payload: null,
            listen_guard: None,
            fans_out: false,
            repaint: None,
            completion: false,
            listen_key: None,
            row: Some(row.to_string()),
            on_one_state: false,
            asker: None,
            asker_row: None,
            own: false,
            seeded: None,
            mapping_failed: None,
        };
        SentUnit { item, at: Some(Box::new((trait_name.to_string(), row.to_string()))), steps: 0, memory: Default::default(), context: Arc::default(), ticket: None, posted: true }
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

    /// The operation this message is part of, from the context it carries; `None` for a message that carries none.
    pub(super) fn op(&self) -> Option<super::viewer_scope::OpId> {
        match self {
            OwnerMessage::Deliver(unit) => unit.context.op(),
            OwnerMessage::Tick { context, .. } | OwnerMessage::DueTick { context, .. } | OwnerMessage::HostRun { context, .. } | OwnerMessage::Answer { context, .. } | OwnerMessage::EndSession { context, .. } => context.op(),
            OwnerMessage::Completion(completion) => completion.context.op(),
            OwnerMessage::Call(unit, _) => unit.op(),
            OwnerMessage::Continue(turn, _) => turn.continuation.run.op(),
            OwnerMessage::Dispatch(message) => message.thread.context.op(),
            OwnerMessage::Pass(pass) => pass.context.op(),
            OwnerMessage::Driver(mail) => mail.op(),
            OwnerMessage::Drop { .. } | OwnerMessage::CallEnded => None,
        }
    }

    /// The trait whose step this message asks for, when it names one.
    fn named_trait(&self) -> Option<&str> {
        use super::viewer_dispatch::DispatchNameRef as Name;
        match self {
            OwnerMessage::Deliver(sent) => Some(sent.trait_name()),
            OwnerMessage::Call(unit, _) => Some(unit.trait_name()),
            OwnerMessage::Tick { trait_name, .. } | OwnerMessage::DueTick { trait_name, .. } => Some(trait_name),
            OwnerMessage::Dispatch(message) => match message.dispatch.start.name() {
                Name::Event { trait_name, .. } | Name::Tick { trait_name, .. } => Some(trait_name),
                Name::Each { .. } | Name::Announce { .. } | Name::Mount { .. } | Name::Seeds | Name::Kernel(_) => None,
            },
            _ => None,
        }
    }

    /// The line that chose `to` for this message, as its hop names it: the trait's owner line when `to` is of the class
    /// it declares; mechanics for the rest of work already placed; none where no line chose it.
    pub(super) fn chosen_by<'a>(&'a self, program: &'a crate::kernel::program_snapshot::ProgramSnapshot, to: &ProcessId) -> crate::kernel::hop::DeclaredByRef<'a> {
        use super::OwnerClass;
        use crate::kernel::hop::{DeclaredByRef, DeclaredKind};
        if matches!(self, OwnerMessage::Driver(_)) {
            return DeclaredByRef { kind: DeclaredKind::StoreDriver, ..Default::default() };
        }
        let Some(trait_name) = self.named_trait() else {
            let kind = match self {
                OwnerMessage::Completion(_)
                | OwnerMessage::Continue(..)
                | OwnerMessage::EndSession { .. }
                | OwnerMessage::Pass(_)
                | OwnerMessage::CallEnded
                | OwnerMessage::HostRun { .. }
                | OwnerMessage::Answer { .. }
                | OwnerMessage::Drop { .. } => DeclaredKind::Mechanics,
                _ => DeclaredKind::None,
            };
            return DeclaredByRef { kind, ..Default::default() };
        };
        let named = |kind, page| DeclaredByRef { kind, trait_name: Some(trait_name), page, ..Default::default() };
        if matches!(to, ProcessId::StoreCall(_)) {
            return named(DeclaredKind::StoreDriver, None);
        }
        let declared_class = matches!(
            (program.owner_classes.get(trait_name), to),
            (Some(OwnerClass::Shared), ProcessId::Program) | (Some(OwnerClass::Session), ProcessId::Part(..)) | (Some(OwnerClass::Row), ProcessId::Row(..))
        );
        match program.owner_lines.get(trait_name).filter(|_| declared_class) {
            Some(line) => named(line.kind, line.page.as_deref()),
            // Every due tick is the program's to fire (EXEC-TICK-9).
            None if matches!(self, OwnerMessage::DueTick { .. }) => named(DeclaredKind::Tick, None),
            None => DeclaredByRef::default(),
        }
    }

    /// The message's kind, as a hop names it.
    pub(super) fn kind_name(&self) -> &'static str {
        match self {
            OwnerMessage::Deliver(_) => "deliver",
            OwnerMessage::Tick { .. } => "tick",
            OwnerMessage::Completion(_) => "completion",
            OwnerMessage::Call(..) => "call",
            OwnerMessage::DueTick { .. } => "due-tick",
            OwnerMessage::Continue(..) => "continue",
            OwnerMessage::EndSession { .. } => "end-session",
            OwnerMessage::Dispatch(_) => "dispatch",
            OwnerMessage::Pass(_) => "pass",
            OwnerMessage::Driver(_) => "store-driver",
            OwnerMessage::CallEnded => "call-ended",
            OwnerMessage::HostRun { .. } => "host-run",
            OwnerMessage::Answer { .. } => "answer",
            OwnerMessage::Drop { .. } => "drop",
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
            OwnerMessage::Pass(pass) => What::Pass { key: pass.key().to_string() },
            OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } | OwnerMessage::Driver(_) | OwnerMessage::CallEnded => What::HostRun,
            OwnerMessage::Drop { id: dropped, .. } => What::Drop { key: dropped.spelled() },
        };
        super::process::RecordedEntry::of(id.spelled(), what)
    }

    /// Whether running this message records an entry: the kernel's own rest of a recorded one does not, a replay makes its own.
    pub(super) fn records(&self) -> bool {
        !matches!(self, OwnerMessage::Answer { .. } | OwnerMessage::Driver(_) | OwnerMessage::CallEnded | OwnerMessage::HostRun { kind: MessageKind::Resume | MessageKind::Judgement, .. } | OwnerMessage::EndSession { if_quiet: true, .. })
    }

    pub(super) fn judges(&self) -> bool {
        matches!(self, OwnerMessage::HostRun { kind: MessageKind::Judgement, .. })
    }

    /// Whether this only asks its session to look whether it is quiet: nothing is ended until the session decides so.
    pub(super) fn is_quiet_check(&self) -> bool {
        matches!(self, OwnerMessage::EndSession { if_quiet: true, .. })
    }

    /// The host ask that waits on this message, when it was sent by the thread answering one (EXEC-CONC-1).
    pub(super) fn for_ask(&self) -> Option<&super::process_drive::AskId> {
        match self {
            OwnerMessage::Dispatch(message) => message.dispatch.for_ask.as_ref(),
            OwnerMessage::Answer { answer, .. } => answer.for_ask.as_ref(),
            OwnerMessage::Continue(_, for_ask) => for_ask.as_ref(),
            OwnerMessage::DueTick { waiter: Some(waiter), .. } => waiter.for_ask.as_ref(),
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
            OwnerMessage::Tick { due: false, .. } | OwnerMessage::Completion(_) | OwnerMessage::Deliver(_) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. } | OwnerMessage::Driver(_) | OwnerMessage::CallEnded => Origin::root(),
        }
    }

    /// Whether a wait cycle can refuse this message: the others are waited on by nobody, or are their process's own.
    pub(super) fn refusable(&self) -> bool {
        match self {
            OwnerMessage::Dispatch(_) | OwnerMessage::Call(..) | OwnerMessage::Pass(_) | OwnerMessage::Completion(_) | OwnerMessage::Answer { .. } | OwnerMessage::HostRun { .. } => true,
            OwnerMessage::DueTick { waiter, .. } => waiter.is_some(),
            OwnerMessage::Tick { due, .. } => *due,
            OwnerMessage::Deliver(_) | OwnerMessage::Continue(..) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. } | OwnerMessage::Driver(_) | OwnerMessage::CallEnded => false,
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
            OwnerMessage::Continue(..) | OwnerMessage::Completion(_) | OwnerMessage::EndSession { .. } | OwnerMessage::DueTick { .. } | OwnerMessage::Pass(_) | OwnerMessage::Driver(_) | OwnerMessage::CallEnded | OwnerMessage::HostRun { .. } | OwnerMessage::Drop { .. } => None,
        }
    }
}

impl OwnerMessage {
    /// Taken to run: it no longer waits in the mailbox, so it is counted held back no more.
    pub(super) fn release_held_back(&mut self) {
        match self {
            OwnerMessage::Dispatch(sent) => drop(sent.dispatch.held_back.take()),
            OwnerMessage::Completion(completion) => drop(completion.receipt.as_mut().and_then(|receipt| receipt.held_back.take())),
            _ => {}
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
    /// Set while its asker's mailbox holds the completion back; declared first, so it is uncounted before the tickets close.
    pub(super) held_back: Option<crate::kernel::mount_barrier::HeldBack>,
    /// The open lineage tickets this completion stands for.
    pub(super) tickets: usize,
    _held: Box<dyn Send>,
}

impl Receipt {
    pub fn new(held: impl Send + 'static) -> Self {
        Receipt { held_back: None, tickets: 0, _held: Box::new(held) }
    }

    pub(crate) fn holding(mut self, tickets: usize) -> Self {
        self.tickets = tickets;
        self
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
    /// The kernel's judgement of the frames a process's record holds for a newly loaded trait: admitted whatever the
    /// process is parked on or held by, run before its other mail, unrecorded.
    Judgement,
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

/// A hold on a session with a mailbox in the table, for work owed to it outside that mailbox: a message naming it that
/// waits or runs in another process's mailbox, a host ask made for it that is not answered, a parked turn working for
/// it. Taking one and dropping one each tell the session's own mailbox, which alone keeps the count ([`Proc::owed`]); a
/// mailbox owed work stays in the table, so a mount that revives the session finds it. A hold is let go by
/// [`OwnerPool::let_go`], which looks whether the session is quiet; one dropped any other way (its kernel is gone) only
/// lowers the count. Never dropped under its own session's mailbox lock.
pub(in crate::kernel) struct Owed {
    slot: Arc<Slot>,
    /// Whether the work is one of the session's own traits' ([`ProcessId::Part`]): the session's end waits for it.
    part: bool,
}

impl Owed {
    fn is_for(&self, session: &str) -> bool {
        self.slot.session.as_deref() == Some(session)
    }
}

impl OwnerPool {
    /// The mark of a page opening run in `to`, when that is a session's own process.
    pub(in crate::kernel) fn opening_of(&self, to: &ProcessId) -> Option<KeepsOrder> {
        matches!(to, ProcessId::Session(_)).then(|| self.procs.in_turn(to))
    }

    /// The mark of a dispatch of `session` that saves rows in another process.
    pub(super) fn saves_beside(self: &Arc<Self>, session: &ProcessId) -> KeepsOrder {
        KeepsOrder::Saves { _open: SaveOpen { pool: Arc::downgrade(self), slot: self.procs.marked(session, |proc| proc.saving += 1) } }
    }

    /// `owed` is the hold of a turn parked on an ask that does not hold its process: the session's end abandons it, so
    /// it does not wait for it. [`Self::owed_runs`] once its rest goes back to the mailbox.
    pub(super) fn owed_parks(&self, owed: &mut Option<Owed>) {
        let Some(owed) = owed.as_mut().filter(|owed| owed.part) else { return };
        owed.part = false;
        let ends = {
            let mut proc = owed.slot.proc.lock();
            proc.parts -= 1;
            proc.parts == 0 && proc.end_waits().is_some()
        };
        if let Some(session) = owed.slot.session.as_deref().filter(|_| ends) {
            if let Some(kernel) = self.kernel() {
                kernel.owner_pool().wake_process(&ProcessId::viewer(session));
            }
        }
    }

    /// `owed` is work of `by` again: a session's end waits for that of its own traits.
    pub(super) fn owed_runs(&self, owed: &mut Option<Owed>, by: &ProcessId) {
        let ProcessId::Part(session, _) = by else { return };
        if let Some(owed) = owed.as_mut().filter(|owed| !owed.part && owed.is_for(session)) {
            owed.part = true;
            owed.slot.proc.lock().parts += 1;
        }
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        let mut proc = self.slot.proc.lock();
        proc.owed -= 1;
        proc.parts -= usize::from(self.part);
    }
}

/// What a session's later events are kept behind until its run has ended: held by the dispatch itself.
pub(crate) enum KeepsOrder {
    /// It waits or runs in the session's own mailbox, which keeps what follows it there in order: a page opening, or an
    /// event that was itself sent behind something.
    InTurn { _mark: Arc<()> },
    /// It saves rows in a process beside the session's own: what the viewer sends after it waits in the session's mailbox
    /// for its end.
    Saves { _open: SaveOpen },
}

/// One running dispatch of the session that saves rows ([`Proc::saving`]).
pub(crate) struct SaveOpen {
    pool: std::sync::Weak<OwnerPool>,
    slot: Arc<Slot>,
}

impl Drop for SaveOpen {
    fn drop(&mut self) {
        let over = {
            let mut proc = self.slot.proc.lock();
            proc.saving -= 1;
            proc.saving == 0
        };
        if let Some((pool, session)) = self.pool.upgrade().zip(self.slot.session.as_deref()).filter(|_| over) {
            let session = ProcessId::viewer(session);
            pool.wake_process(&session);
            pool.rest(&session);
        }
    }
}

/// One message in a mailbox, and the hold it keeps on the session it works for when the mailbox is another process's.
pub(super) struct Queued {
    pub(super) message: OwnerMessage,
    pub(super) owed: Option<Owed>,
    /// When it was put, read only while hops are on; 0 otherwise.
    pub(super) put_ns: u64,
}

/// One process's mailbox: its messages in arrival order, whether it is on a run queue or in a turn (it is on at most one,
/// so one thread runs its messages at a time), what its parked turns hold of it, and the kernel it is placed on.
pub(super) struct Proc {
    pub(super) queue: VecDeque<Queued>,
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
    /// Its turns parked on calls (P5-4): each goes to the front of `queue` once its call's reply lands.
    pub(super) parked: Vec<super::parked::ParkedTurn>,
    /// Its turns parked on asks a host answers: what each is part of, and the tick pass one of its asks waits for.
    pub(super) host_parks: Vec<super::host_asks::HostPark>,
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
    /// Host starts that found the process free and have not yet parked their dispatch on it: a start arriving meanwhile waits.
    pub(super) starting: usize,
    /// Made by a `proc/submit` create: the process stays until a drop, though nothing is queued.
    pub(super) created: bool,
    /// The processes a `proc/submit` monitor registered to hear of this one ending.
    pub(super) monitors: Vec<super::proc_submit::Monitor>,
    /// The holds of `held` that a `proc/submit` hold took and its release has not given back.
    pub(super) holds_made: usize,
    /// How many times a wake has visited this mailbox, running or not: facts read off its lock are stale once it moves.
    pub(super) wakes: u64,
    /// Its process lives past this message (a session set up and not yet ended): once it holds and runs nothing it is
    /// emptied and left in the table, where another process's mailbox is forgotten ([`Procs::retire`]).
    pub(super) kept: bool,
    /// The [`Owed`] holds that live on it: work owed to a session outside this mailbox. It stays in the table while any does.
    owed: usize,
    /// How many of `owed` are work of the session's own traits.
    parts: usize,
    /// Shared with every dispatch in this session's own mailbox whose followers stay behind it; made by the first.
    in_turn: Option<Arc<()>>,
    /// The session's running dispatches that save rows in another process: no dispatch of this mailbox runs meanwhile.
    pub(super) saving: usize,
    /// Every stream of the session has dropped, so its end is wanted once it is owed nothing (EXEC-DIST-9). Set under the
    /// session-lives lock beside the fact it mirrors.
    end_wanted: bool,
    /// A quiet check waits in this mailbox: no second one is sent.
    quiet_asked: bool,
    /// The last message taken was a quiet check, so coming to rest after it asks for no other.
    looked: bool,
    /// A store ask's frame: what it holds of its open call, put by the driver pass. It lives until that call ends.
    pub(super) frame: Option<Arc<crate::kernel::store_park::FrameCall>>,
    /// A store driver's process: the calls it answers and the reads it keeps, written in its own turns.
    pub(super) driver: Option<Box<crate::kernel::store_park::DriverCalls>>,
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
    /// A kept mailbox that holds and runs nothing: every reader takes it as absent, and the next message fills it.
    /// Written under `proc`'s lock only; a walk reads it without the lock to pass the mailbox by.
    vacant: std::sync::atomic::AtomicBool,
    /// The session whose mailbox this is; `None` for any other process.
    session: Option<Box<str>>,
}

impl Proc {
    fn new() -> Self {
        Proc { queue: VecDeque::new(), ahead: 0, opener_mail: VecDeque::new(), queued: false, pass_sent_ns: None, rank: Arc::new(std::sync::atomic::AtomicU8::new(RANK_LAST)), held: 0, hold_waiters: None, parked: Vec::new(), host_parks: Vec::new(), dead: false, instances: Vec::new(), waits: Vec::new(), seq: 0, answering: Vec::new(), asking: 0, starting: 0, created: false, monitors: Vec::new(), holds_made: 0, wakes: 0, kept: false, owed: 0, parts: 0, in_turn: None, saving: 0, end_wanted: false, quiet_asked: false, looked: false, frame: None, driver: None }
    }

    /// Empty a kept mailbox that holds and runs nothing, to what a mailbox made anew holds. Its wake count moves on, so a
    /// reader that looked before sees its facts are stale; a runnable still holding its rank cell reads the last rank.
    fn empty(&mut self) {
        let Proc { queue, ahead, opener_mail, queued, pass_sent_ns, rank, held, hold_waiters, parked, host_parks, dead: _, instances, waits, seq, answering, asking, starting, created, monitors, holds_made, wakes, kept: _, owed: _, parts: _, in_turn: _, saving: _, end_wanted: _, quiet_asked, looked, frame, driver } = self;
        *frame = None;
        *driver = None;
        *quiet_asked = false;
        *looked = false;
        queue.clear();
        *ahead = 0;
        opener_mail.clear();
        *queued = false;
        *pass_sent_ns = None;
        rank.store(RANK_LAST, std::sync::atomic::Ordering::Release);
        *held = 0;
        *hold_waiters = None;
        for held in parked.drain(..) {
            held.turn.origin.note_unparked(held.id);
        }
        host_parks.clear();
        instances.clear();
        waits.clear();
        *seq = 0;
        answering.clear();
        *asking = 0;
        *starting = 0;
        *created = false;
        monitors.clear();
        *holds_made = 0;
        *wakes += 1;
    }

    /// The messages in the mailbox, in the order they would run.
    pub(super) fn messages(&self) -> impl Iterator<Item = &OwnerMessage> {
        self.queue.iter().map(|queued| &queued.message)
    }

    /// Put `message` in the mailbox where `how` says, with the hold it keeps on the session it works for.
    pub(super) fn put(&mut self, message: OwnerMessage, how: Deposit, owed: Option<Owed>, put_ns: u64) {
        if Self::ranks_first(&message) {
            self.rank.store(RANK_FIRST, std::sync::atomic::Ordering::Release);
        }
        let queued = Queued { message, owed, put_ns };
        let at = match how {
            Deposit::Bounded | Deposit::PastBound => return self.queue.push_back(queued),
            Deposit::Front => self.ahead,
            Deposit::Next => 0,
        };
        self.queue.insert(at, queued);
        self.ahead += 1;
    }

    /// Take every dispatch that answers `reply` out of the mailbox into `taken`, which the caller drops off the lock
    /// (EXEC-CONC-15).
    fn retract(&mut self, reply: &super::viewer_dispatch::ViewerReply, taken: &mut Vec<Queued>) {
        let mut at = 0;
        while at < self.queue.len() {
            if matches!(&self.queue[at].message, OwnerMessage::Dispatch(sent) if sent.reply.answers(reply)) {
                taken.extend(self.take(at));
            } else {
                at += 1;
            }
        }
    }

    /// Whether work of `origin` is something this process waits on, or an answer it gives synchronously.
    pub(super) fn waits_on(&self, origin: &Origin) -> bool {
        self.waits.iter().flat_map(|(_, on)| on).any(|work| origin.part_of(work)) || self.answering.iter().any(|ask| origin.part_of(&Work::Ask(ask.clone())))
    }

    pub(super) fn waits_for_tick(&self, tick: &(String, String)) -> bool {
        self.waits.iter().flat_map(|(_, on)| on).any(|on| matches!(on, Work::Tick(trait_name, name) if *trait_name == tick.0 && *name == tick.1))
    }

    /// Whether a turn of this process is parked or asking: the one hold fact, for every kind of process.
    pub(super) fn occupied(&self) -> bool {
        self.held > 0 || self.asking > 0
    }

    /// Whether an event of the session sent now stays behind one sent before it ([`KeepsOrder`]).
    pub(super) fn keeps_order(&self) -> bool {
        self.saving > 0 || self.in_turn.as_ref().is_some_and(|mark| Arc::strong_count(mark) > 1)
    }

    /// Whether a trait of the session whose mailbox this is has work queued, running or parked.
    pub(super) fn traits_at_work(&self) -> bool {
        self.parts > 0
    }

    /// Where the session's asked end waits in this mailbox, if it does.
    pub(super) fn end_waits(&self) -> Option<usize> {
        self.messages().position(|message| matches!(message, OwnerMessage::EndSession { if_quiet: false, .. }))
    }

    /// Whether `at` stands at or behind the session's end while work of the session's own traits still runs: the end takes
    /// its turn after them, and what came after it after it (EXEC-DIST-9).
    pub(super) fn behind_open_end(&self, at: usize) -> bool {
        self.parts > 0 && self.end_waits().is_some_and(|end| at >= end)
    }

    /// Whether the end of a dropped dispatch waits here to run: until it has, the process still stands in that dispatch.
    pub(super) fn dropped_run_waits(&self) -> bool {
        self.messages().any(|message| matches!(message, OwnerMessage::HostRun { kind: MessageKind::Resume, .. }))
    }

    /// Whether a host start arriving now must wait behind what holds the process or what it already has waiting.
    pub(super) fn host_start_waits(&self) -> bool {
        self.occupied() || self.starting > 0 || self.messages().any(|message| matches!(message, OwnerMessage::HostRun { .. }))
    }

    /// Take the message at `at` out of the mailbox, with its hold on the session it works for.
    pub(super) fn take(&mut self, at: usize) -> Option<Queued> {
        let queued = self.queue.remove(at);
        if queued.is_some() && at < self.ahead {
            self.ahead -= 1;
        }
        // The rank can only fall when a first-rank message leaves.
        if queued.as_ref().is_some_and(|queued| Self::ranks_first(&queued.message)) {
            self.refresh_rank();
        }
        if let Some(queued) = &queued {
            self.looked = queued.message.is_quiet_check();
            if self.looked {
                self.quiet_asked = false;
            }
        }
        queued
    }

    fn ranks_first(message: &OwnerMessage) -> bool {
        matches!(message, OwnerMessage::Call(..)) || YieldedTurn::resumes(message)
    }

    pub(super) fn refresh_rank(&self) {
        let first = self.messages().any(Self::ranks_first);
        self.rank.store(if first { RANK_FIRST } else { RANK_LAST }, std::sync::atomic::Ordering::Release);
    }

    /// Whether the mailbox is idle and holds mail a worker may run.
    pub(super) fn wakeable(&self) -> bool {
        !self.queued && !self.queue.is_empty()
    }
}

impl Slot {
    fn new(id: &ProcessId) -> Arc<Slot> {
        Arc::new(Slot { proc: orbital_core_base::sync::Mutex::new(Proc::new()), vacant: std::sync::atomic::AtomicBool::new(false), session: id.viewer_id().map(Box::from) })
    }

    /// A kept mailbox, made before its process's first message: vacant until one arrives.
    fn kept(id: &ProcessId) -> Arc<Slot> {
        Slot::resting(id, true)
    }

    /// A mailbox holding nothing yet, vacant until a message arrives.
    fn resting(id: &ProcessId, kept: bool) -> Arc<Slot> {
        let mut proc = Proc::new();
        proc.kept = kept;
        Arc::new(Slot { proc: orbital_core_base::sync::Mutex::new(proc), vacant: std::sync::atomic::AtomicBool::new(true), session: id.viewer_id().map(Box::from) })
    }

    /// Whether this is a kept mailbox holding nothing. Exact under `proc`'s lock; without it, a walk's reason to pass by.
    pub(super) fn vacant(&self) -> bool {
        self.vacant.load(std::sync::atomic::Ordering::Acquire)
    }

    fn set_vacant(&self, vacant: bool) {
        self.vacant.store(vacant, std::sync::atomic::Ordering::Release);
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

    /// Whether the process holds mail, runs a message, or has a turn parked, asking or starting: work of its own.
    pub(super) fn busy(&self) -> bool {
        self.working() || self.call_open()
    }

    fn working(&self) -> bool {
        !self.queue.is_empty() || !self.opener_mail.is_empty() || self.queued || self.held != 0 || self.asking != 0 || self.starting != 0 || !self.instances.is_empty() || self.waits_parked()
    }

    fn call_open(&self) -> bool {
        self.frame.as_ref().is_some_and(|call| call.open())
    }

    fn holds_nothing_more(&self) -> bool {
        !self.created && self.monitors.is_empty() && self.parked.is_empty() && self.host_parks.is_empty() && self.driver.as_ref().is_none_or(|driver| driver.is_empty())
    }

    /// Whether the mailbox is kept by its open store call alone.
    pub(super) fn kept_by_call_only(&self) -> bool {
        self.call_open() && !self.working() && self.holds_nothing_more()
    }

    /// Whether a turn of this process waits parked. A turn whose session ended is not work of the process any
    /// more.
    pub(super) fn waits_parked(&self) -> bool {
        self.parked.iter().any(|parked| !parked.turn.abandoned)
    }

    /// What this process's parked turns of `work` wait on.
    pub(super) fn waited_by_turns_of<'a>(&'a self, work: &'a Work) -> impl Iterator<Item = Work> + 'a {
        self.parked.iter().filter(|parked| parked.turn.origin.part_of(work)).flat_map(|parked| OwnerPool::waited(&parked.turn.continuation))
    }

    fn idle(&self) -> bool {
        !self.busy() && self.holds_nothing_more()
    }
}

impl Procs {
    pub(super) fn slot(&self, id: &ProcessId) -> Option<Arc<Slot>> {
        self.map.read().get(id).cloned()
    }

    /// Whether an event of session `id` sent now stays behind one sent before it.
    pub(super) fn keeps_order(&self, id: &ProcessId) -> bool {
        self.slot(id).is_some_and(|slot| slot.proc.lock().keeps_order())
    }

    /// The mark of a dispatch sent to session `id`'s own mailbox, whose followers stay behind it.
    pub(super) fn in_turn(&self, id: &ProcessId) -> KeepsOrder {
        let mut mark = None;
        self.marked(id, |proc| mark = Some(Arc::clone(proc.in_turn.get_or_insert_with(Default::default))));
        KeepsOrder::InTurn { _mark: mark.unwrap_or_default() }
    }

    /// `note` on session `id`'s mailbox, made at rest when it has none, and that mailbox: a fact about other work leaves it
    /// as much at rest as it was.
    fn marked(&self, id: &ProcessId, mut note: impl FnMut(&mut Proc)) -> Arc<Slot> {
        loop {
            let slot = match self.slot(id) {
                Some(slot) => slot,
                None => Arc::clone(self.map.write().entry(id.clone()).or_insert_with(|| Slot::resting(id, false))),
            };
            let mut proc = slot.proc.lock();
            if !proc.dead {
                note(&mut proc);
                drop(proc);
                return slot;
            }
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// Whether a trait of session `id` has work queued, running or parked, though the session's own mailbox is at rest.
    pub(super) fn traits_at_work(&self, id: &ProcessId) -> bool {
        self.slot(id).is_some_and(|slot| slot.proc.lock().traits_at_work())
    }

    /// Whether `id` has a mailbox that holds or runs something, or is not a kept one.
    #[cfg(test)]
    pub(super) fn has(&self, id: &ProcessId) -> bool {
        self.map.read().get(id).is_some_and(|slot| !slot.vacant())
    }

    /// Whether `id`'s mailbox is in the table, vacant or not.
    #[cfg(test)]
    pub(super) fn placed(&self, id: &ProcessId) -> bool {
        self.map.read().contains_key(id)
    }

    /// Run `f` on `id`'s process under its own lock; `None` when it has none, or a kept one holding nothing.
    pub(super) fn with<R>(&self, id: &ProcessId, f: impl FnOnce(&mut Proc) -> R) -> Option<R> {
        let slot = self.slot(id)?;
        let mut proc = slot.proc.lock();
        if proc.dead || slot.vacant() {
            return None;
        }
        Some(f(&mut proc))
    }

    /// Run `f` on `id`'s process, made first when it has none; a kept one holding nothing is filled, not made.
    pub(super) fn with_or_new<R>(&self, id: &ProcessId, f: impl FnOnce(&mut Proc) -> R) -> R {
        let mut f = Some(f);
        loop {
            let found = self.slot(id);
            let slot = match found {
                Some(slot) => slot,
                None => Arc::clone(self.map.write().entry(id.clone()).or_insert_with(|| Slot::new(id))),
            };
            let mut proc = slot.proc.lock();
            if !proc.dead {
                slot.set_vacant(false);
                return (f.take().expect("run once"))(&mut proc);
            }
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// How many times an empty mailbox got mail. A sender counts it before its own turn ends, so whoever reads that turn as
    /// ended reads the count too.
    pub(super) fn times_mailed(&self) -> u64 {
        self.next_seq.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Every process that holds or runs something, found under the read lock and then locked one at a time.
    pub(super) fn each(&self, mut f: impl FnMut(&ProcessId, &mut Proc)) {
        let slots: Vec<(ProcessId, Arc<Slot>)> = self.map.read().iter().filter(|(_, slot)| !slot.vacant()).map(|(id, slot)| (id.clone(), Arc::clone(slot))).collect();
        for (id, slot) in slots {
            let mut proc = slot.proc.lock();
            if !proc.dead && !slot.vacant() {
                f(&id, &mut proc);
            }
        }
    }

    /// `id` may hold nothing and run nothing now: a kept mailbox is emptied and stays in the table, any other is
    /// forgotten. For a session's mailbox that rests, answers whether that session's end is wanted: the caller, off
    /// every lock, then looks whether the session is quiet ([`OwnerPool::rest`]). `None` for any other process and for
    /// a mailbox that does not rest.
    #[must_use = "a session whose mailbox came to rest is looked at by the caller"]
    pub(super) fn retire(&self, id: &ProcessId) -> Option<bool> {
        // The program's process lives as long as the program: its idle mailbox is kept, not re-made per dispatch.
        if matches!(id, ProcessId::Program) {
            return None;
        }
        let slot = self.slot(id)?;
        let mut proc = slot.proc.lock();
        // A vacant mailbox is looked at again only when it is one to forget: ended, and owed nothing any more.
        if proc.dead || (slot.vacant() && (proc.kept || proc.owed > 0 || proc.keeps_order())) || proc.busy() {
            return None;
        }
        // Read after the mailbox was seen to rest, under its lock: a stream that drops from here on finds it resting.
        let rested = slot.session.as_ref().filter(|_| !proc.looked).map(|_| proc.end_wanted);
        if !proc.idle() {
            return rested;
        }
        if proc.kept || proc.owed > 0 || proc.keeps_order() {
            proc.empty();
            slot.set_vacant(true);
            return rested;
        }
        proc.dead = true;
        drop(proc);
        self.forget(id, &slot);
        rested
    }

    /// `id`'s process lives from now until [`Self::release`]: its mailbox stays in the table between its messages.
    /// `end_wanted`: for a session, whether every stream of it has already dropped.
    pub(super) fn keep(&self, id: &ProcessId, end_wanted: bool) {
        loop {
            let found = self.slot(id);
            let slot = match found {
                Some(slot) => slot,
                None => Arc::clone(self.map.write().entry(id.clone()).or_insert_with(|| Slot::kept(id))),
            };
            let mut proc = slot.proc.lock();
            if !proc.dead {
                proc.kept = true;
                proc.end_wanted = end_wanted;
                return;
            }
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// Every stream of `session` has dropped (`wanted`), or one is open again. The caller then looks whether the session
    /// is quiet: a hold let go before this was set did not.
    pub(super) fn want_end(&self, session: &str, wanted: bool) {
        let slot = self.map.read().get(&super::process::ProcessRef::Session(session)).cloned();
        if let Some(slot) = slot {
            slot.proc.lock().end_wanted = wanted;
        }
    }

    /// `id`'s process ended: its mailbox is forgotten now if it holds and runs nothing, else when it next does.
    pub(super) fn release(&self, id: &ProcessId) {
        let Some(slot) = self.slot(id) else { return };
        let mut proc = slot.proc.lock();
        if proc.dead {
            return;
        }
        proc.kept = false;
        if !proc.idle() {
            return;
        }
        if proc.owed > 0 {
            // Holds nothing and runs nothing, but is owed work: [`OwnerPool::let_go`] takes it out with the last hold.
            proc.empty();
            slot.set_vacant(true);
        } else {
            proc.dead = true;
            drop(proc);
            self.forget(id, &slot);
        }
    }

    /// A hold on `session` for work owed to it outside its own mailbox. `None` for a session with no record in the table:
    /// no door made it, so nothing asks whether it is quiet.
    #[cfg(test)]
    pub(in crate::kernel) fn owed(&self, session: &str) -> Option<Owed> {
        self.owed_by(session, &ProcessId::Program)
    }

    /// [`Self::owes`]'s hold on `session` for work in the mailbox or a turn of `by`, another process.
    pub(in crate::kernel) fn owed_by(&self, session: &str, by: &ProcessId) -> Option<Owed> {
        let part = matches!(by, ProcessId::Part(own, _) if **own == *session);
        loop {
            let found = self.map.read().get(&super::process::ProcessRef::Session(session)).cloned();
            // A session no door set up still ends after its own traits: their first work makes its mailbox.
            let slot = match found {
                Some(slot) => slot,
                None if part => {
                    let id = ProcessId::viewer(session);
                    Arc::clone(self.map.write().entry(id.clone()).or_insert_with(|| Slot::resting(&id, false)))
                }
                None => return None,
            };
            let mut proc = slot.proc.lock();
            if !proc.dead {
                proc.owed += 1;
                proc.parts += usize::from(part);
                drop(proc);
                return Some(Owed { slot, part });
            }
            drop(proc);
            self.forget(&ProcessId::viewer(session), &slot);
        }
    }

    /// Whether work is owed to `session`: its own process holds mail, runs a message or has a turn parked, or an
    /// [`Owed`] hold lives. Both are read under the session's own mailbox lock: nothing enters or leaves that mailbox
    /// meanwhile, and whoever takes a new hold for the session is itself counted here (it runs a message of this
    /// mailbox, or holds a hold) or is a request the session-lives lock orders against the end. So a session read as
    /// owed nothing stays so until a door admits a request to it.
    pub(super) fn owes(&self, session: &str) -> bool {
        let Some(slot) = self.map.read().get(&super::process::ProcessRef::Session(session)).cloned() else { return false };
        let proc = slot.proc.lock();
        !proc.dead && (proc.owed > 0 || (!slot.vacant() && proc.busy()))
    }

    /// [`Self::owes`] read by the session's own quiet check, the message now running: everything but itself. Work of the
    /// mailbox's own found here has the mailbox looked at again when it next rests.
    pub(super) fn owes_beside_check(&self, session: &str) -> bool {
        let Some(slot) = self.map.read().get(&super::process::ProcessRef::Session(session)).cloned() else { return false };
        let mut proc = slot.proc.lock();
        let own = !proc.queue.is_empty() || !proc.opener_mail.is_empty() || proc.held != 0 || proc.asking != 0 || proc.starting != 0 || !proc.instances.is_empty() || proc.waits_parked();
        if own {
            proc.looked = false;
        }
        own || proc.owed > 0
    }

    /// Mark a quiet check as sent to `session`'s mailbox. `None`: it has none. `Some(false)`: one already waits there.
    pub(super) fn ask_quiet(&self, session: &str) -> Option<bool> {
        let slot = self.map.read().get(&super::process::ProcessRef::Session(session)).cloned()?;
        let mut proc = slot.proc.lock();
        (!proc.dead).then(|| !std::mem::replace(&mut proc.quiet_asked, true))
    }

    /// Whether a quiet check of `session` waits to run.
    pub(super) fn quiet_asked(&self, session: &str) -> bool {
        let Some(slot) = self.map.read().get(&super::process::ProcessRef::Session(session)).cloned() else { return false };
        let asked = slot.proc.lock().quiet_asked;
        asked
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
}

/// An instance a called unit parked on its process holds, and the store call it waits on.
pub(super) struct HeldInstance {
    pub(super) trait_name: String,
    pub(super) row: String,
    pub(super) waits_on: Option<crate::kernel::store_park::StoreCall>,
}

impl OwnerPool {
    /// What a message of `process` is part of by being its own.
    pub(super) fn process_origin(&self, process: &ProcessId) -> Origin {
        match process {
            ProcessId::Program => self.program_work.clone(),
            ProcessId::StoreCall(frame) => Origin::root().also(Work::Frame(Arc::clone(frame))),
            ProcessId::Session(_) | ProcessId::Part(..) | ProcessId::Row(..) | ProcessId::Driver(_) => Origin::root(),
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
            ProcessId::Part(session, owner) => {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                session.hash(&mut hasher);
                owner.hash(&mut hasher);
                Some((hasher.finish() % self.sessions as u64) as usize)
            }
            ProcessId::StoreCall(frame) => Some(self.store_call_scheduler(frame)),
            ProcessId::Driver(name) => Some(self.store_call_scheduler(name)),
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

    /// The process of `session` that owns `trait_name`'s instance `row`: the trait's own, else the session's, which calls the
    /// owner ([`RuntimeKernel::viewer_process`]).
    pub(super) fn owner_in(&self, session: &str, trait_name: &str, row: &str) -> ProcessId {
        self.kernel().map_or_else(|| ProcessId::viewer(session), |kernel| kernel.viewer_process(Some((trait_name, row)), session))
    }

    /// The process `message`, sent to the kernel `to`, is mail for.
    pub(super) fn process_of(&self, to: Option<usize>, message: &OwnerMessage) -> ProcessId {
        let row = |trait_name: &str, row: &str| self.row_id(trait_name, row);
        if let OwnerMessage::Pass(pass) = message {
            return ProcessId::store_call(pass.key());
        }
        if let OwnerMessage::Driver(_) | OwnerMessage::CallEnded = message {
            unreachable!("mail to or from a store driver names its process");
        }
        let Some(index) = to else { return ProcessId::Program };
        let on_session = index < self.sessions;
        match message {
            OwnerMessage::Pass(_) | OwnerMessage::Driver(_) | OwnerMessage::CallEnded => ProcessId::Program,
            OwnerMessage::EndSession { session, .. } => ProcessId::viewer(session),
            OwnerMessage::Tick { trait_name, rows, context, .. } => match context.session() {
                Some(session) => self.owner_in(session, trait_name, rows.first().map_or(crate::process_result::RUNTIME_SINGLETON, |(_, row)| row.as_str())),
                None => row(trait_name, rows.first().map_or("", |(_, row)| row.as_str())),
            },
            OwnerMessage::Deliver(sent) => match (sent.context.session_held(), on_session) {
                (Some(session), true) => self.owner_in(session, sent.trait_name(), sent.row()),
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
        if let Some(asker) = dispatch.for_ask.as_ref().and_then(|ask| self.asker_origin(ask)) {
            dispatch.join_waited(&asker);
        }
        let (reply, mut waiting) = self.viewer_dispatches_reply_to();
        waiting.resend = Some(to.clone());
        waiting.for_ask = dispatch.for_ask.clone();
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
        }
    }

    /// Take a viewer's dispatch whose waiter was refused back out of every mailbox: its poster has its refusal, so it never
    /// runs (EXEC-CONC-2).
    pub(crate) fn withdraw(&self, reply: &super::viewer_dispatch::ViewerReply) {
        let mut taken = Vec::new();
        let mut left: Vec<ProcessId> = Vec::new();
        self.procs.each(|id, proc| {
            let before = taken.len();
            proc.retract(reply, &mut taken);
            if taken.len() > before {
                left.push(id.clone());
            }
        });
        // Off every lock: the dispatch is over for the session it named and for the mailbox it left.
        for Queued { message, owed, .. } in taken {
            drop(message);
            self.let_go(owed);
        }
        for id in &left {
            self.rest(id);
        }
    }

    /// Let a hold go: the work it stood for has ended, or waits where it is counted again. Called off every lock. The
    /// last hold of a session whose end is wanted looks whether that session is quiet now (EXEC-DIST-9), so no ended
    /// work leaves a dropped session waiting for an unrelated pass.
    pub(in crate::kernel) fn let_go(&self, owed: Option<Owed>) {
        let Some(owed) = owed else { return };
        let slot = Arc::clone(&owed.slot);
        let part = owed.part;
        drop(owed);
        let (last, wanted, kept, ends) = {
            let proc = slot.proc.lock();
            (proc.owed == 0, proc.end_wanted, proc.kept, part && proc.parts == 0 && proc.end_waits().is_some())
        };
        let Some(session) = slot.session.as_deref() else { return };
        if ends {
            if let Some(kernel) = self.kernel() {
                kernel.owner_pool().wake_process(&ProcessId::viewer(session));
            }
        }
        if !last {
            return;
        }
        if wanted {
            if let Some(kernel) = self.kernel() {
                kernel.session_lives.owed_work_ended(session);
            }
        }
        if !kept {
            // Work of the session that began before its end and ran past it may have written its record anew.
            if let (Some(kernel), Ok(key)) = (self.kernel().filter(|kernel| kernel.session_lives.end_is_over(session)), orbital_core_base::session_key::SessionKey::viewer(session)) {
                kernel.records.drop_ended(&key, || kernel.sessions.ended_sessions.read().contains_key(session));
            }
            // Its session ended while it was owed work: nothing else looks at it again.
            let _ = self.procs.retire(&ProcessId::viewer(session));
        }
    }

    /// `id` may hold and run nothing now ([`Procs::retire`]). A session whose mailbox came to rest is looked at: one
    /// whose end is wanted ends now if it is owed nothing else (EXEC-DIST-9); one past its unconnected expiry that was
    /// kept by its own work has the clock look again (G-ORBITAL-CORE-366). Called off every lock, wherever a process
    /// stops holding or running something: the run loop's end, a hold, an ask or a start given back, mail taken out.
    pub(in crate::kernel) fn rest(&self, id: &ProcessId) {
        let Some(wanted) = self.procs.retire(id) else { return };
        let (Some(session), Some(kernel)) = (id.viewer_id(), self.kernel()) else { return };
        if wanted {
            kernel.session_lives.owed_work_ended(session);
        } else if kernel.session_lives.expired_unfreed(session) {
            kernel.wake_moved();
        }
    }

    /// Put `message` in the mailbox of process `id`; `false` when the mailbox turned it away ([`Self::turn_away`]).
    pub(crate) fn mail(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) -> bool {
        self.mail_as(id, message, Deposit::Bounded).is_ok()
    }

    /// [`Self::mail`], saying why a refused message was refused.
    pub(crate) fn mail_or_reason(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) -> Result<(), crate::kernel::hop::HopReason> {
        self.mail_as(id, message, Deposit::Bounded).map_err(|why| match why {
            Turned::Full => crate::kernel::hop::HopReason::MailboxFull,
        })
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
    /// message back when the full mailbox refuses it. Whether it closes a wait cycle is the receiver's to judge
    /// (EXEC-CONC-14).
    pub(super) fn deposit(self: &Arc<Self>, id: &ProcessId, message: OwnerMessage, how: Deposit) -> Result<bool, Box<(OwnerMessage, Turned)>> {
        self.deposit_owed(id, message, how, None)
    }

    /// [`Self::deposit`] of work that already holds its session (`held`: a parked turn's rest, an answered ask's): the
    /// hold moves into the mailbox with the message instead of a new one being taken beside it, so no moment has the
    /// work uncounted and none has its last hold dropped where nobody looks.
    pub(super) fn deposit_owed(self: &Arc<Self>, id: &ProcessId, message: OwnerMessage, how: Deposit, held: Option<Owed>) -> Result<bool, Box<(OwnerMessage, Turned)>> {
        // What the message keeps in this mailbox: nothing in its session's own, whose mail is read off it
        // ([`Procs::owes`]); the hold handed on when that is for the same session; else one of its own.
        let called = match (id, &message) {
            (ProcessId::Part(session, _), OwnerMessage::Call(..)) => Some(session),
            _ => None,
        };
        let named = message.requesting_session().or(called).filter(|session| id.viewer_id() != Some(session.as_ref()));
        let (owed, spare) = match (held, named) {
            (Some(held), Some(session)) if held.is_for(session) => (Some(held), None),
            (held, Some(session)) => (self.procs.owed_by(session, id), held),
            (held, None) => (None, held),
        };
        let mut owed = owed;
        let put = self.deposit_holding(id, message, how, &mut owed);
        // Off every lock. A hold the mailbox did not take stood for a message turned away; the spare one stood for work
        // that now waits in the mailbox it was put in.
        self.let_go(owed);
        self.let_go(spare);
        let (start, blocked, held_back) = put?;
        // Off every lock: the delivery's settle check looks again.
        if let Some(lineage) = held_back {
            lineage.notify();
        }
        // A process blocked in its turn on its host's answer takes no next message to judge its mailbox at, and what was
        // put there may be what that answer waits for (EXEC-CONC-14).
        if blocked && !start {
            self.refuse_all(self.judge(id));
        }
        Ok(start)
    }

    fn deposit_holding(self: &Arc<Self>, id: &ProcessId, mut message: OwnerMessage, how: Deposit, owed: &mut Option<Owed>) -> Result<(bool, bool, Option<Arc<crate::kernel::mount_barrier::MountLineage>>), Box<(OwnerMessage, Turned)>> {
        self.procs.with_or_new(id, |proc| {
            if matches!(how, Deposit::Bounded) && proc.queue.len() >= MAILBOX_BOUND {
                Err(Box::new((message, Turned::Full)))
            } else {
                let blocked = !proc.answering.is_empty();
                if let OwnerMessage::Pass(pass) = &message {
                    proc.frame = Some(pass.frame.hosted(self, id));
                }
                let held_back = self.hold_back(id, proc, &mut message);
                Ok((self.put_in(proc, message, how, owed.take()), blocked, held_back))
            }
        })
    }

    /// [`Self::deposit`] under `proc`'s lock, past the bound's check; answers whether the mailbox needs starting.
    pub(super) fn put_in(&self, proc: &mut Proc, message: OwnerMessage, how: Deposit, owed: Option<Owed>) -> bool {
        if proc.queue.is_empty() {
            proc.seq = self.procs.next_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if matches!(message, OwnerMessage::Pass(_)) {
            proc.pass_sent_ns = Some(super::scheduler::clock_ns());
        }
        let put_ns = if self.trace.hops_on() { super::hop::now_ns() } else { 0 };
        proc.put(message, how, owed, put_ns);
        !std::mem::replace(&mut proc.queued, true)
    }

    /// The judgements waiting in `id`'s mailbox, taken out for the turn of `id` that is about to step.
    pub(crate) fn take_judgements(&self, id: &ProcessId) -> Vec<HostWork> {
        let taken: Vec<Queued> = self
            .procs
            .with(id, |proc| {
                let mut taken = Vec::new();
                loop {
                    let at = proc.messages().position(OwnerMessage::judges);
                    let Some(at) = at else { break };
                    taken.extend(proc.take(at));
                }
                taken
            })
            .unwrap_or_default();
        let mut works = Vec::new();
        for Queued { message, owed, .. } in taken {
            self.let_go(owed);
            if let OwnerMessage::HostRun { work, .. } = message {
                works.push(work);
            }
        }
        works
    }

    /// Take the first event delivery out of `id`'s mailbox: its event and payload. An event named in `except` is skipped and stays. Calls, resumes and the rest stay.
    pub(crate) fn take_event(&self, id: &ProcessId, except: &[String]) -> Option<(String, Value)> {
        let opener = self.held_for_opener.load(std::sync::atomic::Ordering::Acquire);
        let delivery = |message: &OwnerMessage| matches!(message, OwnerMessage::Deliver(sent) if !except.contains(&sent.item.event) && sent.item.mapping_failed.is_none());
        let Queued { message: taken, owed, .. } = self.procs.with(id, |proc| {
            if opener {
                let at = proc.opener_mail.iter().position(delivery)?;
                proc.opener_mail.remove(at).map(|message| Queued { message, owed: None, put_ns: 0 })
            } else {
                let at = proc.messages().position(delivery)?;
                proc.take(at)
            }
        })??;
        // Taken by its reader instead of run: the work it stood for is over, for the session it named and for the
        // session whose own mailbox it left.
        self.let_go(owed);
        self.rest(id);
        match taken {
            OwnerMessage::Deliver(sent) => Some((sent.item.event, (*sent.item.payload).clone())),
            _ => None,
        }
    }

    /// [`Self::mail`] past the bound: an end is never refused.
    pub(in crate::kernel) fn send_past_bound(self: &Arc<Self>, to: Option<usize>, message: OwnerMessage) {
        let id = self.process_of(to, &message);
        if let Ok(true) = self.deposit(&id, message, Deposit::PastBound) {
            self.start(id);
        }
    }

    /// A delivery its instance had postponed and now takes, ahead of all the mail that came after it.
    pub(in crate::kernel) fn send_released(self: &Arc<Self>, id: ProcessId, message: OwnerMessage) {
        if let Ok(true) = self.deposit(&id, message, Deposit::Next) {
            self.start(id);
        }
    }

    /// Put `turn` ahead of `who`'s ordinary mail, past its bound, as `how` says: it is not new mail.
    /// `held`: the hold the turn kept on its session while it was parked or asking; it moves into the mailbox with it.
    pub(super) fn send_front(self: &Arc<Self>, who: ProcessId, turn: Box<YieldedTurn>, for_ask: Option<super::process_drive::AskId>, how: Deposit, held: Option<Owed>) {
        let resumes = turn.resume.is_some();
        let start = self.deposit_owed(&who, OwnerMessage::Continue(turn, for_ask), how, held).unwrap_or(false);
        match (start, resumes) {
            (true, true) => self.start_next(who),
            (true, false) => self.start(who),
            _ => {}
        }
    }
}
