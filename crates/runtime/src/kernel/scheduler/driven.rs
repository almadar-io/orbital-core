//! The driven lane of the scheduler (EXEC-CONC-2): a pool no scheduler thread serves runs its processes' mailboxes on the
//! threads that send to them, one turn at a time, in the canonical order ([`super::pick::pick`]): a call before any other
//! message of its callee, the caller's resume right after the reply, other messages in arrival order. It never blocks on
//! nothing: a caller that waits on a reply runs what is runnable until the reply lands, and when nothing is runnable the
//! wait is a self-wait and is refused.
//!
//! There is one [`DrivenLane`] and one run queue per program kernel (owner 2026-12-02): the program's here-runner owns it
//! and the program's owner kernels share it, as does a guest it opens (EXEC-CONC-7), whose processes are told apart by pool. A send only enqueues; a
//! thread that waits on a reply runs runnable turns until it lands. A process is the token (owner 2026-12-05): its
//! runnable leaves the queue while its turn runs, so no process runs on two threads at once, and two threads waiting on
//! two processes run them side by side.

use super::pick::{Queued, RunQueue};
use super::slot::{rank_again, Inbox};
use super::{in_turn, HostHook, Ready, TurnEnd, TurnMark};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;

/// How long a followed recording waits for the process it names next while it refuses other mailboxes of its pool.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
const FOLLOW_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
struct Queue {
    /// The threads running a turn now, one entry per turn (a thread draining inside its own turn holds two).
    running: Vec<ThreadId>,
    /// The host threads holding a raw run of a process now, one entry per run: its release makes that process runnable.
    holding: Vec<ThreadId>,
    /// The threads that will run this queue's work before they leave it, one entry per drain or host call in progress.
    draining: Vec<ThreadId>,
    /// A draining thread queued work, so its host was not told: it is, if the last one leaves with work still queued.
    owed: bool,
    /// An ask or answer waits for the host, and no call has told it: the last drainer out does.
    host_owed: bool,
    /// Turns parked on a later answer another thread will land.
    landing: usize,
    /// Runnables a program took off a queue (`sched/submit` `take`): on no queue until `run` runs them.
    taken: Vec<Queued<Ready>>,
    /// The pool that follows a schedule, and the schedule: while its recording has processes left, turns run one at a time,
    /// and a wait whose mailboxes it refuses ends [`Drained::Diverged`].
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    following: Option<Following>,
    /// The deadline armed while only refused mailboxes are left: set once it passes, dropped when a turn runs.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    stalled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[derive(Clone)]
struct Following {
    pool: u64,
    schedule: std::sync::Arc<crate::kernel::schedule::Schedule>,
    queue: std::sync::Weak<DrivenLane>,
}

/// One program's driven lane: its run queue and wake.
#[derive(Default)]
pub struct DrivenLane {
    queue: Mutex<Queue>,
    /// Written only under `queue`'s lock (lock order: `queue`, then the inbox), so a drain about to sleep misses nothing.
    ready: Inbox,
    turn_ended: Condvar,
    /// The wakes of the kernels sharing the queue, told when work becomes runnable that no draining thread will run;
    /// shared so a wake clones no list.
    hooks: Mutex<std::sync::Arc<Vec<std::sync::Weak<HostHook>>>>,
    /// The bells of the kernels sharing the queue, for the host that sleeps on one of them.
    #[cfg(feature = "std")]
    bells: Mutex<Vec<std::sync::Weak<crate::kernel::HostWake>>>,
}

/// A thread's registration as a drainer of a queue: what it queues meanwhile wakes no host.
#[must_use = "the thread drains the queue only while the registration is held"]
struct Draining<'q>(&'q DrivenLane);

impl Drop for Draining<'_> {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// A raw run a host thread holds on the queue: the thread it started on, which the queue's drain skips when it counts who
/// else may still make progress.
#[derive(Debug)]
pub(crate) struct RawHold(ThreadId);

