//! The waits a host's thread outside any turn makes, each by serving the scheduler's runnable turns (EXEC-CONC-9a). The one
//! serve they all end in ([`super::serve::serve_until`]) refuses a caller inside a turn ([`outside_turn`]), and only this
//! module can sleep on a call's [`Bell`].

use super::driven::{Drained, DrivenLane};
use super::serve::{serve_until, OnIdle, Served};
use crate::kernel::call::Down;
use crate::kernel::call::{CallSlot, Callee, State, Wake};
#[cfg(feature = "std")]
use crate::kernel::mount_barrier::{MountLineage, Until};
use crate::kernel::owners::{ChildWait, OwnerPool};
use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart, ViewerReply};
use crate::kernel::{KernelError, RuntimeKernel, Turn};
use crate::resumable::{DispatchError, DispatchOutcomes, Progress};
use orbital_core_base::sync::{Condvar, MutexGuard};
use std::sync::Arc;

/// Refuses `what` from inside a turn, which waits for nothing: it parks and resumes through its mailbox (EXEC-CONC-9a).
pub(crate) fn outside_turn(what: &str) -> Result<(), KernelError> {
    if super::in_turn() {
        return Err(KernelError::SelfWait(format!("{what} was entered from inside a turn")));
    }
    Ok(())
}

/// The condition variable a call's fill rings. Any code may ring it; only this module sleeps on it.
pub(crate) struct Bell(Condvar);

impl Bell {
    pub(crate) fn new() -> Self {
        Bell(Condvar::new())
    }

    pub(crate) fn notify_all(&self) {
        self.0.notify_all();
    }

    fn sleep<T>(&self, state: &mut MutexGuard<'_, State<T>>) {
        self.0.wait(state);
    }
}

/// What ended one [`CallSlot::wait_landed_or_poked_before`].
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Woke {
    Landed,
    TimedOut,
}

impl<T> CallSlot<T> {
    /// Wait in place until the reply has landed, leaving it in the slot: for callers that read it with [`Self::reply`].
    pub(super) fn wait_landed(&self) {
        let (state, bell) = self.watched();
        let mut state = state.lock();
        while !state.landed() {
            bell.sleep(&mut state);
        }
    }

    /// Wait for the reply until `deadline`, then end the call with [`Down::Timeout`].
    #[cfg(feature = "std")]
    fn wait_landed_or_poked_before(&self, deadline: Option<orbital_core_base::time_util::Instant>) -> Woke {
        {
            let (state, bell) = self.watched();
            let mut state = state.lock();
            while !state.landed() {
                match deadline {
                    None => bell.sleep(&mut state),
                    Some(deadline) => {
                        let now = orbital_core_base::time_util::instant_now();
                        if now >= deadline {
                            break;
                        }
                        bell.0.wait_for(&mut state, deadline - now);
                    }
                }
            }
            if state.landed() {
                return Woke::Landed;
            }
        }
        self.fill(Err(Down::Timeout));
        Woke::TimedOut
    }

    /// Wait in place for the reply and take it: for the one caller that owns the answer.
    pub(crate) fn wait(&self) -> Result<T, Down> {
        let (state, bell) = self.watched();
        let mut state = state.lock();
        loop {
            if let Some(reply) = state.take_reply() {
                return reply;
            }
            bell.sleep(&mut state);
        }
    }

    /// As [`Self::wait`], ending the call with [`Down::Timeout`] once `timeout` has passed with no reply.
    #[cfg(test)]
    pub(crate) fn wait_for(&self, timeout: std::time::Duration) -> Result<T, Down> {
        let deadline = orbital_core_base::time_util::instant_now() + timeout;
        {
            let (state, bell) = self.watched();
            let mut state = state.lock();
            loop {
                if let Some(reply) = state.take_reply() {
                    return reply;
                }
                let now = orbital_core_base::time_util::instant_now();
                if now >= deadline {
                    break;
                }
                bell.0.wait_for(&mut state, deadline - now);
            }
        }
        self.fill(Err(Down::Timeout));
        self.watched().0.lock().take_reply().unwrap_or(Err(Down::Timeout))
    }
}

/// A host thread's wait for a call's reply, which it takes: the entry of a dispatch's `ViewerReply::wait`.
pub(in crate::kernel) fn wait_for_reply<T>(pool: Option<&Arc<OwnerPool>>, slot: &CallSlot<T>) -> Result<Result<T, Down>, KernelError> {
    outside_turn("a dispatch's reply")?;
    if !slot.ready() {
        wait_on_host(pool, || slot.ready(), |wake| slot.when_ready(wake), || slot.wait_landed())?;
    } else if let Some(pool) = pool {
        // The drains are woken as a registration on a landed slot would wake them, with nothing boxed.
        let _ = pool.with_here_queue(DrivenLane::wake);
    }
    Ok(slot.wait())
}

/// Held by every message one registration sends an owner; the last holder let go, run or dropped unrun, answers.
pub(crate) struct OwnersAnswer(Arc<CallSlot<()>>);

