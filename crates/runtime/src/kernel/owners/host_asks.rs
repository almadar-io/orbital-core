//! Turns parked on asks a host answers.

use super::*;

/// The later work of a parked turn: the answers so far, how many are still out (the starter counts as one until
/// [`LaterJoin::close`]), and what takes the turn back when the last lands.
struct LaterAnswers {
    left: usize,
    replies: Vec<crate::resumable::IoReply>,
    closed: Option<(HostParked, TurnBack)>,
    /// Kept until the last answer lands: what the later work posts for this ask is admitted while it is here.
    answering: Option<HostAnswering>,
    /// Dropped last: a calling-thread drain waits until the turn is back or gone.
    landing: LandingHold,
    /// The holder let the turn go before [`LaterJoin::close`] stored it.
    ended: bool,
}

/// The turn of a join, held by whoever may end it while its later work runs: dropped, the turn ends unresumed
/// ([`HostParked`]'s drop). Weak, so later work that drops its `done` uncalled still ends the turn.
#[derive(Default)]
pub(crate) struct LaterParked(std::sync::Weak<orbital_core_base::sync::Mutex<LaterAnswers>>);

impl Drop for LaterParked {
    fn drop(&mut self) {
        let Some(waiting) = self.0.upgrade() else { return };
        let (closed, landing) = {
            let mut answers = waiting.lock();
            answers.ended = true;
            (answers.closed.take(), answers.landing.take())
        };
        drop(closed);
        drop(landing);
    }
}

type TurnBack = Box<dyn FnOnce(HostParked, Vec<crate::resumable::IoReply>) + Send>;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
type LandingHold = Option<super::scheduler::driven::Landing>;

