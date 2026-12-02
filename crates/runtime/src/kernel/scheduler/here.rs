//! The calling-thread scheduler (EXEC-CONC-2): a pool no scheduler thread serves runs its processes' mailboxes on the
//! threads that send to them, one turn at a time, in the canonical order ([`super::pick::pick`]): a call before any other
//! message of its callee, the caller's resume right after the reply, other messages in arrival order. It never blocks on
//! nothing: a caller that waits on a reply runs what is runnable until the reply lands, and when nothing is runnable the
//! wait is a self-wait and is refused.
//!
//! There is one [`HereQueue`], one run queue and one drain token, per program kernel (owner 2026-12-02): the program's
//! here-runner owns it and the program's owner kernels share it, so a caller never runs another program's work. A send
//! only enqueues; a thread that waits on a reply takes the token and drains, and one that waits while another drains
//! sleeps until a turn ends. A program's kernel code never runs on two threads at once.

use super::pick::pick;
use super::{Ready, TurnEnd};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;

#[derive(Default)]
struct Queue {
    ready: Vec<Ready>,
    drainer: Option<ThreadId>,
}

/// One program's run queue, drain token and wake.
#[derive(Default)]
pub struct HereQueue {
    queue: Mutex<Queue>,
    turn_ended: Condvar,
}

/// What [`HereQueue::drain_until`] ended on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drained {
    /// The caller's reply landed.
    Ready,
    /// Nothing is runnable and no other thread is draining: the reply can never land.
    Idle,
}

/// Holds the drain token from the moment a thread takes it until its outermost drain ends.
struct Token<'a> {
    queue: &'a HereQueue,
    outer: bool,
}

impl<'a> Token<'a> {
    fn take(queue: &'a HereQueue, state: &mut Queue) -> Option<Self> {
        let me = std::thread::current().id();
        match state.drainer {
            None => {
                state.drainer = Some(me);
                Some(Token { queue, outer: true })
            }
            Some(holder) if holder == me => Some(Token { queue, outer: false }),
            Some(_) => None,
        }
    }
}

impl Drop for Token<'_> {
    fn drop(&mut self) {
        if self.outer {
            self.queue.lock().drainer = None;
            self.queue.turn_ended.notify_all();
        }
    }
}

impl HereQueue {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `run` has mail: a send only enqueues. A turn runs when a thread that waits picks ([`Self::drain_until`]).
    pub(crate) fn offer(&self, run: Ready) {
        self.lock().ready.push(run);
        self.turn_ended.notify_all();
    }

    /// A host thread that mailed work and waits on no reply runs what is runnable until nothing is; a thread already
    /// draining leaves it to its own drain.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn settle(&self) {
        if self.lock().drainer == Some(std::thread::current().id()) {
            return;
        }
        let _ = self.drain_until(|| false);
    }

    /// Run turns until `ready` holds, or nothing is runnable and no other thread drains.
    pub(crate) fn drain_until(&self, ready: impl Fn() -> bool) -> Drained {
        let mut state = self.lock();
        loop {
            if ready() {
                return Drained::Ready;
            }
            match Token::take(self, &mut state) {
                Some(token) => {
                    drop(state);
                    let ran = self.run_one();
                    drop(token);
                    if !ran && !ready() {
                        return Drained::Idle;
                    }
                    state = self.lock();
                }
                None => state = self.turn_ended.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner()),
            }
        }
    }

    /// Run one turn of the picked runnable. The caller holds the drain token.
    fn run_one(&self) -> bool {
        let picked = {
            let mut state = self.lock();
            let at = pick(state.ready.iter().map(|run| run.rank()));
            at.map(|at| state.ready.remove(at))
        };
        let Some(run) = picked else { return false };
        let end = run.turn();
        if end == TurnEnd::More {
            self.lock().ready.push(run);
        }
        self.turn_ended.notify_all();
        true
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

    // EXEC-CONC-2: two threads that offer at once never run two turns at once, and every offered turn runs when a waiter drains.
    #[test]
    fn two_threads_offering_run_at_most_one_turn_at_once() {
        let inside = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let turns = Arc::new(AtomicUsize::new(0));
        let queue = Arc::new(HereQueue::default());
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let (queue, inside, most, turns) = (queue.clone(), inside.clone(), most.clone(), turns.clone());
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        queue.offer(Arc::new(Probe { inside: inside.clone(), most: most.clone(), turns: turns.clone() }));
                    }
                    let _ = queue.drain_until(|| turns.load(Ordering::SeqCst) == 100);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let _ = queue.drain_until(|| turns.load(Ordering::SeqCst) == 100);
        assert_eq!(most.load(Ordering::SeqCst), 1, "two turns ran at once");
        assert_eq!(turns.load(Ordering::SeqCst), 100, "an offered turn never ran");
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
