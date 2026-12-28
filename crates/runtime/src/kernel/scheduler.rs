//! Scheduler threads (P-058 Phase 5, EXEC-CONC-9): one fixed set of threads per process runs every owner's and every
//! store call's mailbox. A thread runs kernel code while it holds one of the scheduler's run-queue slots; a runnable (a
//! mailbox with mail) is on at most one queue, gets one turn (one message) at a time and goes to the back of its queue
//! while it still has mail. A thread whose own queue is empty takes the runnable the pick rule names among the other
//! queues' next entries, watches its own queue briefly, then sleeps; who is woken for queued work is the idle rule
//! (`idle`). A message holds its thread, and so its slot, for as long as it runs: kernel code never blocks in a turn.
//!
//! [`driven`] runs the mailboxes of a pool no scheduler thread serves on the calling thread, [`threads`] on the scheduler
//! threads, and both choose among ready mailboxes by [`pick::pick`], the one pick rule.

use crate::kernel::schedule::{PassedPoint, PointStep, RecordedEntry};
use std::sync::atomic::{AtomicU64, Ordering};

// The scheduler's bookkeeping about the thread, no state of any process.
std::thread_local! {
    /// How many turns this thread is inside.
    static IN_TURN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BUDGET: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
    static PARKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks the calling thread as running a turn, of the driven lane or a scheduler thread, until dropped.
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

pub(crate) mod driven;
mod slot;
mod host_drive;
mod host_hook;
pub(crate) use host_hook::HostHook;
pub(crate) use host_drive::{drain_if_outside_turn, drain_posted, drive, outcome, refuse_in_turn, Driven, OnAsk};
pub(crate) mod host_wait;
pub(crate) mod pick;
pub(crate) mod serve;
pub(crate) mod spares;

/// The kernel's monotonic clock in nanoseconds; zero where the host has none.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) fn clock_ns() -> u64 {
    orbital_core_base::time_util::monotonic_ns()
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn clock_ns() -> u64 {
    0
}

pub(crate) mod clock;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod idle;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod threads;

/// Messages a runnable runs per turn before it goes to the back of its queue (owner 2026-11-30 night, R2).
pub(crate) const MESSAGES_PER_TURN: usize = 1;

/// Units of one cascade a scheduler turn runs before it yields at a unit boundary (P5-1b, owner 2026-11-30 night: turns
/// are bounded). The unit is the kernel's atomic step, so state is consistent at every boundary. A viewer's ordinary
/// dispatch, a delivery or a tick is a few to a few dozen units and ends in one turn; only a long cascade (a fan-out, a
/// loop, a tick over many rows) yields. At the box's measured step cost (tens to a few hundred microseconds) 64 units
/// is a few milliseconds, Erlang's slice of about a millisecond within an order of magnitude, while a yield (a park, a
/// requeue, a resume) costs microseconds, well under one unit.
pub const UNITS_PER_TURN: usize = 64;

/// Turns in a row a scheduler thread may give its run-next slot, or a mailbox its resumes at its front, before the
/// thread's own queue gets one (Go's `runnext` inherits its time slice for the same reason). A viewer's request parks
/// about five times, so eight covers one request's chain of resumes, while a ping-pong of two owners delays the rest of
/// the queue by at most eight short turns.
pub(crate) const RUN_NEXT_STREAK: usize = 8;

/// The units this thread's turn may still run before its cascade yields, and whether it yielded: armed by a scheduler
/// turn that can resume a yielded cascade, off inside a unit and while a host answers, restored when dropped. A turn
/// armed to park (a viewer's dispatch run as its session's message, P5-4) may also end at a call its dispatch waits on.
#[must_use = "a turn's budget holds only while its guard is held"]
pub(crate) struct TurnBudget(Option<(usize, bool)>, bool, usize);

impl TurnBudget {
    fn set(budget: Option<(usize, bool)>, parks: bool) -> Self {
        TurnBudget(BUDGET.with(|held| held.replace(budget)), PARKS.with(|held| held.replace(parks)), budget.map_or(0, |(units, _)| units))
    }

    /// The units this turn has run so far.
    pub(crate) fn spent(&self) -> usize {
        BUDGET.with(|budget| budget.get().map_or(0, |(left, _)| self.2.saturating_sub(left)))
    }

    #[cfg(test)]
    pub(crate) fn arm(units: usize) -> Self {
        Self::set(Some((units.max(1), false)), false)
    }

    pub(crate) fn arm_parking(units: usize) -> Self {
        Self::set(Some((units.max(1), false)), true)
    }

    fn off() -> Self {
        Self::set(None, false)
    }
}

/// Runs `run` with no turn budget armed: what it runs is not the yielded cascade's work.
pub(crate) fn off_budget<R>(run: impl FnOnce() -> R) -> R {
    let _off = TurnBudget::off();
    run()
}

/// Scopes one unit, which runs whole: its nested work is not charged and may not park.
pub(crate) fn atomic_unit_scope() -> TurnBudget {
    TurnBudget::off()
}

impl Drop for TurnBudget {
    fn drop(&mut self) {
        let (outer, parks) = (self.0, self.1);
        BUDGET.with(|budget| budget.set(outer));
        PARKS.with(|held| held.set(parks));
    }
}

/// Whether this thread's turn may end at a call its dispatch waits on, the dispatch's rest parked on the call (P5-4).
pub(crate) fn turn_parks() -> bool {
    PARKS.with(std::cell::Cell::get)
}

/// One unit committed at a unit boundary: whether the turn's budget is spent now and its cascade yields here. A turn
/// yields once; with no budget armed nothing yields.
pub(crate) fn spend_unit() -> bool {
    BUDGET.with(|budget| match budget.get() {
        Some((left, false)) => {
            let left = left.saturating_sub(1);
            budget.set(Some((left, left == 0)));
            left == 0
        }
        _ => false,
    })
}

/// Whether this thread's turn yielded a cascade.
pub(crate) fn turn_yielded() -> bool {
    BUDGET.with(|budget| matches!(budget.get(), Some((_, true))))
}

/// How a turn left its runnable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnEnd {
    /// It still holds a message that can run now: it goes to the back of its queue.
    More,
    /// Nothing it holds can run now: it is on no queue until a new message starts it again.
    Empty,
}

