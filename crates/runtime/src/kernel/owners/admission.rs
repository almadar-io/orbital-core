//! Which queued message may run, and the waits that could never end.

use super::*;

const WAIT_CYCLE: &str = "a message reached a process that waits for work the message is part of (EXEC-CONC-14)";

/// Whether each completion queued in one mailbox waits, as read off its lock from wake `wakes` on.
#[derive(Default)]
pub(super) struct CompletionFacts {
    pub(super) wakes: Option<u64>,
    pub(super) read: Vec<(ProcessId, String, bool)>,
}

impl CompletionFacts {
    pub(super) fn of(&self, completion: &OwnerCompletion) -> Option<bool> {
        self.read.iter().find(|(receiver, key, _)| *receiver == completion.receiver && *key == completion.key).map(|read| read.2)
    }
}

/// What a process's waits rest on, walked off its lock from the waits `from`.
#[derive(Default)]
pub(super) struct Behind {
    from: Vec<Work>,
    rests: Vec<Work>,
}

impl Behind {
    fn walked(&self, proc: &Proc) -> bool {
        self.from.iter().eq(proc.waits.iter().flat_map(|(_, on)| on))
    }

    /// What `proc`'s waits rest on; nothing when they moved since the walk.
    pub(super) fn of(&self, proc: &Proc) -> &[Work] {
        if self.walked(proc) {
            &self.rests
        } else {
            &[]
        }
    }
}

/// The ask the message `turn` runs was admitted for ([`OwnerMessage::for_ask`]).
pub(super) fn admitted_for(turn: &crate::kernel::Turn<'_>) -> Option<super::process_drive::AskId> {
    turn.mailbox().and_then(|mailbox| mailbox.for_ask.clone())
}

/// The wait a host thread stands in ([`OwnerPool::wait_holding`]).
pub(in crate::kernel) struct WaitHolding {
    pool: Arc<OwnerPool>,
    id: u64,
    holders: Vec<ProcessId>,
}

impl Drop for WaitHolding {
    fn drop(&mut self) {
        self.pool.forget_wait(self.id, self.holders.iter());
    }
}

