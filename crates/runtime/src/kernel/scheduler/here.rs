//! The calling-thread scheduler (EXEC-CONC-2): a pool no scheduler thread serves runs its processes' mailboxes on the
//! threads that send to them, one turn at a time, in the canonical order ([`super::pick::pick`]): a call before any other
//! message of its callee, the caller's resume right after the reply, other messages in arrival order. It never blocks on
//! nothing: a caller that waits on a reply runs what is runnable until the reply lands, and when nothing is runnable the
//! wait is a self-wait and is refused.
//!
//! There is one [`HereQueue`] and one run queue per program kernel (owner 2026-12-02): the program's here-runner owns it
//! and the program's owner kernels share it, as does a guest it opens (EXEC-CONC-7), whose processes are told apart by pool. A send only enqueues; a
//! thread that waits on a reply runs runnable turns until it lands. A process is the token (owner 2026-12-05): its
//! runnable leaves the queue while its turn runs, so no process runs on two threads at once, and two threads waiting on
//! two processes run them side by side.

use super::pick::{Queued, RunQueue};
use super::{Ready, TurnEnd};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;

std::thread_local! {
    /// How many turns this thread is inside: the scheduler's bookkeeping about the thread, no state of any process.
    static IN_TURN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Marks the calling thread as running a turn, of whatever queue or scheduler thread, until dropped.
#[must_use = "the thread is in a turn only while the mark is held"]
pub(crate) struct TurnMark(());

impl TurnMark {
    pub(crate) fn enter() -> Self {
        IN_TURN.with(|turns| turns.set(turns.get() + 1));
        TurnMark(())
    }
}

impl Drop for TurnMark {
    fn drop(&mut self) {
        IN_TURN.with(|turns| turns.set(turns.get() - 1));
    }
}

/// Whether the calling thread is running a turn.
pub(crate) fn in_turn() -> bool {
    IN_TURN.with(|turns| turns.get() > 0)
}

/// How long a followed recording waits for the process it names next while other runnables of its pool are queued.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
const FOLLOW_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Default)]
struct Queue {
    ready: RunQueue<Ready>,
    /// The threads running a turn now, one entry per turn (a thread draining inside its own turn holds two).
    running: Vec<ThreadId>,
    /// The host threads holding a raw run of a process now, one entry per run: its release makes that process runnable.
    holding: Vec<ThreadId>,
    /// Turns parked on a later answer another thread will land.
    landing: usize,
    /// Runnables a program took off a queue (`sched/submit` `take`): on no queue until `run` runs them.
    taken: Vec<Queued<Ready>>,
    /// The pool that follows a schedule, and the schedule: while its recording has processes left, that pool's runnables
    /// other than the next one's are held back from the pick.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    following: Option<Following>,
    /// The deadline armed while only held-back runnables are left: set once it passes, dropped when a turn runs.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    stalled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[derive(Clone)]
struct Following {
    pool: u64,
    schedule: std::sync::Arc<crate::kernel::schedule::Schedule>,
    queue: std::sync::Weak<HereQueue>,
}

/// One program's run queue and wake.
#[derive(Default)]
pub struct HereQueue {
    queue: Mutex<Queue>,
    turn_ended: Condvar,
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
    pub(crate) fn on<H: Send + 'static>(holder: H, queue: fn(&H) -> Option<&HereQueue>) -> Option<Self> {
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

/// What [`HereQueue::drain_until`] ended on.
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

impl HereQueue {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `run` has mail: a send only enqueues. A turn runs when a thread that waits picks ([`Self::drain_until`]).
    pub(crate) fn offer(&self, run: Ready) {
        let rank = run.rank();
        self.lock().ready.push(Queued::new(run, rank));
        self.turn_ended.notify_all();
    }

    /// The runnables of `pool` waiting here as `(process, rank, arrival)`, in the order the pick rule takes them.
    pub(crate) fn rows(&self, pool: u64) -> Vec<(String, u8, u64)> {
        self.lock().ready.rows(|run| (run.pool() == pool).then(|| run.process()))
    }

    /// Take `pool`'s runnables in the order `schedule`'s followed recording names their processes.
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
        self.lock().ready.take_where(|run| run.pool() == pool && run.process() == process)
    }

    /// Keep a taken runnable aside until [`Self::run_taken`] runs it.
    pub(crate) fn keep(&self, entry: Queued<Ready>) {
        self.lock().taken.push(entry);
    }

