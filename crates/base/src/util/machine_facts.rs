//! What a run took from the machine it ran on that another run may not be given again: a random draw, the wall clock, the
//! time zone, an environment value, the timer table. Each place that takes one says so, and whoever keeps an answer
//! compares the count before and after: an answer given while it moved is never kept.

use core::sync::atomic::{AtomicUsize, Ordering};

static TAKEN: AtomicUsize = AtomicUsize::new(0);

/// A fact of this machine was taken.
pub fn note_taken() {
    TAKEN.fetch_add(1, Ordering::Relaxed);
}

/// How many were taken in this process so far.
pub fn taken() -> usize {
    TAKEN.load(Ordering::Relaxed)
}
