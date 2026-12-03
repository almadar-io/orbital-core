use super::pick::{pick_across, RunQueue};
use super::{BlockKind, Ready, Timing, TurnEnd, KINDS, MESSAGES, RUN_NEXT_STREAK};
use crate::kernel::scheduler::clock_ns;
use crate::os_host::supervise::{self, Exit, Supervised};
use orbital_core_base::logging::ns::RUNTIME_KERNEL;
use orbital_core_base::sync::{Condvar, Mutex, MutexGuard};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// A runnable on a queue or in a run-next slot, with its rank, arrival and when it was put there (the pick rule.s keys).
type Queued = super::pick::Queued<Ready>;

/// The most slots a process starts, however many cores it reports.
const MAX_SLOTS: usize = 64;
/// The most spare threads besides one per slot. Each spare stands in for a thread blocked inside a message, so this
/// bounds the waits a process overlaps (a box ramp of 160 viewers blocks a few dozen at once), well under the
/// per-process thread limits (2,048 on macOS) after the request, worker and I/O threads. Reaching it is logged at
/// error level and counted (`schedulerSpareCapReached`); the empty slot is filled when a blocked thread returns.
pub(crate) const MAX_SPARES: usize = 512;
/// How long a thread with nothing to run keeps looking before it sleeps: a message a turn just sent (a delivery, a
/// reply-bearing completion) usually arrives within microseconds, and a sleep and wake costs tens of microseconds of
/// system calls; spinning longer would hold a core on an idle process.
pub(crate) const SPIN_BEFORE_SLEEP: Duration = Duration::from_micros(50);
/// How long a spare with no slot waits before it ends, as an idle `os-worker` does.
const SPARE_IDLE: Duration = Duration::from_secs(30);

/// One slot per core the process may use, at least two (so one long turn never leaves a one-core container with
/// nothing else running), at most [`MAX_SLOTS`].
pub(crate) fn slot_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, MAX_SLOTS)
}

struct Worker {
    id: u64,
    slot: Option<usize>,
    /// The slot it gave up when it blocked, taken back when the wait ends if no spare took it.
    released: Option<usize>,
    sleeping: bool,
    blocked: Option<BlockKind>,
    in_hand: Option<Ready>,
    wake: Arc<Condvar>,
    /// The runnable a reply landed in this thread's turn made ready: run as soon as the turn ends.
    next: Option<Queued>,
    /// Turns in a row taken from `next`.
    streak: usize,
    /// When it was last signalled awake, read once it runs again.
    signalled_at: Option<u64>,
}

struct State {
    queues: Vec<RunQueue<Ready>>,
    holders: Vec<Option<u64>>,
    workers: Vec<Worker>,
    next_id: u64,
    stopping: bool,
}

impl State {
    fn at(&self, id: u64) -> Option<usize> {
        self.workers.iter().position(|worker| worker.id == id)
    }

    fn free_slot(&self) -> Option<usize> {
        self.holders.iter().position(Option::is_none)
    }

    /// The runnable the pick rule names across the other queues (the lowest rank, then the earliest arrival, as within one
    /// queue), taken out of its queue.
    fn steal(&mut self, home: usize) -> Option<Queued> {
        let from = pick_across(self.queues.iter().enumerate().filter(|(at, _)| *at != home))?;
        self.queues[from].take()
    }
}

/// A process's scheduler threads and their run queues.
pub(crate) struct Schedulers {
    name: String,
    slots: usize,
    state: Mutex<State>,
    left: Condvar,
    queued: AtomicUsize,
    stolen: AtomicU64,
    capped: AtomicU64,
    run_next_used: AtomicU64,
    run_next_bypassed: AtomicU64,
    woken: AtomicU64,
    /// From a runnable being queued to a thread starting its turn: taken by its queue's holder, stolen by another
    /// thread, or taken from a run-next slot.
    to_run_own: Timing,
    to_run_stolen: Timing,
    to_run_next: Timing,
    idle_sleeps: AtomicU64,
    idle_wakes: AtomicU64,
    /// From a sleeping thread being signalled to it running again.
    wake_latency: Timing,
}

static SHARED: OnceLock<Arc<Schedulers>> = OnceLock::new();

thread_local! {
    static ON: RefCell<Option<(Arc<Schedulers>, u64)>> = const { RefCell::new(None) };
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    static ANSWERING_PARKED: Cell<Option<usize>> = const { Cell::new(None) };
    static DRIVING_HERE: Cell<Option<usize>> = const { Cell::new(None) };
}

/// A host's thread running a dispatch it posted to the owner pool `pool` in place, because the kernel ruled it runs
/// where it is (P-058 step 11 W9), until dropped.
pub(crate) struct DrivingHere(Option<usize>);

impl DrivingHere {
    pub(crate) fn enter(pool: usize) -> Self {
        DrivingHere(DRIVING_HERE.with(|on| on.replace(Some(pool))))
    }
}

impl Drop for DrivingHere {
    fn drop(&mut self) {
        DRIVING_HERE.with(|on| on.set(self.0));
    }
}

/// The owner pool whose posted dispatch the calling thread runs in place.
pub(crate) fn driving_here_for() -> Option<usize> {
    DRIVING_HERE.with(Cell::get)
}

/// An I/O pool thread answering the host asks of a turn of the owner pool `pool` parked, until dropped: what it does is
/// part of that turn.
pub(crate) struct AnsweringParked(Option<usize>);

impl AnsweringParked {
    pub(crate) fn enter(pool: usize) -> Self {
        AnsweringParked(ANSWERING_PARKED.with(|on| on.replace(Some(pool))))
    }
}

impl Drop for AnsweringParked {
    fn drop(&mut self) {
        ANSWERING_PARKED.with(|on| on.set(self.0));
    }
}

/// The owner pool whose parked turn's asks the calling thread answers.
pub(crate) fn answering_parked_for() -> Option<usize> {
    ANSWERING_PARKED.with(Cell::get)
}

fn answering_parked() -> bool {
    answering_parked_for().is_some()
}

/// Whether the calling thread runs a turn, on a scheduler thread or answering a parked turn's asks: it never waits
/// in place on another process.
pub(crate) fn holds_a_turn() -> bool {
    on_scheduler_thread() || answering_parked()
}

