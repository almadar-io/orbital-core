//! The calling-thread scheduler (EXEC-CONC-2): a pool no scheduler thread serves runs its processes' mailboxes on the
//! threads that send to them, one turn at a time, in the canonical order ([`super::pick::pick`]): a call before any other
//! message of its callee, the caller's resume right after the reply, other messages in arrival order. It never blocks on
//! nothing: a caller that waits on a reply runs what is runnable until the reply lands, and when nothing is runnable the
//! wait is a self-wait and is refused.
//!
//! There is one [`HereQueue`] and one run queue per program kernel (owner 2026-12-02): the program's here-runner owns it
//! and the program's owner kernels share it, so a caller never runs another program's work. A send only enqueues; a
//! thread that waits on a reply runs runnable turns until it lands. A process is the token (owner 2026-12-05): its
//! runnable leaves the queue while its turn runs, so no process runs on two threads at once, and two threads waiting on
//! two processes run them side by side.

use super::pick::{Queued, RunQueue};
use super::{Ready, TurnEnd};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;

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
    /// The schedule this queue's kernel follows: while its recording has processes left, only the next one's runnable is taken.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    following: Option<std::sync::Arc<crate::kernel::schedule::Schedule>>,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drained {
    /// The caller's reply landed.
    Ready,
    /// Nothing is runnable and no other thread is running a turn: the reply can never land.
    Idle,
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

    /// The runnables waiting here as `(process, rank, arrival)`, in the order the pick rule takes them.
    pub(crate) fn rows(&self) -> Vec<(String, u8, u64)> {
        self.lock().ready.rows(|run| run.process())
    }

    /// Take runnables in the order `schedule`'s followed recording names their processes.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn follow(&self, schedule: std::sync::Arc<crate::kernel::schedule::Schedule>) {
        self.lock().following = Some(schedule);
        self.turn_ended.notify_all();
    }

    /// The runnable of `process` removed from the ready queue, handed back.
    pub(crate) fn remove_process(&self, process: &str) -> Option<Queued<Ready>> {
        self.lock().ready.take_where(|run| run.process() == process)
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

    /// The runnable of `process` that was taken out: its mailbox runs one turn on this thread, and goes back on the queue
    /// when it still holds mail. `None` when no such runnable is kept aside.
    pub(crate) fn run_taken(&self, process: &str) -> Option<TurnEnd> {
        let mut state = self.lock();
        let at = state.taken.iter().position(|entry| entry.item.process() == process)?;
        let Queued { item: run, .. } = state.taken.remove(at);
        let (state, end) = self.run_locked(state, run);
        drop(state);
        Some(end)
    }

    /// Run one turn of `run` on this thread: it counts as running, and goes to the back of the queue while it holds mail.
    fn run_locked<'a>(&'a self, mut state: MutexGuard<'a, Queue>, run: Ready) -> (MutexGuard<'a, Queue>, TurnEnd) {
        let me = std::thread::current().id();
        state.running.push(me);
        drop(state);
        let end = run.turn();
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

    /// A host thread that mailed work and waits on no reply runs what is runnable until nothing is; a thread inside a
    /// turn leaves it to the drain it runs in.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn settle(&self) {
        if self.lock().running.contains(&std::thread::current().id()) {
            return;
        }
        let _ = self.drain_until(|| false);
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
        let me = std::thread::current().id();
        let mut state = self.lock();
        loop {
            if ready() {
                return Drained::Ready;
            }
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            if let Some(schedule) = state.following.clone() {
                if let Some(next) = schedule.expected_front() {
                    let others = |state: &Queue| state.running.iter().chain(&state.holding).any(|thread| *thread != me);
                    if !others(&state) {
                        if let Some(Queued { item: run, .. }) = state.ready.take_where(|run| run.process() == next) {
                            schedule.expected_pop();
                            state = self.run_locked(state, run).0;
                            continue;
                        }
                    }
                    let (next_state, waited) = self.turn_ended.wait_timeout(state, std::time::Duration::from_secs(30)).unwrap_or_else(|poisoned| poisoned.into_inner());
                    state = next_state;
                    if waited.timed_out() && state.landing == 0 && !others(&state) {
                        return Drained::Idle;
                    }
                    continue;
                }
            }
            if let Some(Queued { item: run, .. }) = state.ready.take() {
                state = self.run_locked(state, run).0;
                continue;
            }
            if state.landing == 0 && state.running.iter().chain(&state.holding).all(|thread| *thread == me) {
                return Drained::Idle;
            }
            state = self.turn_ended.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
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
