//! Turns parked on calls, and their resume.

use super::*;

/// The rest of a cascade whose scheduler turn spent its budget at a unit boundary (P5-1b): it runs as its owner's next
/// turn, ahead of the owner's other mail, so the dispatch stays one dispatch. Dropped unrun (its owner's mailbox or
/// kernel went, its session ended, a panic), what the runner holds for it ends the dispatch with an error to whoever
/// waits.
pub struct YieldedTurn {
    pub(crate) continuation: crate::resumable::DispatchContinuation,
    /// What the runner keeps for the rest of the dispatch: its scope (so its keyed asks' completions stay postponed) and
    /// what its end reports.
    pub(crate) held: Option<super::process_drive::Held>,
    /// `<trait>:<event>` of the message that began the cascade, or `store-pass:<key>`: its schedule point's tail.
    pub(crate) what: String,
    /// The cascade is a viewer's dispatch sent to its session's owner (P5-3): its turns run as its first did.
    pub(crate) viewer: bool,
    /// The cascade is a host's answer's route (P-058 L3): it runs whole, as the answer did before it could park, whatever
    /// becomes of its session meanwhile; that session's end waits for it.
    pub(crate) completion: bool,
    /// The session's turn its dispatch keeps while it is parked on a store call (P5-4, owner 2026-11-30, Q1): given
    /// back when its rest runs.
    pub(crate) session_turn: Option<SessionCallTurn>,
    /// Its rest reached a mailbox after its session ended ([`RuntimeKernel::end_abandoned`]): what is left only ends the
    /// frames of the store calls it had open, once each has its reply, as the dispatch would have.
    pub(crate) abandoned: bool,
    /// Set when the reply its dispatch was parked on landed: the turn is a resume.
    pub(crate) resume: Option<Resume>,
    /// The host's replies to the asks its turn parked on, answered on the I/O pool (S9, one way to wait).
    pub(crate) asked: Option<Asked>,
    /// When it was parked on its call, by the kernel's monotonic clock; 0 when it never was.
    pub(crate) parked_ns: u64,
    /// The works of the turn that parked or yielded it, which its rest's turn takes again (EXEC-CONC-14).
    pub(crate) origin: Origin,
}

/// When a parked dispatch's reply landed, read when its resume begins.
pub(crate) struct Resume {
    pub(super) landed_ns: u64,
}

/// A pool's park and resume running totals (P-058 park cost); atomics only.
#[derive(Default)]
pub(super) struct ParkCounts {
    resumes: std::sync::atomic::AtomicU64,
    resume_wait_us: std::sync::atomic::AtomicU64,
    resume_wait_max_us: std::sync::atomic::AtomicU64,
    on_store_calls: std::sync::atomic::AtomicU64,
    on_owner_calls: std::sync::atomic::AtomicU64,
    /// Turns parked while the I/O pool answered their host asks (S9).
    pub(super) on_host_asks: std::sync::atomic::AtomicU64,
    pub(super) viewer_dispatches: std::sync::atomic::AtomicU64,
    /// Resumes that found the call they were parked on still unanswered.
    pub(super) not_ready: std::sync::atomic::AtomicU64,
    pub(super) run_in_turn: std::sync::atomic::AtomicU64,
    /// Resumes a landed reply handed to the run-next slot of the scheduler thread that landed it.
    pub(super) run_next: std::sync::atomic::AtomicU64,
    pub(super) session_turn_wakes: std::sync::atomic::AtomicU64,
    /// A store call's driver pass, from being sent to starting.
    pub(super) store_call_pass_queue: super::scheduler::Timing,
    /// Each turn of a store call's driver pass, its first and the rest it yielded.
    pub(super) store_call_pass_run: super::scheduler::Timing,
}

