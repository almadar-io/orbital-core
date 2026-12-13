//! The host's worker threads for deferred asks (EXEC-CONC-3): a deferred ask runs on a worker that is waiting for work
//! rather than on a thread started for it. A worker starts only when every worker is busy, up to a bound
//! ([`MAX_WORKERS`], P-058 W19b-2, G-ORBITAL-CORE-309): past it a job waits in arrival order for the next free worker,
//! which no job blocks on, since no job waits on another job. A worker idle for a while ends.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    /// The waiting workers, the one that waited last on top: work goes to it, so a worker left waiting at the bottom
    /// ends once it has waited `idle_for`.
    idle: Vec<Arc<Condvar>>,
    threads: usize,
}

pub(crate) struct Workers {
    state: Mutex<State>,
    idle_for: Duration,
    bound: usize,
    name: &'static str,
}

const IDLE_FOR: Duration = Duration::from_secs(30);

/// The most workers the process runs at once: raw I/O in flight beyond it queues (backpressure, as a bounded set of
/// dirty I/O schedulers does).
pub(crate) const MAX_WORKERS: usize = 64;

impl Workers {
    pub(crate) fn new(idle_for: Duration) -> Arc<Self> {
        Self::bounded(idle_for, MAX_WORKERS)
    }

    pub(crate) fn bounded(idle_for: Duration, bound: usize) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(State::default()), idle_for, bound: bound.max(1), name: "os-worker" })
    }

    /// The process's workers, shared by every kernel and guest host in it.
    pub(crate) fn shared() -> &'static Arc<Workers> {
        static SHARED: OnceLock<Arc<Workers>> = OnceLock::new();
        SHARED.get_or_init(|| Workers::new(IDLE_FOR))
    }

    /// The lane for deferred asks that wait on a dispatch (a guest's, a service handler's): kept off the I/O lane, whose
    /// jobs never wait, so the asks a waiting dispatch makes always find an I/O worker (G-ORBITAL-CORE-366).
    pub(crate) fn waiting() -> &'static Arc<Workers> {
        static WAITING: OnceLock<Arc<Workers>> = OnceLock::new();
        WAITING.get_or_init(|| Arc::new(Self { state: Mutex::new(State::default()), idle_for: IDLE_FOR, bound: MAX_WORKERS, name: "dispatch-worker" }))
    }

    /// Run `job` on a waiting worker, or on a new one when none is waiting.
    pub(crate) fn submit(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.queue.push_back(Box::new(job));
        if let Some(waiting) = state.idle.pop() {
            waiting.notify_one();
            return Ok(());
        }
        if state.threads >= self.bound {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, lane = self.name, workers = state.threads, queued = state.queue.len(), "os-worker:saturated");
            return Ok(());
        }
        state.threads += 1;
        drop(state);
        let workers = Arc::clone(self);
        let started = super::supervise::spawn(self.name.to_string(), move || {
            Arc::clone(&workers).work();
            super::supervise::Exit::Done
        }, super::supervise::host_unhealthy);
        if let Err(error) = started {
            let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.threads -= 1;
            if state.threads == 0 {
                state.queue.pop_back();
                return Err(error);
            }
        }
        Ok(())
    }

    fn work(self: Arc<Self>) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(job) = state.queue.pop_front() {
                drop(state);
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                    tracing::error!("a deferred ask panicked on its worker");
                }
                state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                continue;
            }
            let mine = Arc::new(Condvar::new());
            state.idle.push(Arc::clone(&mine));
            let (woken, wait) = mine.wait_timeout(state, self.idle_for).unwrap_or_else(std::sync::PoisonError::into_inner);
            state = woken;
            state.idle.retain(|waiting| !Arc::ptr_eq(waiting, &mine));
            if wait.timed_out() && state.queue.is_empty() {
                state.threads -= 1;
                return;
            }
        }
    }

    #[cfg(test)]
    fn threads(&self) -> usize {
        self.state.lock().unwrap().threads
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[test]
    fn a_job_runs_on_a_worker() {
        let workers = Workers::new(Duration::from_secs(5));
        let (tx, rx) = mpsc::channel();
        workers.submit(move || tx.send(7).unwrap()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), 7);
    }

    #[test]
    fn jobs_one_after_another_reuse_one_worker() {
        let workers = Workers::new(Duration::from_secs(5));
        for i in 0..50 {
            let (tx, rx) = mpsc::channel();
            workers.submit(move || tx.send(i).unwrap()).unwrap();
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), i);
            while workers.state.lock().unwrap().idle.is_empty() {
                std::thread::yield_now();
            }
        }
        assert_eq!(workers.threads(), 1, "every job found the waiting worker");
    }

    // G-ORBITAL-CORE-309: past its bound the pool starts no thread; the job waits for the next free worker and runs.
    #[test]
    fn a_job_past_the_bound_waits_for_a_free_worker_and_then_runs() {
        let workers = Workers::bounded(Duration::from_secs(5), 2);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let (gate, started) = (Arc::clone(&gate), Arc::clone(&started));
            workers
                .submit(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    let (open, opened) = &*gate;
                    let mut open = open.lock().unwrap();
                    while !*open {
                        open = opened.wait(open).unwrap();
                    }
                })
                .unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < 2 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(started.load(Ordering::SeqCst), 2, "the third job waits while both workers are held");
        assert_eq!(workers.threads(), 2, "no thread past the bound");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < 3 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(started.load(Ordering::SeqCst), 3, "the waiting job ran once a worker was free");
    }

    #[test]
    fn jobs_that_block_each_get_a_worker_so_none_waits_on_another() {
        let workers = Workers::new(Duration::from_secs(5));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        for _ in 0..8 {
            let (gate, started) = (Arc::clone(&gate), Arc::clone(&started));
            workers
                .submit(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    let (open, opened) = &*gate;
                    let mut open = open.lock().unwrap();
                    while !*open {
                        open = opened.wait(open).unwrap();
                    }
                })
                .unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < 8 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(started.load(Ordering::SeqCst), 8, "eight blocked jobs run at once");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
    }

    #[test]
    fn an_idle_worker_ends() {
        let workers = Workers::new(Duration::from_millis(20));
        let (tx, rx) = mpsc::channel();
        workers.submit(move || tx.send(()).unwrap()).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while workers.threads() > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(workers.threads(), 0);
    }

    #[test]
    fn under_steady_light_work_the_workers_beyond_it_end() {
        let workers = Workers::new(Duration::from_millis(100));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        for _ in 0..6 {
            let gate = Arc::clone(&gate);
            workers
                .submit(move || {
                    let (open, opened) = &*gate;
                    let mut open = open.lock().unwrap();
                    while !*open {
                        open = opened.wait(open).unwrap();
                    }
                })
                .unwrap();
        }
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline && workers.threads() > 1 {
            let (tx, rx) = mpsc::channel();
            workers.submit(move || tx.send(()).unwrap()).unwrap();
            rx.recv_timeout(Duration::from_secs(1)).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(workers.threads(), 1, "a job every 20 ms keeps one worker, the burst's others end");
    }

    // P-058 step 11 W8: a worker is started through `supervise`, so it is in the supervision table while it runs.
    #[test]
    fn a_worker_runs_as_a_supervised_thread() {
        let workers = Workers::new(Duration::from_secs(5));
        let (tx, rx) = mpsc::channel();
        workers.submit(move || tx.send(super::super::supervise::thread_named("os-worker").is_some()).unwrap()).unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn edge_a_job_that_panics_leaves_its_worker_working() {
        let workers = Workers::new(Duration::from_secs(5));
        workers.submit(|| panic!("boom")).unwrap();
        let (tx, rx) = mpsc::channel();
        workers.submit(move || tx.send(1).unwrap()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
    }

    // G-ORBITAL-CORE-366: more jobs waiting on I/O than the pool holds all finish, since each waits on the waiting lane
    // and the I/O it needs runs on the I/O lane.
    #[test]
    fn jobs_waiting_on_io_past_the_bound_never_starve_the_io_they_wait_on() {
        let jobs = MAX_WORKERS + 8;
        let (done_tx, done_rx) = mpsc::channel();
        for i in 0..jobs {
            let done_tx = done_tx.clone();
            Workers::waiting()
                .submit(move || {
                    let (io_tx, io_rx) = mpsc::channel();
                    Workers::shared().submit(move || io_tx.send(i).unwrap()).unwrap();
                    done_tx.send(io_rx.recv_timeout(Duration::from_secs(20)).is_ok()).unwrap();
                })
                .unwrap();
        }
        let finished = (0..jobs).filter(|_| done_rx.recv_timeout(Duration::from_secs(30)).unwrap_or(false)).count();
        assert_eq!(finished, jobs);
    }
}
