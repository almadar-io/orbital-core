//! Scheduler threads (P-058 Phase 5, EXEC-CONC-9): one fixed set of threads per process runs every owner's and every
//! store frame's mailbox. A thread runs kernel code while it holds one of the scheduler's run-queue slots; a runnable (a
//! mailbox with mail) is on at most one queue, gets one turn (one message) at a time and goes to the back of its queue
//! while it still has mail. A thread whose own queue is empty steals one runnable from another queue's front, spins
//! briefly, then sleeps. A thread that must block inside a message holds a [`Blocking`] guard: it gives its slot up and a
//! spare takes it, so as many threads as there are slots keep running kernel code; when the wait ends the thread finishes
//! its message, then takes a free slot or parks as a spare.
//!
//! [`here`] runs the mailboxes of a pool no scheduler thread serves on the calling thread, [`threads`] on the scheduler
//! threads, and both choose among ready mailboxes by [`pick::pick`], the one pick rule.

use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) mod here;
pub(crate) mod pick;

/// The kernel's monotonic clock in nanoseconds; zero where the host has none.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) fn clock_ns() -> u64 {
    orbital_core_base::time_util::monotonic_ns()
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn clock_ns() -> u64 {
    0
}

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

std::thread_local! {
    static BUDGET: std::cell::Cell<Option<(usize, bool)>> = const { std::cell::Cell::new(None) };
    static PARKS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The units this thread's turn may still run before its cascade yields, and whether it yielded: armed by a scheduler
/// turn that can resume a yielded cascade, off inside a unit and while a host answers, restored when dropped. A turn
/// armed to park (a viewer's dispatch run as its session's message, P5-4) may also end at a call its dispatch waits on.
#[must_use = "a turn's budget holds only while its guard is held"]
pub(crate) struct TurnBudget(Option<(usize, bool)>, bool);

impl TurnBudget {
    fn set(budget: Option<(usize, bool)>, parks: bool) -> Self {
        TurnBudget(BUDGET.with(|held| held.replace(budget)), PARKS.with(|held| held.replace(parks)))
    }

    #[cfg(test)]
    pub(crate) fn arm(units: usize) -> Self {
        Self::set(Some((units.max(1), false)), false)
    }

    pub(crate) fn arm_parking(units: usize) -> Self {
        Self::set(Some((units.max(1), false)), true)
    }

    pub(crate) fn off() -> Self {
        Self::set(None, false)
    }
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
#[cfg_attr(not(all(feature = "std", not(target_arch = "wasm32"))), allow(dead_code))]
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
#[cfg_attr(not(all(feature = "std", not(target_arch = "wasm32"))), allow(dead_code))]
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

    /// Its rows, named `<name>Us`, `<name>Count` and `<name>MaxUs` by `names`.
    pub(crate) fn rows(&self, names: [&'static str; 3]) -> [(&'static str, usize); 3] {
        let count = |n: &AtomicU64| usize::try_from(n.load(Ordering::Relaxed)).unwrap_or(usize::MAX);
        [(names[0], count(&self.sum_us)), (names[1], count(&self.count)), (names[2], count(&self.max_us))]
    }
}

static MESSAGES: AtomicU64 = AtomicU64::new(0);

/// Count one mailbox message run.
pub(crate) fn note_message() {
    MESSAGES.fetch_add(1, Ordering::Relaxed);
}

/// Why a scheduler thread is blocked inside a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(all(feature = "std", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) enum BlockKind {
    /// A session's turn kept by its dispatch while that dispatch waits on a call.
    SessionTurn,
    /// A call slot's one reply awaited in place: another owner's, a store driver's, a guest's.
    Call,
    /// A mount's lineage settling.
    MountLineage,
    /// A completion waiting for the dispatch that deferred its key.
    AskingDispatch,
    /// An orbital another kernel is loading.
    LazyLoad,
    /// A synchronous host ask answered in place.
    HostAsk,
    /// A socket's earlier write.
    SocketWrite,
    /// An inbound request waiting for its late answer.
    InboundAnswer,
    /// A controlled schedule's stop point.
    Schedule,
}