/// No other thread lands an answer here, so no drain waits for one.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
type LandingHold = Option<std::convert::Infallible>;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn landing_on(pool: &OwnerPool) -> LandingHold {
    pool.runner().and_then(|runner| super::scheduler::driven::Landing::on(runner, |runner| runner.lane()))
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn landing_on(_: &OwnerPool) -> LandingHold {
    None
}

/// The one join of a parked turn's later work, held by its starter: it starts work as it walks the batch and closes once
/// it has handed out every run, so no thread waits (G-ORBITAL-CORE-366). Dropped unclosed, the turn ends unresumed.
pub(crate) struct LaterJoin {
    pub(crate) parked: HostParked,
    waiting: Arc<orbital_core_base::sync::Mutex<LaterAnswers>>,
}

impl LaterAnswers {
    /// True when this was the last answer of a closed join, which gave the turn back.
    fn land(waiting: &orbital_core_base::sync::Mutex<LaterAnswers>, reply: Option<crate::resumable::IoReply>) -> bool {
        let (finished, settled) = {
            let mut answers = waiting.lock();
            answers.replies.extend(reply);
            answers.left -= 1;
            // Only the starter is left: no later work is out, so no drain waits for one.
            let settled = if answers.left == 1 && answers.closed.is_none() { answers.landing.take() } else { None };
            let finished = (answers.left == 0).then(|| (answers.closed.take(), std::mem::take(&mut answers.replies), answers.landing.take(), answers.answering.take()));
            (finished, settled)
        };
        drop(settled);
        let Some((Some((parked, then)), replies, landing, answering)) = finished else { return false };
        then(parked, replies);
        drop(answering);
        drop(landing);
        true
    }
}

impl LaterJoin {
    /// Start `later`; false when the turn holds no driver to start it on, so it can only be dropped.
    pub(crate) fn start(&mut self, kernel: &RuntimeKernel, later: &[crate::resumable::PendingRequest]) -> bool {
        let Some(held) = self.parked.with_turn(|turn| turn.held.take()).flatten() else { return false };
        let (unawaited, marked) = {
            let mut answers = self.waiting.lock();
            answers.left += later.len();
            let marked = answers.answering.is_none();
            if marked {
                let (pool, process, ask) = (Arc::clone(&self.parked.pool), self.parked.who.clone(), self.parked.asked.ask());
                pool.procs.with_or_new(&process, |proc| proc.answering.push(ask.clone()));
                answers.answering = Some(HostAnswering { pool, process, ask });
            }
            (!later.is_empty() && answers.landing.is_none(), marked)
        };
        // A message sent under the ask before it was marked as being answered is admitted from now on: its mailbox looks again.
        if marked {
            self.parked.pool.wake_process(&self.parked.who);
        }
        // Held before the work starts, so no drain reads the pool Idle while it is out. No answer of `later` has landed yet.
        if unawaited {
            let landing = landing_on(&self.parked.pool);
            self.waiting.lock().landing = landing;
        }
        let waiting = Arc::clone(&self.waiting);
        let landed: Arc<dyn Fn(crate::resumable::IoReply) + Send + Sync> = Arc::new(move |reply| {
            LaterAnswers::land(&waiting, Some(reply));
        });
        held.start_later(kernel, later, &self.parked.asked, &landed);
        // Refused by a turn abandoned meanwhile: its driver drops here, off the lock, which answers its waiter.
        let mut held = Some(held);
        self.parked.with_turn(|turn| {
            if !turn.abandoned {
                turn.held = held.take();
            }
        });
        drop(held);
        true
    }

    pub(crate) fn parked_hold(&self) -> LaterParked {
        LaterParked(Arc::downgrade(&self.waiting))
    }

    /// Replies to asks the starter had answered itself.
    pub(crate) fn answered(&self, replies: Vec<crate::resumable::IoReply>) {
        self.waiting.lock().replies.extend(replies);
    }

    /// No more to start: `then` takes the turn back with every reply once the last later work has landed, at once when it has.
    pub(crate) fn close(self, then: impl FnOnce(HostParked, Vec<crate::resumable::IoReply>) + Send + 'static) {
        let Self { parked, waiting } = self;
        let unheld = {
            let mut answers = waiting.lock();
            if answers.ended {
                Some((parked, then))
            } else {
                answers.closed = Some((parked, Box::new(then) as TurnBack));
                None
            }
        };
        drop(unheld);
        // No drain here: the starter runs or drives the queue, and concludes before later mail runs.
        LaterAnswers::land(&waiting, None);
    }
}

/// Walk `runs` for the parked turn on its own thread: later work is started, the rest answered in place, in ask order.
fn join_later(kernel: &RuntimeKernel, parked: HostParked, runs: &[AskRun], answering: HostAnswering) {
    let mut join = parked.join_with(Some(answering));
    for run in runs {
        match run {
            AskRun::Later(later) => {
                if !join.start(kernel, later) {
                    return;
                }
            }
            AskRun::Answered(now) => {
                let Some(mut turn) = join.parked.take_turn() else { return };
                let answered = turn.held.as_mut().map(|held| contained(|| held.answer_asks(kernel, &turn.continuation, now, join.parked.asked.ask(), join.parked.pool.id())));
                join.parked.put_turn(turn);
                let Some(answered) = answered else { return };
                match answered {
                    Ok(replies) => join.answered(replies),
                    Err(crash) => {
                        let LaterJoin { parked, waiting } = join;
                        let answering = waiting.lock().answering.take();
                        drop(answering);
                        parked.resume_with(Err(crash));
                        return;
                    }
                }
            }
        }
    }
    join.close(HostParked::answer);
}

/// What the I/O pool brought back for a turn parked on host asks: the replies, or why answering them crashed. Its
/// process admits nothing but this turn's rest until the rest runs (`AskingHold`).
pub(crate) struct Asked {
    pub(crate) replies: Result<Vec<crate::resumable::IoReply>, String>,
    _hold: Option<AskingHold>,
}

impl Asked {
    /// Whether this rest is the turn that holds its process while asking.
    pub(super) fn holds(&self) -> bool {
        self._hold.is_some()
    }
}

/// A turn parked on asks its host answers: its process counts it as asking until [`Self::answer`] sends it its rest.
/// Dropped unanswered, the turn is mailed back abandoned, so its process ends it as one of its own messages.
pub(crate) struct HostParked {
    pub(super) pool: Arc<OwnerPool>,
    pub(super) who: ProcessId,
    /// The parked turn's own ask identity, under which its later work runs.
    pub(super) asked: super::process_drive::Answering,
    /// The turn and all it keeps are in the process's record ([`HostPark`]) under `asked`'s ask, which leaves with this.
    _record: AskerEntry,
}

/// The rest of a parked turn, checked out of its record and not yet mailed.
pub(super) struct Rest {
    turn: Box<YieldedTurn>,
    for_ask: Option<super::process_drive::AskId>,
    owed: Option<Owed>,
}

impl HostParked {
    /// The host's `replies`: the turn goes to the front of its process's mailbox, where its rest resumes with them.
    pub(crate) fn answer(self, replies: Vec<crate::resumable::IoReply>) {
        self.resume_with(Ok(replies));
    }

    /// The replies, or why answering them crashed.
    fn resume_with(mut self, replies: Result<Vec<crate::resumable::IoReply>, String>) {
        let Some(rest) = self.rest_of(replies) else { return };
        self.mail(rest);
    }

    /// The record stays: its process has this work until the rest is in its mailbox.
    pub(super) fn rest_of(&mut self, replies: Result<Vec<crate::resumable::IoReply>, String>) -> Option<Rest> {
        let (mut turn, for_ask, owed, hold) = self.check_out(true)?;
        // An answer that carries a failure is a failed answer, as one that crashed is.
        let failed = self.pool.trace.hops_on() && replies.as_ref().map_or(true, |replies| replies.iter().any(|reply| reply.answer.is_failure()));
        let outcome = if failed { super::hop::HopOutcome::Failed } else { super::hop::HopOutcome::Ok };
        // Accounted for only when every failed reply answers a call whose effect line declares a failure route; a
        // crashed answer is accounted for by nothing.
        let handled_by = replies.as_ref().ok().filter(|_| failed).and_then(|replies| {
            let mut routes = replies.iter().filter(|reply| reply.answer.is_failure()).map(|reply| {
                turn.continuation.pending.iter().find(|pending| pending.id == reply.id).and_then(|pending| match &pending.request {
                    crate::resumable::IoRequest::CallService { site, .. } => site.as_ref().and_then(|site| site.emit.failure.as_deref()),
                    _ => None,
                })
            });
            let first = routes.next().flatten()?;
            routes.all(|route| route.is_some()).then_some(first)
        });
        self.answer_hop(&turn, outcome, None, handled_by);
        turn.asked = Some(Asked { replies, _hold: hold });
        Some(Rest { turn: Box::new(turn), for_ask, owed })
    }

    /// `self` drops on return, so the record leaves after the rest is queued.
    pub(super) fn mail(self, rest: Rest) {
        // The ask's hold on the session the turn works for moves into the mailbox with its rest.
        self.pool.send_front(self.who.clone(), rest.turn, rest.for_ask, Deposit::Front, rest.owed);
    }

    /// The turn and what travels with its rest; with `answered`, the hold on its process too, which else the record's
    /// removal lets go. The wait for a tick ends here, ahead of the rest.
    fn check_out(&self, answered: bool) -> Option<(YieldedTurn, Option<super::process_drive::AskId>, Option<Owed>, Option<AskingHold>)> {
        let ask = self.asked.ask();
        let (turn, for_ask, owed, hold, wait) = self
            .pool
            .procs
            .with(&self.who, |proc| {
                let park = proc.host_parks.iter_mut().find(|park| park.ask == ask)?;
                let turn = park.turn.take()?;
                let hold = (answered && std::mem::take(&mut park.holds)).then(|| AskingHold { pool: Arc::clone(&self.pool), process: self.who.clone() });
                let (for_ask, owed, wait) = (park.for_ask.take(), park.owed.take(), park.wait.take().map(|(id, _)| id));
                if let Some(wait) = wait {
                    proc.waits.retain(|(id, _)| *id != wait);
                }
                Some((turn, for_ask, owed, hold, wait))
            })
            .flatten()?;
        if let Some(wait) = wait {
            self.pool.retract_frame_wait(&self.who, wait);
            self.pool.due_ticks.unawait(&ask);
        }
        let mut owed = owed;
        self.pool.owed_runs(&mut owed, &self.who);
        Some((turn, for_ask, owed, hold))
    }

    /// `None` once the turn left the record.
    pub(crate) fn holds_process(&self) -> Option<bool> {
        self.with_turn(|turn| turn.continuation.holds_process())
    }

    /// Run `f` on the parked turn, under its process's lock: `f` drops nothing. `None` once the turn left the record.
    pub(crate) fn with_turn<R>(&self, f: impl FnOnce(&mut YieldedTurn) -> R) -> Option<R> {
        let ask = self.asked.ask();
        self.pool.procs.with(&self.who, |proc| proc.host_parks.iter_mut().find(|park| park.ask == ask).and_then(|park| park.turn.as_mut()).map(f)).flatten()
    }

    /// Check the turn out of the record, to resume it or to run it off the lock; [`Self::put_turn`] gives it back.
    pub(crate) fn take_turn(&self) -> Option<YieldedTurn> {
        let ask = self.asked.ask();
        self.pool.procs.with(&self.who, |proc| proc.host_parks.iter_mut().find(|park| park.ask == ask).and_then(|park| park.turn.take())).flatten()
    }

    /// The park itself: what the record keeps for the turn's rest, then the turn.
    fn seat(&self, turn: YieldedTurn, holds: bool, for_ask: Option<super::process_drive::AskId>) {
        let ask = self.asked.ask();
        let owed = self.pool.procs.with(&self.who, |proc| {
            let park = proc.host_parks.iter_mut().find(|park| park.ask == ask)?;
            park.holds = holds;
            park.for_ask = for_ask;
            (!holds).then(|| park.owed.take()).flatten()
        });
        // Off this process's lock: the hold is counted in the session's mailbox.
        let mut owed = owed.flatten();
        if owed.is_some() {
            self.pool.owed_parks(&mut owed);
            let left = self.pool.procs.with(&self.who, |proc| match proc.host_parks.iter_mut().find(|park| park.ask == ask) {
                Some(park) => {
                    park.owed = owed.take();
                    None
                }
                None => owed.take(),
            });
            self.pool.let_go(left.flatten());
        }
        self.put_turn(turn);
    }

    fn put_turn(&self, mut turn: YieldedTurn) {
        let ask = self.asked.ask();
        let mut held = None;
        let left = self.pool.procs.with(&self.who, |proc| {
            let Some(park) = proc.host_parks.iter_mut().find(|park| park.ask == ask) else { return Some(turn) };
            park.session = turn.continuation.run.session().map(Arc::from);
            if park.ended && !turn.completion {
                turn.abandoned = true;
                held = turn.held.take();
            }
            park.turn = Some(turn);
            None
        });
        // Off the lock (EXEC-CONC-15).
        drop(held);
        drop(left);
    }

    /// The hop of the host's answer to the asks `turn` parked on, timed from its park; nothing while hops are off.
    fn answer_hop(&self, turn: &YieldedTurn, outcome: super::hop::HopOutcome, reason: Option<super::hop::HopReason>, handled_by: Option<&str>) {
        if !self.pool.trace.hops_on() {
            return;
        }
        let Some(kernel) = self.pool.kernel() else { return };
        // A park nobody stamped has no duration to report.
        let parked = Some(turn.parked_ns).filter(|&ns| ns != 0);
        // The call's effect line is named by its trait; the transition that holds it is not at hand here.
        let site = call_site(&turn.continuation.pending);
        let facts = super::hop::HopFacts { t_in_ns: parked, t_out_ns: parked.map(|_| super::hop::now_ns()), outcome, reason, declared_by: effect_of(site, None), handled_by, ..Default::default() };
        kernel.hop_of(super::hop::HopKind::Answer, turn.continuation.run.op(), super::hop::HopProcess::of(&self.who), facts);
    }

    pub(crate) fn join(self) -> LaterJoin {
        self.join_with(None)
    }

    fn join_with(self, answering: Option<HostAnswering>) -> LaterJoin {
        let waiting = Arc::new(orbital_core_base::sync::Mutex::new(LaterAnswers { left: 1, replies: Vec::new(), closed: None, answering, landing: None, ended: false }));
        LaterJoin { parked: self, waiting }
    }
}

impl Drop for HostParked {
    fn drop(&mut self) {
        // With the kernel or its runner gone nothing runs the mailbox: the turn drops with its record.
        if self.pool.program.upgrade().is_none() || self.pool.runner().is_none() {
            return;
        }
        let Some((mut turn, for_ask, owed, _)) = self.check_out(false) else { return };
        turn.abandoned = true;
        self.answer_hop(&turn, super::hop::HopOutcome::Dropped, Some(super::hop::HopReason::TurnAbandoned), None);
        // Ahead of ordinary mail, an end of its session included; the record lets the hold go after this, so nothing runs in between.
        self.pool.send_front(self.who.clone(), Box::new(turn), for_ask, Deposit::Front, owed);
    }
}

/// A process whose turn waits on host asks: its mailbox runs no other message, a call included, since that turn waits on
/// nobody's caller and its step is not over (EXEC-CONC-1).
pub(crate) struct AskingHold {
    pub(super) pool: Arc<OwnerPool>,
    pub(super) process: ProcessId,
}

impl Drop for AskingHold {
    fn drop(&mut self) {
        {
            self.pool.procs.with(&self.process, |proc| proc.asking = proc.asking.saturating_sub(1));
            self.pool.rest(&self.process);
        }
        self.pool.wake_process(&self.process);
        self.pool.ring_host();
    }
}

/// A turn of a process parked on host asks, in that process's own record.
pub(super) struct HostPark {
    pub(super) ask: super::process_drive::AskId,
    /// The works of the parked turn and of its process; the ask itself is added when read ([`OwnerPool::asker_origin`]).
    pub(super) origin: Origin,
    /// The wait a tick pass one of its asks asked for recorded, and the tick it waits for.
    pub(super) wait: Option<(u64, (String, String))>,
    /// The parked turn; `None` while its answer runs it off this lock or once it went to the mailbox.
    pub(super) turn: Option<YieldedTurn>,
    /// Its ask holds the process (EXEC-CONC-1); false once the rest took that hold.
    pub(super) holds: bool,
    /// What the turn's message was admitted under, for its rest.
    pub(super) for_ask: Option<super::process_drive::AskId>,
    /// The session the asking turn works for is not quiet until the ask is answered or dropped.
    pub(super) owed: Option<Owed>,
    /// The session the parked turn's run steps in; `None` for the program session, a step a viewer asked of it included.
    pub(super) session: Option<Arc<str>>,
    /// Its session ended while it waited.
    pub(super) ended: bool,
}

impl OwnerPool {
    /// `session` ends: each turn of its process parked on an ask that does not hold it is abandoned, as a turn parked on a
    /// call is ([`Self::abandon_parked_of`]): its waiter hears the end now and the answer only ends its frames.
    pub(super) fn abandon_host_parks_of(&self, session: &str) {
        let mut dropped = Vec::new();
        self.procs.each(|id, proc| {
            if id.of_session().is_none_or(|own| **own != *session) {
                return;
            }
            for park in proc.host_parks.iter_mut().filter(|park| !park.holds && !park.ended) {
                dropped.extend(park.end_wait());
            }
        });
        // Off the process's lock (EXEC-CONC-15).
        drop(dropped);
    }

    /// `session` ends and no caller waits for it: each turn another process runs for it, parked on a host ask that does
    /// not hold that process, is abandoned, as its parked calls are ([`Self::abandon_parked_of`]).
    pub(super) fn abandon_host_parks_run_for(&self, session: &str) {
        let mut dropped = Vec::new();
        self.procs.each(|id, proc| {
            if id.of_session().is_some_and(|own| **own == *session) {
                return;
            }
            for park in proc.host_parks.iter_mut().filter(|park| !park.holds && !park.ended && park.session.as_deref() == Some(session)) {
                dropped.extend(park.end_wait());
            }
        });
        // Off every process's lock (EXEC-CONC-15).
        drop(dropped);
    }
}

impl HostPark {
    /// Its session ended: its turn is abandoned, a host answer's route excepted; the returned hold is dropped off the lock.
    fn end_wait(&mut self) -> Option<super::process_drive::Held> {
        match self.turn.as_mut() {
            Some(turn) if turn.completion => None,
            Some(turn) => {
                self.ended = true;
                turn.abandoned = true;
                turn.held.take()
            }
            None => {
                self.ended = true;
                None
            }
        }
    }
}

impl Proc {
    /// Put `on` behind wait `wait` of `ask`'s turn; false when that turn is no longer parked under it.
    pub(super) fn extend_tick_wait(&mut self, ask: &super::process_drive::AskId, wait: u64, on: &[Work]) -> bool {
        if !self.host_parks.iter().any(|park| park.ask == *ask && park.wait.as_ref().is_some_and(|(id, _)| *id == wait)) {
            return false;
        }
        match self.waits.iter_mut().find(|(id, _)| *id == wait) {
            Some((_, works)) => works.extend_from_slice(on),
            None => self.waits.push((wait, on.to_vec())),
        }
        true
    }
}

/// The record of one ask: it leaves its process when this drops.
pub(super) struct AskerEntry {
    pool: Arc<OwnerPool>,
    ask: super::process_drive::AskId,
}

impl Drop for AskerEntry {
    fn drop(&mut self) {
        let Some(process) = self.ask.asker() else { return };
        let removed = self.pool.procs.with(process, |proc| {
            let at = proc.host_parks.iter().position(|park| park.ask == self.ask)?;
            let park = proc.host_parks.swap_remove(at);
            if let Some((id, _)) = &park.wait {
                proc.waits.retain(|(wait, _)| wait != id);
            }
            Some(park)
        });
        // The record drops off the lock, with whatever it still kept: an ask with no rest to send lets its holds go here.
        let Some(mut park) = removed.flatten() else { return };
        drop(park.turn.take());
        if let Some((id, _)) = park.wait.take() {
            self.pool.retract_frame_wait(process, id);
            self.pool.due_ticks.unawait(&self.ask);
        }
        self.pool.rest(process);
        drop(park.holds.then(|| AskingHold { pool: Arc::clone(&self.pool), process: process.clone() }));
        self.pool.let_go(park.owed.take());
    }
}

/// The process whose message waits on a host's synchronous answer `ask` until the guard drops.
pub(crate) struct HostAnswering {
    pool: Arc<OwnerPool>,
    process: ProcessId,
    ask: super::process_drive::AskId,
}

impl Drop for HostAnswering {
    fn drop(&mut self) {
        self.pool.procs.with(&self.process, |proc| {
            if let Some(at) = proc.answering.iter().position(|ask| *ask == self.ask) {
                proc.answering.swap_remove(at);
            }
        });
    }
}

impl OwnerPool {
    /// What a send made for `ask` is part of: the works of the turn parked on it and the ask itself when that turn waits
    /// for the answer in place, else what an unwaited send keeps of them (EXEC-CONC-14).
    pub(super) fn asker_origin(&self, ask: &super::process_drive::AskId) -> Option<Origin> {
        let origin = self.procs.with(ask.asker()?, |proc| proc.host_parks.iter().find(|park| park.ask == *ask).map(|park| park.origin.clone())).flatten()?;
        Some(match ask.sender() {
            super::process::Sender::Waits => origin.also(Work::Ask(ask.clone())),
            super::process::Sender::DoesNotWait => origin.for_unwaited_send(),
        })
    }

    /// `viewer`: who the asking turn's step runs as. The session held is the asking process's own, else that viewer's:
    /// a program or row turn that works for a session keeps that session until its ask is answered, as a parked turn does.
    pub(super) fn note_asking(self: &Arc<Self>, message: &crate::kernel::Turn<'_>, process: &ProcessId, ask: super::process_drive::AskId, viewer: Option<&str>) -> AskerEntry {
        let mut origin = message.origin();
        origin.join(&self.process_origin(process));
        let owed = process.of_session().map(|session| &**session).or(viewer).and_then(|session| self.procs.owed_by(session, process));
        let park = HostPark { ask: ask.clone(), origin, wait: None, turn: None, holds: false, for_ask: None, owed, session: None, ended: false };
        self.procs.with_or_new(process, |proc| proc.host_parks.push(park));
        AskerEntry { pool: Arc::clone(self), ask }
    }
}

impl crate::kernel::Turn<'_> {
    /// Mark the process whose message this turn runs as waiting on the host's synchronous answer `ask`, until the guard
    /// drops; `None` off a scheduler turn.
    pub(crate) fn answering_host(&self, ask: super::process_drive::AskId) -> Option<HostAnswering> {
        let pool = &self.kernel().owners;
        let process = self.own_mailbox()?.process.clone();
        pool.procs.with_or_new(&process, |proc| proc.answering.push(ask.clone()));
        Some(HostAnswering { pool: Arc::clone(pool), process, ask })
    }
}

