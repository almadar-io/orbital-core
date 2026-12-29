//! A mailbox turn: wake, pick and run.

use super::*;

/// Run one mailbox message (owner 2026-11-30 night, R3) or one dispatch in place (owner 2026-12-01), a panic in it caught
/// and answered with its cause.
pub(crate) fn contained<R>(work: impl FnOnce() -> R) -> Result<R, String> {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|cause| {
            cause
                .downcast_ref::<&str>()
                .map(|text| (*text).to_string())
                .or_else(|| cause.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a panic with no message".to_string())
        })
    }
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    {
        Ok(work())
    }
}

pub(super) fn owner_label(owner: Option<usize>) -> String {
    owner.map_or_else(|| "program".to_string(), |index| format!("scheduler-{index}"))
}

/// The owner's mailbox message a turn runs: which pool's, on which kernel, of what kind, and for which process; and the
/// dispatch a panic unwound through while it ran, for its containment to report.
pub(crate) struct MailboxTurn {
    pub(crate) pool: u64,
    pub(crate) to: Option<usize>,
    pub(crate) kind: MessageKind,
    pub(crate) process: ProcessId,
    /// The message's [`OwnerMessage::for_ask`]: what it parks or yields carries it on.
    pub(super) for_ask: Option<super::process_drive::AskId>,
    /// The works this message is part of, read only through [`crate::kernel::Turn::origin`].
    pub(super) origin: Origin,
    crashed: std::sync::atomic::AtomicU64,
}

impl MailboxTurn {
    pub(crate) fn new(pool: u64, to: Option<usize>, kind: MessageKind, process: ProcessId) -> Arc<Self> {
        Arc::new(MailboxTurn { pool, to, kind, process, for_ask: None, origin: Origin::root(), crashed: std::sync::atomic::AtomicU64::new(0) })
    }