impl ParkCounts {
    pub(super) fn note(counter: &std::sync::atomic::AtomicU64) {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn resumed(&self, resume: &Resume) {
        let waited_us = super::scheduler::clock_ns().saturating_sub(resume.landed_ns) / 1_000;
        Self::note(&self.resumes);
        self.resume_wait_us.fetch_add(waited_us, std::sync::atomic::Ordering::Relaxed);
        self.resume_wait_max_us.fetch_max(waited_us, std::sync::atomic::Ordering::Relaxed);
    }

    fn tables(&self) -> Vec<(&'static str, usize)> {
        let count = |counter: &std::sync::atomic::AtomicU64| usize::try_from(counter.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX);
        let mut rows = vec![
            ("parkResumes", count(&self.resumes)),
            ("parkResumeWaitUs", count(&self.resume_wait_us)),
            ("parkResumeWaitMaxUs", count(&self.resume_wait_max_us)),
            ("parksOnStoreCalls", count(&self.on_store_calls)),
            ("parksOnOwnerCalls", count(&self.on_owner_calls)),
            ("parksOnHostAsks", count(&self.on_host_asks)),
            ("viewerDispatchesRun", count(&self.viewer_dispatches)),
            ("parkResumesNotReady", count(&self.not_ready)),
            ("resumesRunInTurn", count(&self.run_in_turn)),
            ("resumesRunNext", count(&self.run_next)),
            ("sessionTurnWakes", count(&self.session_turn_wakes)),
        ];
        rows.extend(self.store_call_pass_queue.rows(["storeCallPassQueueUs", "storeCallPassQueueCount", "storeCallPassQueueMaxUs"]));
        rows.extend(self.store_call_pass_run.rows(["storeCallPassRunUs", "storeCallPassRunCount", "storeCallPassRunMaxUs"]));
        rows
    }
}

impl YieldedTurn {
    /// Whether this is the rest of a parked dispatch whose reply has landed.
    pub(super) fn resumes(message: &OwnerMessage) -> bool {
        matches!(message, OwnerMessage::Continue(turn, _) if turn.resume.is_some())
    }
}

/// The parks a pool keeps named for its report: enough for one dispatch's chain of calls.
const PARK_LOG: usize = 64;

/// A dispatch of a process parked on a call, kept by that process ([`Proc::parked`]).
pub(super) struct ParkedTurn {
    id: u64,
    pub(super) turn: YieldedTurn,
    /// The hold on the session the turn works for in another process's mailbox: it goes back into that mailbox with the
    /// rest. A session's own parked turn is read off its own process ([`Proc::waits_parked`]).
    owed: Option<Owed>,
    /// The hold the park itself took on the process, given back once the rest is back at the front of its mailbox.
    hold: Option<SessionCallTurn>,
    for_ask: Option<super::process_drive::AskId>,
}

impl ParkedTurn {
    /// The processes this turn holds while it is parked.
    fn holders(&self) -> Vec<ProcessId> {
        self.turn.session_turn.iter().chain(self.hold.iter()).map(|held| held.process.clone()).collect()
    }
}

/// A process's turn kept by its message while that message waits on a call; dropping it gives the turn back.
pub(crate) struct SessionCallTurn {
    pub(super) pool: Arc<OwnerPool>,
    pub(super) process: ProcessId,
    /// The instance a parked called unit holds besides its process (P-058 L2).
    pub(super) instance: Option<(String, String)>,
    /// The answer a raw run it holds was started for: the host answers that run's asks as it, so what it sends the process
    /// is admitted beside the run (EXEC-CONC-3), as a parked turn's answer is. Its place on the calling-thread queue is
    /// kept until the hold drops.
    pub(super) holder: Option<(super::process_drive::AskId, Option<super::scheduler::here::RawHold>)>,
}

impl SessionCallTurn {
    /// The answer a raw run this hold keeps is made under; `None` for a hold no host run took.
    pub(crate) fn ask(&self) -> Option<super::process_drive::AskId> {
        self.holder.as_ref().map(|(ask, _)| ask.clone())
    }