/// What a hop calls the first ask a turn parked on.
fn ask_name(request: &crate::resumable::IoRequest) -> &'static str {
    use crate::resumable::IoRequest;
    match request {
        request if request.is_row_ask() => "rows",
        IoRequest::CallService { .. } | IoRequest::CancelCall { .. } => "service",
        IoRequest::Os { .. } => "os",
        IoRequest::Guest { .. } | IoRequest::GuestWork { .. } => "guest",
        _ => "host",
    }
}

/// The first call site carried among `asks`.
fn call_site(asks: &[crate::resumable::PendingRequest]) -> Option<&crate::resumable::CallSite> {
    use crate::resumable::IoRequest;
    asks.iter().find_map(|pending| match &pending.request {
        IoRequest::CallService { site, .. }
        | IoRequest::Substrate { site, .. }
        | IoRequest::Guest { site, .. }
        | IoRequest::GuestWork { site, .. }
        | IoRequest::Os { site, .. } => site.as_ref(),
        IoRequest::Deliver { site, .. } => Some(site),
        IoRequest::ReadRow { .. }
        | IoRequest::ListRows { .. }
        | IoRequest::QueryRows { .. }
        | IoRequest::WriteRows { .. }
        | IoRequest::CommitRows { .. }
        | IoRequest::CreateRow { .. }
        | IoRequest::WriteRow { .. }
        | IoRequest::DeleteRow { .. }
        | IoRequest::CancelCall { .. }
        | IoRequest::PageFacts { .. }
        | IoRequest::Prompt { .. }
        | IoRequest::Embed { .. }
        | IoRequest::Tab { .. }
        | IoRequest::Secret { .. }
        | IoRequest::SecretSet { .. }
        | IoRequest::SecretRotate { .. }
        | IoRequest::Random { .. }
        | IoRequest::Clock
        | IoRequest::Sealed { .. }
        | IoRequest::CredentialStatus { .. }
        | IoRequest::CredentialForget { .. }
        | IoRequest::CredentialConnect { .. }
        | IoRequest::CredentialStoreList
        | IoRequest::CredentialEnvTails { .. }
        | IoRequest::CredentialStoreRead { .. }
        | IoRequest::CredentialStoreWrite { .. }
        | IoRequest::CredentialStoreRemove { .. }
        | IoRequest::CredentialStoreRotate
        | IoRequest::CredentialModeRead
        | IoRequest::CredentialModeWrite { .. } => None,
    })
}

