//! The kernel's one clock (P-058 step 11 W7, Erlang's timer wheel): every timer the kernel keeps is an entry in a
//! [`Deadlines`] table. Natively one supervised thread sleeps until the earliest and delivers what is due; a [`Timer`] is
//! data naming its owner, so the clock thread never runs the owner's work itself. Where there is no thread, the table's holder takes
//! what is due at the instant its host wakes it. Nothing else in the kernel sleeps to keep time.

use std::collections::BTreeMap;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use crate::os_host::supervise::{self, Exit};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use orbital_core_base::sync::{Condvar, Mutex};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use std::sync::{Arc, OnceLock, Weak};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use std::time::Duration;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use super::driven::DrivenLane;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use super::Ready;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use crate::kernel::reply_wait::CallGate;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use crate::kernel::RuntimeKernel;

/// An armed entry of a [`Deadlines`] table: its instant, then its place among entries of that instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DeadlineId {
    at_ms: u64,
    arrival: u64,
}

/// The one deadline table: entries in the order they fall due, on the clock of whoever holds it.
pub(crate) struct Deadlines<T> {
    due: BTreeMap<DeadlineId, T>,
    next: u64,
}

impl<T> Default for Deadlines<T> {
    fn default() -> Self {
        Deadlines { due: BTreeMap::new(), next: 0 }
    }
}

impl<T> Deadlines<T> {
    pub(crate) fn arm(&mut self, at_ms: u64, entry: T) -> DeadlineId {
        let id = DeadlineId { at_ms, arrival: self.next };
        self.next += 1;
        self.due.insert(id, entry);
        id
    }

    pub(crate) fn cancel(&mut self, id: DeadlineId) -> Option<T> {
        self.due.remove(&id)
    }

    pub(crate) fn next_due_ms(&self) -> Option<u64> {
        self.due.keys().next().map(|id| id.at_ms)
    }