    /// What the steps of the raw run this hold keeps run under: the answer its host's own sends are admitted by.
    pub(crate) fn answering_of(&self, dispatch: u64) -> Option<super::process_drive::Answering> {
        self.ask().map(|ask| super::process_drive::Answering::of(ask, dispatch, None, false))
    }
}

impl Drop for SessionCallTurn {
    fn drop(&mut self) {
        let released = {
            let released = self.pool.procs.with(&self.process, |proc| {
                if let Some((trait_name, row)) = self.instance.take() {
                    if let Some(at) = proc.instances.iter().position(|held| held.trait_name == trait_name && held.row == row) {
                        proc.instances.swap_remove(at);
                    }
                }
                if let Some(at) = self.holder.as_ref().and_then(|(ask, _)| proc.answering.iter().position(|held| held == ask)) {
                    proc.answering.swap_remove(at);
                }
                proc.hold_down()
            });
            self.pool.rest(&self.process);
            released.unwrap_or_default()
        };
        self.pool.wake_after_turn(&self.process, released);
        if let Some((_, Some(held))) = self.holder.take() {
            if let Some(runner) = self.pool.runner() {
                if let Some(queue) = runner.here_queue() {
                    queue.released(held);
                }
            }
        }
    }
}

impl OwnerPool {
    /// Park `turn`, whose dispatch waits on `call`, for `who`'s mailbox: once the call's reply lands, whatever lands it puts
    /// the turn at the front of that mailbox.
    pub(super) fn park(self: &Arc<Self>, who: ProcessId, turn: YieldedTurn, for_ask: Option<super::process_drive::AskId>, call: &super::store_park::StoreCall) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %who.spelled(), call = %call.key(), "owner:parked-on-call");
        self.park_until(who, turn, for_ask, None, |wake| call.when_ready(wake));
    }

    /// Park `turn`, whose dispatch waits on the reply to a call it sent another owner (P5-4), as [`Self::park`] does.
    fn park_on_owner_call(self: &Arc<Self>, who: ProcessId, turn: YieldedTurn, for_ask: Option<super::process_drive::AskId>, slot: &CalledSlot) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, owner = %who.spelled(), what = %turn.what, "owner:parked-on-owner-call");
        self.park_until(who, turn, for_ask, None, |wake| slot.when_ready(wake));
    }

    /// Park `turn`, a message of store ask `frame` run on kernel `to` that waits on a call (P-058 L5): the frame's mailbox
    /// runs nothing else until its rest, which goes to the front of the frame's mailbox once the call has its reply.
    fn park_store_call(self: &Arc<Self>, frame: &str, turn: YieldedTurn, when_ready: impl FnOnce(super::store_park::Wake)) {
        tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame, what = %turn.what, "owner:frame-parked");
        let who = ProcessId::store_call(frame);
        let hold = self.hold(who.clone());
        self.park_until(who, turn, None, Some(hold), when_ready);
    }

    /// Hold `process` while a turn of its is parked: the same for a program, a session, a row and a store call. A called
    /// unit, and a completion's route on its row, hold their instance besides ([`RuntimeKernel::hold_parked_turn`]).
    pub(super) fn hold(self: &Arc<Self>, process: ProcessId) -> SessionCallTurn {
        self.procs.with_or_new(&process, Proc::hold_up);
        SessionCallTurn { pool: Arc::clone(self), process, instance: None, holder: None }
    }

    /// Keep `what` as the latest park, numbered; the oldest of more than [`PARK_LOG`] goes.
    fn log_park(&self, what: String) {
        let mut log = self.park_log.lock();
        log.0 += 1;
        let at = log.0;
        if log.1.len() >= PARK_LOG {
            log.1.pop_front();
        }
        log.1.push_back((at, what));
    }

    pub(super) fn park_until(self: &Arc<Self>, who: ProcessId, mut turn: YieldedTurn, for_ask: Option<super::process_drive::AskId>, hold: Option<SessionCallTurn>, when_ready: impl FnOnce(super::store_park::Wake)) {
        turn.parked_ns = super::scheduler::clock_ns();
        let on = Self::waited(&turn.continuation);
        let origin = turn.origin.clone();
        let owed = turn.continuation.run.step_viewer().filter(|session| who.viewer_id() != Some(session.as_ref())).and_then(|session| self.procs.owed(session));
        let id = self.next_wait();
        origin.note_parked(&who);
        let parked = ParkedTurn { id, turn, owed, hold, for_ask };
        let holders = parked.holders();
        self.procs.with_or_new(&who, |proc| proc.parked.push(parked));
        let refused = self.record_wait(id, &holders, on, &origin);
        let pool = Arc::downgrade(self);
        when_ready(Box::new(move || {
            if let Some(pool) = pool.upgrade() {
                pool.unpark(&who, id);
            }
        }));
        self.refuse_all(refused);
    }

    /// The call turn `id` of `who` waited on has its reply: its wait ends, then the turn moves from the process's parked
    /// turns to the front of its mailbox under the process's one lock, so no moment has it in neither.
    fn unpark(self: &Arc<Self>, who: &ProcessId, id: u64) {
        let holders = self.procs.with(who, |proc| proc.parked.iter().find(|held| held.id == id).map(ParkedTurn::holders));
        let Some(holders) = holders.flatten() else { return };
        self.forget_wait(id, holders.iter());
        let landed_ns = super::scheduler::clock_ns();
        let moved = self.procs.with(who, |proc| {
            let at = proc.parked.iter().position(|held| held.id == id)?;
            let ParkedTurn { mut turn, owed, hold, for_ask, .. } = proc.parked.swap_remove(at);
            let resumes = !turn.abandoned;
            if resumes {
                turn.resume = Some(Resume { landed_ns });
            }
            let (origin, waited) = (turn.origin.clone(), (resumes && turn.viewer).then_some(turn.parked_ns));
            let start = self.put_in(proc, OwnerMessage::Continue(Box::new(turn), for_ask), Deposit::Front, owed);
            Some((start, resumes, origin, waited, hold))
        });
        let Some((start, resumes, origin, waited, hold)) = moved.flatten() else { return };
        origin.note_unparked(who);
        if let Some(parked_ns) = waited {
            self.viewer_dispatches.times.parked.since(parked_ns);
        }
        match (start, resumes) {
            (true, true) => self.start_next(who.clone()),
            (true, false) => self.start(who.clone()),
            (false, _) => {}
        }
        self.ring_host();
        drop(hold);
    }

    /// `session` ended while dispatches of its were parked on calls: each is dropped now, its waiter answered with the
    /// error and the session's turn given back; what is left waits for its call only to end the call's frame.
    pub(super) fn abandon_parked_of(&self, session: &str) {
        let mut dropped: Vec<(Option<super::process_drive::Held>, Option<SessionCallTurn>, Option<Owed>)> = Vec::new();
        // One rule for every process (G-ORBITAL-CORE-339): a store call's run is the program's work and names no session.
        self.procs.each(|_, proc| {
            for held in proc.parked.iter_mut().filter(|held| !held.turn.abandoned && !held.turn.completion && held.turn.continuation.run.session() == Some(session)) {
                held.turn.abandoned = true;
                dropped.push((held.turn.held.take(), held.turn.session_turn.take(), held.owed.take()));
            }
        });
        if !dropped.is_empty() {
            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, session, parked = dropped.len(), "owner: a parked dispatch's session ended; the dispatch is dropped");
        }
        // Off every process's lock: each turn's hold on its process is given back, then its hold on its session let go.
        for (held, turn, owed) in dropped {
            drop(held);
            drop(turn);
            self.let_go(owed);
        }
    }
}