    /// Put a runnable on the ready queue under the rank and arrival it holds.
    pub(crate) fn place(&self, entry: Queued<Ready>) {
        self.lock().ready.push(entry);
        self.turn_ended.notify_all();
    }

    /// The runnable of `pool`'s `process` that was taken out: its mailbox runs one turn on this thread, and goes back on the queue
    /// when it still holds mail. `None` when no such runnable is kept aside.
    pub(crate) fn run_taken(&self, pool: u64, process: &str) -> Option<TurnEnd> {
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
        if end == TurnEnd::More {
            let rank = run.rank();
            state.ready.push(Queued::new(run, rank));
        }
        self.turn_ended.notify_all();
        (state, end)
    }

    /// A thread that mailed work and waits on no reply runs what is runnable until nothing is, awaiting no landing; a
    /// thread inside a turn leaves it to the drain it runs in.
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
        let mut state = self.lock();
        loop {
            if ready() {
                return Drained::Ready;
            }
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            if let Some(Following { pool, schedule, queue }) = state.following.clone() {
                if let Some(next) = schedule.expected_front() {
                    if !others(&state) {
                        if let Some(Queued { item: run, .. }) = state.ready.take_where(|run| run.pool() != pool || run.scheduled_name() == next) {
                            if run.pool() == pool {
                                schedule.expected_pop();
                            }
                            state = self.run_locked(state, run).0;
                            continue;
                        }
                        let held = state.ready.rows(|run| (run.pool() == pool).then(|| run.scheduled_name()));
                        if sleeps && !held.is_empty() && awaits_landings && state.landing == 0 {
                            match state.stalled.as_ref().map(|expired| expired.load(std::sync::atomic::Ordering::Acquire)) {
                                Some(true) => {
                                    state.stalled = None;
                                    return Drained::Diverged { expected: next, queued: held.into_iter().map(|(name, _, _)| name).collect() };
                                }
                                Some(false) => {}
                                None => state.stalled = Some(Self::arm_stall(queue)),
                            }
                        } else if !serves && !(awaits_landings && state.landing > 0) {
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
            if let Some(Queued { item: run, .. }) = state.ready.take() {
                state = self.run_locked(state, run).0;
                continue;
            }
            if !serves && !(awaits_landings && state.landing > 0) && !others(&state) {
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
    fn arm_stall(queue: std::sync::Weak<HereQueue>) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let expired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let passed = std::sync::Arc::clone(&expired);
        super::clock::Clock::shared().after(FOLLOW_BOUND, move || {
            passed.store(true, std::sync::atomic::Ordering::Release);
            if let Some(queue) = queue.upgrade() {
                queue.wake();
            }
        });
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
        let queue = Arc::new(HereQueue::default());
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
        let queue = Arc::new(HereQueue::default());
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
        let queue = HereQueue::default();
        queue.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: turns.clone() }));
        assert_eq!(turns.load(Ordering::SeqCst), 0, "an offer ran before a thread waited");
        assert_eq!(queue.drain_until(|| turns.load(Ordering::SeqCst) == 1), Drained::Ready);
        assert_eq!(queue.drain_until(|| false), Drained::Idle);
    }

    // EXEC-CONC-9a: a reply another thread will land is waited for, never read as a self-wait.
    #[test]
    fn a_drain_waits_for_an_awaited_landing_then_sees_the_reply() {
        let queue = Arc::new(HereQueue::default());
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

    /// A process of `pool` that notes its turn and may offer `enables` from inside it.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    struct Pooled {
        name: &'static str,
        pool: u64,
        ran: Arc<Mutex<Vec<&'static str>>>,
        enables: Option<(Arc<HereQueue>, Ready)>,
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    impl Runnable for Pooled {
        fn turn(&self) -> TurnEnd {
            self.ran.lock().unwrap().push(self.name);
            if let Some((queue, run)) = &self.enables {
                queue.offer(run.clone());
            }
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            self.name.to_string()
        }
        fn abandoned(&self) {}
        fn process(&self) -> String {
            self.name.to_string()
        }
        fn pool(&self) -> u64 {
            self.pool
        }
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn following(names: [&str; 2]) -> Arc<HereQueue> {
        use crate::kernel::schedule::{RecordedEntry, RecordedMessage, Schedule};
        let schedule = Schedule::new();
        schedule.allow_recorded("program", &names.map(|name| RecordedEntry::of(name.to_string(), RecordedMessage::Dispatch)));
        let queue = Arc::new(HereQueue::default());
        queue.follow(1, schedule);
        queue
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn following_a_record_keeps_the_pick_rule_for_other_pools() {
        let queue = following(["a", "b"]);
        let ran = Arc::new(Mutex::new(Vec::new()));
        for (name, pool) in [("a", 1), ("guest", 2), ("b", 1)] {
            queue.offer(Arc::new(Pooled { name, pool, ran: ran.clone(), enables: None }));
        }
        assert_eq!(queue.drain_until(|| ran.lock().unwrap().len() == 3), Drained::Ready);
        assert_eq!(*ran.lock().unwrap(), ["a", "guest", "b"]);
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_followed_recording_holds_back_only_its_own_pool() {
        let queue = following(["a", "b"]);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let guest: Ready = Arc::new(Pooled { name: "guest", pool: 2, ran: ran.clone(), enables: None });
        queue.offer(Arc::new(Pooled { name: "b", pool: 1, ran: ran.clone(), enables: None }));
        queue.offer(Arc::new(Pooled { name: "a", pool: 1, ran: ran.clone(), enables: Some((queue.clone(), guest)) }));
        assert_eq!(queue.drain_until(|| ran.lock().unwrap().len() == 3), Drained::Ready);
        assert_eq!(*ran.lock().unwrap(), ["a", "b", "guest"]);
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_diverged_record_is_a_named_error() {
        let queue = following(["a", "b"]);
        let ran = Arc::new(Mutex::new(Vec::new()));
        queue.offer(Arc::new(Pooled { name: "b", pool: 1, ran: ran.clone(), enables: None }));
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
    fn control_a_same_pool_runnable_not_next_in_the_recording_waits() {
        let queue = following(["a", "b"]);
        let ran = Arc::new(Mutex::new(Vec::new()));
        queue.offer(Arc::new(Pooled { name: "b", pool: 1, ran: ran.clone(), enables: None }));
        let drain = {
            let (queue, ran) = (queue.clone(), ran.clone());
            std::thread::spawn(move || queue.drain_until(|| ran.lock().unwrap().len() == 2))
        };
        std::thread::sleep(Duration::from_millis(20));
        assert!(ran.lock().unwrap().is_empty(), "b ran before a");
        queue.offer(Arc::new(Pooled { name: "a", pool: 1, ran: ran.clone(), enables: None }));
        assert_eq!(drain.join().unwrap(), Drained::Ready);
        assert_eq!(*ran.lock().unwrap(), ["a", "b"]);
    }

    #[test]
    fn settle_returns_while_a_landing_is_outstanding() {
        let queue = Arc::new(HereQueue::default());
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
        other: Arc<HereQueue>,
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
        let (a, b) = (HereQueue::default(), Arc::new(HereQueue::default()));
        let (turns, saw) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(None)));
        b.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: turns.clone() }));
        a.offer(Arc::new(Settles { other: b.clone(), turns: turns.clone(), saw: saw.clone() }));
        assert_eq!(a.drain_until(|| saw.lock().unwrap().is_some()), Drained::Ready);
        assert_eq!(*saw.lock().unwrap(), Some(0), "the other queue's work ran inside this turn");
        b.settle();
        assert_eq!(turns.load(Ordering::SeqCst), 1, "control: outside a turn it runs");
    }

    // Control: with no landing awaited, an empty queue is idle at once.
    #[test]
    fn control_a_drain_with_nothing_awaited_is_idle() {
        assert_eq!(HereQueue::default().drain_until(|| false), Drained::Idle);
    }

    // Owner 2026-12-02: one queue per program. A caller draining program A never runs program B's queued work; A's own runs.
    #[test]
    fn a_caller_of_one_queue_never_runs_another_queues_work() {
        let (a, b) = (HereQueue::default(), HereQueue::default());
        let (a_turns, b_turns) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        a.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: a_turns.clone() }));
        b.offer(Arc::new(Probe { inside: Arc::default(), most: Arc::default(), turns: b_turns.clone() }));
        assert_eq!(a.drain_until(|| a_turns.load(Ordering::SeqCst) == 1), Drained::Ready);
        assert_eq!(a.drain_until(|| false), Drained::Idle);
        assert_eq!(b_turns.load(Ordering::SeqCst), 0, "a caller of one program ran another program's work");
    }
}
