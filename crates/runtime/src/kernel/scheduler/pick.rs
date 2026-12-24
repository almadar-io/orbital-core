//! The one pick rule (EXEC-CONC-2, EXEC-CONC-9): of the runnables ready at once the lowest rank runs first, and equal ranks
//! run in arrival order. Every driver that chooses among ready work keeps it in the one run-queue type, which holds its
//! entries in that order: the calling-thread scheduler, a scheduler thread's run queue and its steal across queues, a
//! controlled schedule that runs free, and the client port's inputs.

use std::collections::VecDeque;

/// The pick rule: of `ready`, each a name with its `(rank, arrival)`, the name of the one to run: the lowest rank, then
/// the earliest arrival, then the first named; `None` when nothing is ready. A [`RunQueue`] gives its entries out in this
/// order, and a thread that takes from other threads' queues picks among their next entries by it.
pub(crate) fn pick<K>(ready: impl IntoIterator<Item = (K, (u8, u64))>) -> Option<K> {
    ready.into_iter().min_by_key(|(_, key)| *key).map(|(name, _)| name)
}

/// An entry of a [`RunQueue`]: what runs, its rank and its arrival.
pub(crate) struct Queued<T> {
    pub(crate) item: T,
    pub(crate) rank: u8,
    /// The kernel clock's reading when it became ready. What a queue stamps itself it stamps later than every arrival
    /// before it, so entries that joined one queue are in the order they joined; an entry put in from elsewhere keeps
    /// its own stamp, and entries of two queues compare by the clock.
    pub(crate) arrival: u64,
}

impl<T> Queued<T> {
    fn key(&self) -> (u8, u64) {
        (self.rank, self.arrival)
    }
}

/// The one run-queue type: one line per rank, each in arrival order, so the entry the pick rule names is the front of the
/// lowest rank that holds any. Putting one in and taking the next out cost the same however many wait.
pub(crate) struct RunQueue<T> {
    /// By rank.
    lines: Vec<VecDeque<Queued<T>>>,
    len: usize,
    /// The latest arrival stamped or put here.
    last: u64,
}

impl<T> Default for RunQueue<T> {
    fn default() -> Self {
        RunQueue { lines: Vec::new(), len: 0, last: 0 }
    }
}

impl<T> RunQueue<T> {
    /// `item` joins the back of its rank's line, stamped with the clock's reading and later than every stamp before it
    /// (where the host has no clock the stamps count up).
    pub(crate) fn push(&mut self, item: T, rank: u8) {
        let arrival = super::clock_ns().max(self.last.saturating_add(1));
        self.put(Queued { item, rank, arrival });
    }