impl RuntimeKernel {
    /// The rest of a cascade this kernel's turn yielded runs as this owner's next turn, ahead of its other mail (P5-1b).
    pub(crate) fn continue_owner_turn(&self, message: &super::Turn<'_>, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        let who = message.running_process();
        message.note_rest(turn.continuation.dispatch_id(), false);
        self.owners.send_front(who, Box::new(turn), admitted_for(message), Deposit::Next, None);
    }

    /// The rest of store ask `frame`'s pass, which its turn yielded, runs as the frame's next turn (P5-1b).
    pub(crate) fn continue_store_call_turn(&self, message: &super::Turn<'_>, frame: &str, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        self.owners.send_front(ProcessId::store_call(frame), Box::new(turn), None, Deposit::Next, None);
    }

    /// The yielded cascades waiting for their owner's or frame's next turn.
    pub(crate) fn yielded_turn_count(&self) -> usize {
        let pool = &self.owners;
        let mut total = 0;
        pool.procs.each(|_, proc| total += proc.messages().filter(|message| matches!(message, OwnerMessage::Continue(..))).count());
        total
    }

    /// Park `turn`, whose dispatch waits on a store call, until that call's reply lands (P5-4): it keeps the session turn
    /// its drive handed over on this thread, and its rest goes to the front of this kernel's mailbox. A turn with no
    /// reply left to wait on is ready: its rest goes there now, as a yielded one does.
    pub(crate) fn park_turn(&self, message: &super::Turn<'_>, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        turn.session_turn = turn.continuation.held.take().map(|held| *held);
        // A run whose children are all parked waits on all of their replies with one wake (P-058 L7).
        let children = RuntimeKernel::child_waits(&turn.continuation);
        let who = message.running_process();
        if !children.is_empty() {
            let pool = &self.owners;
            let on_owner = children.iter().any(|wait| matches!(wait, ChildWait::Owner(_)));
            ParkCounts::note(if on_owner { &pool.parks.on_owner_calls } else { &pool.parks.on_store_calls });
            pool.log_park(format!("children:{}", children.len()));
            message.note_rest(turn.continuation.dispatch_id(), true);
            pool.park_until(who, turn, admitted_for(message), None, |wake| RuntimeKernel::when_a_child_ready(&children, wake));
            return;
        }
        let call = turn.continuation.parked_on_call().cloned();
        let owner_call = turn.continuation.parked_on_owner_call().cloned();
        let pool = &self.owners;
        match (call, owner_call) {
            (Some(call), _) => {
                ParkCounts::note(&pool.parks.on_store_calls);
                pool.log_park(format!("store:{}", call.key()));
                message.note_rest(turn.continuation.dispatch_id(), true);
                pool.park(who, turn, admitted_for(message), &call);
            }
            (None, Some(slot)) => {
                ParkCounts::note(&pool.parks.on_owner_calls);
                pool.log_park(slot.what().to_string());
                message.note_rest(turn.continuation.dispatch_id(), true);
                pool.park_on_owner_call(who, turn, admitted_for(message), &slot);
            }
            (None, None) => {
                turn.continuation.running = true;
                self.continue_owner_turn(message, turn);
            }
        }
    }