const KINDS: usize = 9;

#[cfg_attr(not(all(feature = "std", not(target_arch = "wasm32"))), allow(dead_code))]
static EVER_BLOCKED: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];

#[cfg_attr(not(all(feature = "std", not(target_arch = "wasm32"))), allow(dead_code))]
impl BlockKind {
    pub(crate) const ALL: [BlockKind; KINDS] = [
        BlockKind::SessionTurn,
        BlockKind::Call,
        BlockKind::MountLineage,
        BlockKind::AskingDispatch,
        BlockKind::LazyLoad,
        BlockKind::HostAsk,
        BlockKind::SocketWrite,
        BlockKind::InboundAnswer,
        BlockKind::Schedule,
    ];

    fn index(self) -> usize {
        self as usize
    }

    pub(crate) fn table(self) -> &'static str {
        match self {
            BlockKind::SessionTurn => "schedulerBlockedSessionTurn",
            BlockKind::Call => "schedulerBlockedCall",
            BlockKind::MountLineage => "schedulerBlockedMountLineage",
            BlockKind::AskingDispatch => "schedulerBlockedAskingDispatch",
            BlockKind::LazyLoad => "schedulerBlockedLazyLoad",
            BlockKind::HostAsk => "schedulerBlockedHostAsk",
            BlockKind::SocketWrite => "schedulerBlockedSocketWrite",
            BlockKind::InboundAnswer => "schedulerBlockedInboundAnswer",
            BlockKind::Schedule => "schedulerBlockedSchedule",
        }
    }

    /// The row counting every wait of this kind a scheduler thread ever entered.
    pub(crate) fn ever_table(self) -> &'static str {
        match self {
            BlockKind::SessionTurn => "schedulerEverBlockedSessionTurn",
            BlockKind::Call => "schedulerEverBlockedCall",
            BlockKind::MountLineage => "schedulerEverBlockedMountLineage",
            BlockKind::AskingDispatch => "schedulerEverBlockedAskingDispatch",
            BlockKind::LazyLoad => "schedulerEverBlockedLazyLoad",
            BlockKind::HostAsk => "schedulerEverBlockedHostAsk",
            BlockKind::SocketWrite => "schedulerEverBlockedSocketWrite",
            BlockKind::InboundAnswer => "schedulerEverBlockedInboundAnswer",
            BlockKind::Schedule => "schedulerEverBlockedSchedule",
        }
    }

    pub(crate) fn ever_blocked(self) -> usize {
        usize::try_from(EVER_BLOCKED[self.index()].load(Ordering::Relaxed)).unwrap_or(usize::MAX)
    }
}

/// A wait inside a message, held for as long as the wait lasts. On a scheduler thread the outermost one gives the
/// thread's slot up, so a spare runs the queues meanwhile; anywhere else it does nothing.
#[must_use = "a wait is compensated only while its guard is held"]
pub(crate) struct Blocking {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    held: threads::Held,
}

impl Blocking {
    #[allow(clippy::let_and_return)]
    pub(crate) fn enter(kind: BlockKind) -> Self {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let entered = {
            if threads::on_scheduler_thread() {
                EVER_BLOCKED[kind.index()].fetch_add(1, Ordering::Relaxed);
            }
            Blocking { held: threads::block(kind) }
        };
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let entered = {
            let _ = kind;
            Blocking {}
        };
        entered
    }
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl Drop for Blocking {
    fn drop(&mut self) {
        threads::unblock(&mut self.held);
    }
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) use threads::{on_scheduler_thread, run_next_tables, scheduler_tables, Schedulers};

/// Whether the calling thread is one of the process's scheduler threads.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn on_scheduler_thread() -> bool {
    false
}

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

    // The table report carries one blocked row per kind; a wait off the scheduler threads changes nothing.
    #[test]
    fn the_tables_carry_a_blocked_row_per_kind() {
        let _blocked = Blocking::enter(BlockKind::HostAsk);
        let tables = scheduler_tables();
        assert!(tables.iter().any(|(table, _)| *table == "schedulerBlockedHostAsk"), "{tables:?}");
    }
}
