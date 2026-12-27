//! One slot's run queue, the same under scheduler threads and under a host that drives it.

use super::pick::{Queued, RunQueue};
use super::{Ready, TurnEnd};
use orbital_core_base::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The rank a turn's runnable rejoins its queue under, ranked by the mail it holds now; `None` when it leaves every queue.
pub(super) fn rank_again(ready: &Ready, end: TurnEnd) -> Option<u8> {
    (end == TurnEnd::More).then(|| ready.rank())
}

#[derive(Default)]
pub(super) struct Inbox {
    queue: Mutex<RunQueue<Ready>>,
    /// The queue's length, for a reader that looks without the queue's lock.
    len: AtomicUsize,
}

impl Inbox {
    /// `change` made to the queue under its lock, and the new length published before the lock is given back. Whoever
    /// must not miss it orders itself (a fence of the idle rule, or the driven lane's own lock), so the length is `Relaxed`.
    pub(super) fn change<R>(&self, change: impl FnOnce(&mut RunQueue<Ready>) -> R) -> (R, usize) {
        let mut queue = self.queue.lock();
        let changed = change(&mut queue);
        let len = queue.len();
        self.len.store(len, Ordering::Relaxed);
        (changed, len)
    }

    /// Queue `ready` at the back of its rank; the queue's length after it.
    pub(super) fn push(&self, ready: Ready, rank: u8) -> usize {
        self.change(|queue| queue.push(ready, rank)).1
    }

    /// Queue `entry` under the rank and arrival it holds.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(super) fn put(&self, entry: Queued<Ready>) {
        self.change(|queue| queue.put(entry));
    }

    pub(super) fn pop(&self) -> Option<Queued<Ready>> {
        self.change(RunQueue::take).0
    }

    /// Whether the queue holds a runnable, read without its lock.
    pub(super) fn holds(&self) -> bool {
        self.len.load(Ordering::Relaxed) > 0
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(super) fn len(&self, order: Ordering) -> usize {
        self.len.load(order)
    }

    /// The pick rule's key of the entry this queue gives out next.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(super) fn best(&self) -> Option<(u8, u64)> {
        self.queue.lock().best()
    }

    /// The runnable of `pool`'s `process` taken out of this queue by the pick rule among its own.
    pub(super) fn remove_process(&self, pool: u64, process: &str) -> Option<Queued<Ready>> {
        self.change(|queue| queue.take_where(|run| run.pool() == pool && run.process() == process)).0
    }

    /// `pool`'s runnables on this queue as `(process, rank, arrival)`, in pick order.
    pub(super) fn rows(&self, pool: u64) -> Vec<(String, u8, u64)> {
        self.queue.lock().rows(|run| (run.pool() == pool).then(|| run.process()))
    }
}