    /// Park `turn`, a message of store ask `frame` that waits on a store call or on a call to another owner (P-058 L5),
    /// until that call's reply lands: its rest goes to the front of the frame's mailbox, which runs nothing else meanwhile.
    /// A pass with no reply left to wait on is ready, as in [`Self::park_turn`].
    pub(crate) fn park_store_call_turn(&self, message: &super::Turn<'_>, frame: &str, mut turn: YieldedTurn) {
        turn.origin.join(&message.origin());
        let pool = &self.owners;
        let children = RuntimeKernel::child_waits(&turn.continuation);
        if !children.is_empty() {
            turn.session_turn = turn.continuation.held.take().map(|held| *held);
            pool.log_park(format!("store-call:{frame}:children:{}", children.len()));
            message.note_store_call_parked();
            pool.park_store_call(frame, turn, |wake| RuntimeKernel::when_a_child_ready(&children, wake));
            return;
        }
        if let Some(call) = turn.continuation.parked_on_call().cloned() {
            turn.session_turn = turn.continuation.held.take().map(|held| *held);
            ParkCounts::note(&pool.parks.on_store_calls);
            pool.log_park(format!("store-call:{frame}:store:{}", call.key()));
            message.note_store_call_parked();
            pool.park_store_call(frame, turn, |wake| call.when_ready(wake));
            return;
        }
        if let Some(slot) = turn.continuation.parked_on_owner_call().cloned() {
            turn.session_turn = turn.continuation.held.take().map(|held| *held);
            ParkCounts::note(&pool.parks.on_owner_calls);
            pool.log_park(format!("store-call:{frame}:{}", slot.what()));
            message.note_store_call_parked();
            pool.park_store_call(frame, turn, |wake| slot.when_ready(wake));
            return;
        }
        turn.session_turn = turn.continuation.held.take().map(|held| *held);
        turn.continuation.running = true;
        self.continue_store_call_turn(message, frame, turn);
    }

    /// The dispatches parked on calls, abandoned ones waiting to end their calls' frames included.
    pub fn parked_call_count(&self) -> usize {
        let mut count = 0;
        self.owners.procs.each(|_, proc| count += proc.parked.len());
        count
    }

    /// The latest parks, numbered from the pool's first: `<trait>:<event>` of a call to another owner, `store:<key>` of a
    /// store call.
    pub fn recent_parks(&self) -> Vec<(u64, String)> {
        let pool = &self.owners;
        pool.park_log.lock().1.iter().cloned().collect()
    }

    /// `<trait>:<event>` of the unit each dispatch parked on a call to another owner now waits on, in park order.
    pub fn parked_owner_call_units(&self) -> Vec<String> {
        let mut units: Vec<(u64, String)> = Vec::new();
        self.owners.procs.each(|_, proc| units.extend(proc.parked.iter().filter_map(|held| held.turn.continuation.parked_on_owner_call().map(|slot| (held.id, slot.what().to_string())))));
        units.sort();
        units.into_iter().map(|(_, what)| what).collect()
    }

    /// The dispatches parked on a call to another owner, abandoned ones waiting for the reply included.
    pub(crate) fn parked_owner_call_count(&self) -> usize {
        let mut count = 0;
        self.owners.procs.each(|_, proc| count += proc.parked.iter().filter(|held| held.turn.continuation.parked_on_owner_call().is_some()).count());
        count
    }

