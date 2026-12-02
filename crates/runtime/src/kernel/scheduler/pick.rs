//! The one pick rule (EXEC-CONC-2, EXEC-CONC-9): of the runnables ready at once the lowest rank runs first, and equal ranks
//! run in arrival order. Every driver that chooses among ready mailboxes calls it: the calling-thread scheduler, a
//! scheduler thread's run queue, and a controlled schedule that runs free.

/// The index of the runnable to run among `ranks`, listed in arrival order: the lowest rank, then the earliest arrival;
/// `None` when nothing is ready.
pub(crate) fn pick(ranks: impl IntoIterator<Item = u8>) -> Option<usize> {
    ranks.into_iter().enumerate().min_by_key(|(at, rank)| (*rank, *at)).map(|(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::pick;

    #[test]
    fn the_lowest_rank_runs_first_and_equal_ranks_in_arrival_order() {
        assert_eq!(pick([1, 1, 0, 0]), Some(2));
        assert_eq!(pick([1, 1, 1]), Some(0));
        assert_eq!(pick([]), None);
    }
}