/// One awaited landing on a queue, counted until it drops: a drain waits for it instead of ending idle.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) struct Landing(Option<Box<dyn FnOnce() + Send>>);

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl Landing {
    /// Await a landing on the queue `queue` reads from `holder`, which keeps it alive; `None` when it has none.
    pub(crate) fn on<H: Send + 'static>(holder: H, queue: fn(&H) -> Option<&DrivenLane>) -> Option<Self> {
        queue(&holder)?.lock().landing += 1;
        Some(Self(Some(Box::new(move || {
            if let Some(queue) = queue(&holder) {
                queue.lock().landing -= 1;
                queue.turn_ended.notify_all();
            }
        }))))
    }
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl Drop for Landing {
    fn drop(&mut self) {
        if let Some(landed) = self.0.take() {
            landed();
        }
    }
}

/// What [`DrivenLane::drain_until`] ended on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Drained {
    /// The caller's reply landed.
    Ready,
    /// Nothing is runnable and no other thread is running a turn: the reply can never land.
    Idle,
    /// The followed recording names `expected` next, which never became runnable while `queued` waited behind it.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    Diverged { expected: String, queued: Vec<String> },
}

impl DrivenLane {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Tell `hook`'s kernel too; it is told at once of work queued before it was registered.
    pub(crate) fn tell_also(&self, hook: &std::sync::Arc<HostHook>) {
        {
            let mut held = self.hooks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let hooks = std::sync::Arc::make_mut(&mut held);
            hooks.retain(|known| known.strong_count() > 0);
            if !hooks.iter().any(|known| std::ptr::eq(known.as_ptr(), std::sync::Arc::as_ptr(hook))) {
                hooks.push(std::sync::Arc::downgrade(hook));
            }
        }
        // Read under the queue's lock, after the hook is in: an offer that read the hooks without it is seen here.
        let queued = {
            let _state = self.lock();
            self.ready.holds()
        };
        if queued {
            hook.tell();
        }
    }