/// The effect line that made a host ask, with the route `event` its answer takes; none without a call site.
fn effect_of<'a>(site: Option<&'a crate::resumable::CallSite>, event: Option<&'a str>) -> super::hop::DeclaredByRef<'a> {
    site.map_or_else(Default::default, |s| super::hop::DeclaredByRef { kind: super::hop::DeclaredKind::Effect, trait_name: Some(&s.trait_name), event, ..Default::default() })
}

impl RuntimeKernel {
    /// [`OwnerPool::abandon_host_parks_of`], for the session's end.
    pub(in crate::kernel) fn abandon_host_parks_of(&self, session: &str) {
        self.owners.abandon_host_parks_of(session);
    }

    /// The hop of a turn parking on host asks, at the instant it parked; nothing while hops are off.
    fn ask_hop(&self, turn: &YieldedTurn, who: &ProcessId, name: Option<&'static str>) {
        if self.hop_clock().is_none() {
            return;
        }
        let facts = super::hop::HopFacts { name, t_in_ns: Some(turn.parked_ns).filter(|&ns| ns != 0), outcome: super::hop::HopOutcome::Parked, declared_by: effect_of(call_site(&turn.continuation.pending), None), ..Default::default() };
        self.hop_of(super::hop::HopKind::Ask, turn.continuation.run.op(), super::hop::HopProcess::of(who), facts);
    }