    /// The dispatches parked on a call to another owner that only the thread landing the call's reply resumes: the wake
    /// is registered on the call and the mailbox it resumes in runs no turn (a running one takes the resume itself).
    pub fn parked_owner_calls_awaiting_reply(&self) -> usize {
        let mut count = 0;
        self.owners.procs.each(|_, proc| {
            if !proc.queued {
                count += proc.parked.iter().filter(|held| held.turn.continuation.parked_on_owner_call().is_some_and(|slot| slot.awaits_wake())).count();
            }
        });
        count
    }

    /// The park and resume running totals for this program.
    pub(crate) fn park_tables(&self) -> Vec<(&'static str, usize)> {
        let pool = &self.owners;
        let mut rows = pool.parks.tables();
        rows.extend(pool.viewer_dispatches.times.tables());
        rows
    }
}

impl crate::kernel::Turn<'_> {
    /// `session`'s turn, kept while its dispatch parks on a call (P5-4): its turn ends, so the mailbox goes on.
    pub(crate) fn hold_session_turn(&self, session: Option<&str>) -> Option<SessionCallTurn> {
        let (Some(session), Some(_)) = (session, self.owner_index()) else { return None };
        Some(self.kernel().owners.hold(ProcessId::viewer(session)))
    }

    pub(crate) fn hold_parked_owner(&self, session: Option<&str>) -> Option<SessionCallTurn> {
        let pool = &self.kernel().owners;
        // At a session place the hold is the viewer's process, and a turn with no viewer holds nothing.
        let process = match self.owner_index() {
            Some(index) if index < pool.sessions && matches!(self.running_in_pool(), None | Some(ProcessId::Session(_))) => ProcessId::viewer(session?),
            _ => self.running_process(),
        };
        Some(pool.hold(process))
    }

    /// [`Self::hold_parked_owner`] for a turn that parks, and the `instance` its suspended step or called unit stands on
    /// besides (P-058 L2): a call to it waits too, so its replay steps the state it suspended on. `waits_on` is the store
    /// call it parks on.
    pub(crate) fn hold_parked_turn(&self, session: Option<&str>, instance: Option<(String, String)>, waits_on: Option<&str>) -> Option<SessionCallTurn> {
        let mut held = self.hold_parked_owner(session)?;
        let strict = match (instance, &held.process, waits_on) {
            (Some((trait_name, row)), _, _) => Some((self.kernel().row_owner(&trait_name).to_string(), row)),
            (None, ProcessId::Row(trait_name, row), Some(_)) if self.mailbox().is_some_and(|mailbox| mailbox.kind == MessageKind::Completion) => Some((trait_name.to_string(), row.to_string())),
            _ => None,
        };
        if let Some((trait_name, row)) = strict {
            held.pool.procs.with_or_new(&held.process, |proc| proc.instances.push(HeldInstance { trait_name: trait_name.clone(), row: row.clone(), waits_on: waits_on.map(str::to_string) }));
            held.instance = Some((trait_name, row));
        }
        Some(held)
    }

    /// Whether a dispatch on this kernel that must wait on a store call parks instead (P5-4, P-058 L1): it runs as a
    /// message of this kernel's own mailbox driven through its runner's turn (a viewer's dispatch, a delivery, a tick, a
    /// called unit or the rest of one), in that message's turn armed to park, outside any unit or host answer. A dispatch
    /// nested in place, a completion, a store call's work and a dispatch a host's thread drives wait in place.
    pub(crate) fn parks_here(&self) -> bool {
        super::scheduler::turn_parks() && self.own_mailbox().is_some_and(|mailbox| mailbox.to == self.owner_index())
    }

    /// The rest of a dispatch dropped while parked (its session ended): its waiter is answered with the error now, and the
    /// frame of each store call it had open ends once that call has its reply, as the dispatch would have ended it; a
    /// call whose driver ran nested in the dispatch ends with it.
    pub(crate) fn end_abandoned(&self, mut turn: YieldedTurn) {
        drop(turn.held.take());
        drop(turn.session_turn.take());
        turn.abandoned = true;
        let mut waiting = None;
        for (call, in_place) in turn.continuation.open_store_calls() {
            if in_place && !call.ready() {
                self.kernel().store_calls.land(call.key(), &crate::resumable::DispatchOutcomes::default());
            }
            if call.ready() {
                self.end_store_call(call.key());
            } else if waiting.is_none() {
                waiting = Some(call);
            }
        }
        match waiting {
            Some(call) => self.kernel().owners.park(self.running_process(), turn, admitted_for(self), &call),
            None => drop(turn),
        }
    }
}
