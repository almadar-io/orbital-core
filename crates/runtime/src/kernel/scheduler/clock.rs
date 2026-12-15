//! The kernel's one clock (P-058 step 11 W7, Erlang's timer wheel): every timer the kernel keeps is an entry in one
//! deadline table, and one supervised thread sleeps until the earliest and runs what is due. A timer's job only sends a
//! message, so the clock thread never runs kernel work itself. Nothing else in the kernel sleeps to keep time.

use crate::os_host::supervise::{self, Exit};
use orbital_core_base::sync::{Condvar, Mutex};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::{Arc, OnceLock};
use orbital_core_base::time_util::Instant;
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct Table {
    due: BinaryHeap<Reverse<(Instant, u64)>>,
    jobs: HashMap<u64, Job>,
    next: u64,
    started: bool,
}

/// The deadline table and the thread that keeps it.
#[derive(Default)]
pub(crate) struct Clock {
    table: Mutex<Table>,
    moved: Condvar,
}

/// How long the clock thread sleeps with nothing armed before it looks again; a new timer wakes it at once.
const IDLE: Duration = Duration::from_secs(60);

impl Clock {
    pub(crate) fn shared() -> &'static Arc<Clock> {
        static SHARED: OnceLock<Arc<Clock>> = OnceLock::new();
        SHARED.get_or_init(Arc::default)
    }

    /// Run `job` on the clock thread once `delay` has passed.
    pub(crate) fn after(self: &Arc<Self>, delay: Duration, job: impl FnOnce() + Send + 'static) {
        let mut table = self.table.lock();
        let id = table.next;
        table.next += 1;
        table.due.push(Reverse((orbital_core_base::time_util::instant_now() + delay, id)));
        table.jobs.insert(id, Box::new(job));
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

    /// Armed timers, for the table report.
    pub(crate) fn armed(&self) -> usize {
        self.table.lock().jobs.len()
    }

    fn keep(&self) -> Exit {
        loop {
            let due = {
                let mut table = self.table.lock();
                loop {
                    let now = orbital_core_base::time_util::instant_now();
                    match table.due.peek().map(|Reverse((at, id))| (*at, *id)) {
                        Some((at, id)) if at <= now => {
                            table.due.pop();
                            if let Some(job) = table.jobs.remove(&id) {
                                break job;
                            }
                        }
                        Some((at, _)) => {
                            self.moved.wait_for(&mut table, at - now);
                        }
                        None => {
                            self.moved.wait_for(&mut table, IDLE);
                        }
                    }
                }
            };
            due();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    // The clock runs timers in the order they fall due, whatever order they were armed in.
    #[test]
    fn timers_run_in_the_order_they_fall_due() {
        let clock = Arc::new(Clock::default());
        let (tx, rx) = mpsc::channel();
        for (name, ms) in [("late", 40u64), ("early", 5), ("middle", 20)] {
            let tx = tx.clone();
            clock.after(Duration::from_millis(ms), move || tx.send(name).unwrap());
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
        clock.after(Duration::from_millis(30), move || tx.send(Instant::now()).unwrap());
        let ran = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(ran.duration_since(armed) >= Duration::from_millis(30));
    }
}