/// A mailbox a scheduler thread gives turns to.
pub(crate) trait Runnable: Send + Sync {
    /// Run at most [`MESSAGES_PER_TURN`] messages.
    fn turn(&self) -> TurnEnd;
    /// The name a controlled schedule offers it under (`pick:<label>`).
    fn label(&self) -> String;
    /// A scheduler thread crashed outside a message with it in hand: let its mail run again.
    fn abandoned(&self);
    /// The pick rule's order ([`pick::pick`]): 0 for a runnable whose next message is a call or a resume after a reply,
    /// 1 for any other. Lower runs first; equal ranks run in arrival order (EXEC-CONC-2).
    fn rank(&self) -> u8 {
        1
    }
    /// The process this runnable runs the mail of, spelled as `proc/table` names it; empty when it names none.
    fn process(&self) -> String {
        String::new()
    }
    /// The pool whose process this runs: a queue two pools share answers each pool only its own.
    fn pool(&self) -> u64 {
        0
    }
}

/// The messages the scheduler ran for one pool, in start order, kept once the pool's record is turned on.
#[derive(Default)]
pub(crate) struct PoolRecord(std::sync::OnceLock<std::sync::Mutex<Vec<PassedPoint>>>);

impl PoolRecord {
    pub(crate) fn turn_on(&self) {
        self.0.get_or_init(Default::default);
    }

    pub(crate) fn is_on(&self) -> bool {
        self.0.get().is_some()
    }

    /// The message `entry` starts at the place `place`; dropped while the record is off.
    pub(crate) fn note(&self, place: Option<usize>, entry: &RecordedEntry) {
        let Some(ran) = self.0.get() else { return };
        let step = entry.step();
        if matches!(step, PointStep::Message { .. }) {
            let mailbox = place.map_or_else(|| "program".to_string(), |index| format!("scheduler-{index}"));
            ran.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(PassedPoint { mailbox, step });
        }
    }

    /// What was recorded; `None` while the record is off.
    pub(crate) fn passed(&self) -> Option<Vec<PassedPoint>> {
        self.0.get().map(|ran| ran.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone())
    }
}

/// One scheduler slot as `sched/slots` and `sched/queues` read it for one pool: its index, how many of the pool's
/// runnables its run queue holds, whether its thread sleeps, and those runnables as `(process, rank, arrival)` in pick order.
pub(crate) struct SlotRow {
    pub(crate) slot: usize,
    pub(crate) queued: usize,
    pub(crate) sleeping: bool,
    pub(crate) entries: Vec<(String, u8, u64)>,
}

/// The units this thread's turn may still run before its cascade yields; none when no turn is armed.
pub(crate) fn units_left() -> Option<usize> {
    BUDGET.with(|budget| budget.get().map(|(left, _)| left))
}

pub(crate) type Ready = std::sync::Arc<dyn Runnable>;

/// One timed leg's running totals: microseconds summed, times, and the longest; atomics only.
#[derive(Default)]
pub(crate) struct Timing {
    sum_us: AtomicU64,
    count: AtomicU64,
    max_us: AtomicU64,
}