    /// The earliest entry due by `now_ms`, taken out.
    pub(crate) fn take_due(&mut self, now_ms: u64) -> Option<T> {
        let id = *self.due.keys().next().filter(|id| id.at_ms <= now_ms)?;
        self.due.remove(&id)
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn len(&self) -> usize {
        self.due.len()
    }
}

/// What the clock delivers when a timer falls due: each variant names one fixed, non-blocking step.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) enum Timer {
    /// A kept clock's wake: its pass is sent to the scheduler.
    Pass { kernel: Weak<RuntimeKernel>, generation: u64 },
    /// A waiting answer's timeout: a turn of the scheduler ends the call, as its wakes are its waiter's work.
    Answer(Ready),
    /// A follow's wait ran out: it is marked and the queue's drains are woken.
    Stall { expired: Arc<AtomicBool>, queue: Weak<DrivenLane> },
    /// A `program/dispatch { reply }` wait ran out: its route is sent to a worker.
    Reply(Weak<CallGate>),
    #[cfg(test)]
    Test(Box<dyn FnOnce() + Send>),
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl Timer {
    fn deliver(self) {
        match self {
            Timer::Pass { kernel, generation } => crate::kernel::deadlines::post_pass(kernel, generation),
            Timer::Answer(ready) => {
                if let Err(ready) = super::Schedulers::shared().enqueue(ready, 0) {
                    ready.abandoned();
                }
            }
            Timer::Stall { expired, queue } => {
                expired.store(true, Ordering::Release);
                if let Some(queue) = queue.upgrade() {
                    queue.wake();
                }
            }
            Timer::Reply(gate) => {
                if let Some(gate) = gate.upgrade() {
                    gate.ran_out();
                }
            }
            #[cfg(test)]
            Timer::Test(run) => run(),
        }
    }
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
const NS_PER_MS: u64 = 1_000_000;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[derive(Default)]
struct Table {
    due: Deadlines<Timer>,
    started: bool,
}

/// The deadline table and the thread that keeps it.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[derive(Default)]
pub(crate) struct Clock {
    table: Mutex<Table>,
    moved: Condvar,
}

/// How long the clock thread sleeps with nothing armed before it looks again; a new timer wakes it at once.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
const IDLE: Duration = Duration::from_secs(60);

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl Clock {
    pub(crate) fn shared() -> &'static Arc<Clock> {
        static SHARED: OnceLock<Arc<Clock>> = OnceLock::new();
        SHARED.get_or_init(Arc::default)
    }

    /// Deliver `timer` once `delay` has passed.
    pub(crate) fn after(self: &Arc<Self>, delay: Duration, timer: Timer) {
        let mut table = self.table.lock();
        // Rounded up, so a timer is never delivered before its delay has passed.
        let delay_ns = u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX);
        let at_ms = orbital_core_base::time_util::monotonic_ns().saturating_add(delay_ns).div_ceil(NS_PER_MS);
        table.due.arm(at_ms, timer);
        if !table.started {
            table.started = true;
            let clock = Arc::clone(self);
            #[allow(clippy::disallowed_methods)] // the scheduler's clock thread (EXEC-CONC-0)
            if let Err(error) = supervise::spawn("orb-clock".to_string(), move || clock.keep(), supervise::host_unhealthy) {
                table.started = false;
                tracing::error!(%error, "the kernel clock could not start");
            }
        }
        self.moved.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn after_run(self: &Arc<Self>, delay: Duration, run: impl FnOnce() + Send + 'static) {
        self.after(delay, Timer::Test(Box::new(run)));
    }

    /// Armed timers, for the table report.
    pub(crate) fn armed(&self) -> usize {
        self.table.lock().due.len()
    }

    fn keep(&self) -> Exit {
        loop {
            let due = {
                let mut table = self.table.lock();
                loop {
                    let now_ns = orbital_core_base::time_util::monotonic_ns();
                    if let Some(timer) = table.due.take_due(now_ns / NS_PER_MS) {
                        break timer;
                    }
                    match table.due.next_due_ms() {
                        Some(at_ms) => {
                            let wait = at_ms.saturating_mul(NS_PER_MS).saturating_sub(now_ns);
                            self.moved.wait_for(&mut table, Duration::from_nanos(wait));
                        }
                        None => {
                            self.moved.wait_for(&mut table, IDLE);
                        }
                    }
                }
            };
            due.deliver();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::time_util::Instant;
    use std::sync::mpsc;

    #[test]
    fn due_entries_taken_in_deadline_order_without_a_thread() {
        let mut table = Deadlines::default();
        table.arm(40, "late");
        let gone = table.arm(5, "cancelled");
        table.arm(10, "early");
        table.arm(20, "middle");
        assert_eq!(table.cancel(gone), Some("cancelled"));
        assert_eq!(table.next_due_ms(), Some(10));
        assert_eq!(table.take_due(9), None);
        assert_eq!(table.take_due(30), Some("early"));
        assert_eq!(table.take_due(30), Some("middle"));
        assert_eq!(table.take_due(30), None);
        assert_eq!(table.next_due_ms(), Some(40));
    }

    // The clock runs timers in the order they fall due, whatever order they were armed in.
    #[test]
    fn timers_run_in_the_order_they_fall_due() {
        let clock = Arc::new(Clock::default());
        let (tx, rx) = mpsc::channel();
        for (name, ms) in [("late", 40u64), ("early", 5), ("middle", 20)] {
            let tx = tx.clone();
            clock.after_run(Duration::from_millis(ms), move || tx.send(name).unwrap());
        }
        let order: Vec<&str> = (0..3).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect();
        assert_eq!(order, ["early", "middle", "late"]);
        assert_eq!(clock.armed(), 0);
    }

    // Control: a timer does not run before its delay.
    #[test]
    fn control_a_timer_waits_for_its_delay() {
        let clock = Arc::new(Clock::default());
        let (tx, rx) = mpsc::channel();
        let armed = Instant::now();
        clock.after_run(Duration::from_millis(30), move || tx.send(Instant::now()).unwrap());
        let ran = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(ran.duration_since(armed) >= Duration::from_millis(30));
    }
}