impl OwnersAnswer {
    /// The holder the messages share, and the slot it answers.
    pub(in crate::kernel) fn pair() -> (Arc<Self>, Arc<CallSlot<()>>) {
        let slot = Arc::new(CallSlot::new("the owners' answer to a registration".to_string(), None));
        (Arc::new(OwnersAnswer(Arc::clone(&slot))), slot)
    }
}

impl Drop for OwnersAnswer {
    fn drop(&mut self) {
        self.0.fill(Ok(()));
    }
}

impl RuntimeKernel {
    /// Wait for [`OwnersAnswer`], running the calling-thread scheduler meanwhile; a wait nothing runnable can end is
    /// refused, never slept on. A turn waits for nothing: what it sent runs ahead of each owner's other mail.
    pub(in crate::kernel) fn wait_for_owners(&self, answered: &Arc<CallSlot<()>>) -> Result<(), KernelError> {
        if answered.ready() || super::in_turn() {
            return Ok(());
        }
        // An owner's judgement makes no ask, so the thread that answers asks may block for it.
        let what = "the owners' answer to a registration";
        wait_woken(self.owner_pool(), OnIdle::Hears(what), what, || answered.ready(), |wake| answered.when_ready(wake), || answered.wait_landed())
    }

    /// What `start` tells its callback, waited for as a host waits for a reply: refused inside a turn unless it is
    /// already there, and the calling-thread scheduler is served meanwhile.
    pub fn told_to_host<T: Send + 'static>(&self, start: impl FnOnce(Box<dyn FnOnce(T) + Send>)) -> Result<T, KernelError> {
        let slot = Arc::new(CallSlot::new("a host's wait for an answer".to_string(), None));
        let told = Callee::new(Arc::clone(&slot), "the answer was dropped before it was told", "telling the answer panicked");
        start(Box::new(move |answer| told.answer(Ok(answer))));
        let landed = if slot.ready() { slot.wait() } else { wait_for_reply(Some(self.owner_pool()), &slot)? };
        landed.map_err(|down| KernelError::Internal(down.to_string()))
    }
}

/// A host thread's wait for a session's asked-for end (P-058 L8).
pub(in crate::kernel) fn wait_for_session_end(pool: &Arc<OwnerPool>, ended: &Arc<CallSlot<()>>) -> Result<(), KernelError> {
    wait_in_place_woken(pool, "a session's asked-for end", || ended.ready(), |wake| ended.when_ready(wake), || ended.wait_landed())
}

/// On the calling-thread scheduler a send runs nothing: the sender that waits for its message to have run drains until
/// `ran` holds (EXEC-CONC-2).
pub(crate) fn drain_here_until(pool: &OwnerPool, ran: impl Fn() -> bool) -> Result<(), KernelError> {
    serve_until(Some(pool), &ran, OnIdle::Return).map(|_| ())
}

/// A wait no turn can park for. A reply already in is taken. The calling-thread scheduler runs what is runnable until
/// `ready`, and a reply nothing runnable can land is a wait on itself, refused; a host's thread, which serves no
/// mailbox, blocks in `block` (EXEC-CONC-2). A scheduler thread never reaches it: every turn parks on a reply.
fn wait_in_place(pool: Option<&OwnerPool>, on_idle: OnIdle<'_>, ready: impl Fn() -> bool, block: impl FnOnce()) -> Result<(), KernelError> {
    if serve_until(pool, &ready, on_idle)? == Served::Idle {
        block();
    }
    Ok(())
}

/// What a host sent answers in `slot`: its thread runs what is runnable here and never waits for an owner that is parked
/// or held, so `None` is work that is sent and still to run.
pub(in crate::kernel) fn run_sent<T>(pool: &OwnerPool, slot: &CallSlot<T>) -> Result<Option<Result<T, Down>>, KernelError> {
    drain_here_until(pool, || slot.ready())?;
    Ok(slot.take())
}

/// A wake of `pool`'s calling-thread queue: registered on whatever a drain awaits, so a fill off any turn is heard.
pub(crate) fn queue_wake(pool: &Arc<OwnerPool>) -> Wake {
    let pool = Arc::downgrade(pool);
    Box::new(move || {
        if let Some(pool) = pool.upgrade() {
            // No calling-thread queue is no drain to wake.
            let _ = pool.with_here_queue(DrivenLane::wake);
        }
    })
}

/// [`wait_in_place`] whose drain also wakes when what `wake_by` watches is filled off any turn. The calling-thread
/// scheduler first runs what is runnable without sleeping, and the wake is registered only for a reply still out.
pub(super) fn wait_in_place_woken(pool: &Arc<OwnerPool>, what: &str, ready: impl Fn() -> bool, wake_by: impl FnOnce(Wake), block: impl FnOnce()) -> Result<(), KernelError> {
    wait_woken(pool, OnIdle::Refuse(what), what, ready, wake_by, block)
}

