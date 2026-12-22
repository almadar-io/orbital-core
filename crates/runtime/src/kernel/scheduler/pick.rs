//! The one pick rule (EXEC-CONC-2, EXEC-CONC-9): of the runnables ready at once the lowest rank runs first, and equal ranks
//! run in arrival order. Every driver that chooses among ready work calls it, through the one run-queue type: the
//! calling-thread scheduler, a scheduler thread's run queue and its steal across queues, a controlled schedule that runs
//! free, and the embedded server's run queue.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

/// The index of the entry to run among `keys`, each `(rank, arrival)`: the lowest rank, then the earliest arrival;
/// `None` when nothing is ready.
pub(crate) fn pick(keys: impl IntoIterator<Item = (u8, u64)>) -> Option<usize> {
    keys.into_iter().enumerate().min_by_key(|(_, key)| *key).map(|(at, _)| at)
}

static ARRIVALS: AtomicU64 = AtomicU64::new(0);

/// The next arrival number: every queue of the process draws from one sequence, so arrivals compare across queues.
pub(crate) fn arrival() -> u64 {
    ARRIVALS.fetch_add(1, Ordering::Relaxed)
}

/// An entry of a [`RunQueue`]: what runs, its rank, when it arrived, and the clock reading it was queued at.
pub(crate) struct Queued<T> {
    pub(crate) item: T,
    pub(crate) rank: u8,
    pub(crate) arrival: u64,
    pub(crate) since_ns: u64,
}

impl<T> Queued<T> {
    pub(crate) fn new(item: T, rank: u8) -> Self {
        Queued { item, rank, arrival: arrival(), since_ns: super::clock_ns() }
    }

    fn key(&self) -> (u8, u64) {
        (self.rank, self.arrival)
    }
}

/// The one run-queue type: ready work in arrival order, taken by [`pick`].
pub(crate) struct RunQueue<T> {
    entries: VecDeque<Queued<T>>,
}

impl<T> Default for RunQueue<T> {
    fn default() -> Self {
        RunQueue { entries: VecDeque::new() }
    }
}

impl<T> RunQueue<T> {
    pub(crate) fn push(&mut self, entry: Queued<T>) {
        self.entries.push_back(entry);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// The key [`pick`] would take next here, without taking it.
    pub(crate) fn best(&self) -> Option<(u8, u64)> {
        pick(self.entries.iter().map(Queued::key)).map(|at| self.entries[at].key())
    }

    /// `(name, rank, arrival)` of every entry `name` names, in the order [`pick`] takes them, none taken out.
    pub(crate) fn rows(&self, name: impl Fn(&T) -> Option<String>) -> Vec<(String, u8, u64)> {
        let mut rows: Vec<(String, u8, u64)> = self.entries.iter().filter_map(|entry| Some((name(&entry.item)?, entry.rank, entry.arrival))).collect();
        rows.sort_by_key(|(_, rank, arrival)| (*rank, *arrival));
        rows
    }

    /// The entry [`pick`] names, taken out.
    pub(crate) fn take(&mut self) -> Option<Queued<T>> {
        let at = pick(self.entries.iter().map(Queued::key))?;
        self.entries.remove(at)
    }

    /// Whether any queued entry is one `named` accepts.
    pub(crate) fn any(&self, named: impl Fn(&T) -> bool) -> bool {
        self.entries.iter().any(|entry| named(&entry.item))
    }

    /// The first entry [`pick`] would take among those `named` accepts, taken out.
    pub(crate) fn take_where(&mut self, named: impl Fn(&T) -> bool) -> Option<Queued<T>> {
        let at = self.entries.iter().enumerate().filter(|(_, entry)| named(&entry.item)).min_by_key(|(_, entry)| entry.key()).map(|(at, _)| at)?;
        self.entries.remove(at)
    }
}

/// The queue among `queues` whose best entry [`pick`] takes first, by the same rule across queues as within one.
#[cfg(test)]
pub(crate) fn pick_across<'a, T: 'a>(queues: impl IntoIterator<Item = (usize, &'a RunQueue<T>)>) -> Option<usize> {
    queues.into_iter().filter_map(|(at, queue)| queue.best().map(|key| (key, at))).min_by_key(|(key, _)| *key).map(|(_, at)| at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lowest_rank_runs_first_and_equal_ranks_in_arrival_order() {
        assert_eq!(pick([(1, 0), (1, 1), (0, 3), (0, 2)]), Some(3));
        assert_eq!(pick([(1, 5), (1, 6), (1, 7)]), Some(0));
        assert_eq!(pick([]), None);
    }

    // G-ORBITAL-CORE-286: across queues the arrival tie-break applies as within one, so of two equal ranks on two queues
    // the earlier arrival is taken.
    #[test]
    fn across_queues_equal_ranks_run_in_arrival_order() {
        let (mut a, mut b) = (RunQueue::default(), RunQueue::default());
        let early = Queued::new("early", 1);
        let late = Queued::new("late", 1);
        b.push(early);
        a.push(late);
        assert_eq!(pick_across([(0, &a), (1, &b)]), Some(1), "the later arrival on the first queue was taken");
    }

    // Control: a lower rank wins across queues whatever its arrival.
    #[test]
    fn take_where_removes_the_named_entry_by_the_pick_rule_and_keeps_the_rest() {
        let mut queue = RunQueue::default();
        queue.push(Queued::new("a", 1));
        queue.push(Queued::new("b", 1));
        queue.push(Queued::new("b", 0));
        let taken = queue.take_where(|name| *name == "b").expect("b is queued");
        assert_eq!(taken.rank, 0, "the pick rule orders the named entries too");
        assert_eq!(queue.len(), 2);
        assert!(queue.take_where(|name| *name == "zzz").is_none(), "control: an absent name takes nothing");
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn control_across_queues_the_lower_rank_runs_first() {
        let (mut a, mut b) = (RunQueue::default(), RunQueue::default());
        a.push(Queued::new("early", 1));
        b.push(Queued::new("call", 0));
        assert_eq!(pick_across([(0, &a), (1, &b)]), Some(1));
        assert_eq!(b.take().map(|entry| entry.item), Some("call"));
    }
}