    fn hooks(&self) -> std::sync::Arc<Vec<std::sync::Weak<HostHook>>> {
        std::sync::Arc::clone(&self.hooks.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn heard(&self) -> bool {
        self.hooks().iter().filter_map(std::sync::Weak::upgrade).any(|hook| hook.is_set())
    }

    #[cfg(feature = "std")]
    pub(crate) fn ring_also(&self, bell: std::sync::Arc<crate::kernel::HostWake>) {
        let mut bells = self.bells.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        bells.retain(|known| known.strong_count() > 0);
        if !bells.iter().any(|known| std::ptr::eq(known.as_ptr(), std::sync::Arc::as_ptr(&bell))) {
            bells.push(std::sync::Arc::downgrade(&bell));
        }
    }

    /// The calling thread drains this queue until [`Self::leave`].
    pub(crate) fn enter(&self) {
        let me = std::thread::current().id();
        self.lock().draining.push(me);
    }

    /// One registration of the calling thread ends. The last drainer out tells the host of work it queued and left.
    pub(crate) fn leave(&self) {
        let me = std::thread::current().id();
        let wakes = {
            let mut state = self.lock();
            if let Some(at) = state.draining.iter().position(|thread| *thread == me) {
                state.draining.swap_remove(at);
            }
            state.draining.is_empty() && {
                let queued = std::mem::take(&mut state.owed) && self.ready.holds();
                std::mem::take(&mut state.host_owed) || queued
            }
        };
        if wakes {
            self.wake_host();
        }
    }

    /// A host call of this thread ends. With no hook to tell, the thread's last registration first runs what is
    /// runnable, waiting on nothing.
    pub(crate) fn end_call(&self) {
        let me = std::thread::current().id();
        if !self.heard() && !in_turn() && !std::thread::panicking() && self.lock().draining.iter().filter(|thread| **thread == me).count() == 1 {
            let _ = self.drain(|| false, false, false, false);
        }
        self.leave();
    }

    /// Whether this thread is in a host call or drain.
    pub(crate) fn drains_here(&self) -> bool {
        let me = std::thread::current().id();
        self.lock().draining.contains(&me)
    }

    /// Whether this thread's one host call compares the wake as it leaves: a hook hears it, and no turn holds the thread.
    pub(crate) fn watches_wake(&self) -> bool {
        let me = std::thread::current().id();
        self.heard()
            && !in_turn()
            && !std::thread::panicking()
            && self.lock().draining.iter().filter(|thread| **thread == me).count() == 1
    }

    /// The next wake moved earlier: the hosts are told; a draining thread's host call tells them as it leaves.
    pub(crate) fn tell_earlier_wake(&self) {
        if !self.drains_here() {
            self.tell();
        }
    }

    /// The host has something to take that is no runnable: told now, or by the last drainer out when this thread drains.
    pub(crate) fn owe_host(&self) {
        let me = std::thread::current().id();
        let wakes = {
            let mut state = self.lock();
            let drains = state.draining.contains(&me);
            state.host_owed |= drains;
            !drains
        };
        if wakes {
            self.wake_host();
        }
    }

    /// A host call is telling its host itself, so no drainer owes it that wake.
    pub(crate) fn host_told(&self) {
        self.lock().host_owed = false;
    }

    /// The one door onto the run queue: a thread that does not drain this queue wakes its host, with no lock held.
    fn enqueue(&self, join: impl FnOnce(&mut RunQueue<Ready>)) {
        let me = std::thread::current().id();
        let wakes = {
            let mut state = self.lock();
            self.ready.change(join);
            let drains = state.draining.contains(&me);
            state.owed |= drains;
            !drains
        };
        self.turn_ended.notify_all();
        if wakes {
            self.wake_host();
        }
    }

    fn wake_host(&self) {
        self.ring_bells();
        self.tell();
    }

    fn ring_bells(&self) {
        #[cfg(feature = "std")]
        for bell in self.bells.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).iter().filter_map(std::sync::Weak::upgrade) {
            bell.ring();
        }
    }

    fn tell(&self) {
        for hook in self.hooks().iter().filter_map(std::sync::Weak::upgrade) {
            hook.tell();
        }
    }

    /// `run` has mail: a send only enqueues. A turn runs when a thread that waits picks ([`Self::drain_until`]).
    pub(crate) fn offer(&self, run: Ready) {
        let rank = run.rank();
        self.enqueue(|ready| ready.push(run, rank));
    }

    /// The runnables of `pool` waiting here as `(process, rank, arrival)`, in the order the pick rule takes them.
    pub(crate) fn rows(&self, pool: u64) -> Vec<(String, u8, u64)> {
        self.ready.rows(pool)
    }

    /// `pool`'s mailboxes follow `schedule`'s recording.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn follow(self: &std::sync::Arc<Self>, pool: u64, schedule: std::sync::Arc<crate::kernel::schedule::Schedule>) {
        self.lock().following = Some(Following { pool, schedule, queue: std::sync::Arc::downgrade(self) });
        self.turn_ended.notify_all();
    }

    /// Wake every drain to look again; taken under the queue's lock, so a drain about to sleep cannot miss it.
    pub(crate) fn wake(&self) {
        let _state = self.lock();
        self.turn_ended.notify_all();
    }

    /// The runnable of `pool`'s `process` removed from the ready queue, handed back.
    pub(crate) fn remove_process(&self, pool: u64, process: &str) -> Option<Queued<Ready>> {
        let _state = self.lock();
        self.ready.remove_process(pool, process)
    }

    /// Keep a taken runnable aside until [`Self::run_taken`] runs it.
    pub(crate) fn keep(&self, entry: Queued<Ready>) {
        self.lock().taken.push(entry);
    }