impl Timing {
    /// The leg that began at `start_ns` (the kernel's monotonic clock) ended now.
    pub(crate) fn since(&self, start_ns: u64) {
        let us = clock_ns().saturating_sub(start_ns) / 1_000;
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    /// `other`'s totals added to these: a leg timed per thread is read as one.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn absorb(&self, other: &Timing) {
        self.sum_us.fetch_add(other.sum_us.load(Ordering::Relaxed), Ordering::Relaxed);
        self.count.fetch_add(other.count.load(Ordering::Relaxed), Ordering::Relaxed);
        self.max_us.fetch_max(other.max_us.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// Its rows, named `<name>Us`, `<name>Count` and `<name>MaxUs` by `names`.
    pub(crate) fn rows(&self, names: [&'static str; 3]) -> [(&'static str, usize); 3] {
        let count = |n: &AtomicU64| usize::try_from(n.load(Ordering::Relaxed)).unwrap_or(usize::MAX);
        [(names[0], count(&self.sum_us)), (names[1], count(&self.count)), (names[2], count(&self.max_us))]
    }
}

/// Messages run on threads that hold no slot of the process's shared scheduler: a host's thread on a calling-thread
/// scheduler, a controlled schedule's one thread.
static MESSAGES_ELSEWHERE: AtomicU64 = AtomicU64::new(0);

/// Count one mailbox message run: by the scheduler slot the calling thread holds (a count only that thread writes),
/// else by the one count the other threads share.
pub(crate) fn note_message() {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    if threads::note_message() {
        return;
    }
    MESSAGES_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn messages_elsewhere() -> u64 {
    MESSAGES_ELSEWHERE.load(Ordering::Relaxed)
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) use threads::{place_on_slot, remove_from_slot, slot_rows};

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use threads::{slot_count, slot_held};
/// No scheduler thread runs: every step is its host thread's.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn slot_count() -> usize {
    0
}
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn slot_held() -> Option<usize> {
    None
}

/// One place per scheduler slot for its front of a program's memo.
pub(super) fn memo_fronts() -> Box<[std::sync::OnceLock<std::sync::Arc<orbital_core_eval::evaluator::literal_list::ProgramMemo>>]> {
    (0..slot_count()).map(|_| Default::default()).collect()
}

impl super::RuntimeKernel {
    /// The program's per-list memo as the thread running a step reads it: its scheduler slot's own front, so finding a
    /// list's plan or a binding's path writes no word another slot writes; the program's memo itself on any other thread.
    pub(super) fn step_memo(&self) -> std::sync::Arc<orbital_core_eval::evaluator::literal_list::ProgramMemo> {
        use orbital_core_eval::evaluator::literal_list::ProgramMemo;
        let front = slot_held().and_then(|slot| self.memo_fronts.get(slot));
        std::sync::Arc::clone(front.map_or(&self.program_memo, |front| front.get_or_init(|| ProgramMemo::front_of(&self.program_memo))))
    }
}

/// No scheduler thread runs here: no slot holds a runnable.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn remove_from_slot(_at: usize, _pool: u64, _process: &str) -> Option<pick::Queued<Ready>> {
    None
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn place_on_slot(_at: usize, entry: pick::Queued<Ready>) -> Result<(), pick::Queued<Ready>> {
    Err(entry)
}

/// The process's scheduler slots; none where no scheduler thread runs.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn slot_rows(_pool: u64) -> Vec<SlotRow> {
    Vec::new()
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) use threads::{never_blocks_a_scheduler, SCHEDULER_BLOCKS, on_scheduler_thread, run_next_tables, scheduler_tables, Schedulers};

/// Whether the calling thread is one of the process's scheduler threads.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn on_scheduler_thread() -> bool {
    false
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn never_blocks_a_scheduler(_what: &str) {}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    // P5-1b: an armed turn yields once, at the unit that spends its budget; off inside a unit, and restored after.
    #[test]
    fn an_armed_turn_yields_once_at_the_unit_that_spends_its_budget() {
        let _turn = TurnBudget::arm(3);
        assert!(!spend_unit() && !spend_unit());
        {
            let _unit = TurnBudget::off();
            assert!(!spend_unit() && !turn_yielded(), "a unit's own nested work spent the turn's budget");
        }
        assert!(spend_unit(), "the third unit did not spend the budget");
        assert!(turn_yielded());
        assert!(!spend_unit(), "a turn yielded twice");
    }

    // P5-4: only a turn armed to park parks; off inside a unit or a host's answer, and restored after.
    #[test]
    fn a_turn_armed_to_park_parks_and_its_units_and_answers_do_not() {
        assert!(!turn_parks());
        {
            let _turn = TurnBudget::arm_parking(3);
            assert!(turn_parks());
            {
                let _unit = TurnBudget::off();
                assert!(!turn_parks(), "a unit's own nested work may park");
            }
            assert!(turn_parks(), "the turn's parking was not restored after its unit");
        }
        assert!(!turn_parks());
        let _plain = TurnBudget::arm(3);
        assert!(!turn_parks(), "a turn armed only to yield parks");
    }

    // Control: with no turn armed no unit yields.
    #[test]
    fn control_with_no_turn_armed_no_unit_yields() {
        assert!((0..2 * UNITS_PER_TURN).all(|_| !spend_unit()));
        assert!(!turn_yielded());
    }
}
