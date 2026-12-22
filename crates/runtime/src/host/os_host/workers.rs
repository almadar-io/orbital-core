//! The host's worker threads for deferred asks (EXEC-CONC-3): a deferred ask runs on a worker that is waiting for work
//! rather than on a thread started for it. A worker starts only when every worker is busy, up to a bound
//! ([`MAX_WORKERS`], P-058 W19b-2, G-ORBITAL-CORE-309): past it a job waits in arrival order for the next free worker,
//! which no job blocks on, since no job waits on another job. A worker idle for a while ends.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// Called once: `None` runs the job, `Some` says why no thread could run it.
pub(crate) type Job = Box<dyn FnOnce(Option<std::io::Error>) + Send + 'static>;

/// A job with nobody to tell: one that cannot run is dropped.
pub(crate) fn job(run: impl FnOnce() + Send + 'static) -> Job {
    Box::new(move |refused| {
        if refused.is_none() {
            run();
        }
    })
}

#[derive(Default)]
struct State {
    /// Each owner's jobs in arrival order; `ring` holds the owners with jobs queued, the next to be served first.
    queues: HashMap<usize, VecDeque<Job>>,
    ring: VecDeque<usize>,
    running: HashMap<usize, usize>,
    queued: usize,
    /// The waiting workers, the one that waited last on top: work goes to it, so a worker left waiting at the bottom
    /// ends once it has waited `idle_for`.
    idle: Vec<Arc<Condvar>>,
    threads: usize,
}

impl State {
    fn push(&mut self, owner: usize, job: Job) {
        let queue = self.queues.entry(owner).or_default();
        if queue.is_empty() {
            self.ring.push_back(owner);
        }
        queue.push_back(job);
        self.queued += 1;
    }

    /// The owner's last queued job, handed back so its drop runs outside the state lock (EXEC-CONC-15).
    fn unpush(&mut self, owner: usize) -> Option<Job> {
        let queue = self.queues.get_mut(&owner)?;
        let job = queue.pop_back();
        if job.is_some() {
            self.queued -= 1;
        }
        if queue.is_empty() {
            self.queues.remove(&owner);
            self.ring.retain(|o| *o != owner);
        }
        job
    }

    /// The next job round-robin across owners, skipping an owner already running `share` jobs; jobs no program owns are
    /// many callers' own, so they are not held to one owner's share.
    fn take(&mut self, share: usize) -> Option<(usize, Job)> {
        let at = self.ring.iter().position(|o| *o == NO_OWNER || self.running.get(o).copied().unwrap_or(0) < share)?;
        let owner = self.ring.remove(at)?;
        let queue = self.queues.get_mut(&owner)?;
        let job = queue.pop_front()?;
        if queue.is_empty() {
            self.queues.remove(&owner);
        } else {
            self.ring.push_back(owner);
        }
        self.queued -= 1;
        *self.running.entry(owner).or_default() += 1;
        Some((owner, job))
    }

    fn finish(&mut self, owner: usize) {
        if let Some(n) = self.running.get_mut(&owner) {
            *n -= 1;
            if *n == 0 {
                self.running.remove(&owner);
            }
        }
    }
}

pub(crate) struct Workers {
    state: Mutex<State>,
    idle_for: Duration,
    bound: usize,
    share: usize,
    name: &'static str,
}

const IDLE_FOR: Duration = Duration::from_secs(30);

/// The most workers the process runs at once: raw I/O in flight beyond it queues (backpressure, as a bounded set of
/// dirty I/O schedulers does).
pub(crate) const MAX_WORKERS: usize = 64;

/// The fraction of the pool one owner may hold at once (1/N): an app whose store is dead holds its workers until each
/// connect times out, and a quarter of the pool is all it may take from the apps sharing the host (G-ORBITAL-CORE-366).
const SHARE_DIVISOR: usize = 4;

/// The owner of a job that names none.
const NO_OWNER: usize = 0;

impl Workers {
    pub(crate) fn new(idle_for: Duration) -> Arc<Self> {
        Self::bounded(idle_for, MAX_WORKERS)
    }

    pub(crate) fn bounded(idle_for: Duration, bound: usize) -> Arc<Self> {
        let bound = bound.max(1);
        Arc::new(Self { state: Mutex::new(State::default()), idle_for, bound, share: (bound / SHARE_DIVISOR).max(1), name: "os-worker" })
    }