    /// Park `turn`, whose dispatch waits on `requests`, host asks a scheduler thread does not answer in place (S9, one way
    /// to wait): its process keeps its turn, the asks are answered on the I/O pool, or on this thread by a kernel with
    /// none and no host to hand them to, in the turn's own scope, and the turn goes to the front of its mailbox with the
    /// replies.
    pub(crate) fn park_on_host_asks(&self, message: &super::Turn<'_>, mut turn: YieldedTurn, frame: Option<String>, requests: Vec<crate::resumable::PendingRequest>) {
        let pool = Arc::clone(&self.owners);
        let who = frame.map_or_else(|| message.running_process(), |frame| ProcessId::store_call(&frame));
        let kernel = self.self_ref.read().clone().and_then(|own| own.upgrade());
        // Let go by the rest, or by the record when none is sent.
        pool.procs.with_or_new(&who, |proc| proc.asking += 1);
        turn.origin.join(&message.origin());
        turn.parked_ns = self.hop_clock().unwrap_or(0);
        self.ask_hop(&turn, &who, requests.first().map(|pending| ask_name(&pending.request)));
        ParkCounts::note(&pool.parks.on_host_asks);
        // A due tick's chain goes on as this turn's rest: the tick stays open until that rest ends.
        message.note_rest(turn.continuation.dispatch_id(), true);
        let pool_id = pool.id();
        // Held until the turn is back in its mailbox, so a calling-thread drain does not read the pool as idle.
        let landing = landing_on(&pool);
        let ask = super::process_drive::AskId::of_parked(who.clone());
        let asked = super::process_drive::Answering::of(ask.clone(), turn.continuation.dispatch_id(), Some(pool_id), true);
        // Parked before the asks are handed to a thread: a refused hand-over drops it, which ends the turn.
        let record = pool.note_asking(message, &who, ask.clone(), turn.continuation.run.step_viewer().map(|viewer| &**viewer));
        let parked = HostParked { pool, who, asked, _record: record };
        parked.seat(turn, true, admitted_for(message));
        let answer = move |parked: HostParked| {
            parked.pool.procs.with_or_new(&parked.who, |proc| proc.answering.push(ask.clone()));
            let answering = HostAnswering { pool: Arc::clone(&parked.pool), process: parked.who.clone(), ask: ask.clone() };
            let runs = crate::resumable::ask_runs(requests);
            if let Some(kernel) = kernel.as_deref().filter(|_| runs.iter().any(|run| matches!(run, AskRun::Later(_)))) {
                join_later(kernel, parked, &runs, answering);
                return;
            }
            let mut taken = parked.take_turn();
            let replies = contained(|| {
                let (Some(kernel), Some(turn)) = (kernel.as_deref(), taken.as_mut()) else { return Vec::new() };
                let Some(held) = turn.held.as_mut() else { return Vec::new() };
                runs.iter()
                    .flat_map(|run| match run {
                        AskRun::Answered(now) => held.answer_asks(kernel, &turn.continuation, now, ask.clone(), pool_id),
                        AskRun::Later(_) => Vec::new(),
                    })
                    .collect()
            });
            if let Some(turn) = taken {
                parked.put_turn(turn);
            }
            drop(answering);
            parked.resume_with(replies);
        };
        // One value, so a refused hand-over drops the turn, which mails it back, before its landing.
        let held = (parked, landing);
        let answered = move || {
            let held = held;
            let (parked, landing) = held;
            answer(parked);
            drop(landing);
        };
        // Its asks may wait on a dispatch whose store reads need the I/O pool (G-ORBITAL-CORE-368).
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Err(error) = crate::os_host::workers::Workers::waiting().submit(answered) {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, %error, "the dispatch lane refused a parked turn's host asks; the turn ends");
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        answered();
    }