    pub(crate) fn note_crash(&self, dispatch: u64) {
        self.crashed.store(dispatch.saturating_add(1), std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn take_crash(&self) -> Option<u64> {
        self.crashed.swap(0, std::sync::atomic::Ordering::Relaxed).checked_sub(1)
    }
}

/// Why a message ends without running ([`OwnerPool::end_unrun`]).
#[derive(Clone, Copy)]
pub(super) enum Unrun {
    Refused,
    SessionEnded,
}

/// A process's mailbox as a scheduler thread runs it: one message per turn.
struct ProcRun {
    pool: std::sync::Weak<OwnerPool>,
    pool_id: u64,
    id: ProcessId,
    place: Option<usize>,
    rank: Arc<std::sync::atomic::AtomicU8>,
}

impl Runnable for ProcRun {
    fn turn(&self) -> TurnEnd {
        let Some(pool) = self.pool.upgrade() else { return TurnEnd::Empty };
        let end = pool.drain_turn(&self.id,super::scheduler::MESSAGES_PER_TURN);
        if let Some(program) = pool.program.upgrade() {
            program.ring_host();
        }
        if pool.threads() {
            pool.host.tell_until_taken();
        }
        end
    }

    fn label(&self) -> String {
        owner_label(self.place)
    }

    fn abandoned(&self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.procs.with(&self.id, |proc| proc.queued = false);
            // A pool no scheduler serves any more can start nothing: waking it would only abandon the same mailbox again.
            if pool.threads() || pool.with_here_queue(|_| ()).is_some() {
                pool.wake();
            }
        }
    }

    fn rank(&self) -> u8 {
        self.rank.load(std::sync::atomic::Ordering::Acquire)
    }

    fn process(&self) -> String {
        self.id.spelled()
    }

    fn pool(&self) -> u64 {
        self.pool_id
    }
}

/// The finished message records a pool keeps: one per place a turn can run at once is enough to allocate none.
const SPARE_MAILBOX_TURNS: usize = 8;

impl OwnerPool {
    /// The one place a message that will not run ends (EXEC-CONC-11), whatever its kind: whoever waits on it hears why and
    /// what it held is let go. `Refused`: `to`'s full mailbox refused it; a call is answered with the refusal, a viewer's
    /// dispatch with a refused call, a sent delivery or tick counted (`sendsRefused`, its sender hears it from
    /// [`Self::mail`]'s answer), and any message of a store call, or a completion, fails its ask's call as a pass that
    /// failed does. `SessionEnded`: the session it steps ended before it began; the rest of a dispatch that was parked is
    /// abandoned, and every other kind is dropped, its waiter answered
    /// `Down::Ended` by what it carries.
    pub(super) fn end_unrun(&self, kernel: Option<&RuntimeKernel>, id: &ProcessId, message: OwnerMessage, why: Unrun) {
        match why {
            Unrun::Refused => tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %id.spelled(), message = %message.point_in(id), bound = MAILBOX_BOUND, "an owner's mailbox is full: the message is refused"),
            Unrun::SessionEnded => tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, message = %message.point_in(id), "owner message: a message of an ended session dropped unrun"),
        }
        let reason = match why {
            Unrun::Refused => super::hop::HopReason::MailboxFull,
            Unrun::SessionEnded => super::hop::HopReason::SessionEndAsked,
        };
        self.unrun_hop(id, &message, reason);
        match (why, id, message) {
            (Unrun::Refused, _, OwnerMessage::Pass(pass)) => self.refuse_pass(&pass, refused_text()),
            (Unrun::Refused, _, OwnerMessage::Driver(mail)) => mail.refuse(refused_text()),
            (Unrun::Refused, _, OwnerMessage::Call(_, call)) => call.end(super::call::Down::Refused(refused_text())),
            (Unrun::Refused, _, OwnerMessage::Dispatch(message)) => message.reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Refused(refused_text())))),
            (Unrun::Refused, _, OwnerMessage::Deliver(_) | OwnerMessage::Tick { .. }) => {
                self.sends_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            (Unrun::Refused, _, OwnerMessage::Completion(completion)) => self.refuse_call_of(&completion.key, refused_text()),
            (Unrun::SessionEnded, _, OwnerMessage::Dispatch(message)) => {
                let session = message.viewer.clone();
                message.reply.send(Err(crate::resumable::DispatchError::Kernel(super::KernelError::SessionEnded { session })))
            }
            (Unrun::SessionEnded, _, OwnerMessage::Continue(turn, _)) => match kernel {
                Some(kernel) => kernel.program_turn().end_abandoned(*turn),
                None => drop(turn),
            },
            (_, _, message) => drop(message),
        }
    }

    /// The hop of a message that ends without running; nothing while hops are off.
    pub(super) fn unrun_hop(&self, id: &ProcessId, message: &OwnerMessage, reason: super::hop::HopReason) {
        if !self.trace.hops_on() {
            return;
        }
        let Some(kernel) = self.kernel() else { return };
        let outcome = match reason {
            super::hop::HopReason::SessionEndAsked => super::hop::HopOutcome::Dropped,
            _ => super::hop::HopOutcome::Refused,
        };
        let program = kernel.program();
        let facts = super::hop::HopFacts { name: Some(message.kind_name()), outcome, reason: Some(reason), declared_by: message.chosen_by(&program, id), ..Default::default() };
        kernel.hop_of(super::hop::HopKind::Mailbox, message.op(), super::hop::HopProcess::of(id), facts);
    }

    /// Start a drain of every idle mailbox that holds messages, in the order their mail arrived: a scheduler let a queued
    /// mailbox go unrun ([`ProcRun::abandoned`]). No message's path calls this; a release wakes its own waiters
    /// ([`Self::wake_after_turn`]).
    fn wake(self: &Arc<Self>) {
        let mut woken = Vec::new();
        self.procs.each(|id, proc| {
            proc.wakes += 1;
            if proc.wakeable() {
                proc.queued = true;
                woken.push((proc.seq, id.clone()));
            }
        });
        self.start_woken(woken);
    }

    /// Start the drain of each mailbox of `woken`, just marked queued, in the order their mail arrived; answers how many.
    fn start_woken(self: &Arc<Self>, mut woken: Vec<(u64, ProcessId)>) -> u64 {
        woken.sort_by_key(|(seq, ..)| *seq);
        let count = woken.len() as u64;
        for (_, id) in woken {
            self.start(id);
        }
        count
    }

    /// Start a drain of each mailbox of `ids` that is idle and holds messages, in the order their mail arrived; answers
    /// how many. No other mailbox is looked at; one named twice is started once.
    pub(crate) fn wake_each<'a>(self: &Arc<Self>, ids: impl IntoIterator<Item = &'a ProcessId>) -> u64 {
        let mut ids = ids.into_iter();
        let Some(first) = ids.next() else { return 0 };
        let Some(second) = ids.next() else { return u64::from(self.wake_process(first)) };
        let mut woken = Vec::new();
        for id in [first, second].into_iter().chain(ids) {
            let marked = self.procs.with(id, |proc| {
                proc.wakes += 1;
                proc.wakeable().then(|| {
                    proc.queued = true;
                    proc.seq
                })
            });
            if let Some(seq) = marked.flatten() {
                woken.push((seq, id.clone()));
            }
        }
        self.start_woken(woken)
    }

    /// Work a host's idle test counts ([`Self::busy`]) has ended: its bell rings, whether or not a turn is left to ring it.
    pub(super) fn ring_host(&self) {
        if let Some(program) = self.program.upgrade() {
            program.ring_host();
        }
    }

    /// Start a drain of `id`'s mailbox when it is idle and holds messages.
    pub(crate) fn wake_process(self: &Arc<Self>, id: &ProcessId) -> bool {
        let start = self.procs.with(id, |proc| {
            proc.wakes += 1;
            proc.wakeable().then(|| proc.queued = true)
        }).flatten();
        if start.is_some() {
            self.start(id.clone());
        }
        start.is_some()
    }

    /// A process's turn came back: wake its own mailbox, whose messages waited on it, and each mailbox in `released`, whose
    /// completion waited for this process to stop holding (the list its last hold gave back). No other mailbox is looked at.
    pub(super) fn wake_after_turn(self: &Arc<Self>, id: &ProcessId, released: Vec<ProcessId>) {
        let woken = self.wake_each(std::iter::once(id).chain(&released));
        self.parks.session_turn_wakes.fetch_add(woken, std::sync::atomic::Ordering::Relaxed);
    }

    /// Put `id`'s mailbox, just marked running, on a scheduler's run queue.
    pub(super) fn start(self: &Arc<Self>, id: ProcessId) {
        let to = self.place_of(&id);
        let run = self.proc_run(id);
        self.enqueue(run, to.map_or(0, |index| index + 1));
    }

    /// `id`'s mailbox as a runnable, ranked by the mailbox's own rank cell.
    pub(super) fn proc_run(self: &Arc<Self>, id: ProcessId) -> super::scheduler::Ready {
        let to = self.place_of(&id);
        let rank = self.procs.with(&id, |proc| Arc::clone(&proc.rank)).unwrap_or_else(|| Arc::new(std::sync::atomic::AtomicU8::new(RANK_LAST)));
        Arc::new(ProcRun { pool: Arc::downgrade(self), pool_id: self.id, id, place: to, rank })
    }

    /// [`Self::start`] for a mailbox a landed reply made ready: on a scheduler thread it runs there as soon as the turn
    /// that landed the reply ends (its run-next slot), on a controlled schedule's one-slot scheduler as on the shared one.
    /// Off the scheduler threads it is queued as any start is.
    pub(super) fn start_next(self: &Arc<Self>, id: ProcessId) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let to = self.place_of(&id);
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if self.threads() && super::scheduler::on_scheduler_thread() {
            self.on_driver(self.proc_run(id.clone()), |schedulers, run| match schedulers.run_next(run) {
                Ok(()) => ParkCounts::note(&self.parks.run_next),
                Err(run) => self.queue_on(schedulers, run, to.map_or(0, |index| index + 1)),
            });
            return;
        }
        self.start(id);
    }

    /// `then`, handed the scheduler that runs this pool's mailboxes and `run` as that scheduler takes it: the process's
    /// shared scheduler, or, under a controlled schedule that picks, that schedule's one-slot scheduler with the schedule
    /// as its picker. A pool whose program follows no schedule reads that from its own flag and counts no reference.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn on_driver<R>(&self, run: super::scheduler::Ready, then: impl FnOnce(&Arc<super::scheduler::Schedulers>, super::scheduler::Ready) -> R) -> R {
        let picking = if self.follows() { self.program.upgrade().and_then(|program| program.followed_schedule()).filter(|schedule| schedule.picks()) } else { None };
        match picking {
            Some(schedule) => then(schedule.scheduler(), schedule.picker(run)),
            None => then(super::scheduler::Schedulers::shared(), run),
        }
    }

    /// Put `run`, already as `schedulers` take it, on the run queue `home` names among this pool's.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn queue_on(&self, schedulers: &Arc<super::scheduler::Schedulers>, run: super::scheduler::Ready, home: usize) {
        let home = usize::try_from(self.id).unwrap_or_default().wrapping_mul(31).wrapping_add(home);
        if let Err(run) = schedulers.enqueue(run, home) {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, runnable = %run.label(), "no scheduler thread runs: a mailbox's messages run on the thread that sent them");
            self.offer_here(run);
        }
    }

    fn offer_here(&self, run: super::scheduler::Ready) {
        if self.with_here_queue(|queue| queue.offer(Arc::clone(&run))).is_none() {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, runnable = %run.label(), "no calling-thread queue serves this pool: its message is dropped");
            run.abandoned();
        }
    }

    /// Put `run` on the run queue `home` names among this pool's scheduler's. A pool no scheduler thread serves runs it on
    /// the calling thread, in the canonical order ([`super::scheduler::driven`]).
    fn enqueue(self: &Arc<Self>, run: super::scheduler::Ready, home: usize) {
        if !self.threads() {
            let _ = home;
            self.offer_here(run);
            return;
        }
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.on_driver(run, |schedulers, run| self.queue_on(schedulers, run, home));
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        {
            let _ = home;
            self.offer_here(run);
        }
    }

    /// Whether the recording this pool's program follows runs `id` next; a refusal is woken when the recording moves. A
    /// guest's pool follows none.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn replay_gate(&self, id: &ProcessId) -> Option<Box<dyn Fn() -> bool>> {
        if !self.follows() || self.guest_name.read().is_some() {
            return None;
        }
        let schedule = self.program.upgrade()?.followed_schedule()?;
        let (program, id, pool, name) = (self.program.clone(), id.clone(), self.id, id.spelled());
        schedule.unpark(pool, &name);
        Some(Box::new(move || {
            let (program, id) = (program.clone(), id.clone());
            schedule.admits(pool, &name, move || {
                if let Some(program) = program.upgrade() {
                    program.owner_pool().wake_process(&id);
                }
            })
        }))
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    fn replay_gate(&self, _id: &ProcessId) -> Option<Box<dyn Fn() -> bool>> {
        None
    }

    /// Lock `slot`'s process and find its first runnable message; `None` once it is dead. Whether a completion waits is
    /// the program's and the host's to say, asked with no process lock held (EXEC-CONC-15). The last answer is `false`
    /// when nothing can run by facts a wake has since overtaken: the mailbox is not to go idle on them.
    fn lock_runnable<'p>(self: &Arc<Self>, id: &ProcessId, slot: &'p Slot, runner: Option<&Arc<dyn OwnerRunner>>) -> Option<(orbital_core_base::sync::MutexGuard<'p, Proc>, Option<usize>, bool)> {
        let mut facts = CompletionFacts::default();
        let mut behind = super::admission::Behind::default();
        loop {
            let mut proc = slot.proc.lock();
            if proc.dead || slot.vacant() {
                return None;
            }
            // The receiver alone judges what its waits refuse (EXEC-CONC-14). A wait recorded further along while it
            // walks wakes this mailbox, so the walk is dated here.
            let mut refused = Vec::new();
            if let Some(from) = self.take_cycles(id, &mut proc, &behind, &mut refused) {
                facts.wakes.get_or_insert(proc.wakes);
                drop(proc);
                self.refuse_all(refused);
                behind = self.walk(from);
                continue;
            }
            if !refused.is_empty() {
                drop(proc);
                self.refuse_all(refused);
                continue;
            }
            let unread: Vec<(ProcessId, String)> = match runner {
                Some(_) => proc
                    .messages()
                    .filter_map(|message| match message {
                        OwnerMessage::Completion(completion) if facts.of(completion).is_none() => Some((completion.receiver.clone(), completion.key.clone())),
                        _ => None,
                    })
                    .collect(),
                None => Vec::new(),
            };
            if let (Some(runner), false) = (runner, unread.is_empty()) {
                facts.wakes.get_or_insert(proc.wakes);
                drop(proc);
                self.read_completion_facts(id, &mut facts, runner, unread);
                continue;
            }
            let replayed = self.replay_gate(id);
            let at = self.runnable_at(&proc, runner.is_some().then_some(&facts), replayed.as_deref());
            let current = at.is_some() || facts.wakes.is_none_or(|read| read == proc.wakes);
            return Some((proc, at, current));
        }
    }

    /// `reader` is the mailbox the completions wait in. A session read as holding lists `reader` under its own lock, in the
    /// same critical section as the read, and wakes it when its last hold goes; a key read as open is closed by the hold
    /// that opened it, which wakes the key's receiver ([`super::keyed_parks::KeyedHold`]).
    fn read_completion_facts(&self, reader: &ProcessId, facts: &mut CompletionFacts, runner: &Arc<dyn OwnerRunner>, unread: Vec<(ProcessId, String)>) {
        // A session's trait waits behind its own turns only; its session holding a mount holds up no other trait's answer.
        let session_waits = |session: &str| !matches!(reader, ProcessId::Part(..)) && self.procs.with(&ProcessId::viewer(session), |holder| holder.held_for(reader)).unwrap_or(false);
        let program = self.program.upgrade();
        for (receiver, key) in unread {
            let waits = program.as_ref().is_some_and(|program| program.keyed_open(&receiver, &key)) || runner.completion_waits(&key, &session_waits);
            facts.read.push((receiver, key, waits));
        }
    }

    /// Run up to `budget` of `id`'s messages, each the first that can run now ([`Self::runnable_at`]); answers whether one
    /// that can run is still waiting. A mailbox with none left is taken off the run queues until a send or a wake.
    pub(super) fn drain_turn(self: &Arc<Self>, id: &ProcessId, budget: usize) -> TurnEnd {
        let to = self.place_of(id);
        for _ in 0..budget.max(1) {
            let runner = self.runner();
            let (next, postponed) = {
                let Some(slot) = self.procs.slot(id) else { return TurnEnd::Empty };
                let Some((mut proc, at, current)) = self.lock_runnable(id, &slot, runner.as_ref()) else { return TurnEnd::Empty };
                if !current {
                    return TurnEnd::More;
                }
                let taken = match at.and_then(|at| proc.take(at)) {
                    Some(queued) => {
                        if let (OwnerMessage::Pass(_), Some(sent)) = (&queued.message, proc.pass_sent_ns.take()) {
                            self.parks.store_call_pass_queue.since(sent);
                        }
                        Some(queued)
                    }
                    None => {
                        proc.queued = false;
                        None
                    }
                };
                match taken {
                    Some(message) => (Some(message), false),
                    None => {
                        let postponed = !proc.queue.is_empty();
                        drop(proc);
                        self.rest(id);
                        (None, postponed)
                    }
                }
            };
            let Some(next) = next else {
                self.note_postponed(to, postponed);
                return TurnEnd::Empty;
            };
            self.run_taken(id, to, runner, next);
        }
        // A resume now at the front runs in this turn rather than behind the queue's other turns, at most
        // RUN_NEXT_STREAK of them, under a controlled schedule as under any scheduler.
        let mut resumed = 0;
        loop {
            let runner = self.runner();
            let (next, idle) = {
                let Some(slot) = self.procs.slot(id) else { return TurnEnd::Empty };
                let Some((mut proc, at, current)) = self.lock_runnable(id, &slot, runner.as_ref()) else { return TurnEnd::Empty };
                if !current {
                    return TurnEnd::More;
                }
                match at {
                    Some(at) if resumed < super::scheduler::RUN_NEXT_STREAK && YieldedTurn::resumes(&proc.queue[at].message) => (proc.take(at), None),
                    Some(_) => return TurnEnd::More,
                    None => {
                        proc.queued = false;
                        let postponed = !proc.queue.is_empty();
                        drop(proc);
                        self.rest(id);
                        (None, Some(postponed))
                    }
                }
            };
            if let Some(postponed) = idle {
                self.note_postponed(to, postponed);
                return TurnEnd::Empty;
            }
            let Some(next) = next else { return TurnEnd::More };
            resumed += 1;
            ParkCounts::note(&self.parks.run_in_turn);
            self.run_taken(id, to, runner, next);
        }
    }

    /// Run `next`, just taken from `to`'s mailbox.
    fn run_taken(self: &Arc<Self>, id: &ProcessId, to: Option<usize>, runner: Option<Arc<dyn OwnerRunner>>, next: Queued) {
        // The message's hold on the session it works for lasts until its run has ended.
        let Queued { message: mut next, owed: held, put_ns } = next;
        next.release_held_back();
        let (Some(kernel), Some(runner)) = (self.kernel(), runner) else { return };
        super::scheduler::note_message();
        // Taken once: a schedule followed while this message runs records neither its start nor its end.
        let tap = kernel.schedule_tap_at(to);
        let entry = next.recorded(id, tap.is_some() || self.record.is_on());
        let records = next.records();
        let budgeted = !matches!(next, OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. });
        let due = self.due_ticks.of(&next);
        // Who another process runs this message for: looked at again once it has run.
        let owed = match id {
            ProcessId::Session(_) => None,
            _ => next.requesting_session().cloned(),
        };
        let kind = match &next {
            OwnerMessage::Completion(_) => MessageKind::Completion,
            OwnerMessage::Continue(turn, _) if turn.completion => MessageKind::Completion,
            _ if due.as_ref().is_some_and(|firing| !firing.part) => MessageKind::DueTick,
            _ => MessageKind::Other,
        };
        let pass_call = match &next {
            OwnerMessage::Pass(pass) => Some(pass.call().clone()),
            _ => None,
        };
        let frame = next.runs_frame();
        let dispatches = !matches!(next, OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. } | OwnerMessage::Driver(_) | OwnerMessage::CallEnded);
        let began = (frame && matches!(next, OwnerMessage::Pass(_) | OwnerMessage::Continue(..))).then(super::scheduler::clock_ns);
        let turn_began = super::scheduler::clock_ns();
        let mailbox = self.tagged_mailbox_turn(to, kind, id.clone(), &next);
        let message_turn = kernel.mailbox_turn(Arc::clone(&mailbox));
        // A message that panics is dropped, a call's caller answered with the crash, and the mailbox goes on (R3).
        let ran = contained(|| {
            // The rest of a dispatch that was running when its session's end was asked ends whole (owner 2026-12-01); one
            // parked then was abandoned, and every message not yet begun is dropped.
            let dropped = match &next {
                OwnerMessage::Continue(turn, _) => turn.abandoned || next.session().is_some_and(|session| kernel.sessions.ended_sessions.read().contains_key(session)),
                // The end of a dispatch already run: its session's end drops it only once that end has happened.
                OwnerMessage::Answer { .. } => next.session().is_some_and(|session| kernel.sessions.ended_sessions.read().contains_key(session)),
                // What a dispatch already running calls or sends is part of it, and it ends whole.
                OwnerMessage::Call(..) => next.session().is_some_and(|session| kernel.session_is_over(session)),
                OwnerMessage::Deliver(sent) if matches!(id, ProcessId::Part(..)) && !sent.posted => next.session().is_some_and(|session| kernel.session_is_over(session)),
                _ => next.session().is_some_and(|session| kernel.session_ended(session)),
            };
            if dropped {
                self.end_unrun(Some(&kernel),id, next, Unrun::SessionEnded);
                return None;
            }
            // A message of no operation (the kernel's own housekeeping) is in no operation's chain.
            if let Some(op) = next.op().filter(|_| put_ns != 0) {
                let program = kernel.program();
                let facts = super::hop::HopFacts { name: Some(next.kind_name()), t_in_ns: Some(put_ns), t_out_ns: Some(super::hop::now_ns()), declared_by: next.chosen_by(&program, id), ..Default::default() };
                kernel.hop_of(super::hop::HopKind::Mailbox, Some(op), super::hop::HopProcess::of(id), facts);
            }
            // A quiet check ends nothing by itself: the end it decides on is sent, and recorded, as its own message.
            if !next.is_quiet_check() {
                #[cfg(feature = "std")]
                if tap.is_some() {
                    kernel.schedule_message_as(to, &entry);
                }
                self.record.note(to, &entry);
            }
            // A cascade a message starts or continues yields at a unit boundary once its turn's budget is spent (P5-1b), and
            // parks on a call it must wait for (P-058 L1-L5, P5-3, P5-4).
            let turn = budgeted.then(|| super::scheduler::TurnBudget::arm_parking(UNITS_PER_TURN));
            Self::run_message(&kernel, &message_turn, &runner, next, self);
            Some(turn.as_ref().map_or(0, super::scheduler::TurnBudget::spent))
        });
        if let Err(cause) = &ran {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %owner_label(to), message = %entry.point(), cause = %cause, "crashed: an owner's message panicked; it is dropped and the mailbox goes on");
            if dispatches {
                kernel.dispatch_crashed(cause, message_turn.take_crash());
            }
            // A pass that panicked inside its runner's turn was already failed when the turn's hold dropped.
            if let Some(call) = pass_call {
                kernel.fail_store_call(call.key(), super::call::Down::Crashed(format!("store driver pass for ask {} panicked: {cause}", call.key())));
            }
            let sent_again = due.as_ref().filter(|firing| !firing.part).map(|firing| Restarted::Tick(firing.tick.0.clone(), firing.tick.1.clone()));
            if let Some(what) = sent_again.filter(|what| self.due_ticks.crashed(what)) {
                self.give_up(&what, cause);
            }
        }
        if let Some(began) = began {
            self.parks.store_call_pass_run.since(began);
        }
        let (rest, parked) = message_turn.rest();
        drop(message_turn);
        self.spare_mailbox_turn(mailbox);
        #[cfg(feature = "std")]
        if let (Ok(Some(units)), Some(tap)) = (&ran, tap.filter(|_| records)) {
            tap.record(super::process::RecordedEntry { units: Some(*units), parked: Some(parked), ..entry }, self.guest_name.read().is_none());
        }
        #[cfg(not(feature = "std"))]
        let _ = (entry, parked, records);
        // A deadline tick's rows stay due while its firing is open or a full mailbox holds it back, and a session past its
        // expiry stays while its own work runs: the clock looks again once that ends (G-ORBITAL-CORE-366). It looks again
        // too once a step entered a state a tick runs in.
        let firing_ended = self.firing_moved(self.due_ticks.ended(due, rest));
        let room = self.due_ticks.release_held_back();
        // The end of this run is the event the session it was run for waited on (EXEC-DIST-9): its hold goes now, the
        // turn's record given back and any rest of it parked or queued under a hold of its own. A session's own mailbox
        // is looked at where it comes to rest ([`Self::rest`]).
        self.let_go(held);
        let session_quiet = owed.as_ref().is_some_and(|session| kernel.session_lives.expired_unfreed(session));
        if firing_ended || room || session_quiet || kernel.sooner_untold() {
            kernel.wake_moved();
        }
        self.note_turn(to, turn_began);
    }

    /// The record of the turn that runs `next`: its works are its process's and the message's (EXEC-CONC-14).
    pub(super) fn tagged_mailbox_turn(&self, to: Option<usize>, kind: MessageKind, process: ProcessId, next: &OwnerMessage) -> Arc<MailboxTurn> {
        let mut mailbox = self.mailbox_turn_for(to, kind, process, next.for_ask().cloned());
        if let Some(new) = Arc::get_mut(&mut mailbox) {
            new.origin.join(&next.origin());
            if matches!(new.process, ProcessId::StoreCall(_)) {
                if let Some(asked) = self.procs.with(&new.process, |proc| proc.frame.as_ref().map(|call| call.origin())).flatten() {
                    new.origin.join(&asked);
                }
            }
        }
        mailbox
    }

    /// The record of the next message a turn runs: one a finished message left, else a new one.
    pub(super) fn mailbox_turn_for(&self, to: Option<usize>, kind: MessageKind, process: ProcessId, for_ask: Option<super::process_drive::AskId>) -> Arc<MailboxTurn> {
        let origin = self.process_origin(&process);
        let spare = self.spare_turns.lock().pop();
        if let Some(mut turn) = spare {
            if let Some(reused) = Arc::get_mut(&mut turn) {
                reused.to = to;
                reused.kind = kind;
                reused.process = process;
                reused.for_ask = for_ask;
                reused.origin = origin;
                *reused.crashed.get_mut() = 0;
                return turn;
            }
        }
        let mut turn = MailboxTurn::new(self.id, to, kind, process);
        if let Some(new) = Arc::get_mut(&mut turn) {
            new.for_ask = for_ask;
            new.origin = origin;
        }
        turn
    }

    /// Keep the record of a message no turn holds any more for the next message.
    fn spare_mailbox_turn(&self, turn: Arc<MailboxTurn>) {
        let mut turn = turn;
        if let Some(finished) = Arc::get_mut(&mut turn) {
            finished.origin = Origin::root();
            let mut spare = self.spare_turns.lock();
            if spare.len() < SPARE_MAILBOX_TURNS {
                spare.push(turn);
            }
        }
    }

    /// One message of kernel `to`'s mailboxes ran from `began` until now.
    fn note_turn(&self, to: Option<usize>, began: u64) {
        let slot = to.map_or(0, |index| index + 1);
        let mut turns = self.turns.lock();
        if turns.len() <= slot {
            turns.resize(slot + 1, TurnStats::default());
        }
        turns[slot].entries += 1;
        turns[slot].held_ns += super::scheduler::clock_ns().saturating_sub(began);
    }

    /// `what` crashed more often than the restart intensity allows (EXEC-TICK-10): it is never sent again, it is logged at
    /// error level and counted (`ticksGivenUp`), and the calls queued for its trait's units hear a named crash.
    fn give_up(&self, what: &Restarted, cause: &str) {
        let (name, waiters) = match what {
            Restarted::Tick(trait_name, tick) => {
                let down = format!("tick {tick} of {trait_name} crashed too often and is given up on: {cause}");
                let followers = self.due_ticks.book.lock().next.remove(&(trait_name.clone(), tick.clone())).unwrap_or_default();
                for message in followers {
                    if let OwnerMessage::DueTick { waiter: Some(waiter), .. } = message {
                        waiter.reply.send(Err(crate::resumable::DispatchError::Down(super::call::Down::Crashed(down.clone()))));
                    }
                }
                let waiting = {
                    self.procs
                        .with(&ProcessId::Program, |proc| {
                            let (waiting, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut proc.queue).into_iter().partition(|queued| matches!(&queued.message, OwnerMessage::Call(unit, _) if unit.trait_name() == trait_name.as_str()));
                            proc.queue = kept.into();
                            proc.refresh_rank();
                            waiting
                        })
                        .unwrap_or_default()
                };
                // Off the program's lock: each hold is let go, so its session is looked at.
                let waiting: Vec<_> = waiting
                    .into_iter()
                    .map(|Queued { message, owed, .. }| {
                        self.let_go(owed);
                        message
                    })
                    .collect();
                (format!("{trait_name}:{tick}"), waiting.into_iter().map(|message| (message, down.clone())).collect::<Vec<_>>())
            }
        };
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, tick = %name, cause, waiters = waiters.len(), "crashed too often: a restarted tick is given up on and is no longer sent");
        for (message, down) in waiters {
            if let OwnerMessage::Call(_, call) = message {
                call.end(super::call::Down::Crashed(down));
            }
        }
    }

    /// A scheduler's mailbox went idle holding messages that wait for their process: recorded in the schedule its kernel
    /// follows.
    fn note_postponed(&self, to: Option<usize>, postponed: bool) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some(kernel) = self.kernel().filter(|_| postponed && to.is_some()) {
            kernel.schedule_note_as(to, "mailbox-postponed");
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let _ = (to, postponed);
    }

    /// Run a host's `work` as the message in hand, in `context`, on a turn that takes its process's hold as a host's does.
    fn run_host_work(&self, in_turn: &crate::kernel::Turn<'_>, context: &Arc<super::viewer_dispatch::RunContext>, kind: MessageKind, work: HostWork) {
        let record = self.mailbox_turn_for(in_turn.mailbox().and_then(|mailbox| mailbox.to), kind, in_turn.mailbox().map_or(ProcessId::Program, |mailbox| mailbox.process.clone()), admitted_for(in_turn));
        let mut record = record;
        if let (Some(new), Some(in_hand)) = (Arc::get_mut(&mut record), in_turn.mailbox()) {
            new.origin = in_hand.origin.clone();
        }
        let turn = in_turn.message_context_sibling(context).in_message(Some(Arc::clone(&record)));
        let _envelope = turn.enter_context(context);
        work(&turn);
        drop(_envelope);
        drop(turn);
        self.spare_mailbox_turn(record);
    }

    /// Run one message `kernel`'s mailbox handed it.
    fn run_message(kernel: &Arc<RuntimeKernel>, in_turn: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, next: OwnerMessage, pool: &OwnerPool) {
        let frame = next.runs_frame();
        let next = match next {
            // A store driver's first pass runs on its row kernel, in bounded turns that park on the calls it waits for,
            // apart from the detachment of whoever asked (P-058 L5).
            OwnerMessage::Pass(pass) => {
                in_turn.message_context_sibling(&pass.context).run_driver_pass(in_turn, *pass, runner);
                return;
            }
            OwnerMessage::Driver(mail) => {
                if let Some(mailbox) = in_turn.mailbox() {
                    kernel.owner_pool().run_driver_mail(kernel, &mailbox.process, mail);
                }
                return;
            }
            OwnerMessage::CallEnded => {
                if let Some(ProcessId::StoreCall(key)) = in_turn.mailbox().map(|mailbox| &mailbox.process) {
                    in_turn.program_sibling().exit_store_call(key);
                }
                return;
            }
            OwnerMessage::HostRun { work, context, kind, .. } => {
                pool.run_host_work(in_turn, &context, kind, work);
                return;
            }
            OwnerMessage::Drop { id, done } => {
                kernel.drop_now(&id, done);
                return;
            }
            OwnerMessage::Answer { answer, context } => {
                pool.run_host_work(in_turn, &context, MessageKind::HostRun, Box::new(move |turn| answer.run(turn)));
                return;
            }
            // A due tick runs as the pass ran it, not detached and not in place, in bounded turns that park on a call it
            // must wait for (P-058 L4).
            OwnerMessage::DueTick { trait_name, tick, waiter, asked_by_host, context, .. } => {
                match in_turn.sibling(Arc::clone(&context)).start_due_tick(&trait_name, &tick) {
                    Ok(progress) => kernel.drive_due_tick(in_turn, runner, (&trait_name, &tick), progress, waiter, asked_by_host),
                    Err(error) => {
                        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %trait_name, tick = %tick, error = %error, "a due tick could not start");
                        if let Some(waiter) = waiter {
                            waiter.reply.send(Err(error));
                        }
                    }
                }
                return;
            }
            // A viewer's dispatch runs as the host's request thread ran it, in the viewer's own thread state: not in place,
            // its own detachment, bounded turns (P5-3).
            OwnerMessage::Dispatch(message) => {
                ParkCounts::note(&pool.parks.viewer_dispatches);
                let began = super::scheduler::clock_ns();
                pool.viewer_dispatches.times.queue.since(message.reply.sent_ns);
                let super::viewer_dispatch::ViewerMessage { dispatch, thread, reply, .. } = *message;
                kernel.run_viewer_message(in_turn, runner, dispatch, thread, reply);
                pool.viewer_dispatches.times.run.since(began);
                return;
            }
            OwnerMessage::Continue(mut turn, _) if turn.viewer => {
                let began = super::scheduler::clock_ns();
                if let Some(resume) = turn.resume.take() {
                    pool.parks.resumed(&resume);
                    let answered = RuntimeKernel::parked_reply_ready(&turn.continuation);
                    if !answered && turn.asked.is_none() {
                        ParkCounts::note(&pool.parks.not_ready);
                    }
                }
                if turn.abandoned {
                    tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, "owner message: the rest of an abandoned viewer's dispatch dropped");
                    in_turn.program_sibling().end_abandoned(*turn);
                    return;
                }
                drop(turn.session_turn.take());
                kernel.continue_held(in_turn, runner, *turn);
                pool.viewer_dispatches.times.run.since(began);
                return;
            }
            other => other,
        };
        {
            // A completion sets its own scope from who asked; every other message is nobody's answer.
            let entered = match &next {
                OwnerMessage::Tick { context, .. } | OwnerMessage::EndSession { context, .. } => in_turn.message_context_sibling(context),
                _ => in_turn.program_sibling(),
            };
            let _detached = (!frame && !matches!(next, OwnerMessage::Completion(_))).then(|| entered.enter_detached());
            let mut chain = None;
            let mut sender = None;
            let mut fired = None;
            let started = match next {
                OwnerMessage::Continue(mut turn, _) => {
                    if let Some(resume) = turn.resume.take() {
                        pool.parks.resumed(&resume);
                        let answered = RuntimeKernel::parked_reply_ready(&turn.continuation);
                        if !answered && turn.asked.is_none() {
                            ParkCounts::note(&pool.parks.not_ready);
                        }
                    }
                    if turn.abandoned {
                        tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %turn.what, "owner message: the rest of an abandoned cascade dropped");
                        in_turn.program_sibling().end_abandoned(*turn);
                        return;
                    }
                    if !frame {
                        drop(turn.session_turn.take());
                    }
                    kernel.continue_held(in_turn, runner, *turn);
                    return;
                }
                OwnerMessage::Completion(completion) => {
                    runner.run_completion(kernel, in_turn, completion, true);
                    return;
                }
                OwnerMessage::Call(unit, call) => {
                    kernel.run_called_unit(in_turn, &entered, *unit, call, runner);
                    return;
                }
                OwnerMessage::Deliver(mut sent) => {
                    let first = (sent.trait_name().to_string(), sent.row().to_string(), sent.event().to_string());
                    chain = sent.ticket.take();
                    sender = sent.context.step_viewer().cloned();
                    (first, entered.start_crossing(*sent))
                }
                OwnerMessage::Tick { trait_name, tick, rows, mail, context, .. } => {
                    let failure_is_a_crash = mail == TickMail::Rows;
                    fired = Some(super::process_drive::MailedTick { session: context.session_held().cloned(), failure_is_a_crash });
                    let first = (trait_name.clone(), rows.first().map(|r| r.1.clone()).unwrap_or_default(), orbital_core_base::bus_event::tick_event_key(&tick));
                    let started = entered.start_tick_rows(&trait_name, &tick, &rows);
                    (first, started)
                }
                OwnerMessage::Dispatch(_) | OwnerMessage::DueTick { .. } | OwnerMessage::Pass(_) | OwnerMessage::Driver(_) | OwnerMessage::CallEnded | OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } | OwnerMessage::Drop { .. } => return,
                OwnerMessage::EndSession { session, ended, if_quiet, context } => {
                    if if_quiet {
                        kernel.session_checks_quiet(&session);
                    } else if let Err(ended) = kernel.end_session_now(&session, ended) {
                        kernel.mail_end_session(&session, ended, context.op());
                    }
                    return;
                }
            };
            match started {
                ((trait_name, row, event), Ok(progress)) => kernel.drive_owned(in_turn, runner, (&trait_name, &row, &event), progress, chain, sender, fired),
                ((trait_name, _, event), Err(error)) => tracing::error!(trait_name, event, error = %error, "an owner could not start a message it was sent"),
            }
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// The mailbox message this turn runs, when this kernel's pool is the one it belongs to.
    pub(crate) fn own_mailbox(&self) -> Option<&Arc<MailboxTurn>> {
        self.mailbox().filter(|mailbox| mailbox.pool == self.kernel().owners.id())
    }

    /// Whether this turn's process owns `owner`'s renders: that session's, or the program's. A turn of no message is its
    /// caller's own.
    pub(crate) fn owns_renders(&self, owner: &orbital_core_base::session_key::SessionKey) -> bool {
        use orbital_core_base::session_key::SessionKey;
        self.own_mailbox().is_none_or(|mailbox| match (&mailbox.process, owner) {
            (ProcessId::Program, SessionKey::Program) => true,
            (ProcessId::Session(session) | ProcessId::Part(session, _), SessionKey::Viewer(viewer)) => &**session == viewer.as_str(),
            _ => false,
        })
    }

    /// Hand `write`, a change to renders this turn's process does not own, to their owner, which makes it in its own
    /// turn, in the order each sender posted. An ended session takes none.
    pub(crate) fn post_render_write(&self, owner: &orbital_core_base::session_key::SessionKey, write: impl FnOnce(&crate::kernel::Turn<'_>, &orbital_core_base::session_key::SessionKey) + Send + 'static) {
        use orbital_core_base::session_key::SessionKey;
        let process = match owner {
            SessionKey::Program => ProcessId::Program,
            SessionKey::Viewer(viewer) => ProcessId::Session(Arc::clone(viewer.arc())),
        };
        let owner = owner.clone();
        self.kernel().post_process_run(process, Box::new(move |turn| {
            if let SessionKey::Viewer(viewer) = &owner {
                if turn.kernel().session_ended(viewer.as_str()) {
                    return;
                }
            }
            write(turn, &owner);
        }));
    }

    /// The works this turn is part of (EXEC-CONC-14): those of the mailbox message it runs, else those of the parked turn
    /// whose ask it answers; a turn of neither is part of none. Another pool's works are never read: its keys are its own.
    /// A message admitted for an ask is part of that ask.
    pub(crate) fn origin(&self) -> Origin {
        if let Some(mailbox) = self.own_mailbox() {
            return match &mailbox.for_ask {
                Some(ask) if ask.sender() == super::process::Sender::Waits && !mailbox.origin.part_of(&Work::Ask(ask.clone())) => mailbox.origin.also(Work::Ask(ask.clone())),
                _ => mailbox.origin.clone(),
            };
        }
        let pool = &self.kernel().owners;
        self.answered().filter(|answering| answering.pool() == Some(pool.id())).and_then(|answering| pool.asker_origin(&answering.ask())).unwrap_or_else(Origin::root)
    }

    /// The process whose message this turn runs on this kernel; the program's for a turn of no message.
    pub(crate) fn running_process(&self) -> ProcessId {
        self.own_mailbox().map_or(ProcessId::Program, |mailbox| mailbox.process.clone())
    }

    /// The process a turn of this kernel's mailbox that parks on a call holds until its rest runs (P-058 L1): its session
    /// on a session kernel (none without one), else the program or the row whose message it runs.
    pub(in crate::kernel) fn running_in_pool(&self) -> Option<ProcessId> {
        self.own_mailbox().map(|mailbox| mailbox.process.clone())
    }

    /// The scheduler place of the process this turn acts as; `None` for the program's, or for none.
    pub(crate) fn owner_index(&self) -> Option<usize> {
        match self.acting()? {
            ProcessId::Program => None,
            process => self.kernel().owners.place_of(&process),
        }
    }
}