/// [`wait_in_place_woken`] for a drive, whose reply an ask also ends.
pub(super) fn wait_for_notice(pool: &Arc<OwnerPool>, ready: impl Fn() -> bool, wake_by: impl FnOnce(Wake), block: impl FnOnce()) -> Result<(), KernelError> {
    wait_woken(pool, OnIdle::Hears("the dispatch"), "the dispatch", ready, wake_by, block)
}

fn wait_woken(pool: &Arc<OwnerPool>, on_idle: OnIdle<'_>, what: &str, ready: impl Fn() -> bool, wake_by: impl FnOnce(Wake), block: impl FnOnce()) -> Result<(), KernelError> {
    outside_turn(what)?;
    if ready() {
        return Ok(());
    }
    if !pool.threads() && pool.with_here_queue(|queue| queue.drain_runnable(&ready)) == Some(Drained::Ready) {
        return Ok(());
    }
    wake_by(queue_wake(pool));
    wait_in_place(Some(pool), on_idle, ready, block)
}

/// [`wait_in_place`] for a reply a host's own thread may still land (a dispatch's, a deferred ask's completion closing a
/// lineage ticket): the host's thread serves the calling-thread scheduler until `ready`, woken by each offer and by
/// `wake_by`, and sleeps in `block` only where scheduler threads (or no pool) serve.
fn wait_on_host(pool: Option<&Arc<OwnerPool>>, ready: impl Fn() -> bool, wake_by: impl FnOnce(Wake), block: impl FnOnce()) -> Result<(), KernelError> {
    if let Some(pool) = pool {
        wake_by(queue_wake(pool));
    }
    serve_until(pool.map(|pool| &**pool), &ready, OnIdle::Block(Box::new(block))).map(|_| ())
}

/// The door a host's thread outside any turn sends its entries through and waits at; built only by [`Turn::host_entry`].
pub(in crate::kernel) struct HostEntry<'a, 'k> {
    turn: &'a Turn<'k>,
}

/// Where an entry's body leaves its value for the thread that waits on the entry.
pub(in crate::kernel) type EntryValue<R> = Arc<std::sync::Mutex<Option<R>>>;

pub(in crate::kernel) fn keep_value<R>(slot: &EntryValue<R>, value: R) -> Progress<DispatchOutcomes> {
    *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value);
    Progress::Done(Vec::new())
}

pub(in crate::kernel) fn take_value<R>(slot: &EntryValue<R>) -> Result<R, KernelError> {
    let taken = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    taken.ok_or_else(|| KernelError::Internal("an entry ended before it made its value".to_string()))
}

impl<'k> Turn<'k> {
    /// Refused from inside a turn, before anything is sent (EXEC-CONC-9a).
    pub(in crate::kernel) fn host_entry(&self) -> Result<HostEntry<'_, 'k>, KernelError> {
        outside_turn("the dispatch")?;
        Ok(HostEntry { turn: self })
    }

    /// The one wait a drive makes, for a host's thread outside any turn (EXEC-CONC-9a).
    pub(in crate::kernel) fn wait_as_host(&self, waits: &[ChildWait]) -> Result<(), KernelError> {
        wait_for_a_child(&self.kernel().owners, waits)
    }
}

impl HostEntry<'_, '_> {
    /// Run the dispatch `start` begins to its end for a host's thread: a message to the program's mailbox, run in turns
    /// bounded at [`crate::kernel::owners::UNITS_PER_TURN`] units by the calling-thread scheduler while this thread drains
    /// until the reply lands; the kernel answers its asks itself. An entry nothing could answer while its caller waits (its own
    /// turn holds the program's process, a step of this kernel runs on this thread) is refused, never run in place. A
    /// kernel a host's own threads serve takes the same send and waits on the reply.
    pub(in crate::kernel) fn run(
        &self,
        name: DispatchName,
        start: impl for<'t> FnOnce(&Turn<'t>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static,
    ) -> Result<DispatchOutcomes, KernelError> {
        self.run_to(None, name, start)
    }

    /// [`Self::run`] for an entry addressed to `trait_name`'s keyed `row`: the message goes to that row's process
    /// (P-058 L8b).
    pub(in crate::kernel) fn run_to(
        &self,
        target: Option<(&str, &str)>,
        name: DispatchName,
        start: impl for<'t> FnOnce(&Turn<'t>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static,
    ) -> Result<DispatchOutcomes, KernelError> {
        let (program, reply) = self.turn.send_entry_to(target, |prologue| DispatchStart::new(name, move |turn| prologue.enter(turn, start)))?;
        await_served_entry(&program, reply).map_err(RuntimeKernel::kernel_error)
    }