    /// Put a runnable on the ready queue under the rank and arrival it holds.
    pub(crate) fn place(&self, entry: Queued<Ready>) {
        self.enqueue(|ready| ready.put(entry));
    }

    /// The runnable of `pool`'s `process` that was taken out: its mailbox runs one turn on this thread, and goes back on the queue
    /// when it still holds mail. `None` when no such runnable is kept aside.
    pub(crate) fn run_taken(&self, pool: u64, process: &str) -> Option<TurnEnd> {
        self.enter();
        let _draining = Draining(self);
        let mut state = self.lock();
        let at = state.taken.iter().position(|entry| entry.item.pool() == pool && entry.item.process() == process)?;
        let Queued { item: run, .. } = state.taken.remove(at);
        let (state, end) = self.run_locked(state, run);
        drop(state);
        Some(end)
    }

    /// Run one turn of `run` on this thread: it counts as running, and goes to the back of the queue while it holds mail.
    fn run_locked<'a>(&'a self, mut state: MutexGuard<'a, Queue>, run: Ready) -> (MutexGuard<'a, Queue>, TurnEnd) {
        let me = std::thread::current().id();
        state.running.push(me);
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        {
            state.stalled = None;
        }
        drop(state);
        let end = {
            let _turn = TurnMark::enter();
            run.turn()
        };
        let mut state = self.lock();
        if let Some(at) = state.running.iter().position(|thread| *thread == me) {
            state.running.swap_remove(at);
        }
        if let Some(rank) = rank_again(&run, end) {
            self.ready.push(run, rank);
            state.owed = true;
        }
        self.turn_ended.notify_all();
        (state, end)
    }

    /// A thread that mailed work and waits on no reply runs what is runnable until nothing is, awaiting no landing: what is
    /// parked on a later answer is run by whoever lands it. A thread inside a turn leaves it to the drain it runs in.
    pub(crate) fn settle(&self) {
        if in_turn() {
            return;
        }
        let _ = self.drain(|| false, false, false, true);
    }

    /// A raw run of a process starts on this thread and holds it until [`Self::released`]: a caller on another thread waits
    /// on its release.
    pub(crate) fn held(&self) -> RawHold {
        let thread = std::thread::current().id();
        self.lock().holding.push(thread);
        RawHold(thread)
    }

    /// The raw run `hold` names let go: the process it held runs its mailbox again.
    pub(crate) fn released(&self, hold: RawHold) {
        let mut state = self.lock();
        if let Some(at) = state.holding.iter().position(|holder| *holder == hold.0) {
            state.holding.swap_remove(at);
        }
        drop(state);
        self.turn_ended.notify_all();
    }

    /// Run turns until `ready` holds, or nothing is runnable, no landing is awaited and no other thread runs a turn or holds
    /// a raw run that could make it so.
    pub(crate) fn drain_until(&self, ready: impl Fn() -> bool) -> Drained {
        self.drain(ready, true, false, true)
    }

    /// [`Self::drain_until`] that never sleeps: it ends [`Drained::Idle`] where that one would, having armed no stall.
    pub(super) fn drain_runnable(&self, ready: impl Fn() -> bool) -> Drained {
        self.drain(ready, true, false, false)
    }

    /// A host thread's wait: run turns until `ready` holds, sleeping while nothing is runnable until an offer or
    /// [`Self::wake`]; it never ends [`Drained::Idle`]. Whoever makes `ready` hold off a turn calls [`Self::wake`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn serve_host_until(&self, ready: impl Fn() -> bool) -> Drained {
        self.drain(ready, true, true, true)
    }

    fn drain(&self, ready: impl Fn() -> bool, awaits_landings: bool, serves: bool, sleeps: bool) -> Drained {
        let me = std::thread::current().id();
        let others = |state: &Queue| state.running.iter().chain(&state.holding).any(|thread| *thread != me);
        let awaited = |state: &Queue| awaits_landings && state.landing > 0;
        // Declared before the lock's guard, so it drops after it: leaving may call the host.
        self.enter();
        let _draining = Draining(self);
        let mut state = self.lock();
        loop {
            if ready() {
                return Drained::Ready;
            }
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            if let Some(Following { pool, schedule, queue }) = state.following.clone() {
                if let Some(next) = schedule.expected_front() {
                    if !others(&state) {
                        if let Some(Queued { item: run, .. }) = self.ready.pop() {
                            state = self.run_locked(state, run).0;
                            continue;
                        }
                        let refused = schedule.refused(pool);
                        if sleeps && !refused.is_empty() && awaits_landings && state.landing == 0 {
                            match state.stalled.as_ref().map(|expired| expired.load(std::sync::atomic::Ordering::Acquire)) {
                                Some(true) => {
                                    state.stalled = None;
                                    return Drained::Diverged { expected: next, queued: refused };
                                }
                                Some(false) => {}
                                None => state.stalled = Some(Self::arm_stall(queue)),
                            }
                        } else if !(serves || awaited(&state)) {
                            return Drained::Idle;
                        }
                    }
                    if !sleeps {
                        return Drained::Idle;
                    }
                    state = self.turn_ended.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
            }
            if let Some(Queued { item: run, .. }) = self.ready.pop() {
                state = self.run_locked(state, run).0;
                continue;
            }
            if !(serves || awaited(&state) || others(&state)) {
                return Drained::Idle;
            }
            if !sleeps {
                return Drained::Idle;
            }
            state = self.turn_ended.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// An entry of the scheduler's deadline table that marks a follow's wait expired and wakes its drains.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn arm_stall(queue: std::sync::Weak<DrivenLane>) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let expired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let passed = std::sync::Arc::clone(&expired);
        super::clock::Clock::shared().after(FOLLOW_BOUND, super::clock::Timer::Stall { expired: passed, queue });
        expired
    }
}

#[cfg(test)]
mod tests {
    use super::super::Runnable;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    struct Probe {
        inside: Arc<AtomicUsize>,
        most: Arc<AtomicUsize>,
        turns: Arc<AtomicUsize>,
    }

    impl Runnable for Probe {
        fn turn(&self) -> TurnEnd {
            let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(2));
            self.inside.fetch_sub(1, Ordering::SeqCst);
            self.turns.fetch_add(1, Ordering::SeqCst);
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "probe".to_string()
        }
        fn abandoned(&self) {}
    }

    /// A process whose turn says it has more `left` times, and waits up to a bound inside each turn for `meet` other turns.
    struct Busy {
        inside: Arc<AtomicUsize>,
        most: Arc<AtomicUsize>,
        everyone: Arc<AtomicUsize>,
        /// The most turns of any process inside at once.
        peak: Arc<AtomicUsize>,
        meet: usize,
        left: AtomicUsize,
        turns: Arc<AtomicUsize>,
    }

    impl Runnable for Busy {
        fn turn(&self) -> TurnEnd {
            let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            let together = self.everyone.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(together, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while self.everyone.load(Ordering::SeqCst) < self.meet && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(1));
            self.everyone.fetch_sub(1, Ordering::SeqCst);
            self.inside.fetch_sub(1, Ordering::SeqCst);
            self.turns.fetch_add(1, Ordering::SeqCst);
            if self.left.fetch_sub(1, Ordering::SeqCst) > 1 { TurnEnd::More } else { TurnEnd::Empty }
        }
        fn label(&self) -> String {
            "busy".to_string()
        }
        fn abandoned(&self) {}
    }

    fn busy(everyone: &Arc<AtomicUsize>, peak: &Arc<AtomicUsize>, meet: usize, left: usize, turns: &Arc<AtomicUsize>) -> (Arc<Busy>, Arc<AtomicUsize>) {
        let most = Arc::new(AtomicUsize::new(0));
        let process = Arc::new(Busy { inside: Arc::default(), most: most.clone(), everyone: everyone.clone(), peak: peak.clone(), meet, left: AtomicUsize::new(left), turns: turns.clone() });
        (process, most)
    }

    // Owner 2026-12-05: a process is the token. Two threads draining one process's many turns never run two of them at once.
    #[test]
    fn one_process_never_runs_on_two_threads_at_once() {
        let (everyone, turns) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (process, most) = busy(&everyone, &Arc::default(), 1, 50, &turns);
        let queue = Arc::new(DrivenLane::default());
        queue.offer(process);
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let (queue, turns) = (queue.clone(), turns.clone());
                std::thread::spawn(move || { let _ = queue.drain_until(|| turns.load(Ordering::SeqCst) == 50); })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), 1, "one process ran two turns at once");
        assert_eq!(turns.load(Ordering::SeqCst), 50, "a turn never ran");
    }

    // Owner 2026-12-05 (S9): two threads waiting on two processes run them side by side: each turn meets the other inside.
    #[test]
    fn two_processes_run_side_by_side_on_two_waiting_threads() {
        let (everyone, turns) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let queue = Arc::new(DrivenLane::default());
        let peak = Arc::new(AtomicUsize::new(0));
        let (a, a_most) = busy(&everyone, &peak, 2, 1, &turns);
        let (b, b_most) = busy(&everyone, &peak, 2, 1, &turns);
        let threads: Vec<_> = [a, b]
            .into_iter()
            .map(|process| {
                let (queue, turns) = (queue.clone(), turns.clone());
                std::thread::spawn(move || {
                    queue.offer(process);
                    let _ = queue.drain_until(|| turns.load(Ordering::SeqCst) == 2);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(turns.load(Ordering::SeqCst), 2);
        assert_eq!((a_most.load(Ordering::SeqCst), b_most.load(Ordering::SeqCst)), (1, 1));
        assert_eq!(peak.load(Ordering::SeqCst), 2, "the two processes never ran side by side");
    }

    // Control: an offer runs nothing until its thread waits; the wait drains it and then finds nothing runnable.
    #[test]
    fn one_thread_alone_runs_its_offers_and_then_is_idle() {
        let turns = Arc::new(AtomicUsize::new(0));
        let queue = DrivenLane::default();
        queue.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: turns.clone() }));
        assert_eq!(turns.load(Ordering::SeqCst), 0, "an offer ran before a thread waited");
        assert_eq!(queue.drain_until(|| turns.load(Ordering::SeqCst) == 1), Drained::Ready);
        assert_eq!(queue.drain_until(|| false), Drained::Idle);
    }

    // EXEC-CONC-9a: a reply another thread will land is waited for, never read as a self-wait.
    #[test]
    fn a_drain_waits_for_an_awaited_landing_then_sees_the_reply() {
        let queue = Arc::new(DrivenLane::default());
        let replied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let landing = Landing::on(queue.clone(), |queue| Some(&**queue)).unwrap();
        let lands = {
            let replied = replied.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                replied.store(true, Ordering::SeqCst);
                drop(landing);
            })
        };
        assert_eq!(queue.drain_until(|| replied.load(Ordering::SeqCst)), Drained::Ready);
        lands.join().unwrap();
        assert_eq!(queue.drain_until(|| false), Drained::Idle);
    }

    /// A mailbox of one recorded message of pool 1: its turn runs it only when the recording admits it.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    struct Recorded {
        name: &'static str,
        schedule: Arc<crate::kernel::schedule::Schedule>,
        ran: Arc<Mutex<Vec<&'static str>>>,
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    impl Runnable for Recorded {
        fn turn(&self) -> TurnEnd {
            if self.schedule.admits(1, self.name, || {}) {
                self.ran.lock().unwrap().push(self.name);
            }
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            self.name.to_string()
        }
        fn abandoned(&self) {}
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn following(names: [&str; 2]) -> (Arc<DrivenLane>, Arc<crate::kernel::schedule::Schedule>) {
        use crate::kernel::schedule::{DispatchTarget, RecordedEntry, RecordedWhat, Schedule};
        let schedule = Schedule::new();
        schedule.allow_recorded("program", &names.map(|name| RecordedEntry::of(name.to_string(), RecordedWhat::Dispatch(DispatchTarget::Unnamed))));
        let queue = Arc::new(DrivenLane::default());
        queue.follow(1, schedule.clone());
        (queue, schedule)
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_replay_whose_front_can_never_run_is_diverged() {
        let (queue, schedule) = following(["a", "b"]);
        let ran = Arc::new(Mutex::new(Vec::new()));
        queue.offer(Arc::new(Recorded { name: "b", schedule, ran: ran.clone() }));
        let (told, heard) = std::sync::mpsc::channel();
        let drain = queue.clone();
        std::thread::spawn(move || told.send(drain.drain_until(|| false)));
        let armed = std::time::Instant::now();
        let expired = loop {
            if let Some(expired) = queue.lock().stalled.clone() {
                break expired;
            }
            assert!(armed.elapsed() < Duration::from_secs(5), "no deadline was armed");
            std::thread::yield_now();
        };
        // What the deadline's job does once FOLLOW_BOUND has passed.
        expired.store(true, Ordering::Release);
        queue.wake();
        let ended = heard.recv_timeout(Duration::from_secs(5)).expect("the drain did not end");
        assert_eq!(ended, Drained::Diverged { expected: "a".to_string(), queued: vec!["b".to_string()] });
        assert!(ran.lock().unwrap().is_empty());
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn control_a_replay_whose_front_is_offered_runs_it() {
        let (queue, schedule) = following(["a", "b"]);
        let ran = Arc::new(Mutex::new(Vec::new()));
        queue.offer(Arc::new(Recorded { name: "a", schedule, ran: ran.clone() }));
        assert_eq!(queue.drain_until(|| ran.lock().unwrap().len() == 1), Drained::Ready);
    }

    #[test]
    fn settle_returns_while_a_landing_is_outstanding() {
        let queue = Arc::new(DrivenLane::default());
        let landing = Landing::on(queue.clone(), |queue| Some(&**queue)).unwrap();
        let turns = Arc::new(AtomicUsize::new(0));
        queue.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: turns.clone() }));
        let (told, heard) = std::sync::mpsc::channel();
        let settling = queue.clone();
        std::thread::spawn(move || {
            settling.settle();
            told.send(())
        });
        heard.recv_timeout(Duration::from_secs(5)).expect("settle waited for the landing");
        assert_eq!(turns.load(Ordering::SeqCst), 1);
        drop(landing);
    }

    /// A turn of one queue that settles another and notes how many turns that ran.
    struct Settles {
        other: Arc<DrivenLane>,
        turns: Arc<AtomicUsize>,
        saw: Arc<Mutex<Option<usize>>>,
    }

    impl Runnable for Settles {
        fn turn(&self) -> TurnEnd {
            self.other.settle();
            *self.saw.lock().unwrap() = Some(self.turns.load(Ordering::SeqCst));
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "settles".to_string()
        }
        fn abandoned(&self) {}
    }

    #[test]
    fn a_settle_from_a_turn_of_another_queue_runs_nothing() {
        let (a, b) = (DrivenLane::default(), Arc::new(DrivenLane::default()));
        let (turns, saw) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(None)));
        b.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: turns.clone() }));
        a.offer(Arc::new(Settles { other: b.clone(), turns: turns.clone(), saw: saw.clone() }));
        assert_eq!(a.drain_until(|| saw.lock().unwrap().is_some()), Drained::Ready);
        assert_eq!(*saw.lock().unwrap(), Some(0), "the other queue's work ran inside this turn");
        b.settle();
        assert_eq!(turns.load(Ordering::SeqCst), 1, "control: outside a turn it runs");
    }

    /// A turn that offers a probe to `into`.
    struct Offers {
        into: Arc<DrivenLane>,
    }

    impl Runnable for Offers {
        fn turn(&self) -> TurnEnd {
            self.into.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: Arc::default() }));
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            "offers".to_string()
        }
        fn abandoned(&self) {}
    }

    fn count_into(hook: &HostHook, count: &Arc<AtomicUsize>) {
        let into = Arc::clone(count);
        hook.set(Arc::new(move || {
            into.fetch_add(1, Ordering::SeqCst);
        }));
    }

    fn counting_hook(queue: &DrivenLane) -> (Arc<HostHook>, Arc<AtomicUsize>) {
        let (hook, wakes) = (Arc::new(HostHook::default()), Arc::new(AtomicUsize::new(0)));
        count_into(&hook, &wakes);
        queue.tell_also(&hook);
        (hook, wakes)
    }

    // M2: two kernels on one queue are both told; a kernel's later wake replaces its own.
    #[test]
    fn a_second_kernels_wake_replaces_no_other_kernels() {
        let queue = DrivenLane::default();
        let (opener, guest, replaced) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let kernels = [Arc::new(HostHook::default()), Arc::new(HostHook::default())];
        for (kernel, count) in [(0, &replaced), (0, &opener), (1, &guest)] {
            count_into(&kernels[kernel], count);
            queue.tell_also(&kernels[kernel]);
        }
        queue.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: Arc::default() }));
        assert_eq!((opener.load(Ordering::SeqCst), guest.load(Ordering::SeqCst), replaced.load(Ordering::SeqCst)), (1, 1, 0));
    }

    // H1c: a turn of one queue that queues into another wakes the other's host.
    #[test]
    fn a_turn_of_one_queue_mailing_into_another_wakes_its_host() {
        let (a, b) = (DrivenLane::default(), Arc::new(DrivenLane::default()));
        let (_hook, wakes) = counting_hook(&b);
        a.offer(Arc::new(Offers { into: b.clone() }));
        assert_eq!(a.drain_until(|| false), Drained::Idle);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn control_a_draining_threads_own_enqueue_wakes_nobody() {
        let queue = Arc::new(DrivenLane::default());
        queue.enter();
        let (_hook, wakes) = counting_hook(&queue);
        queue.offer(Arc::new(Offers { into: queue.clone() }));
        queue.settle();
        queue.leave();
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_wake_registered_after_work_was_queued_is_told_of_it() {
        let queue = DrivenLane::default();
        queue.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: Arc::default() }));
        let (_hook, wakes) = counting_hook(&queue);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_drainer_that_leaves_its_own_work_queued_wakes_the_host_once() {
        let queue = DrivenLane::default();
        let (_hook, wakes) = counting_hook(&queue);
        queue.enter();
        queue.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: Arc::default() }));
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        queue.leave();
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    // Control: with no landing awaited, an empty queue is idle at once.
    #[test]
    fn control_a_drain_with_nothing_awaited_is_idle() {
        assert_eq!(DrivenLane::default().drain_until(|| false), Drained::Idle);
    }

    // Owner 2026-12-02: one queue per program. A caller draining program A never runs program B's queued work; A's own runs.
    #[test]
    fn a_caller_of_one_queue_never_runs_another_queues_work() {
        let (a, b) = (DrivenLane::default(), DrivenLane::default());
        let (a_turns, b_turns) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        a.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: a_turns.clone() }));
        b.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: b_turns.clone() }));
        assert_eq!(a.drain_until(|| a_turns.load(Ordering::SeqCst) == 1), Drained::Ready);
        assert_eq!(a.drain_until(|| false), Drained::Idle);
        assert_eq!(b_turns.load(Ordering::SeqCst), 0, "a caller of one program ran another program's work");
    }
}