    /// The process's workers, shared by every kernel and guest host in it.
    pub(crate) fn shared() -> &'static Arc<Workers> {
        static SHARED: OnceLock<Arc<Workers>> = OnceLock::new();
        SHARED.get_or_init(|| Workers::new(IDLE_FOR))
    }

    /// The lane for deferred asks that wait on a dispatch (a guest's, a service handler's): kept off the I/O lane, whose
    /// jobs never wait, so the asks a waiting dispatch makes always find an I/O worker (G-ORBITAL-CORE-366). Its jobs
    /// wait on each other's dispatches, so no owner share applies.
    pub(crate) fn waiting() -> &'static Arc<Workers> {
        static WAITING: OnceLock<Arc<Workers>> = OnceLock::new();
        WAITING.get_or_init(|| Arc::new(Self { state: Mutex::new(State::default()), idle_for: IDLE_FOR, bound: MAX_WORKERS, share: MAX_WORKERS, name: "dispatch-worker" }))
    }

    /// Run `job` for no named owner.
    pub(crate) fn submit(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        self.submit_for(NO_OWNER, job)
    }

    /// Run `job` on a waiting worker, or on a new one when none is waiting, within the owner's share (a program instance, named by the address of its completions) of the pool.
    pub(crate) fn submit_for(self: &Arc<Self>, owner: usize, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
        self.submit_job(owner, job(run))
    }

    /// [`Self::submit_for`] for a job told why when no thread can run it.
    pub(crate) fn submit_job(self: &Arc<Self>, owner: usize, job: Job) -> std::io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.push(owner, job);
        if let Some(waiting) = state.idle.pop() {
            waiting.notify_one();
            return Ok(());
        }
        if state.threads >= self.bound {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, lane = self.name, workers = state.threads, queued = state.queued, "os-worker:saturated");
            return Ok(());
        }
        state.threads += 1;
        drop(state);
        let workers = Arc::clone(self);
        #[allow(clippy::disallowed_methods)] // the os worker pool: blocking host I/O, never a kernel step
        let started = super::supervise::spawn(self.name.to_string(), move || {
            Arc::clone(&workers).work();
            super::supervise::Exit::Done
        }, super::supervise::host_unhealthy);
        if let Err(error) = started {
            let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.threads -= 1;
            if state.threads == 0 {
                let unstarted = state.unpush(owner);
                drop(state);
                if let Some(unstarted) = unstarted {
                    unstarted(Some(std::io::Error::new(error.kind(), error.to_string())));
                }
                return Err(error);
            }
        }
        Ok(())
    }

    fn work(self: Arc<Self>) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some((owner, job)) = state.take(self.share) {
                drop(state);
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || job(None))).is_err() {
                    tracing::error!("a deferred ask panicked on its worker");
                }
                state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                state.finish(owner);
                continue;
            }
            let mine = Arc::new(Condvar::new());
            state.idle.push(Arc::clone(&mine));
            let (woken, wait) = mine.wait_timeout(state, self.idle_for).unwrap_or_else(std::sync::PoisonError::into_inner);
            state = woken;
            state.idle.retain(|waiting| !Arc::ptr_eq(waiting, &mine));
            if wait.timed_out() && state.queued == 0 {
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

    struct SubmitsOnDrop(Arc<Workers>, mpsc::Sender<bool>);

    impl Drop for SubmitsOnDrop {
        fn drop(&mut self) {
            let unlocked = self.0.state.try_lock().is_ok();
            let done = self.1.clone();
            if unlocked {
                self.0.submit(move || done.send(true).unwrap()).unwrap();
            } else {
                done.send(false).unwrap();
            }
        }
    }

    #[test]
    fn a_job_unpushed_on_a_failed_spawn_is_dropped_outside_the_lock() {
        let workers = Workers::new(Duration::from_secs(5));
        let (tx, rx) = mpsc::channel();
        let held = SubmitsOnDrop(Arc::clone(&workers), tx);
        let unstarted = {
            let mut state = workers.state.lock().unwrap();
            state.push(1, job(move || drop(held)));
            let unstarted = state.unpush(1);
            assert!(rx.try_recv().is_err(), "the job outlives the guard");
            assert_eq!(state.queued, 0, "control: the job left the queue");
            unstarted
        };
        drop(unstarted);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true), "its drop submits another job, which runs");
    }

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
        for i in 0..3 {
            let (gate, started) = (Arc::clone(&gate), Arc::clone(&started));
            workers
                .submit_for(i + 1, move || {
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
    fn a_blocked_owner_holds_no_more_than_its_share_of_workers_and_another_owner_still_runs() {
        let workers = Workers::bounded(Duration::from_secs(5), 8);
        let share = workers.share;
        assert_eq!(share, 2);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new(AtomicUsize::new(0));
        let jobs = share * 3;
        for _ in 0..jobs {
            let (gate, started) = (Arc::clone(&gate), Arc::clone(&started));
            workers
                .submit_for(1, move || {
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
        while started.load(Ordering::SeqCst) < share && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(started.load(Ordering::SeqCst), share, "the blocked owner runs only its share at once");
        let (tx, rx) = mpsc::channel();
        workers.submit_for(2, move || tx.send(1).unwrap()).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), 1, "another owner's job still runs");
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) < jobs && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(started.load(Ordering::SeqCst), jobs, "every job of the blocked owner completes once released");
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