    /// [`Self::run_to`] for an event whose work takes the trait and event back ([`DispatchStart::event`]).
    pub(in crate::kernel) fn event(
        &self,
        target: Option<(&str, &str)>,
        trait_name: String,
        event: String,
        start: impl for<'t> FnOnce(&Turn<'t>, String, String) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static,
    ) -> Result<DispatchOutcomes, KernelError> {
        let (program, reply) = self.turn.send_entry_to(target, |prologue| {
            DispatchStart::event(trait_name, event, move |turn, trait_name, event| prologue.enter(turn, move |entered| start(entered, trait_name, event)))
        })?;
        await_served_entry(&program, reply).map_err(RuntimeKernel::kernel_error)
    }

    /// [`Self::run`] for a tick whose work takes the trait and tick back ([`DispatchStart::tick`]).
    pub(in crate::kernel) fn tick(
        &self,
        trait_name: String,
        tick: String,
        start: impl for<'t> FnOnce(&Turn<'t>, String, String) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static,
    ) -> Result<DispatchOutcomes, KernelError> {
        let (program, reply) = self.turn.send_entry_to(None, |prologue| {
            DispatchStart::tick(trait_name, tick, move |turn, trait_name, tick| prologue.enter(turn, move |entered| start(entered, trait_name, tick)))
        })?;
        await_served_entry(&program, reply).map_err(RuntimeKernel::kernel_error)
    }

    /// Run `body`, one step of the program that ends with its value, as a message of the program's mailbox like
    /// [`Self::run`] and give that value back: a process event, a tick, the first or last part of a client leg.
    pub(in crate::kernel) fn value<R: Send + 'static>(
        &self,
        name: DispatchName,
        body: impl for<'t> FnOnce(&Turn<'t>) -> Result<R, KernelError> + Send + 'static,
    ) -> Result<R, KernelError> {
        let slot: EntryValue<R> = Arc::default();
        let put = Arc::clone(&slot);
        self.run(name, move |turn| {
            let value = body(turn)?;
            Ok(keep_value(&put, value))
        })?;
        take_value(&slot)
    }

    /// [`Self::value`] for an event's body that takes the trait and event back.
    pub(in crate::kernel) fn value_event<R: Send + 'static>(
        &self,
        trait_name: String,
        event: String,
        body: impl for<'t> FnOnce(&Turn<'t>, String, String) -> Result<R, KernelError> + Send + 'static,
    ) -> Result<R, KernelError> {
        let slot: EntryValue<R> = Arc::default();
        let put = Arc::clone(&slot);
        self.event(None, trait_name, event, move |turn, trait_name, event| {
            let value = body(turn, trait_name, event)?;
            Ok(keep_value(&put, value))
        })?;
        take_value(&slot)
    }
}

/// Scopes one unit, which runs whole and waits for nothing: it sends its calls and suspends.
pub(in crate::kernel) fn atomic_unit<R>(f: impl FnOnce() -> R) -> R {
    let _unit = super::atomic_unit_scope();
    f()
}

/// A host thread's wait until `until` holds for `lineage` (EXEC-SEED-7).
#[cfg(feature = "std")]
pub(in crate::kernel) fn wait_for_lineage(pool: &Arc<OwnerPool>, lineage: &MountLineage, until: Until) -> Result<(), KernelError> {
    let landed = Arc::new(CallSlot::<()>::new("a mount lineage settling".to_string(), None));
    let signal = Arc::clone(&landed);
    lineage.when(until, Box::new(move || signal.fill(Ok(()))));
    wait_on_host(Some(pool), || landed.ready(), |wake| landed.when_ready(wake), || landed.wait_landed())
}

/// An answer's timeout as the clock sends it to the scheduler: the fill runs the slot's wakes, off the clock thread.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct TimedOut<T>(std::sync::Weak<CallSlot<T>>);

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl<T: Send + 'static> super::Runnable for TimedOut<T> {
    fn turn(&self) -> super::TurnEnd {
        if let Some(slot) = self.0.upgrade() {
            slot.fill(Err(Down::Timeout));
        }
        super::TurnEnd::Empty
    }

    fn label(&self) -> String {
        "answer-timeout".to_string()
    }

    // No scheduler thread will run this turn, so the waiter is told that here rather than left waiting.
    fn abandoned(&self) {
        if let Some(slot) = self.0.upgrade() {
            let why = "no scheduler thread ran an answer's timeout";
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "{why}");
            slot.fill(Err(Down::Crashed(why.to_string())));
        }
    }
}

/// A host thread's wait for a delivery's answer slot, filled with [`Down::Timeout`] by an entry of the scheduler's
/// deadline table once `timeout` passes (EXEC-INBOUND-1).
#[cfg(feature = "std")]
pub(in crate::kernel) fn wait_for_answer<T: Send + 'static>(pool: Option<&Arc<OwnerPool>>, slot: &Arc<CallSlot<T>>, timeout: Option<std::time::Duration>) -> Result<(), KernelError> {
    #[cfg(not(target_arch = "wasm32"))]
    let deadline = {
        if let Some(timeout) = timeout {
            let ran_out: super::Ready = Arc::new(TimedOut(Arc::downgrade(slot)));
            super::clock::Clock::shared().after(timeout, super::clock::Timer::Answer(ran_out));
        }
        None
    };
    // No clock thread: the blocked wait keeps the instant itself.
    #[cfg(target_arch = "wasm32")]
    let deadline = timeout.map(|limit| orbital_core_base::time_util::instant_now() + limit);
    wait_on_host(pool, || slot.ready(), |wake| slot.when_ready(wake), || {
        slot.wait_landed_or_poked_before(deadline);
    })
}