impl OwnerPool {
    /// A dispatch that could never be answered is refused to its poster (EXEC-CONC-14). Called off every lock.
    fn refuse_wait_cycle(id: &ProcessId, message: Box<super::viewer_dispatch::ViewerMessage>) {
        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %id.spelled(), origin = ?message.dispatch.origin, "owner:store-wait-cycle-refused");
        message.reply.send(Err(crate::kernel::Turn::refused_post().into()));
    }

    /// What `run` is parked on: its store calls with no reply yet and the owner calls it waits for.
    pub(super) fn waited(run: &crate::resumable::DispatchContinuation) -> Vec<Work> {
        let mut on: Vec<Work> = run.open_store_calls().into_iter().filter(|call| !call.ready()).flat_map(|call| [Work::Frame(Arc::from(call.key())), call.frame_work()]).collect();
        let children = RuntimeKernel::child_waits(run);
        let calls: Vec<&Arc<CalledSlot>> = if children.is_empty() {
            run.parked_on_owner_call().into_iter().collect()
        } else {
            children
                .iter()
                .filter_map(|wait| match wait {
                    ChildWait::Owner(slot) => Some(slot),
                    ChildWait::Store(_) => None,
                })
                .collect()
        };
        on.extend(calls.into_iter().filter(|slot| !slot.ready()).filter_map(|slot| slot.work()));
        on
    }

    /// Record that wait `id` holds `holders` until the work `on` answers, extend it to every tick pass that waits on
    /// the parked turn of `parked` or on a holder, and wake each process whose queued mail it may now refuse.
    pub(super) fn record_wait(self: &Arc<Self>, id: u64, holders: &[ProcessId], on: Vec<Work>, parked: &Origin) {
        if on.is_empty() {
            return;
        }
        for process in holders {
            self.publish_frame_wait(process, id, &on);
            self.procs.with_or_new(process, |proc| proc.waits.push((id, on.clone())));
            self.wake_process(process);
        }
        // A caller parked on a call this turn is part of now waits, through it, on what this turn waits on.
        if on.iter().any(Work::rests) {
            for caller in self.askers_of(parked) {
                self.wake_process(&caller);
            }
        }
        for ask in self.due_ticks.awaited() {
            let Some(asker) = ask.asker() else { continue };
            let Some((wait, tick)) = self.procs.with(asker, |proc| proc.host_parks.iter().find(|park| park.ask == ask).and_then(|park| park.wait.clone())).flatten() else { continue };
            let behind = parked.part_of(&Work::Tick(tick.0.clone(), tick.1.clone()))
                || parked.part_of(&Work::Program)
                || holders.iter().any(|holder| matches!(holder, ProcessId::Program))
                || self.resting_on(self.works_waited_by(asker)).iter().any(|work| parked.part_of(work) || holders.iter().any(|holder| matches!((holder, work), (ProcessId::StoreCall(own), Work::Frame(frame)) if own == frame)));
            // The answer may have landed since: only a turn still parked under this wait takes the longer one.
            let extended = behind && self.procs.with(asker, |proc| proc.extend_tick_wait(&ask, wait, &on)).unwrap_or(false);
            if extended {
                self.publish_frame_wait(asker, wait, &on);
                self.wake_process(asker);
            }
        }
    }

    /// What `asker` waits on, for work of `origin`, now rests on another ask's call: each process whose own wait rests on
    /// that work judges its mailbox again, one blocked in its turn on its host's answer now, since it takes no message to
    /// judge at (EXEC-CONC-14). Called off every lock.
    pub(super) fn wait_moved(self: &Arc<Self>, asker: ProcessId, origin: &Origin) {
        let mut behind = self.askers_of(origin);
        behind.push(asker);
        behind.extend(self.due_ticks.awaited().iter().filter_map(|ask| ask.asker().cloned()));
        for process in &behind {
            if self.procs.with(process, |proc| !proc.answering.is_empty()).unwrap_or(false) {
                self.refuse_all(self.judge(process));
            }
            self.wake_process(process);
        }
    }

    /// The processes that asked the calls among `works`: each call names its own.
    fn askers_of(&self, works: &Origin) -> Vec<ProcessId> {
        let mut askers: Vec<ProcessId> = Vec::new();
        for work in works.resting() {
            let asked = match work {
                Work::Call(call) => vec![call.caller().clone()],
                Work::Frame(frame) => self.procs.with(&ProcessId::StoreCall(Arc::clone(frame)), |proc| proc.frame.as_ref().map(|call| call.askers())).flatten().unwrap_or_default(),
                Work::Program | Work::Tick(..) | Work::Ask(_) => Vec::new(),
            };
            for process in asked {
                if !askers.contains(&process) {
                    askers.push(process);
                }
            }
        }
        askers
    }

    /// A store frame publishes its wait `id` on its own call's chain, where a walker reads it; no other process has one.
    pub(super) fn publish_frame_wait(&self, process: &ProcessId, id: u64, on: &[Work]) {
        if let Some(chain) = self.frame_chain(process) {
            chain.publish(id, on.into());
        }
    }

    pub(super) fn retract_frame_wait(&self, process: &ProcessId, id: u64) {
        if let Some(chain) = self.frame_chain(process) {
            chain.retract(id);
        }
    }

    fn frame_chain(&self, process: &ProcessId) -> Option<Arc<crate::kernel::process::CallChain>> {
        let ProcessId::StoreCall(_) = process else { return None };
        self.procs.with(process, |proc| proc.frame.as_ref().and_then(|call| call.chain())).flatten()
    }

    /// The number the next wait goes by.
    pub(super) fn next_wait(&self) -> u64 {
        self.waits_made.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn forget_wait<'a>(&self, id: u64, holders: impl Iterator<Item = &'a ProcessId>) {
        for process in holders {
            self.retract_frame_wait(process, id);
            self.procs.with(process, |proc| proc.waits.retain(|(wait, _)| *wait != id));
        }
    }

    /// Answer each message a wait cycle refused. Called off every lock: a refused message keeps the hold it had in its
    /// mailbox until here, where the hold is let go and the mailbox it left is looked at ([`Self::let_go`], [`Self::rest`]).
    pub(super) fn refuse_all(self: &Arc<Self>, refused: Vec<(ProcessId, Queued)>) {
        let mut left: Vec<ProcessId> = Vec::new();
        for (process, Queued { message, owed, .. }) in refused {
            self.unrun_hop(&process, &message, super::hop::HopReason::WaitCycle);
            match message {
                OwnerMessage::Dispatch(message) => Self::refuse_wait_cycle(&process, message),
                OwnerMessage::Call(_, call) => call.refuse(KernelError::SelfWait(format!("a call reached {}, which waits for work the call is part of (EXEC-CONC-14)", process.spelled()))),
                OwnerMessage::DueTick { trait_name, tick, waiter: Some(waiter), .. } => {
                    waiter.reply.send(Err(KernelError::SelfWait(WAIT_CYCLE.to_string()).into()));
                    let step = self.due_ticks.book.lock().chain_ended(&(trait_name, tick));
                    self.firing_moved(step);
                }
                OwnerMessage::Tick { trait_name, tick, due: true, join, .. } => {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), trait_name = %trait_name, tick = %tick, why = WAIT_CYCLE, "owner:tick-part-refused");
                    self.sends_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let step = self.due_ticks.book.lock().part_ended(&(trait_name, tick), join);
                    self.firing_moved(step);
                }
                OwnerMessage::Pass(pass) => self.refuse_pass(&pass, WAIT_CYCLE.to_string()),
                OwnerMessage::Completion(completion) => self.refuse_call_of(&completion.key, WAIT_CYCLE.to_string()),
                OwnerMessage::Answer { answer, .. } => {
                    tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), why = WAIT_CYCLE, "owner:answer-refused");
                    drop(answer);
                }
                OwnerMessage::HostRun { work, .. } => {
                    tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), why = WAIT_CYCLE, "owner:host-work-refused");
                    drop(work);
                }
                message @ (OwnerMessage::Driver(_) | OwnerMessage::CallEnded | OwnerMessage::DueTick { waiter: None, .. } | OwnerMessage::Tick { due: false, .. } | OwnerMessage::Deliver(_) | OwnerMessage::Continue(..) | OwnerMessage::EndSession { .. } | OwnerMessage::Drop { .. }) => {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = %process.spelled(), message = %message.point_in(&process), "owner: a message no wait cycle refuses was refused and dropped");
                }
            }
            self.let_go(owed);
            if !left.contains(&process) {
                left.push(process);
            }
        }
        for process in &left {
            self.rest(process);
        }
    }

    /// A host thread's wait in place for `run`, part of `parked`'s works: the processes its host hold and `session` keep
    /// wait on what it is parked on until the guard drops, as a parked turn's do.
    pub(in crate::kernel) fn wait_holding(self: &Arc<Self>, run: &crate::resumable::DispatchContinuation, session: Option<&SessionCallTurn>, parked: &Origin) -> WaitHolding {
        let holders: Vec<ProcessId> = run.host_hold.as_deref().into_iter().chain(session).map(|held| held.process.clone()).collect();
        let id = self.next_wait();
        self.record_wait(id, &holders, Self::waited(run), parked);
        WaitHolding { pool: Arc::clone(self), id, holders }
    }

    /// [`Self::record_wait`] of one process and the judgment its next turn makes, for tests of that judgment.
    #[cfg(test)]
    pub(super) fn wait_on(&self, process: &ProcessId, id: u64, on: Vec<Work>) -> Vec<(ProcessId, Queued)> {
        self.publish_frame_wait(process, id, &on);
        self.procs.with_or_new(process, |proc| proc.waits.push((id, on)));
        self.judge(process)
    }

    /// The receiver's judgment of its whole mailbox, taken out for [`Self::refuse_all`]: made for a process that is
    /// blocked in its turn and so runs none to make it.
    pub(super) fn judge(&self, process: &ProcessId) -> Vec<(ProcessId, Queued)> {
        let mut refused = Vec::new();
        let mut behind = Behind::default();
        loop {
            let unwalked = self.procs.with(process, |proc| self.take_cycles(process, proc, &behind, &mut refused));
            match unwalked.flatten() {
                Some(from) => behind = self.walk(from),
                None => return refused,
            }
        }
    }

    /// Take out of `proc`'s mailbox what would wait on work its waits rest on; answers the waits still to be walked off
    /// the lock. What is taken out keeps its hold, and [`Self::refuse_all`] lets it go off every lock.
    pub(super) fn take_cycles(&self, process: &ProcessId, proc: &mut Proc, behind: &Behind, refused: &mut Vec<(ProcessId, Queued)>) -> Option<Vec<Work>> {
        if proc.waits.is_empty() && proc.answering.is_empty() {
            return None;
        }
        let mut at = 0;
        while at < proc.queue.len() {
            if let Some(from) = self.to_walk(proc, &proc.queue[at].message, behind) {
                return Some(from);
            }
            if self.closes_cycle(proc, &proc.queue[at].message, behind.of(proc)) {
                if let Some(queued) = proc.take(at) {
                    refused.push((process.clone(), queued));
                }
            } else {
                at += 1;
            }
        }
        None
    }

    /// [`Self::resting_on`] the waits `from`, for [`Self::closes_cycle`]. Called off every process's lock.
    pub(super) fn walk(&self, from: Vec<Work>) -> Behind {
        Behind { rests: self.resting_on(from.clone()), from }
    }

    /// `proc`'s waits, when [`Self::closes_cycle`] of `message` needs what they rest on and `behind` is not that walk.
    pub(super) fn to_walk(&self, proc: &Proc, message: &OwnerMessage, behind: &Behind) -> Option<Vec<Work>> {
        if !proc.waits.iter().any(|(_, on)| on.iter().any(Work::rests)) || behind.walked(proc) || !self.could_close(proc, message) {
            return None;
        }
        let origin = message.origin();
        if origin == Origin::root() || proc.waits_on(&origin) {
            return None;
        }
        Some(proc.waits.iter().flat_map(|(_, on)| on.iter().cloned()).collect())
    }

    pub(super) fn works_waited_by(&self, process: &ProcessId) -> Vec<Work> {
        self.procs.with(process, |proc| proc.waits.iter().flat_map(|(_, on)| on.iter().cloned()).collect()).unwrap_or_default()
    }

    /// Whether a follower of `origin`'s works joining the open store call of `chain` would close a wait cycle: that call's
    /// frame waits, directly or through what it waits on, for one of them (EXEC-CONC-14). Read off the call's chain: no
    /// process is looked at.
    pub(crate) fn join_closes_cycle(&self, chain: Arc<crate::kernel::process::CallChain>, origin: &Origin) -> bool {
        self.resting_on(vec![Work::Call(chain)]).iter().any(|work| origin.part_of(work))
    }

    /// `works`, and what that work waits on in turn, read off the chains the works carry: no process is looked at.
    pub(super) fn resting_on(&self, mut works: Vec<Work>) -> Vec<Work> {
        let mut at = 0;
        while at < works.len() {
            let work = works[at].clone();
            // A store call's waits ride the chain listed beside its frame.
            if let Work::Call(call) = &work {
                call.add_waited(&mut works);
            }
            at += 1;
        }
        works
    }

    /// The call `key` names ends refused (EXEC-CALL-1): whoever waits on it hears the refusal of the message it was
    /// waiting for, as a call of a dropped message does.
    pub(super) fn refuse_call_of(&self, key: &str, why: String) {
        if let Some(program) = self.program.upgrade() {
            program.fail_store_call(key, super::call::Down::Refused(why));
        }
    }

    /// [`Self::refuse_call_of`] for a driver pass, whose frame may not have a process yet: the pass names its driver.
    pub(super) fn refuse_pass(&self, pass: &crate::kernel::store_park::DriverPass, why: String) {
        if let Some(program) = self.program.upgrade() {
            program.owner_pool().tell_driver(pass.frame.driver().clone(), crate::kernel::store_park::DriverMail::Failed { key: pass.key().to_string(), down: super::call::Down::Refused(why) });
        }
    }

    /// Whether what holds `proc` lets `message` run beside it: the one admission rule, of the scheduler's pick and of the
    /// wait-cycle test alike.
    pub(super) fn admits_under_hold(&self, proc: &Proc, message: &OwnerMessage) -> bool {
        // What the thread answering an ask the process waits on sent (a dispatch, its continuation, every later piece of
        // either): the answer waits on it, as a call (EXEC-CONC-1, EXEC-CONC-3).
        if message.for_ask().is_some_and(|ask| proc.answering.contains(ask)) {
            return true;
        }
        // The open firing an asked pass waits for, and the queued run of it, are what the answer waits on.
        if proc.asking > 0 && self.due_ticks.of(message).is_some_and(|firing| proc.waits_for_tick(&firing.tick)) {
            return true;
        }
        let (asking, hold) = (proc.asking > 0, proc.held > 0);
        match message {
            // A driver decides from its own calls and never waits; a frame whose call ended holds nothing for it.
            OwnerMessage::Driver(_) | OwnerMessage::CallEnded => true,
            // A drop waits for every turn and ask of its process to end; the submit holds it releases itself.
            OwnerMessage::Drop { .. } => !asking && proc.held == proc.holds_made,
            // A turn waiting on host asks waits on nobody's caller: only its own rest runs (S9).
            OwnerMessage::Continue(turn, _) if asking => turn.asked.as_ref().is_some_and(Asked::holds),
            // The rest of a dispatch is its process's own next message: it runs whatever its owner's hold, which is its
            // own (P5-4, P-058 L1), and the process's other messages stay behind it in the mailbox until it has ended.
            OwnerMessage::Continue(turn, _) => !hold || turn.abandoned || turn.continuation.running || turn.viewer || turn.session_turn.is_some() || turn.asked.is_some(),
            // A call is always admitted, held or not: the turn holding its owner may be waiting on its caller (P-058 L1).
            // Only one to an instance a parked called unit holds waits (P-058 L2).
            OwnerMessage::Call(unit, _) => !asking && !proc.instances.iter().any(|held| *held.trait_name == *self.row_owner(unit.trait_name()) && held.row == unit.row()),
            // A program's own dispatch to this row, asked by the work the held row waits on, is that work's call to it.
            OwnerMessage::Dispatch(sent) if hold && !asking && proc.waits_on(&sent.dispatch.origin) => {
                sent.dispatch.target.as_ref().is_some_and(|(trait_name, row)| {
                    !proc.instances.iter().any(|held| *held.trait_name == *self.row_owner(trait_name) && held.row == **row)
                })
            }
            // A judgement waits on nothing and no turn waits on it: it writes only frames no parked turn can have read.
            OwnerMessage::HostRun { kind: MessageKind::Judgement, .. } => true,
            // A held process runs only what its parked turn names: its rest, a call, an answering dispatch. The rest waits.
            OwnerMessage::Deliver(_) | OwnerMessage::Tick { .. } | OwnerMessage::Completion(_) | OwnerMessage::DueTick { .. } | OwnerMessage::EndSession { .. } | OwnerMessage::Dispatch(_) | OwnerMessage::Pass(_) | OwnerMessage::HostRun { .. } | OwnerMessage::Answer { .. } => !asking && !hold,
        }
    }

    /// Count `message` on the delivery it is open work of when `process`, which waits for that delivery's answer, holds
    /// it back; answers the lineage counted on.
    pub(super) fn hold_back(&self, process: &ProcessId, proc: &Proc, message: &mut OwnerMessage) -> Option<Arc<crate::kernel::mount_barrier::MountLineage>> {
        let lineage = match &*message {
            OwnerMessage::Dispatch(sent) => sent.dispatch.lineage.as_ref(),
            OwnerMessage::Completion(completion) => completion.context.lineage(),
            _ => None,
        };
        let lineage = Arc::clone(lineage.filter(|lineage| lineage.is_awaited_by(process))?);
        if self.admits_under_hold(proc, message) {
            return None;
        }
        match message {
            OwnerMessage::Dispatch(sent) => {
                sent.dispatch.held_back = Some(lineage.hold_back(1 + usize::from(sent.dispatch.completes_ask)));
                Some(lineage)
            }
            OwnerMessage::Completion(completion) => {
                let receipt = completion.receipt.as_mut()?;
                receipt.held_back = Some(lineage.hold_back(receipt.tickets));
                Some(lineage)
            }
            _ => None,
        }
    }

    fn could_close(&self, proc: &Proc, message: &OwnerMessage) -> bool {
        !(proc.waits.is_empty() && proc.answering.is_empty()) && message.refusable() && !self.admits_under_hold(proc, message)
    }

    /// Whether `message` is part of work `proc` waits on, directly or through `behind` (what its waits rest on), and
    /// cannot run beside the wait (EXEC-CONC-14): it would wait on that work and that work on it.
    pub(super) fn closes_cycle(&self, proc: &Proc, message: &OwnerMessage, behind: &[Work]) -> bool {
        if !self.could_close(proc, message) {
            return false;
        }
        let origin = message.origin();
        proc.waits_on(&origin) || behind.iter().any(|work| origin.part_of(work))
    }

    /// The first message of `id`'s mailbox, in arrival order, that can run now: a completion whose asking
    /// dispatch is still open is postponed and keeps its place ahead of later arrivals (Erlang's selective receive). A
    /// message of a process whose own message is parked on a call or a host ask is postponed the same way: a process's
    /// messages wait for it, and its siblings on the kernel run meanwhile. `facts` is what the queued completions wait
    /// on, `None` with no host. While a recording is followed, a message that records an entry waits for `replayed` too.
    pub(super) fn runnable_at(&self, proc: &Proc, facts: Option<&CompletionFacts>, replayed: Option<&dyn Fn() -> bool>) -> Option<usize> {
        if let Some(at) = proc.messages().position(OwnerMessage::judges) {
            return Some(at);
        }
        proc.messages().enumerate().position(|(at, message)| {
            (matches!(message, OwnerMessage::Continue(..) | OwnerMessage::Call(..)) || message.for_ask().is_some_and(|ask| proc.answering.contains(ask)) || !proc.behind_open_end(at))
                && self.admits_under_hold(proc, message)
                && match message {
                    OwnerMessage::Completion(completion) => facts.is_none_or(|facts| facts.of(completion) == Some(false)),
                    // What the viewer sends after a save is handled after it (EXEC-CONC-8); an answer it waits for is not.
                    OwnerMessage::Dispatch(_) => proc.saving == 0 || message.for_ask().is_some(),
                    // Host work waiting for its process runs after an end of its session already sent, which a mount it
                    // carries then revives (EXEC-DIST-9).
                    OwnerMessage::HostRun { .. } => proc.starting == 0 && !proc.messages().any(|message| matches!(message, OwnerMessage::EndSession { if_quiet: false, .. })),
                    _ => true,
                }
                && (!message.records() || replayed.is_none_or(|admits| admits()))
        })
    }
}

impl crate::kernel::Turn<'_> {
    /// Whether this turn answers a host ask of a mailbox message it runs, in a raw start that holds that message's turn
    /// (owner 2026-12-01): a synchronous frame that cannot park, so it may not wait on or call another process.
    pub(crate) fn nested_here(&self) -> bool {
        self.answering_in_turn()
    }

    /// Whether this turn runs inside a host's answer to an ask of a mailbox message or parked turn of this pool: an entry it
    /// makes now holds that message's turn, so it is nested in place and may not wait on or call another process.
    fn answering_in_turn(&self) -> bool {
        self.answered().is_some_and(|answering| answering.pool() == Some(self.kernel().owners.id()) && answering.dispatch_id().is_some())
    }
}
