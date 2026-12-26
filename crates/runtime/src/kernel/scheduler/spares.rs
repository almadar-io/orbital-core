//! What a scheduler's thread keeps of the runs that finished on it, for its next run to take: no run locks a shared pool.
//! It holds no state a step reads: a run that finds no spare makes its own.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_eval::evaluator::islands::RunIslands;
use orbital_core_eval::evaluator::steps::StepMeter;
use std::sync::Arc;

/// The step meters and published island runners. Runners of an older publication are dropped.
#[derive(Default)]
struct Spares {
    meters: Vec<Arc<StepMeter>>,
    generation: u64,
    islands: Vec<RunIslands>,
}

/// The most of each a thread keeps: a run may end on another thread than the one that started it, so a thread that
/// ends more runs than it starts would otherwise keep one of each per run, for good.
const SPARES_PER_THREAD: usize = 8;

std::thread_local! {
    static SPARES: std::cell::RefCell<Spares> = std::cell::RefCell::default();
}

pub(in crate::kernel) fn take_meter() -> Arc<StepMeter> {
    SPARES.with_borrow_mut(|spares| spares.meters.pop()).unwrap_or_default()
}

/// A spare runner of the publication `generation`.
pub(in crate::kernel) fn take_islands(generation: u64) -> Option<RunIslands> {
    SPARES.with_borrow_mut(|spares| {
        if spares.generation != generation {
            spares.islands.clear();
            spares.generation = generation;
        }
        spares.islands.pop()
    })
}

/// What a finished run held: its meter when nothing else holds it, and its runner with the publication it is of.
pub(in crate::kernel) fn give_back(meter: Option<Arc<StepMeter>>, islands: Option<(RunIslands, u64)>) {
    // A run dropped while its thread is ending has no spares to return to; what it holds is freed.
    let _ = SPARES.try_with(|spares| {
        let mut spares = spares.borrow_mut();
        if let Some(meter) = meter.filter(|_| spares.meters.len() < SPARES_PER_THREAD) {
            meter.reset();
            spares.meters.push(meter);
        }
        if let Some((islands, published)) = islands {
            if published != 0 && spares.generation == published && spares.islands.len() < SPARES_PER_THREAD {
                spares.islands.push(islands);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_keeps_a_bounded_number_of_spare_meters() {
        for _ in 0..SPARES_PER_THREAD * 3 {
            give_back(Some(Arc::default()), None);
        }
        assert_eq!(SPARES.with_borrow(|spares| spares.meters.len()), SPARES_PER_THREAD);
    }
}