/// An outermost drive's wait for the first of its parked children's replies (EXEC-CONC-1a).
fn wait_for_a_child(pool: &Arc<OwnerPool>, waits: &[ChildWait]) -> Result<(), KernelError> {
    let landed = Arc::new(CallSlot::<()>::new("a run's wait on its children".to_string(), None));
    let signal = Arc::clone(&landed);
    RuntimeKernel::when_a_child_ready(waits, Box::new(move || signal.fill(Ok(()))));
    wait_in_place_woken(pool, "a run's wait on its children", || landed.ready(), |wake| landed.when_ready(wake), || landed.wait_landed())
}

/// The result of a dispatch sent to the Program mailbox of a kernel a host serves: a pool run by the calling thread is
/// drained for on this thread until the reply lands, a pool of scheduler threads is waited on.
fn await_served_entry(kernel: &RuntimeKernel, reply: ViewerReply) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    let pool = kernel.owner_pool();
    if let Err(refused) = wait_in_place_woken(pool, "the dispatch", || reply.ready(), |wake| (reply.landing())(wake), || {}) {
        pool.withdraw(&reply);
        return Err(refused.into());
    }
    reply.wait()
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::super::{Runnable, TurnEnd};
    use super::*;
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    use super::super::clock::Clock;
    use crate::config::KernelConfig;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::mount_barrier::LineageTicket;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::mpsc;
    use std::time::Duration;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER))
    }

    /// `cond`, telling `seen` after each look. A wait looks once on entry and once under the queue's lock; after the
    /// second look an offer or a wake, which take that lock, lands only once the waiter is asleep.
    fn looked(cond: impl Fn() -> bool, seen: mpsc::Sender<()>) -> impl Fn() -> bool {
        move || {
            let held = cond();
            let _ = seen.send(());
            held
        }
    }

    fn asleep(seen: &mpsc::Receiver<()>) {
        for _ in 0..2 {
            seen.recv_timeout(Duration::from_secs(5)).expect("the waiter never looked");
        }
    }

    struct Fills(Arc<CallSlot<()>>);

    impl Runnable for Fills {
        fn turn(&self) -> TurnEnd {
            self.0.fill(Ok(()));
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "fills".to_string()
        }
        fn abandoned(&self) {}
    }

    #[test]
    fn an_offer_made_after_the_queue_went_idle_is_run_by_the_waiting_host_thread() {
        let kernel = kernel();
        let pool = Arc::clone(kernel.owner_pool());
        let slot = Arc::new(CallSlot::<()>::new("the probe".to_string(), None));
        let (seen, looks) = mpsc::channel();
        let (told, done) = mpsc::channel();
        let (waiting, awaited) = (Arc::clone(&pool), Arc::clone(&slot));
        std::thread::spawn(move || {
            let waited = wait_on_host(Some(&waiting), looked(|| awaited.ready(), seen), |wake| awaited.when_ready(wake), || awaited.wait_landed());
            told.send(waited.is_ok())
        });
        asleep(&looks);
        pool.with_here_queue(|queue| queue.offer(Arc::new(Fills(Arc::clone(&slot))))).expect("a calling-thread queue");
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true), "the offered run was never run");
    }

    /// Says when the queue has dropped it: the drop comes under the queue's lock, so an offer made after it is told lands
    /// only once the waiter has looked at an empty queue.
    struct Dropped(mpsc::Sender<()>);

    impl Runnable for Dropped {
        fn turn(&self) -> TurnEnd {
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "dropped".to_string()
        }
        fn abandoned(&self) {}
    }

    impl Drop for Dropped {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn a_reply_wait_serves_work_offered_after_the_queue_went_idle() {
        let kernel = kernel();
        let pool = Arc::clone(kernel.owner_pool());
        let slot = Arc::new(CallSlot::<()>::new("the probe".to_string(), None));
        let (dropped, idle) = mpsc::channel();
        pool.with_here_queue(|queue| queue.offer(Arc::new(Dropped(dropped)))).expect("a calling-thread queue");
        let (told, done) = mpsc::channel();
        let (waiting, awaited) = (Arc::clone(&pool), Arc::clone(&slot));
        std::thread::spawn(move || told.send(matches!(wait_for_reply(Some(&waiting), &awaited), Ok(Ok(())))));
        idle.recv_timeout(Duration::from_secs(5)).expect("the waiter never served the queue");
        pool.with_here_queue(|queue| queue.offer(Arc::new(Fills(Arc::clone(&slot))))).expect("a calling-thread queue");
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true), "the offered run was never run");
    }

    #[test]
    fn control_a_reply_already_landed_returns_without_serving() {
        let kernel = kernel();
        let pool = Arc::clone(kernel.owner_pool());
        let slot = Arc::new(CallSlot::<()>::new("the probe".to_string(), None));
        slot.fill(Ok(()));
        let (dropped, ran) = mpsc::channel();
        pool.with_here_queue(|queue| queue.offer(Arc::new(Dropped(dropped)))).expect("a calling-thread queue");
        let (told, done) = mpsc::channel();
        let waiting = Arc::clone(&pool);
        std::thread::spawn(move || told.send(matches!(wait_for_reply(Some(&waiting), &slot), Ok(Ok(())))));
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true));
        assert!(ran.try_recv().is_err(), "a landed reply's wait served the queue");
    }

    #[test]
    fn a_lineage_settled_while_the_host_thread_sleeps_wakes_it() {
        let kernel = kernel();
        let pool = Arc::clone(kernel.owner_pool());
        let lineage = Arc::new(MountLineage::default());
        let ticket: LineageTicket = lineage.ticket();
        // A raw run held elsewhere: the queue has something to sleep on.
        let hold = pool.with_here_queue(DrivenLane::held).expect("a calling-thread queue");
        let (seen, looks) = mpsc::channel();
        let (told, done) = mpsc::channel();
        let (waiting, awaited) = (Arc::clone(&pool), Arc::clone(&lineage));
        std::thread::spawn(move || {
            let waited = wait_on_host(Some(&waiting), looked(|| awaited.open_tickets() == 0, seen), |wake| awaited.when_settled(wake), || {});
            told.send(waited.is_ok())
        });
        asleep(&looks);
        drop(ticket);
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true), "the settled lineage woke nobody");
        pool.with_here_queue(|queue| queue.released(hold));
    }

    #[test]
    fn a_child_answer_while_the_host_thread_sleeps_wakes_it() {
        let kernel = kernel();
        let pool = Arc::clone(kernel.owner_pool());
        let child = Arc::new(CallSlot::<()>::new("a child".to_string(), None));
        let hold = pool.with_here_queue(DrivenLane::held).expect("a calling-thread queue");
        let (seen, looks) = mpsc::channel();
        let (told, done) = mpsc::channel();
        let (waiting, awaited) = (Arc::clone(&pool), Arc::clone(&child));
        std::thread::spawn(move || {
            let waited = wait_in_place_woken(&waiting, "the probe", looked(|| awaited.ready(), seen), |wake| awaited.when_ready(wake), || {});
            told.send(waited.is_ok())
        });
        // Two looks before the wake is registered and two after, the last under the queue's lock.
        for _ in 0..4 {
            looks.recv_timeout(Duration::from_secs(5)).expect("the waiter never looked");
        }
        child.fill(Ok(()));
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true), "the child's answer woke nobody");
        pool.with_here_queue(|queue| queue.released(hold));
    }

    #[test]
    fn a_reply_answered_between_the_drain_and_the_registration_is_not_missed() {
        let kernel = kernel();
        let pool = Arc::clone(kernel.owner_pool());
        let slot = Arc::new(CallSlot::<()>::new("the probe".to_string(), None));
        // A raw run held elsewhere: a drain that missed the answer would sleep on it.
        let hold = pool.with_here_queue(DrivenLane::held).expect("a calling-thread queue");
        let (told, done) = mpsc::channel();
        let (waiting, awaited) = (Arc::clone(&pool), Arc::clone(&slot));
        std::thread::spawn(move || {
            let answered_first = |wake: Wake| {
                awaited.fill(Ok(()));
                awaited.when_ready(wake);
            };
            let waited = wait_in_place_woken(&waiting, "the probe", || awaited.ready(), answered_first, || {});
            told.send(waited.is_ok())
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true), "the answer was missed");
        pool.with_here_queue(|queue| queue.released(hold));
    }

    struct Waits {
        kernel: Arc<RuntimeKernel>,
        seen: mpsc::Sender<Result<(), String>>,
    }

    impl Runnable for Waits {
        fn turn(&self) -> TurnEnd {
            let waited = drain_here_until(self.kernel.owner_pool(), || true);
            let _ = self.seen.send(waited.map_err(|refused| refused.to_string()));
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "waits".to_string()
        }
        fn abandoned(&self) {}
    }

    #[test]
    fn a_host_wait_entered_inside_a_turn_is_refused() {
        let (told, done) = mpsc::channel();
        std::thread::spawn(move || {
            let kernel = kernel();
            let turn = Arc::new(Waits { kernel: Arc::clone(&kernel), seen: told });
            kernel.owner_pool().with_here_queue(|queue| {
                queue.offer(turn);
                queue.settle();
            });
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(Err("a host's wait was entered from inside a turn".to_string())));
    }

    struct WaitsForALandedReply {
        kernel: Arc<RuntimeKernel>,
        seen: mpsc::Sender<Result<(), String>>,
    }

    impl Runnable for WaitsForALandedReply {
        fn turn(&self) -> TurnEnd {
            let slot = CallSlot::<()>::new("the probe".to_string(), None);
            slot.fill(Ok(()));
            let waited = wait_for_reply(Some(self.kernel.owner_pool()), &slot);
            let _ = self.seen.send(waited.map(|_| ()).map_err(|refused| refused.to_string()));
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "waits for a landed reply".to_string()
        }
        fn abandoned(&self) {}
    }

    #[test]
    fn control_a_landed_replys_wait_inside_a_turn_is_still_refused() {
        let (told, done) = mpsc::channel();
        std::thread::spawn(move || {
            let kernel = kernel();
            let turn = Arc::new(WaitsForALandedReply { kernel: Arc::clone(&kernel), seen: told });
            kernel.owner_pool().with_here_queue(|queue| {
                queue.offer(turn);
                queue.settle();
            });
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(Err("a dispatch's reply was entered from inside a turn".to_string())));
    }

    /// A runner of scheduler threads: its pool has no calling-thread queue to drain.
    struct Threaded;

    impl crate::kernel::owners::OwnerRunner for Threaded {
        fn scope(&self, _: crate::kernel::process_drive::AskScopeOf<'_>) -> Box<dyn crate::kernel::process_drive::AskScope> {
            unreachable!("no dispatch runs")
        }
        fn report(&self, _: &crate::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) {}
        fn run_completion(&self, _: &RuntimeKernel, _: &crate::kernel::Turn<'_>, _: crate::kernel::owners::OwnerCompletion, _: bool) {}
        fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
            false
        }
    }

    struct OpensTheHostDoor {
        kernel: Arc<RuntimeKernel>,
        seen: mpsc::Sender<Result<(), String>>,
    }

    impl Runnable for OpensTheHostDoor {
        fn turn(&self) -> TurnEnd {
            let opened = self.kernel.program_turn().host_entry().map(|_| ()).map_err(|refused| refused.to_string());
            let _ = self.seen.send(opened);
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "opens the host door".to_string()
        }
        fn abandoned(&self) {}
    }

    #[test]
    fn the_host_entry_door_refuses_a_caller_inside_a_turn() {
        let (told, done) = mpsc::channel();
        std::thread::spawn(move || {
            let kernel = kernel();
            let turn = Arc::new(OpensTheHostDoor { kernel: Arc::clone(&kernel), seen: told });
            kernel.owner_pool().with_here_queue(|queue| {
                queue.offer(turn);
                queue.settle();
            });
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(Err("the dispatch was entered from inside a turn".to_string())));
    }

    #[test]
    fn control_the_host_entry_door_serves_a_host_thread() {
        let (told, done) = mpsc::channel();
        std::thread::spawn(move || {
            let kernel = kernel();
            let fold = DispatchName::Kernel(crate::kernel::viewer_dispatch::KernelEntry::Fold);
            let served = kernel.program_turn().host_entry().and_then(|door| door.value(fold, |_| Ok(7u32)));
            told.send(served.map_err(|refused| refused.to_string()))
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(Ok(7)));
    }

    #[test]
    fn a_wait_in_place_on_the_calling_thread_scheduler_runs_what_is_runnable_until_the_reply_lands() {
        let kernel = kernel();
        let pool = kernel.owner_pool();
        let slot = Arc::new(CallSlot::<()>::new("the probe".to_string(), None));
        pool.with_here_queue(|queue| queue.offer(Arc::new(Fills(Arc::clone(&slot))))).expect("a calling-thread queue");
        let waited = wait_in_place(Some(pool), OnIdle::Refuse("the probe"), || slot.ready(), || panic!("a calling-thread wait blocked"));
        assert!(waited.is_ok(), "{waited:?}");
        assert!(slot.ready());
    }

    #[test]
    fn control_a_wait_in_place_with_nothing_runnable_on_the_calling_thread_scheduler_is_refused() {
        let kernel = kernel();
        let waited = wait_in_place(Some(kernel.owner_pool()), OnIdle::Refuse("the probe"), || false, || panic!("a calling-thread wait blocked"));
        assert!(waited.is_err_and(|error| error.to_string().contains("wait on itself")));
    }

    #[test]
    fn control_a_host_thread_blocks_for_a_reply_not_in_and_takes_one_that_is() {
        let kernel = kernel();
        let runner: Arc<dyn crate::kernel::owners::OwnerRunner> = Arc::new(Threaded);
        kernel.serve_owners(Arc::downgrade(&runner));
        let pool = kernel.owner_pool();
        let mut blocked = false;
        wait_in_place(Some(pool), OnIdle::Refuse("the probe"), || false, || blocked = true).unwrap();
        assert!(blocked, "a host thread did not block for a reply that was not in");
        wait_in_place(Some(pool), OnIdle::Refuse("the probe"), || true, || panic!("blocked for a reply already in")).unwrap();
    }

    fn on_schedulers_answered_by_host() -> Arc<RuntimeKernel> {
        // Chosen at birth: `kernel()` is served on the calling thread, which `serve_on_schedulers` never replaces.
        let config = KernelConfig { scheduler: crate::config::HostScheduler::Threads, ..KernelConfig::new(crate::support::SCHEDULER) };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
        kernel.answer_calls_by_host();
        kernel
    }

    #[test]
    fn a_thread_that_answers_the_asks_is_refused_a_wait_on_scheduler_threads() {
        let kernel = on_schedulers_answered_by_host();
        let waited = wait_in_place(Some(kernel.owner_pool()), OnIdle::Refuse("the probe"), || false, || panic!("the answering thread blocked"));
        let error = waited.expect_err("the wait was taken").to_string();
        assert!(error.contains("answers the kernel's asks"), "{error}");
    }

    #[test]
    fn a_registration_waits_for_its_owners_on_the_thread_that_answers_asks() {
        let kernel = on_schedulers_answered_by_host();
        let (answer, answered) = OwnersAnswer::pair();
        let owner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(answer);
        });
        kernel.wait_for_owners(&answered).expect("the wait for the owners was refused");
        assert!(answered.ready());
        owner.join().unwrap();
    }

    #[test]
    fn control_its_drive_still_blocks_since_an_ask_wakes_it() {
        let kernel = on_schedulers_answered_by_host();
        let mut blocked = false;
        wait_for_notice(kernel.owner_pool(), || false, |_| {}, || blocked = true).unwrap();
        assert!(blocked);
    }

    #[test]
    fn a_self_wait_on_the_calling_thread_scheduler_is_refused() {
        let kernel = kernel();
        let pool = kernel.owner_pool();
        assert!(!pool.threads());
        let slot: CallSlot<()> = CallSlot::default();
        let waited = wait_in_place(Some(pool), OnIdle::Refuse("the call"), || slot.ready(), || panic!("a calling-thread wait blocked"));
        let error = waited.expect_err("the wait was answered").to_string();
        assert!(error.contains("wait on itself"), "{error}");
        assert_eq!(slot.reply(), None, "a reply was read that never landed");
    }

    #[test]
    fn a_deadline_wait_keeps_a_landed_reply_and_ends_an_unanswered_call_with_the_timeout() {
        let slot: CallSlot<u32> = CallSlot::default();
        slot.fill(Ok(4));
        assert_eq!(slot.wait_landed_or_poked_before(None), Woke::Landed);
        assert_eq!(slot.reply(), Some(Ok(4)));

        let idle: CallSlot<u32> = CallSlot::default();
        let deadline = orbital_core_base::time_util::instant_now() + std::time::Duration::from_millis(5);
        assert_eq!(idle.wait_landed_or_poked_before(Some(deadline)), Woke::TimedOut);
        assert_eq!(idle.reply(), Some(Err(Down::Timeout)));
    }

    #[test]
    fn a_wait_that_runs_out_ends_the_call_with_the_timeout() {
        let slot: CallSlot<u32> = CallSlot::default();
        assert_eq!(slot.wait_for(std::time::Duration::from_millis(5)), Err(Down::Timeout));
        slot.fill(Ok(1));
        assert!(slot.ready());
        assert_eq!(slot.reply(), None, "a taken reply stays taken, and a late fill does not replace the timeout");
    }

    #[test]
    fn control_a_host_wait_whose_condition_is_met_never_sleeps() {
        let kernel = kernel();
        let pool = Arc::clone(kernel.owner_pool());
        let (told, done) = mpsc::channel();
        std::thread::spawn(move || {
            let waited = wait_on_host(Some(&pool), || true, |wake| wake(), || panic!("blocked for a condition already met"));
            told.send(waited.is_ok())
        });
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn another_deadline_fires_after(wake_holds: Duration) -> bool {
        let slot = Arc::new(CallSlot::<()>::new("a timed-out answer".to_string(), None));
        let (started, waking) = mpsc::channel();
        slot.when_ready(Box::new(move || {
            let _ = started.send(());
            std::thread::sleep(wake_holds);
        }));
        let (told, done) = mpsc::channel();
        std::thread::spawn(move || told.send(wait_for_answer(None, &slot, Some(Duration::from_millis(10))).map_err(|e| e.to_string())));
        waking.recv_timeout(Duration::from_secs(5)).expect("the answer never timed out");
        let (sent, fired) = mpsc::channel();
        Clock::shared().after_run(Duration::from_millis(10), move || {
            let _ = sent.send(());
        });
        let fired = fired.recv_timeout(Duration::from_millis(400)).is_ok();
        assert_eq!(done.recv_timeout(Duration::from_secs(5)), Ok(Ok(())), "the waiter never ended");
        fired
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn an_answers_timeout_no_scheduler_thread_takes_is_delivered_as_a_failure() {
        let slot = Arc::new(CallSlot::<()>::new("an unscheduled timeout".to_string(), None));
        TimedOut(Arc::downgrade(&slot)).abandoned();
        assert!(matches!(slot.reply(), Some(Err(Down::Crashed(_)))), "the waiter was not told");
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_slow_wake_of_a_timed_out_answer_delays_no_other_deadline() {
        assert!(another_deadline_fires_after(Duration::from_millis(800)), "the wake ran on the clock thread");
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn control_a_quick_wake_of_a_timed_out_answer_delays_no_other_deadline() {
        assert!(another_deadline_fires_after(Duration::ZERO));
    }
}