/// What an entered [`super::Blocking`] holds: whether it counted a level on this thread, and the scheduler thread
/// whose slot it gave up.
pub(super) struct Held {
    counted: bool,
    released: Option<(Arc<Schedulers>, u64)>,
}

pub(super) fn block(kind: BlockKind) -> Held {
    let on = ON.with(|on| on.borrow().clone());
    let Some((schedulers, id)) = on else { return Held { counted: false, released: None } };
    let outermost = DEPTH.with(|depth| {
        let n = depth.get();
        depth.set(n + 1);
        n == 0
    });
    if !outermost {
        return Held { counted: true, released: None };
    }
    super::EVER_BLOCKED[kind.index()].fetch_add(1, Ordering::Relaxed);
    schedulers.block(id, kind);
    Held { counted: true, released: Some((schedulers, id)) }
}

/// Whether the calling thread is one of the process's scheduler threads.
pub(crate) fn on_scheduler_thread() -> bool {
    ON.with(|on| on.borrow().is_some())
}

/// Whether the calling thread is inside a host ask, synchronous on a scheduler thread or a parked turn's on the I/O
/// pool: what it waits on is the host's answer.
pub(crate) fn in_host_ask() -> bool {
    if answering_parked() {
        return true;
    }
    let on = ON.with(|on| on.borrow().clone());
    on.is_some_and(|(schedulers, id)| {
        let state = schedulers.state.lock();
        state.at(id).is_some_and(|at| state.workers[at].blocked == Some(BlockKind::HostAsk))
    })
}