    /// `entry` joins its rank's line where its arrival places it: one taken out of a queue, or one that waited in a
    /// run-next slot, keeps its turn.
    pub(crate) fn put(&mut self, entry: Queued<T>) {
        let rank = usize::from(entry.rank);
        if self.lines.len() <= rank {
            self.lines.resize_with(rank + 1, VecDeque::new);
        }
        let line = &mut self.lines[rank];
        // Looked for from the back: what joins is nearly always the latest.
        let at = line.iter().rposition(|held| held.arrival <= entry.arrival).map_or(0, |held| held + 1);
        self.last = self.last.max(entry.arrival);
        line.insert(at, entry);
        self.len += 1;
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The key of the entry [`Self::take`] takes next.
    pub(crate) fn best(&self) -> Option<(u8, u64)> {
        self.lines.iter().find_map(VecDeque::front).map(Queued::key)
    }

    /// `(name, rank, arrival)` of every entry `name` names, in the order they are taken, none taken out.
    pub(crate) fn rows(&self, name: impl Fn(&T) -> Option<String>) -> Vec<(String, u8, u64)> {
        self.lines.iter().flatten().filter_map(|entry| Some((name(&entry.item)?, entry.rank, entry.arrival))).collect()
    }

    /// The entry the pick rule names, taken out.
    pub(crate) fn take(&mut self) -> Option<Queued<T>> {
        let entry = self.lines.iter_mut().find_map(VecDeque::pop_front)?;
        self.len -= 1;
        Some(entry)
    }

    /// Whether any queued entry is one `named` accepts.
    pub(crate) fn any(&self, named: impl Fn(&T) -> bool) -> bool {
        self.lines.iter().flatten().any(|entry| named(&entry.item))
    }

    /// The entry the pick rule names among those `named` accepts, taken out.
    pub(crate) fn take_where(&mut self, named: impl Fn(&T) -> bool) -> Option<Queued<T>> {
        for line in &mut self.lines {
            if let Some(at) = line.iter().position(|entry| named(&entry.item)) {
                self.len -= 1;
                return line.remove(at);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at<T>(item: T, rank: u8, arrival: u64) -> Queued<T> {
        Queued { item, rank, arrival }
    }

    /// The index the rule picks among `keys`.
    fn picked(keys: impl IntoIterator<Item = (u8, u64)>) -> Option<usize> {
        pick(keys.into_iter().enumerate())
    }

    /// The queue the rule takes from next among `queues`, as a scheduler thread picks among other threads' queues.
    fn picked_across<T>(queues: &[&RunQueue<T>]) -> Option<usize> {
        pick(queues.iter().enumerate().filter_map(|(at, queue)| Some((at, queue.best()?))))
    }

    #[test]
    fn the_lowest_rank_runs_first_and_equal_ranks_in_arrival_order() {
        assert_eq!(picked([(1, 0), (1, 1), (0, 3), (0, 2)]), Some(3));
        assert_eq!(picked([(1, 5), (1, 6), (1, 7)]), Some(0));
        assert_eq!(picked([]), None);
        assert_eq!(pick([("b", (1, 4)), ("a", (1, 4))]), Some("b"), "of two alike, the first named");
    }

    // The queue holds the rule by how it keeps its entries: whatever order they join in, at any rank, pushed or put back
    // under an arrival they hold, each one taken is the one the rule names among those left.
    #[test]
    fn a_queue_gives_its_entries_out_in_the_order_the_pick_rule_names() {
        let joining: [(u8, u64); 12] = [(1, 40), (0, 90), (1, 10), (2, 5), (1, 70), (0, 30), (2, 80), (1, 20), (0, 60), (2, 50), (1, 100), (0, 110)];
        let mut queue = RunQueue::default();
        let mut left: Vec<(u8, u64)> = Vec::new();
        for (name, (rank, arrival)) in joining.into_iter().enumerate() {
            queue.put(at(name, rank, arrival));
            left.push((rank, arrival));
            // Half of the takes happen while entries still join.
            if name % 3 == 2 {
                let named = left.remove(picked(left.iter().copied()).expect("entries are left"));
                let taken = queue.take().expect("entries are left");
                assert_eq!((taken.rank, taken.arrival), named, "the queue took another entry than the rule names");
            }
        }
        while let Some(named) = picked(left.iter().copied()).map(|index| left.remove(index)) {
            let taken = queue.take().expect("the queue ran out before the rule did");
            assert_eq!((taken.rank, taken.arrival), named, "the queue took another entry than the rule names");
        }
        assert!(queue.take().is_none() && queue.len() == 0, "the queue holds an entry the rule does not");
    }

    // The comparison is stated once, in `pick`; the queue keeps its entries in that order. Whatever way an entry leaves
    // (the next one, or the next one among those accepted), it is the one `pick` names among the keys still held.
    #[test]
    fn every_way_out_of_a_queue_gives_what_the_pick_rule_names() {
        let keys = [(2, 5), (0, 9), (1, 3), (0, 4), (2, 1), (1, 3), (0, 9), (1, 8)];
        let filled = || {
            let mut queue = RunQueue::default();
            keys.iter().enumerate().for_each(|(name, (rank, arrival))| queue.put(at(name, *rank, *arrival)));
            queue
        };
        let named = |held: &[usize]| pick(held.iter().map(|name| (*name, keys[*name])));

        let (mut queue, mut held) = (filled(), (0..keys.len()).collect::<Vec<_>>());
        while let Some(next) = named(&held) {
            assert_eq!(queue.best(), Some(keys[next]));
            assert_eq!(queue.take().map(|entry| entry.item), Some(next));
            held.retain(|name| *name != next);
        }
        assert!(queue.take().is_none() && queue.best().is_none());

        let odd = |name: &usize| name % 2 == 1;
        let (mut queue, mut held) = (filled(), (0..keys.len()).filter(odd).collect::<Vec<_>>());
        while let Some(next) = named(&held) {
            assert_eq!(queue.take_where(odd).map(|entry| entry.item), Some(next));
            held.retain(|name| *name != next);
        }
        assert!(queue.take_where(odd).is_none());
        assert_eq!(queue.len(), keys.len() / 2, "an entry nobody accepted left its queue");
    }

    // An entry taken out and put back is not sent to the back of its line: it runs before those that arrived after it.
    #[test]
    fn an_entry_put_back_keeps_its_turn_among_its_rank() {
        let mut queue = RunQueue::default();
        queue.push("first", 1);
        queue.push("second", 1);
        let first = queue.take_where(|name| *name == "first").expect("first is queued");
        queue.push("third", 1);
        queue.put(first);
        let order: Vec<&str> = std::iter::from_fn(|| queue.take()).map(|entry| entry.item).collect();
        assert_eq!(order, ["first", "second", "third"]);
    }

    // Control: an entry pushed anew joins the back of its line.
    #[test]
    fn control_an_entry_pushed_anew_joins_the_back_of_its_rank() {
        let mut queue = RunQueue::default();
        queue.push("first", 1);
        queue.push("second", 1);
        let first = queue.take_where(|name| *name == "first").expect("first is queued");
        queue.push("third", 1);
        queue.push(first.item, first.rank);
        let order: Vec<&str> = std::iter::from_fn(|| queue.take()).map(|entry| entry.item).collect();
        assert_eq!(order, ["second", "third", "first"]);
    }

    // One queue stamps no two entries alike, however fast they join and whatever the clock's step is, and a stamp is never
    // before one the queue already holds: its rows read in exact order.
    #[test]
    fn one_queue_stamps_every_entry_later_than_the_one_before() {
        let mut queue = RunQueue::default();
        queue.put(at(0usize, 1, u64::MAX / 2));
        for name in 1..2_000usize {
            queue.push(name, 1);
        }
        let rows = queue.rows(|name| Some(name.to_string()));
        assert!(rows.windows(2).all(|pair| pair[0].2 < pair[1].2), "two entries of one queue hold one arrival, or run backwards");
        assert_eq!(rows.iter().map(|row| row.0.clone()).collect::<Vec<_>>(), (0..2_000usize).map(|name| name.to_string()).collect::<Vec<_>>());
    }

    // G-ORBITAL-CORE-286: across queues the arrival tie-break applies as within one, so of two equal ranks on two queues
    // the earlier arrival is taken.
    #[test]
    fn across_queues_equal_ranks_run_in_arrival_order() {
        let (mut a, mut b) = (RunQueue::default(), RunQueue::default());
        b.put(at("early", 1, 10));
        a.put(at("late", 1, 11));
        assert_eq!(picked_across(&[&a, &b]), Some(1), "the later arrival on the first queue was taken");
    }

    #[test]
    fn take_where_removes_the_named_entry_by_the_pick_rule_and_keeps_the_rest() {
        let mut queue = RunQueue::default();
        queue.push("a", 1);
        queue.push("b", 1);
        queue.push("b", 0);
        let taken = queue.take_where(|name| *name == "b").expect("b is queued");
        assert_eq!(taken.rank, 0, "the pick rule orders the named entries too");
        assert_eq!(queue.len(), 2);
        assert!(queue.take_where(|name| *name == "zzz").is_none(), "control: an absent name takes nothing");
        assert_eq!(queue.len(), 2);
    }

    // Control: a lower rank wins across queues whatever its arrival.
    #[test]
    fn control_across_queues_the_lower_rank_runs_first() {
        let (mut a, mut b) = (RunQueue::default(), RunQueue::default());
        a.put(at("early", 1, 10));
        b.put(at("call", 0, 11));
        assert_eq!(picked_across(&[&a, &b]), Some(1));
        assert_eq!(b.take().map(|entry| entry.item), Some("call"));
    }
}