    /// Park `turn`, whose dispatch waits on `requests` the host answers (its flight hands them over), as a turn parked on
    /// the I/O pool's answers is: its process counts it as asking and admits nothing but its rest ([`AskingHold`]). The
    /// host's replies come through [`HostParked::answer`], which puts the turn at the front of its mailbox.
    pub(crate) fn park_for_host(&self, message: &super::Turn<'_>, mut turn: YieldedTurn, frame: Option<String>, holds: bool) -> HostParked {
        let pool = Arc::clone(&self.owners);
        let who = frame.map_or_else(|| message.running_process(), |frame| ProcessId::store_call(&frame));
        // Only an unkeyed ask holds the process; a keyed one leaves it free (EXEC-CONC-1).
        if holds {
            pool.procs.with_or_new(&who, |proc| proc.asking += 1);
        }
        turn.origin.join(&message.origin());
        turn.parked_ns = self.hop_clock().unwrap_or(0);
        self.ask_hop(&turn, &who, None);
        ParkCounts::note(&pool.parks.on_host_asks);
        message.note_rest(turn.continuation.dispatch_id(), true);
        let asked = super::process_drive::Answering::of(super::process_drive::AskId::of_parked(who.clone()), turn.continuation.dispatch_id(), Some(pool.id()), true).for_host(turn.held.as_ref().and_then(|held| held.token));
        let record = pool.note_asking(message, &who, asked.ask(), turn.continuation.run.step_viewer().map(|viewer| &**viewer));
        let parked = HostParked { pool, who, asked, _record: record };
        parked.seat(turn, holds, admitted_for(message));
        parked
    }
}