pub(super) fn unblock(held: &mut Held) {
    if std::mem::take(&mut held.counted) {
        DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
    if let Some((schedulers, id)) = held.released.take() {
        schedulers.unblock(id);
    }
}

impl Schedulers {
    /// The process's scheduler threads, started the first time a mailbox has mail. Every owner pool of every kernel
    /// in the process shares them, as they share the `os-worker` pool, so a kernel made and dropped starts no thread.
    pub(crate) fn shared() -> &'static Arc<Schedulers> {
        SHARED.get_or_init(|| Schedulers::start("orb-sched", slot_count()))
    }

    /// Start `slots` threads named `<name>-<n>`, one per slot.
    pub(crate) fn start(name: &str, slots: usize) -> Arc<Self> {
        let slots = slots.max(1);
        let schedulers = Arc::new(Schedulers {
            name: name.to_string(),
            slots,
            state: Mutex::new(State { queues: (0..slots).map(|_| RunQueue::default()).collect(), holders: vec![None; slots], workers: Vec::new(), next_id: 0, stopping: false }),
            left: Condvar::new(),
            queued: AtomicUsize::new(0),
            stolen: AtomicU64::new(0),
            capped: AtomicU64::new(0),
            run_next_used: AtomicU64::new(0),
            run_next_bypassed: AtomicU64::new(0),
            woken: AtomicU64::new(0),
            to_run_own: Timing::default(),
            to_run_stolen: Timing::default(),
            to_run_next: Timing::default(),
            idle_sleeps: AtomicU64::new(0),
            idle_wakes: AtomicU64::new(0),
            wake_latency: Timing::default(),
        });
        {
            let mut state = schedulers.state.lock();
            for slot in 0..slots {
                schedulers.spawn(&mut state, Some(slot));
            }
        }
        tracing::debug!(target: RUNTIME_KERNEL, scheduler = name, slots, "scheduler threads started");
        schedulers
    }

    /// Put `ready` on the queue `home` names; answered back when no scheduler thread runs. Its rank is read before the
    /// scheduler's lock is taken, as ranking looks into the runnable's own mailbox.
    pub(crate) fn enqueue(self: &Arc<Self>, ready: Ready, home: usize) -> Result<(), Ready> {
        let rank = ready.rank();
        let mut state = self.state.lock();
        if state.stopping || state.workers.is_empty() {
            return Err(ready);
        }
        let home = home % self.slots;
        state.queues[home].push(Queued::new(ready, rank));
        self.queued.fetch_add(1, Ordering::AcqRel);
        self.kick(&mut state, home);
        Ok(())
    }

    /// Run `ready` on the calling thread as soon as its turn ends, ahead of its queue (Go's `runnext`): for a mailbox a
    /// reply landed in this turn made ready, the rest of a dispatch after its reply. A runnable already in the slot goes
    /// back on this thread's queue under its own rank and arrival, where another thread may steal it. Answered back when
    /// the caller is not one of these threads holding a slot.
    pub(crate) fn run_next(self: &Arc<Self>, ready: Ready) -> Result<(), Ready> {
        let on = ON.with(|on| on.borrow().as_ref().filter(|(schedulers, _)| Arc::ptr_eq(schedulers, self)).map(|(_, id)| *id));
        let Some(id) = on else { return Err(ready) };
        let rank = ready.rank();
        let mut state = self.state.lock();
        if state.stopping {
            return Err(ready);
        }
        let Some(at) = state.at(id) else { return Err(ready) };
        let slot = match (state.workers[at].slot, state.workers[at].blocked) {
            (Some(slot), None) => slot,
            _ => return Err(ready),
        };
        if let Some(earlier) = state.workers[at].next.replace(Queued::new(ready, rank)) {
            state.queues[slot].push(earlier);
            self.queued.fetch_add(1, Ordering::AcqRel);
            self.kick(&mut state, slot);
        }
        Ok(())
    }

    fn spawn(self: &Arc<Self>, state: &mut State, slot: Option<usize>) -> bool {
        let id = state.next_id;
        state.next_id += 1;
        state.workers.push(Worker { id, slot, released: None, sleeping: false, blocked: None, in_hand: None, wake: Arc::new(Condvar::new()), next: None, streak: 0, signalled_at: None });
        if let Some(slot) = slot {
            state.holders[slot] = Some(id);
        }
        let name = format!("{}-{id}", self.name);
        let supervised = name.clone();
        let schedulers = Arc::clone(self);
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            let runs = Arc::clone(&schedulers);
            let ended = supervise::supervise(&supervised, move || runs.run(id), || schedulers.ended(id, Supervised::GaveUp));
            if ended == Supervised::Ended {
                schedulers.ended(id, ended);
            }
        });
        if let Err(error) = spawned {
            state.workers.retain(|worker| worker.id != id);
            if let Some(slot) = slot {
                state.holders[slot] = None;
            }
            tracing::error!(target: RUNTIME_KERNEL, scheduler = %self.name, error = %error, "a scheduler thread could not start");
            return false;
        }
        true
    }

    /// One run of a scheduler thread's body; a panic outside a message ends it and [`supervise`] runs it again with
    /// the queues intact (they live in `self`, not in the body).
    fn run(self: &Arc<Self>, id: u64) -> Exit {
        ON.with(|on| *on.borrow_mut() = Some((Arc::clone(self), id)));
        DEPTH.with(|depth| depth.set(0));
        self.recover(id);
        while let Some((ready, slot)) = self.next(id) {
            let end = ready.turn();
            self.after(id, ready, slot, end);
        }
        ON.with(|on| *on.borrow_mut() = None);
        Exit::Done
    }

    /// After a crash: the runnable the thread had in hand is released, so its mailbox runs again.
    fn recover(&self, id: u64) {
        let crashed = {
            let mut state = self.state.lock();
            match state.at(id) {
                Some(at) => {
                    let worker = &mut state.workers[at];
                    worker.blocked = None;
                    worker.sleeping = false;
                    worker.in_hand.take()
                }
                None => None,
            }
        };
        if let Some(ready) = crashed {
            tracing::error!(target: RUNTIME_KERNEL, scheduler = %self.name, runnable = %ready.label(), "crashed: a scheduler thread panicked outside a message; its mailbox is released and the thread restarted");
            ready.abandoned();
        }
    }

    /// The next runnable this thread runs and the slot it runs it under; `None` once the thread is to end.
    fn next(self: &Arc<Self>, id: u64) -> Option<(Ready, usize)> {
        let mut state = self.state.lock();
        let mut spun = false;
        loop {
            let at = state.at(id)?;
            if state.stopping {
                self.leave(&mut state, id);
                return None;
            }
            let slot = match state.workers[at].slot {
                Some(slot) => slot,
                None => match state.free_slot() {
                    Some(slot) => {
                        state.holders[slot] = Some(id);
                        state.workers[at].slot = Some(slot);
                        slot
                    }
                    None => {
                        let wake = Arc::clone(&state.workers[at].wake);
                        state.workers[at].sleeping = true;
                        self.idle_sleeps.fetch_add(1, Ordering::Relaxed);
                        let idle = wake.wait_for(&mut state, SPARE_IDLE).timed_out();
                        let at = state.at(id)?;
                        state.workers[at].sleeping = false;
                        self.note_woken(&mut state, at);
                        if idle && state.workers[at].slot.is_none() && !state.stopping {
                            self.leave(&mut state, id);
                            return None;
                        }
                        continue;
                    }
                },
            };
            if state.workers[at].streak < RUN_NEXT_STREAK {
                if let Some(Queued { item: ready, since_ns: since, .. }) = state.workers[at].next.take() {
                    state.workers[at].streak += 1;
                    self.run_next_used.fetch_add(1, Ordering::Relaxed);
                    self.to_run_next.since(since);
                    state.workers[at].in_hand = Some(Arc::clone(&ready));
                    return Some((ready, slot));
                }
            }
            let mut taken = state.queues[slot].take().map(|entry| (entry.item, entry.since_ns, false));
            if taken.is_none() {
                taken = state.steal(slot).map(|entry| (entry.item, entry.since_ns, true));
                if taken.is_some() {
                    self.stolen.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Some((ready, since, stolen)) = taken {
                self.queued.fetch_sub(1, Ordering::AcqRel);
                let leg = if stolen { &self.to_run_stolen } else { &self.to_run_own };
                leg.since(since);
                state.workers[at].streak = 0;
                // The run-next streak is spent: what waits in the slot goes to the front of the queue, next in line
                // here and stealable meanwhile.
                if let Some(waiting) = state.workers[at].next.take() {
                    self.run_next_bypassed.fetch_add(1, Ordering::Relaxed);
                    state.queues[slot].push(waiting);
                    self.queued.fetch_add(1, Ordering::AcqRel);
                    self.kick(&mut state, slot);
                }
                state.workers[at].in_hand = Some(Arc::clone(&ready));
                return Some((ready, slot));
            }
            if let Some(Queued { item: ready, since_ns: since, .. }) = state.workers[at].next.take() {
                state.workers[at].streak = 0;
                self.run_next_used.fetch_add(1, Ordering::Relaxed);
                self.to_run_next.since(since);
                state.workers[at].in_hand = Some(Arc::clone(&ready));
                return Some((ready, slot));
            }
            if !spun {
                spun = true;
                MutexGuard::unlocked(&mut state, || self.spin());
                continue;
            }
            spun = false;
            let wake = Arc::clone(&state.workers[at].wake);
            state.workers[at].sleeping = true;
            self.idle_sleeps.fetch_add(1, Ordering::Relaxed);
            wake.wait(&mut state);
            if let Some(at) = state.at(id) {
                state.workers[at].sleeping = false;
                self.note_woken(&mut state, at);
            }
        }
    }

    /// A sleeping thread runs again: a wake it was signalled counts, with how long it took to run.
    fn note_woken(&self, state: &mut State, at: usize) {
        if let Some(signalled) = state.workers[at].signalled_at.take() {
            self.idle_wakes.fetch_add(1, Ordering::Relaxed);
            self.wake_latency.since(signalled);
        }
    }

    fn spin(&self) {
        let until = Instant::now() + SPIN_BEFORE_SLEEP;
        while self.queued.load(Ordering::Acquire) == 0 && Instant::now() < until {
            std::hint::spin_loop();
        }
    }

    /// A turn ended: a runnable with more mail goes to the back of the queue it was taken from, ranked by the mail it
    /// holds now.
    fn after(self: &Arc<Self>, id: u64, ready: Ready, slot: usize, end: TurnEnd) {
        let rank = (end == TurnEnd::More).then(|| ready.rank());
        let mut state = self.state.lock();
        let holds = match state.at(id) {
            Some(at) => {
                state.workers[at].in_hand = None;
                state.workers[at].slot
            }
            None => None,
        };
        if let Some(rank) = rank {
            state.queues[slot].push(Queued::new(ready, rank));
            self.queued.fetch_add(1, Ordering::AcqRel);
            if holds.is_none() || state.queues[slot].len() > 1 {
                self.kick(&mut state, slot);
            }
        }
    }

    /// Work is queued on `home`: wake the thread that holds it if it sleeps, else another sleeping slot holder (it
    /// steals), else give a free slot to a spare.
    fn kick(self: &Arc<Self>, state: &mut State, home: usize) {
        let sleeping_holder = |worker: &Worker| worker.sleeping && worker.slot.is_some();
        let woken = state.holders[home]
            .and_then(|holder| state.at(holder))
            .filter(|at| sleeping_holder(&state.workers[*at]))
            .or_else(|| state.workers.iter().position(sleeping_holder));
        if let Some(at) = woken {
            state.workers[at].sleeping = false;
            state.workers[at].signalled_at = Some(clock_ns());
            state.workers[at].wake.notify_one();
            self.woken.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Some(slot) = state.free_slot() {
            self.hand(state, slot);
        }
    }

    /// Give `slot` to a parked spare, or to a new one while fewer than [`MAX_SPARES`] spares exist.
    fn hand(self: &Arc<Self>, state: &mut State, slot: usize) {
        if let Some(at) = state.workers.iter().position(|worker| worker.slot.is_none() && worker.sleeping && worker.blocked.is_none()) {
            let worker = &mut state.workers[at];
            worker.slot = Some(slot);
            worker.sleeping = false;
            worker.signalled_at = Some(clock_ns());
            worker.wake.notify_one();
            let id = worker.id;
            state.holders[slot] = Some(id);
            self.woken.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let spares = state.workers.len().saturating_sub(self.slots);
        if spares >= MAX_SPARES {
            let times = self.capped.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::error!(target: RUNTIME_KERNEL, scheduler = %self.name, spares, bound = MAX_SPARES, times, "scheduler: every spare thread is in use; a run queue's slot stays empty until a blocked thread returns");
            return;
        }
        self.spawn(state, Some(slot));
    }

    fn block(self: &Arc<Self>, id: u64, kind: BlockKind) {
        let mut state = self.state.lock();
        let Some(at) = state.at(id) else { return };
        state.workers[at].blocked = Some(kind);
        let released = state.workers[at].slot.take();
        state.workers[at].released = released;
        if let Some(slot) = released {
            state.holders[slot] = None;
            // A runnable waiting to run next on this thread must not wait out its block.
            if let Some(waiting) = state.workers[at].next.take() {
                state.queues[slot].push(waiting);
                self.queued.fetch_add(1, Ordering::AcqRel);
            }
            if self.queued.load(Ordering::Acquire) > 0 {
                self.kick(&mut state, slot);
            }
        }
    }

    fn unblock(&self, id: u64) {
        let mut state = self.state.lock();
        let Some(at) = state.at(id) else { return };
        state.workers[at].blocked = None;
        if let Some(slot) = state.workers[at].released.take() {
            if state.workers[at].slot.is_none() && state.holders[slot].is_none() {
                state.holders[slot] = Some(id);
                state.workers[at].slot = Some(slot);
            }
        }
    }

    fn leave(self: &Arc<Self>, state: &mut State, id: u64) {
        let Some(at) = state.at(id) else { return };
        let worker = state.workers.remove(at);
        if let Some(waiting) = worker.next {
            state.queues[worker.slot.unwrap_or_default() % self.slots].push(waiting);
            self.queued.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(slot) = worker.slot {
            state.holders[slot] = None;
            if !state.stopping && self.queued.load(Ordering::Acquire) > 0 {
                self.hand(state, slot);
            }
        }
        self.left.notify_all();
    }

    /// A thread's supervised body ended: on purpose (stopped, an idle spare) or given up on after repeated crashes.
    fn ended(self: &Arc<Self>, id: u64, ended: Supervised) {
        let abandoned = {
            let mut state = self.state.lock();
            let held = match state.at(id) {
                Some(at) => state.workers[at].in_hand.take(),
                None => None,
            };
            self.leave(&mut state, id);
            held
        };
        if ended == Supervised::GaveUp {
            tracing::error!(target: RUNTIME_KERNEL, scheduler = %self.name, "a scheduler thread crashed too often and is given up on: its slot goes to a spare");
        }
        if let Some(ready) = abandoned {
            ready.abandoned();
        }
    }

    fn counts(&self) -> (usize, usize, [usize; KINDS]) {
        let state = self.state.lock();
        let mut blocked = [0usize; KINDS];
        for worker in &state.workers {
            if let Some(kind) = worker.blocked {
                blocked[kind.index()] += 1;
            }
        }
        (state.workers.len(), self.queued.load(Ordering::Acquire), blocked)
    }

    #[cfg(test)]
    pub(crate) fn threads(&self) -> usize {
        self.state.lock().workers.len()
    }

    #[cfg(test)]
    pub(crate) fn blocked(&self, kind: BlockKind) -> usize {
        self.counts().2[kind.index()]
    }

    #[cfg(test)]
    pub(crate) fn stolen(&self) -> u64 {
        self.stolen.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn run_next_counts(&self) -> (u64, u64) {
        (self.run_next_used.load(Ordering::Relaxed), self.run_next_bypassed.load(Ordering::Relaxed))
    }

    /// Sleeping threads woken to run queued work.
    #[cfg(test)]
    pub(crate) fn woken(&self) -> u64 {
        self.woken.load(Ordering::Relaxed)
    }

    /// Slot holders asleep now.
    #[cfg(test)]
    pub(crate) fn sleeping(&self) -> usize {
        self.state.lock().workers.iter().filter(|worker| worker.sleeping && worker.slot.is_some()).count()
    }

    /// End every thread once its turn in hand is over, for a test's own scheduler.
    #[cfg(test)]
    pub(crate) fn stop(&self) {
        let mut state = self.state.lock();
        state.stopping = true;
        for worker in &state.workers {
            worker.wake.notify_one();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while !state.workers.is_empty() && Instant::now() < deadline {
            self.left.wait_for(&mut state, Duration::from_millis(50));
        }
    }
}

/// The scheduler's rows of the kernel's table report: the process's scheduler threads (all zero before a mailbox
/// first had mail).
pub(crate) fn scheduler_tables() -> Vec<(&'static str, usize)> {
    let (slots, threads, queued, stolen, capped, blocked) = match SHARED.get() {
        Some(schedulers) => {
            let (threads, queued, blocked) = schedulers.counts();
            (schedulers.slots, threads, queued, schedulers.stolen.load(Ordering::Relaxed), schedulers.capped.load(Ordering::Relaxed), blocked)
        }
        None => (0, 0, 0, 0, 0, [0; KINDS]),
    };
    let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    let mut rows = vec![
        ("schedulerSlots", slots),
        ("schedulerThreads", threads),
        ("schedulerSpares", threads.saturating_sub(slots)),
        ("schedulerRunQueue", queued),
        ("schedulerMessagesRun", count(MESSAGES.load(Ordering::Relaxed))),
        ("schedulerStolen", count(stolen)),
        ("schedulerSpareCapReached", count(capped)),
        ("schedulerClockTimersArmed", super::clock::Clock::shared().armed()),
    ];
    rows.extend(BlockKind::ALL.iter().map(|kind| (kind.table(), blocked[kind.index()])));
    rows.extend(BlockKind::ALL.iter().map(|kind| (kind.ever_table(), kind.ever_blocked())));
    rows
}

/// The process's run-next running totals: turns taken from a thread's run-next slot, and slots that waited one queue
/// turn because the streak was spent.
/// Then the process's queue-to-run legs (by its queue's holder, stolen, from a run-next slot), its threads' idle
/// sleeps and signalled wakes, and how long a signalled thread took to run.
pub(crate) fn run_next_tables() -> Vec<(&'static str, usize)> {
    let idle = Schedulers { name: String::new(), slots: 0, state: Mutex::new(State { queues: Vec::new(), holders: Vec::new(), workers: Vec::new(), next_id: 0, stopping: true }), left: Condvar::new(), queued: AtomicUsize::new(0), stolen: AtomicU64::new(0), capped: AtomicU64::new(0), run_next_used: AtomicU64::new(0), run_next_bypassed: AtomicU64::new(0), woken: AtomicU64::new(0), to_run_own: Timing::default(), to_run_stolen: Timing::default(), to_run_next: Timing::default(), idle_sleeps: AtomicU64::new(0), idle_wakes: AtomicU64::new(0), wake_latency: Timing::default() };
    let schedulers = SHARED.get().map_or(&idle, |shared| shared.as_ref());
    let count = |n: &AtomicU64| usize::try_from(n.load(Ordering::Relaxed)).unwrap_or(usize::MAX);
    let mut rows = vec![("runNextUsed", count(&schedulers.run_next_used)), ("runNextBypassed", count(&schedulers.run_next_bypassed))];
    rows.extend(schedulers.to_run_own.rows(["mailboxWakeToRunOwnUs", "mailboxWakeToRunOwnCount", "mailboxWakeToRunOwnMaxUs"]));
    rows.extend(schedulers.to_run_stolen.rows(["mailboxWakeToRunStolenUs", "mailboxWakeToRunStolenCount", "mailboxWakeToRunStolenMaxUs"]));
    rows.extend(schedulers.to_run_next.rows(["mailboxWakeToRunNextUs", "mailboxWakeToRunNextCount", "mailboxWakeToRunNextMaxUs"]));
    rows.extend([("idleSleeps", count(&schedulers.idle_sleeps)), ("idleWakes", count(&schedulers.idle_wakes))]);
    rows.extend(schedulers.wake_latency.rows(["wakeLatencyUs", "wakeLatencyCount", "wakeLatencyMaxUs"]));
    rows
}

#[cfg(test)]
mod tests {
    use super::super::{Blocking, Runnable};
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    /// A mailbox holding `left` messages; each turn runs one, handing `work` its name and the messages left after it.
    struct Fake {
        name: String,
        left: Mutex<usize>,
        work: Box<dyn Fn(&str, usize) + Send + Sync>,
        abandoned: AtomicBool,
    }

    impl Fake {
        fn new(name: &str, messages: usize, work: impl Fn(&str, usize) + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Fake { name: name.to_string(), left: Mutex::new(messages), work: Box::new(work), abandoned: AtomicBool::new(false) })
        }
    }

    impl Runnable for Fake {
        fn turn(&self) -> TurnEnd {
            let left = {
                let mut left = self.left.lock().unwrap();
                if *left == 0 {
                    return TurnEnd::Empty;
                }
                *left -= 1;
                *left
            };
            (self.work)(&self.name, left);
            if left > 0 { TurnEnd::More } else { TurnEnd::Empty }
        }

        fn label(&self) -> String {
            self.name.clone()
        }

        fn abandoned(&self) {
            self.abandoned.store(true, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct Gate {
        open: Mutex<bool>,
        opened: Condvar,
    }

    impl Gate {
        fn wait(&self) {
            let mut open = self.open.lock().unwrap();
            while !*open {
                open = self.opened.wait(open).unwrap();
            }
        }

        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }
    }

    fn until(what: &str, ready: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "never reached: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether `ready` holds within a short bound; a negative is reported, never waited out.
    fn within(ready: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_millis(300);
        while !ready() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    // Kernel work of many busy mailboxes runs on at most the scheduler's slots, on its own named threads.
    #[test]
    fn many_busy_mailboxes_run_on_at_most_the_schedulers_slots_at_once() {
        let schedulers = Schedulers::start("orb-sched-test-limit", 2);
        let (running, most, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let names = Arc::new(Mutex::new(Vec::new()));
        for n in 0..12 {
            let (running, most, done, names) = (running.clone(), most.clone(), done.clone(), names.clone());
            let busy = Fake::new(&format!("m{n}"), 3, move |_, _| {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                names.lock().unwrap().push(std::thread::current().name().unwrap_or_default().to_string());
                let until = Instant::now() + Duration::from_millis(1);
                while Instant::now() < until {
                    std::hint::spin_loop();
                }
                running.fetch_sub(1, Ordering::SeqCst);
                done.fetch_add(1, Ordering::SeqCst);
            });
            schedulers.enqueue(busy, n).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        }
        until("every message ran", || done.load(Ordering::SeqCst) == 36);
        schedulers.stop();
        assert!(most.load(Ordering::SeqCst) <= 2, "{} messages ran at once on two slots", most.load(Ordering::SeqCst));
        assert!(names.lock().unwrap().iter().all(|name| name.starts_with("orb-sched-test-limit-")), "{:?}", names.lock().unwrap());
    }

    /// Two mailboxes on one queue of a one-slot scheduler: `a`'s first message holds the thread until `b` is queued.
    fn turns_of_two_mailboxes(messages: usize) -> Vec<String> {
        let schedulers = Schedulers::start("orb-sched-test-turns", 1);
        let order = Arc::new(Mutex::new(Vec::new()));
        let (gate, started) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)));
        let a = {
            let (order, gate, started) = (order.clone(), gate.clone(), started.clone());
            Fake::new("a", messages, move |name, _| {
                order.lock().unwrap().push(name.to_string());
                if !started.swap(true, Ordering::SeqCst) {
                    gate.wait();
                }
            })
        };
        schedulers.enqueue(a, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("a's first message runs", || started.load(Ordering::SeqCst));
        let b = {
            let order = order.clone();
            Fake::new("b", messages, move |name, _| order.lock().unwrap().push(name.to_string()))
        };
        schedulers.enqueue(b, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        gate.open();
        until("every message ran", || order.lock().unwrap().len() == 2 * messages);
        schedulers.stop();
        let ran = order.lock().unwrap().clone();
        ran
    }

    // One message per turn: two mailboxes with a backlog each on one thread take turns, neither starves the other.
    #[test]
    fn a_long_mailbox_does_not_starve_another_on_the_same_thread() {
        assert_eq!(turns_of_two_mailboxes(3), ["a", "b", "a", "b", "a", "b"]);
    }

    // Control: one mailbox's messages run in their arrival order.
    #[test]
    fn control_one_mailboxs_messages_run_in_their_order() {
        let schedulers = Schedulers::start("orb-sched-test-order", 1);
        let order = Arc::new(Mutex::new(Vec::new()));
        let seen = order.clone();
        schedulers.enqueue(Fake::new("a", 4, move |_, left| seen.lock().unwrap().push(left)), 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("every message ran", || order.lock().unwrap().len() == 4);
        schedulers.stop();
        assert_eq!(*order.lock().unwrap(), [3, 2, 1, 0]);
    }

    /// A runnable of one turn with a rank of its own, for the pick rule.
    struct Ranked {
        name: String,
        rank: u8,
        work: Box<dyn Fn(&str) + Send + Sync>,
    }

    impl Runnable for Ranked {
        fn turn(&self) -> TurnEnd {
            (self.work)(&self.name);
            TurnEnd::Empty
        }

        fn label(&self) -> String {
            self.name.clone()
        }

        fn abandoned(&self) {}

        fn rank(&self) -> u8 {
            self.rank
        }
    }

    /// On a one-slot scheduler `held` runs first and holds the thread until `late`, queued in this order behind it, are
    /// all queued; answers the order everything ran in.
    fn order_behind_a_held_turn(late: [(&str, u8); 3]) -> Vec<String> {
        let schedulers = Schedulers::start("orb-sched-test-rank", 1);
        let order: Arc<Mutex<Vec<String>>> = Arc::default();
        let (gate, started) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)));
        let held = {
            let (order, gate, started) = (order.clone(), gate.clone(), started.clone());
            Arc::new(Ranked {
                name: "held".to_string(),
                rank: 1,
                work: Box::new(move |name| {
                    order.lock().unwrap().push(name.to_string());
                    started.store(true, Ordering::SeqCst);
                    gate.wait();
                }),
            })
        };
        schedulers.enqueue(held, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("the held turn runs", || started.load(Ordering::SeqCst));
        for (name, rank) in late {
            let order = order.clone();
            let run = Arc::new(Ranked { name: name.to_string(), rank, work: Box::new(move |name| order.lock().unwrap().push(name.to_string())) });
            schedulers.enqueue(run, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        }
        gate.open();
        until("every runnable ran", || order.lock().unwrap().len() == 4);
        schedulers.stop();
        let ran = order.lock().unwrap().clone();
        ran
    }

    // The pick rule (EXEC-CONC-2): a call, rank 0, queued behind two other messages runs before them.
    #[test]
    fn a_rank_zero_runnable_runs_before_the_rank_one_runnables_queued_ahead_of_it() {
        assert_eq!(order_behind_a_held_turn([("first", 1), ("second", 1), ("call", 0)]), ["held", "call", "first", "second"]);
    }

    // Control: with every rank equal the queue stays first in, first out.
    #[test]
    fn control_equal_ranks_run_in_arrival_order() {
        assert_eq!(order_behind_a_held_turn([("first", 1), ("second", 1), ("third", 1)]), ["held", "first", "second", "third"]);
    }

    /// `x` holds one thread, blocked on a gate inside its message (`compensated` says whether through [`Blocking`]); answers
    /// whether `y`, queued behind it on the same queue, ran before the gate opened.
    fn ran_while_blocked(name: &str, slots: usize, compensated: bool) -> (bool, Arc<Schedulers>) {
        let schedulers = Schedulers::start(name, slots);
        let (gate, inside, ran) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let x = {
            let (gate, inside) = (gate.clone(), inside.clone());
            Fake::new("x", 1, move |_, _| {
                inside.store(true, Ordering::SeqCst);
                let _blocked = compensated.then(|| Blocking::enter(BlockKind::Call));
                gate.wait();
            })
        };
        schedulers.enqueue(x, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("x is inside its message", || inside.load(Ordering::SeqCst));
        let y = {
            let ran = ran.clone();
            Fake::new("y", 1, move |_, _| ran.store(true, Ordering::SeqCst))
        };
        schedulers.enqueue(y, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        let ran_early = within(|| ran.load(Ordering::SeqCst));
        if compensated {
            assert_eq!(schedulers.blocked(BlockKind::Call), 1, "the blocked thread is counted under its kind");
        }
        gate.open();
        until("y ran", || ran.load(Ordering::SeqCst));
        (ran_early, schedulers)
    }

    // A thread blocked in a call wait is compensated: a spare runs the next message meanwhile.
    #[test]
    fn a_scheduler_thread_blocked_in_a_call_wait_is_compensated() {
        let (ran, schedulers) = ran_while_blocked("orb-sched-test-compensated", 1, true);
        assert!(ran, "the message queued behind a blocked thread waited for it");
        assert!(schedulers.threads() >= 2, "no spare stood in for the blocked thread");
        until("the wait is no longer counted", || schedulers.blocked(BlockKind::Call) == 0);
        schedulers.stop();
    }

    // Control: the same wait without the guard holds the only slot, and the next message waits.
    #[test]
    fn control_an_uncompensated_wait_holds_its_slot() {
        let (ran, schedulers) = ran_while_blocked("orb-sched-test-uncompensated", 1, false);
        assert!(!ran, "a message ran beside an uncompensated wait on a one-slot scheduler");
        schedulers.stop();
    }

    // An idle queue steals: with one thread held by a message, the other runs what is queued behind it.
    #[test]
    fn an_idle_queue_steals_from_a_busy_one() {
        let (ran, schedulers) = ran_while_blocked("orb-sched-test-steal", 2, false);
        assert!(ran, "the message queued behind a busy thread was not stolen by the idle one");
        assert!(schedulers.stolen() >= 1, "nothing was counted as stolen");
        assert_eq!(schedulers.threads(), 2, "stealing needs no spare");
        schedulers.stop();
    }

    // A panic outside any message restarts the thread; the runnable in hand is released and the queued ones still run.
    #[test]
    fn a_thread_that_panics_outside_a_message_restarts_and_its_queue_still_runs() {
        struct Crashes(AtomicBool);
        impl Runnable for Crashes {
            fn turn(&self) -> TurnEnd {
                panic!("an injected scheduler crash");
            }
            fn label(&self) -> String {
                "crashes".to_string()
            }
            fn abandoned(&self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let schedulers = Schedulers::start("orb-sched-test-crash", 1);
        let crashes = Arc::new(Crashes(AtomicBool::new(false)));
        let ran = Arc::new(AtomicBool::new(false));
        let after = {
            let ran = ran.clone();
            Fake::new("after", 1, move |_, _| ran.store(true, Ordering::SeqCst))
        };
        schedulers.enqueue(crashes.clone(), 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        schedulers.enqueue(after, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("the queued mailbox ran after the crash", || ran.load(Ordering::SeqCst));
        assert!(crashes.0.load(Ordering::SeqCst), "the crashed runnable was not released");
        let row = crate::os_host::supervise::thread_named("orb-sched-test-crash-0").expect("the scheduler thread is supervised");
        assert_eq!(row.restarts, 1, "{row:?}");
        schedulers.stop();
    }

    // Control: a thread whose turns never panic is never restarted.
    #[test]
    fn control_a_thread_whose_turns_never_panic_is_never_restarted() {
        let schedulers = Schedulers::start("orb-sched-test-steady", 1);
        let ran = Arc::new(AtomicBool::new(false));
        let seen = ran.clone();
        schedulers.enqueue(Fake::new("fine", 1, move |_, _| seen.store(true, Ordering::SeqCst)), 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("it ran", || ran.load(Ordering::SeqCst));
        assert_eq!(crate::os_host::supervise::thread_named("orb-sched-test-steady-0").map(|row| row.restarts), Some(0));
        schedulers.stop();
    }

    // A stopped scheduler ends every thread it started.
    #[test]
    fn a_stopped_scheduler_ends_its_threads() {
        let schedulers = Schedulers::start("orb-sched-test-stop", 3);
        assert_eq!(schedulers.threads(), 3);
        schedulers.stop();
        assert_eq!(schedulers.threads(), 0);
        assert!(schedulers.enqueue(Fake::new("late", 1, |_, _| {}), 0).is_err(), "a stopped scheduler took work");
    }

    /// A runnable with no mail of its own: each turn runs `work` once and ends it.
    struct Once {
        name: String,
        work: Box<dyn Fn() + Send + Sync>,
    }

    impl Runnable for Once {
        fn turn(&self) -> TurnEnd {
            (self.work)();
            TurnEnd::Empty
        }

        fn label(&self) -> String {
            self.name.clone()
        }

        fn abandoned(&self) {}
    }

    fn once(name: &str, work: impl Fn() + Send + Sync + 'static) -> Ready {
        Arc::new(Once { name: name.to_string(), work: Box::new(work) })
    }

    fn thread_name() -> String {
        std::thread::current().name().unwrap_or_default().to_string()
    }

    type Ran = Arc<Mutex<Vec<(String, String)>>>;

    fn recorded(ran: &Ran, name: &str) -> Ready {
        let (ran, label) = (ran.clone(), name.to_string());
        once(name, move || ran.lock().unwrap().push((label.clone(), thread_name())))
    }

    fn thread_of(ran: &Ran, name: &str) -> String {
        ran.lock().unwrap().iter().find(|(ran, _)| ran == name).map(|(_, thread)| thread.clone()).unwrap_or_else(|| panic!("{name} never ran"))
    }

    // Run next: a runnable a turn on thread T makes ready runs on T as soon as that turn ends, though another thread sleeps.
    #[test]
    fn a_runnable_made_ready_in_a_turn_runs_next_on_the_same_thread() {
        let schedulers = Schedulers::start("orb-sched-test-next", 2);
        let ran: Ran = Arc::default();
        let resumed = recorded(&ran, "resumed");
        let lander = {
            let (ran, schedulers) = (ran.clone(), Arc::clone(&schedulers));
            once("lander", move || {
                ran.lock().unwrap().push(("lander".to_string(), thread_name()));
                assert!(schedulers.run_next(Arc::clone(&resumed)).is_ok(), "a scheduler thread in a turn has no run-next slot");
            })
        };
        schedulers.enqueue(lander, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("the resumed runnable ran", || ran.lock().unwrap().len() == 2);
        schedulers.stop();
        assert_eq!(thread_of(&ran, "resumed"), thread_of(&ran, "lander"), "the runnable made ready did not run next on the thread that made it ready");
        assert_eq!(schedulers.run_next_counts().0, 1);
    }

    // A taken run-next slot keeps its newest runnable; the one it displaced goes to the front of the queue and another
    // thread steals it while the first is still in its turn.
    #[test]
    fn a_displaced_run_next_runnable_is_not_lost_and_another_thread_steals_it() {
        let schedulers = Schedulers::start("orb-sched-test-next-displaced", 2);
        let ran: Ran = Arc::default();
        let (first, second) = (recorded(&ran, "first"), recorded(&ran, "second"));
        let lander = {
            let (ran, schedulers) = (ran.clone(), Arc::clone(&schedulers));
            once("lander", move || {
                ran.lock().unwrap().push(("lander".to_string(), thread_name()));
                assert!(schedulers.run_next(Arc::clone(&first)).is_ok());
                assert!(schedulers.run_next(Arc::clone(&second)).is_ok());
                until("the displaced runnable was stolen", || ran.lock().unwrap().iter().any(|(name, _)| name == "first"));
            })
        };
        schedulers.enqueue(lander, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("every runnable ran", || ran.lock().unwrap().len() == 3);
        schedulers.stop();
        assert_ne!(thread_of(&ran, "first"), thread_of(&ran, "lander"), "the displaced runnable waited for the busy thread");
        assert_eq!(thread_of(&ran, "second"), thread_of(&ran, "lander"), "the newest runnable did not run next");
    }

    /// Bounces turns with its partner through the run-next slot until it has run `left` turns; its first turn queues
    /// `third`.
    struct Bounce {
        name: String,
        left: Mutex<usize>,
        partner: std::sync::OnceLock<Ready>,
        third: Mutex<Option<Ready>>,
        schedulers: Arc<Schedulers>,
        order: Arc<Mutex<Vec<String>>>,
    }

    impl Runnable for Bounce {
        fn turn(&self) -> TurnEnd {
            {
                let mut left = self.left.lock().unwrap();
                if *left == 0 {
                    return TurnEnd::Empty;
                }
                *left -= 1;
            }
            self.order.lock().unwrap().push(self.name.clone());
            if let Some(third) = self.third.lock().unwrap().take() {
                self.schedulers.enqueue(third, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
            }
            if let Some(partner) = self.partner.get() {
                assert!(self.schedulers.run_next(Arc::clone(partner)).is_ok());
            }
            TurnEnd::Empty
        }

        fn label(&self) -> String {
            self.name.clone()
        }

        fn abandoned(&self) {}
    }

    // The streak bound: two runnables handing each other the run-next slot on a one-slot scheduler do not starve a third
    // queued behind them; it runs within RUN_NEXT_STREAK + 1 turns of being queued.
    #[test]
    fn a_run_next_ping_pong_does_not_starve_the_queue() {
        let schedulers = Schedulers::start("orb-sched-test-next-streak", 1);
        let order: Arc<Mutex<Vec<String>>> = Arc::default();
        let turns = 4 * RUN_NEXT_STREAK;
        let bounce = |name: &str, third: Option<Ready>| {
            Arc::new(Bounce { name: name.to_string(), left: Mutex::new(turns), partner: std::sync::OnceLock::new(), third: Mutex::new(third), schedulers: Arc::clone(&schedulers), order: order.clone() })
        };
        let third = {
            let order = order.clone();
            once("third", move || order.lock().unwrap().push("third".to_string()))
        };
        let (ping, pong) = (bounce("ping", Some(third)), bounce("pong", None));
        let _ = ping.partner.set(pong.clone());
        let _ = pong.partner.set(ping.clone());
        schedulers.enqueue(ping, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("every turn ran", || order.lock().unwrap().len() == 2 * turns + 1);
        schedulers.stop();
        let order = order.lock().unwrap().clone();
        let at = order.iter().position(|name| name == "third").expect("the third ran");
        assert!(at <= RUN_NEXT_STREAK + 1, "the queued runnable waited {at} turns behind a run-next ping-pong: {order:?}");
        assert!(schedulers.run_next_counts().1 >= 1, "the streak bound was never applied");
    }

    // A thread that is not one of the scheduler's has no run-next slot; what it queues wakes exactly one sleeping thread.
    #[test]
    fn work_queued_off_the_scheduler_threads_wakes_exactly_one_sleeping_thread() {
        let schedulers = Schedulers::start("orb-sched-test-wake-one", 3);
        until("every thread sleeps", || schedulers.sleeping() == 3);
        let ran = Arc::new(AtomicBool::new(false));
        assert!(schedulers.run_next(once("off", || {})).is_err(), "a thread off the scheduler took a run-next slot");
        let before = schedulers.woken();
        let seen = ran.clone();
        schedulers.enqueue(once("late", move || seen.store(true, Ordering::SeqCst)), 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("it ran", || ran.load(Ordering::SeqCst));
        let woken = schedulers.woken() - before;
        schedulers.stop();
        assert_eq!(woken, 1, "one queued runnable woke {woken} threads");
    }

    // A thread that blocks after filling its run-next slot gives the runnable up with its slot: a spare runs it meanwhile.
    #[test]
    fn a_run_next_runnable_does_not_wait_out_its_threads_block() {
        let schedulers = Schedulers::start("orb-sched-test-next-block", 1);
        let ran: Ran = Arc::default();
        let resumed = recorded(&ran, "resumed");
        let lander = {
            let (ran, schedulers) = (ran.clone(), Arc::clone(&schedulers));
            once("lander", move || {
                assert!(schedulers.run_next(Arc::clone(&resumed)).is_ok());
                let _blocked = Blocking::enter(BlockKind::Call);
                until("the resumed runnable ran while this thread was blocked", || ran.lock().unwrap().iter().any(|(name, _)| name == "resumed"));
            })
        };
        schedulers.enqueue(lander, 0).unwrap_or_else(|_| panic!("no scheduler thread runs"));
        until("the resumed runnable ran", || !ran.lock().unwrap().is_empty());
        until("the block ended", || schedulers.blocked(BlockKind::Call) == 0);
        schedulers.stop();
    }
}
