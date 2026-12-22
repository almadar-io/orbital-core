use super::pick::RunQueue;
use super::{Ready, Timing, TurnEnd, MESSAGES, RUN_NEXT_STREAK};
use crate::kernel::scheduler::clock_ns;
use crate::os_host::supervise::{self, Exit, Supervised};
use orbital_core_base::logging::ns::RUNTIME_KERNEL;
use orbital_core_base::sync::{Condvar, Mutex};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// A runnable on a queue or in a run-next slot, with its rank, arrival and when it was put there (the pick rule.s keys).
type Queued = super::pick::Queued<Ready>;

/// The most slots a process starts, however many cores it reports.
const MAX_SLOTS: usize = 64;
/// How long a thread with nothing to run keeps looking before it sleeps: a message a turn just sent (a delivery, a
/// reply-bearing completion) usually arrives within microseconds, and a sleep and wake costs tens of microseconds of
/// system calls; spinning longer would hold a core on an idle process.
pub(crate) const SPIN_BEFORE_SLEEP: Duration = Duration::from_micros(50);

/// One slot per core the process may use, at least two (so one long turn never leaves a one-core container with
/// nothing else running), at most [`MAX_SLOTS`].
pub(crate) fn slot_count() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, MAX_SLOTS)
}

/// What the thread holding a slot owns: only that thread (and the control paths while the slot is free) touches it.
#[derive(Default)]
struct Owner {
    id: Option<u64>,
    in_hand: Option<Ready>,
    /// The runnable a reply landed in this thread's turn made ready: run as soon as the turn ends.
    next: Option<Queued>,
    /// Turns in a row taken from `next`.
    streak: usize,
}

/// One scheduler slot: its own run queue, its holder's state and its holder's park.
struct Slot {
    queue: Mutex<RunQueue<Ready>>,
    len: AtomicUsize,
    owner: Mutex<Owner>,
    sleeping: AtomicBool,
    park: Mutex<bool>,
    wake: Condvar,
    /// When the holder was last signalled awake (0 when not), read once it runs again.
    signalled_at: AtomicU64,
}

impl Slot {
    fn new() -> Self {
        Slot { queue: Mutex::new(RunQueue::default()), len: AtomicUsize::new(0), owner: Mutex::new(Owner::default()), sleeping: AtomicBool::new(false), park: Mutex::new(false), wake: Condvar::new(), signalled_at: AtomicU64::new(0) }
    }

    /// Queue length after the push.
    fn push(&self, entry: Queued) -> usize {
        let mut queue = self.queue.lock();
        queue.push(entry);
        let len = queue.len();
        self.len.store(len, Ordering::Release);
        len
    }

    fn pop(&self) -> Option<Queued> {
        let mut queue = self.queue.lock();
        let entry = queue.take();
        self.len.store(queue.len(), Ordering::Release);
        entry
    }

    fn best(&self) -> Option<(u8, u64)> {
        self.queue.lock().best()
    }

    /// The runnable of `pool`'s `process` taken out of this queue by the pick rule among its own.
    fn remove_process(&self, pool: u64, process: &str) -> Option<Queued> {
        let mut queue = self.queue.lock();
        let entry = queue.take_where(|run| run.pool() == pool && run.process() == process);
        self.len.store(queue.len(), Ordering::Release);
        entry
    }

    fn rows(&self, pool: u64) -> super::SlotRow {
        let entries = self.queue.lock().rows(|run| (run.pool() == pool).then(|| run.process()));
        super::SlotRow { slot: 0, queued: entries.len(), sleeping: self.sleeping.load(Ordering::SeqCst), entries }
    }

    fn signal(&self) {
        *self.park.lock() = true;
        self.wake.notify_one();
    }
}

/// Thread lifecycle only: never taken to enqueue, pick or end a turn.
struct Control {
    holders: Vec<Option<u64>>,
    next_id: u64,
}

/// A process's scheduler threads and their run queues. Lock order: `control`, then one slot's `owner` or `queue` (never
/// two slots' at once, never `owner` with `queue`), `park` last.
pub(crate) struct Schedulers {
    name: String,
    slots: usize,
    table: Box<[Slot]>,
    control: Mutex<Control>,
    stopping: AtomicBool,
    live: AtomicUsize,
    free: AtomicUsize,
    sleepers: AtomicUsize,
    left: Condvar,
    queued: AtomicUsize,
    stolen: AtomicU64,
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
    static ON: RefCell<Option<(Arc<Schedulers>, u64, usize)>> = const { RefCell::new(None) };
}

/// Whether the calling thread is one of the process's scheduler threads.
pub(crate) fn on_scheduler_thread() -> bool {
    ON.with(|on| on.borrow().is_some())
}

/// Scheduler threads that blocked in place: each should have parked (G-ORBITAL-CORE-369).
pub(crate) static SCHEDULER_BLOCKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A scheduler thread never blocks in place: it parks (G-ORBITAL-CORE-369). One that does is counted and named.
#[track_caller]
pub(crate) fn never_blocks_a_scheduler(what: &str) {
    if on_scheduler_thread() {
        SCHEDULER_BLOCKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, caller = %std::panic::Location::caller(), "a scheduler thread blocked in place on {what}");
        debug_assert!(false, "a scheduler thread blocked in place on {what} at {}", std::panic::Location::caller());
    }
}

impl Schedulers {
    fn new(name: &str, slots: usize) -> Self {
        Schedulers {
            name: name.to_string(),
            slots,
            table: (0..slots).map(|_| Slot::new()).collect(),
            control: Mutex::new(Control { holders: vec![None; slots], next_id: 0 }),
            stopping: AtomicBool::new(false),
            live: AtomicUsize::new(0),
            free: AtomicUsize::new(slots),
            sleepers: AtomicUsize::new(0),
            left: Condvar::new(),
            queued: AtomicUsize::new(0),
            stolen: AtomicU64::new(0),
            run_next_used: AtomicU64::new(0),
            run_next_bypassed: AtomicU64::new(0),
            woken: AtomicU64::new(0),
            to_run_own: Timing::default(),
            to_run_stolen: Timing::default(),
            to_run_next: Timing::default(),
            idle_sleeps: AtomicU64::new(0),
            idle_wakes: AtomicU64::new(0),
            wake_latency: Timing::default(),
        }
    }

    /// The process's scheduler threads, started the first time a mailbox has mail. Every owner pool of every kernel
    /// in the process shares them, as they share the `os-worker` pool, so a kernel made and dropped starts no thread.
    pub(crate) fn shared() -> &'static Arc<Schedulers> {
        SHARED.get_or_init(|| Schedulers::start("orb-sched", slot_count()))
    }

    /// Start `slots` threads named `<name>-<n>`, one per slot.
    pub(crate) fn start(name: &str, slots: usize) -> Arc<Self> {
        let slots = slots.max(1);
        let schedulers = Arc::new(Schedulers::new(name, slots));
        {
            let mut control = schedulers.control.lock();
            for slot in 0..slots {
                schedulers.spawn(&mut control, slot);
            }
        }
        tracing::debug!(target: RUNTIME_KERNEL, scheduler = name, slots, "scheduler threads started");
        schedulers
    }

    /// Put `ready` on the queue `home` names; answered back when no scheduler thread runs. Its rank is read before it
    /// is queued, as ranking looks into the runnable's own mailbox.
    pub(crate) fn enqueue(self: &Arc<Self>, ready: Ready, home: usize) -> Result<(), Ready> {
        let rank = ready.rank();
        if self.stopping.load(Ordering::Acquire) || self.live.load(Ordering::Acquire) == 0 {
            return Err(ready);
        }
        let home = home % self.slots;
        let mine = Arc::clone(&ready);
        self.queued.fetch_add(1, Ordering::SeqCst);
        self.table[home].push(Queued::new(ready, rank));
        if self.stopping.load(Ordering::SeqCst) {
            let mut back = None;
            for entry in self.drain(home) {
                if back.is_none() && Arc::ptr_eq(&entry.item, &mine) {
                    back = Some(entry.item);
                } else {
                    entry.item.abandoned();
                }
            }
            return back.map_or(Ok(()), Err);
        }
        self.kick(home);
        Ok(())
    }

    /// Run `ready` on the calling thread as soon as its turn ends, ahead of its queue (Go's `runnext`): for a mailbox a
    /// reply landed in this turn made ready, the rest of a dispatch after its reply. A runnable already in the slot goes
    /// back on this thread's queue under its own rank and arrival, where another thread may steal it. Answered back when
    /// the caller is not one of these threads holding a slot.
    pub(crate) fn run_next(self: &Arc<Self>, ready: Ready) -> Result<(), Ready> {
        let on = ON.with(|on| on.borrow().as_ref().filter(|(schedulers, _, _)| Arc::ptr_eq(schedulers, self)).map(|(_, id, slot)| (*id, *slot)));
        let Some((id, slot)) = on else { return Err(ready) };
        if self.stopping.load(Ordering::Acquire) {
            return Err(ready);
        }
        let rank = ready.rank();
        let earlier = {
            let mut owner = self.table[slot].owner.lock();
            if owner.id != Some(id) {
                return Err(ready);
            }
            let earlier = owner.next.replace(Queued::new(ready, rank));
            if self.stopping.load(Ordering::SeqCst) {
                if let Some(back) = owner.next.take() {
                    drop(owner);
                    if let Some(earlier) = earlier {
                        self.place(slot, earlier);
                    }
                    return Err(back.item);
                }
            }
            earlier
        };
        if let Some(earlier) = earlier {
            self.place(slot, earlier);
        }
        Ok(())
    }

    fn spawn(self: &Arc<Self>, control: &mut Control, slot: usize) -> bool {
        let id = control.next_id;
        control.next_id += 1;
        control.holders[slot] = Some(id);
        self.free.fetch_sub(1, Ordering::AcqRel);
        self.live.fetch_add(1, Ordering::AcqRel);
        {
            let mut owner = self.table[slot].owner.lock();
            owner.id = Some(id);
            owner.streak = 0;
        }
        let name = format!("{}-{id}", self.name);
        let supervised = name.clone();
        let schedulers = Arc::clone(self);
        #[allow(clippy::disallowed_methods)] // the scheduler's own threads (EXEC-CONC-0)
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            let runs = Arc::clone(&schedulers);
            let ended = supervise::supervise(&supervised, move || runs.run(id, slot), || schedulers.ended(id, slot, Supervised::GaveUp));
            if ended == Supervised::Ended {
                schedulers.ended(id, slot, ended);
            }
        });
        if let Err(error) = spawned {
            control.holders[slot] = None;
            self.free.fetch_add(1, Ordering::AcqRel);
            self.live.fetch_sub(1, Ordering::AcqRel);
            self.table[slot].owner.lock().id = None;
            tracing::error!(target: RUNTIME_KERNEL, scheduler = %self.name, error = %error, "a scheduler thread could not start");
            return false;
        }
        true
    }

    /// One run of a scheduler thread's body; a panic outside a message ends it and [`supervise`] runs it again with
    /// the queues intact (they live in `self`, not in the body).
    fn run(self: &Arc<Self>, id: u64, slot: usize) -> Exit {
        ON.with(|on| *on.borrow_mut() = Some((Arc::clone(self), id, slot)));
        self.recover(id, slot);
        let _turns = super::here::TurnMark::enter();
        while let Some(ready) = self.next(id, slot) {
            let end = ready.turn();
            self.after(id, ready, slot, end);
        }
        ON.with(|on| *on.borrow_mut() = None);
        Exit::Done
    }

    /// After a crash: the runnable the thread had in hand is released, so its mailbox runs again.
    fn recover(&self, id: u64, slot: usize) {
        self.unsleep(&self.table[slot]);
        let crashed = {
            let mut owner = self.table[slot].owner.lock();
            if owner.id == Some(id) { owner.in_hand.take() } else { None }
        };
        if let Some(ready) = crashed {
            tracing::error!(target: RUNTIME_KERNEL, scheduler = %self.name, runnable = %ready.label(), "crashed: a scheduler thread panicked outside a message; its mailbox is released and the thread restarted");
            ready.abandoned();
        }
    }

    /// The runnable the thread holding `slot` runs next; `None` once the thread is to end.
    fn next(self: &Arc<Self>, id: u64, slot: usize) -> Option<Ready> {
        let this = &self.table[slot];
        let mut spun = false;
        loop {
            {
                let mut owner = this.owner.lock();
                if owner.id != Some(id) || self.stopping.load(Ordering::Acquire) {
                    drop(owner);
                    self.leave(slot, id);
                    return None;
                }
                if owner.streak < RUN_NEXT_STREAK {
                    if let Some(Queued { item: ready, since_ns: since, .. }) = owner.next.take() {
                        owner.streak += 1;
                        self.run_next_used.fetch_add(1, Ordering::Relaxed);
                        self.to_run_next.since(since);
                        owner.in_hand = Some(Arc::clone(&ready));
                        return Some(ready);
                    }
                }
            }
            let taken = this.pop().map(|entry| (entry, false)).or_else(|| self.steal(slot).map(|entry| (entry, true)));
            if let Some((Queued { item: ready, since_ns: since, .. }, stolen)) = taken {
                if stolen {
                    self.stolen.fetch_add(1, Ordering::Relaxed);
                }
                self.queued.fetch_sub(1, Ordering::AcqRel);
                let leg = if stolen { &self.to_run_stolen } else { &self.to_run_own };
                leg.since(since);
                let waiting = {
                    let mut owner = this.owner.lock();
                    owner.streak = 0;
                    owner.in_hand = Some(Arc::clone(&ready));
                    owner.next.take()
                };
                // The run-next streak is spent: what waits in the slot goes to the queue, stealable meanwhile.
                if let Some(waiting) = waiting {
                    self.run_next_bypassed.fetch_add(1, Ordering::Relaxed);
                    self.place(slot, waiting);
                }
                return Some(ready);
            }
            {
                let mut owner = this.owner.lock();
                if let Some(Queued { item: ready, since_ns: since, .. }) = owner.next.take() {
                    owner.streak = 0;
                    self.run_next_used.fetch_add(1, Ordering::Relaxed);
                    self.to_run_next.since(since);
                    owner.in_hand = Some(Arc::clone(&ready));
                    return Some(ready);
                }
            }
            if !spun {
                spun = true;
                self.spin();
                continue;
            }
            spun = false;
            self.sleep(this);
        }
    }

    /// The runnable the pick rule names across the other slots' queues (the lowest rank, then the earliest arrival, as
    /// within one queue), taken out of its queue. Each queue is locked alone, to read its best and then to take.
    fn steal(&self, home: usize) -> Option<Queued> {
        for _ in 0..self.slots.max(1) {
            let mut best: Option<((u8, u64), usize)> = None;
            for (at, slot) in self.table.iter().enumerate() {
                if at == home || slot.len.load(Ordering::Acquire) == 0 {
                    continue;
                }
                if let Some(key) = slot.best() {
                    if best.is_none_or(|(held, _)| key < held) {
                        best = Some((key, at));
                    }
                }
            }
            let (_, from) = best?;
            if let Some(entry) = self.table[from].pop() {
                return Some(entry);
            }
        }
        None
    }

    /// Sleep until signalled; returns at once when work is queued or the scheduler stops.
    fn sleep(&self, slot: &Slot) {
        *slot.park.lock() = false;
        self.sleepers.fetch_add(1, Ordering::SeqCst);
        slot.sleeping.store(true, Ordering::SeqCst);
        if self.queued.load(Ordering::SeqCst) > 0 || self.stopping.load(Ordering::SeqCst) {
            self.unsleep(slot);
            return;
        }
        self.idle_sleeps.fetch_add(1, Ordering::Relaxed);
        {
            let mut signalled = slot.park.lock();
            while !*signalled {
                slot.wake.wait(&mut signalled);
            }
            *signalled = false;
        }
        self.unsleep(slot);
        let signalled = slot.signalled_at.swap(0, Ordering::AcqRel);
        if signalled != 0 {
            self.idle_wakes.fetch_add(1, Ordering::Relaxed);
            self.wake_latency.since(signalled);
        }
    }

    fn unsleep(&self, slot: &Slot) {
        if slot.sleeping.swap(false, Ordering::SeqCst) {
            self.sleepers.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn spin(&self) {
        let until = orbital_core_base::time_util::instant_now() + SPIN_BEFORE_SLEEP;
        while self.queued.load(Ordering::Acquire) == 0 && orbital_core_base::time_util::instant_now() < until {
            std::hint::spin_loop();
        }
    }

    /// A turn ended: a runnable with more mail goes to the back of the queue it was taken from, ranked by the mail it
    /// holds now.
    fn after(self: &Arc<Self>, id: u64, ready: Ready, slot: usize, end: TurnEnd) {
        let rank = (end == TurnEnd::More).then(|| ready.rank());
        let holds = {
            let mut owner = self.table[slot].owner.lock();
            owner.in_hand = None;
            owner.id == Some(id)
        };
        if let Some(rank) = rank {
            self.queued.fetch_add(1, Ordering::SeqCst);
            let len = self.table[slot].push(Queued::new(ready, rank));
            if self.stopping.load(Ordering::SeqCst) {
                self.abandon_queue(slot);
            } else if !holds || len > 1 {
                self.kick(slot);
            }
        }
    }

    /// Queue `entry` on `slot` and kick it; on a stopping scheduler the queue is abandoned instead.
    fn place(self: &Arc<Self>, slot: usize, entry: Queued) {
        self.queued.fetch_add(1, Ordering::SeqCst);
        self.table[slot].push(entry);
        if self.stopping.load(Ordering::SeqCst) {
            self.abandon_queue(slot);
        } else {
            self.kick(slot);
        }
    }

    fn drain(&self, slot: usize) -> Vec<Queued> {
        let mut out = Vec::new();
        while let Some(entry) = self.table[slot].pop() {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            out.push(entry);
        }
        out
    }

    fn abandon_queue(&self, slot: usize) {
        for entry in self.drain(slot) {
            entry.item.abandoned();
        }
    }

    /// Wake the sleeping slot `at`; whether this call woke it.
    fn wake_slot(&self, at: usize) -> bool {
        let slot = &self.table[at];
        if slot.sleeping.compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return false;
        }
        self.sleepers.fetch_sub(1, Ordering::SeqCst);
        slot.signalled_at.store(clock_ns().max(1), Ordering::Release);
        self.woken.fetch_add(1, Ordering::Relaxed);
        slot.signal();
        true
    }

    /// Work is queued on `home`: wake the thread that holds it if it sleeps, else another sleeping slot holder (it
    /// steals), else give a slot a thread left free to a new thread.
    fn kick(self: &Arc<Self>, home: usize) {
        if self.sleepers.load(Ordering::SeqCst) > 0 && (self.wake_slot(home) || (0..self.slots).any(|at| at != home && self.wake_slot(at))) {
            return;
        }
        if self.free.load(Ordering::Acquire) > 0 && !self.stopping.load(Ordering::Acquire) {
            let mut control = self.control.lock();
            if let Some(slot) = control.holders.iter().position(Option::is_none) {
                self.spawn(&mut control, slot);
            }
        }
    }

    fn leave(self: &Arc<Self>, slot: usize, id: u64) {
        let waiting = {
            let mut owner = self.table[slot].owner.lock();
            if owner.id != Some(id) {
                return;
            }
            owner.id = None;
            owner.streak = 0;
            owner.next.take()
        };
        if let Some(waiting) = waiting {
            self.queued.fetch_add(1, Ordering::SeqCst);
            self.table[slot].push(waiting);
            if self.stopping.load(Ordering::SeqCst) {
                self.abandon_queue(slot);
            }
        }
        let mut control = self.control.lock();
        control.holders[slot] = None;
        self.free.fetch_add(1, Ordering::AcqRel);
        self.live.fetch_sub(1, Ordering::AcqRel);
        if !self.stopping.load(Ordering::Acquire) && self.queued.load(Ordering::Acquire) > 0 {
            self.spawn(&mut control, slot);
        }
        self.left.notify_all();
    }

    /// A thread's supervised body ended: on purpose (stopped) or given up on after repeated crashes.
    fn ended(self: &Arc<Self>, id: u64, slot: usize, ended: Supervised) {
        let abandoned = {
            let mut owner = self.table[slot].owner.lock();
            if owner.id == Some(id) { owner.in_hand.take() } else { None }
        };
        self.leave(slot, id);
        if ended == Supervised::GaveUp {
            tracing::error!(target: RUNTIME_KERNEL, scheduler = %self.name, "a scheduler thread crashed too often and is given up on: its slot goes to a new thread");
        }
        if let Some(ready) = abandoned {
            ready.abandoned();
        }
    }

    fn counts(&self) -> (usize, usize) {
        (self.live.load(Ordering::Acquire), self.queued.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(crate) fn threads(&self) -> usize {
        self.live.load(Ordering::Acquire)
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
        self.table.iter().filter(|slot| slot.sleeping.load(Ordering::SeqCst)).count()
    }

    /// End every thread once its turn in hand is over, for a test's own scheduler.
    #[cfg(test)]
    pub(crate) fn stop(&self) {
        let mut control = self.control.lock();
        self.stopping.store(true, Ordering::SeqCst);
        for (at, slot) in self.table.iter().enumerate() {
            self.abandon_queue(at);
            let waiting = slot.owner.lock().next.take();
            if let Some(waiting) = waiting {
                waiting.item.abandoned();
            }
            slot.signal();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while self.live.load(Ordering::Acquire) > 0 && std::time::Instant::now() < deadline {
            self.left.wait_for(&mut control, Duration::from_millis(50));
        }
    }
}


/// The runnable of `pool`'s `process` taken out of slot `at`'s queue; `None` when no such slot or runnable exists.
pub(crate) fn remove_from_slot(at: usize, pool: u64, process: &str) -> Option<super::pick::Queued<Ready>> {
    let schedulers = SHARED.get()?;
    let entry = schedulers.table.get(at)?.remove_process(pool, process)?;
    schedulers.queued.fetch_sub(1, Ordering::AcqRel);
    Some(entry)
}

/// Put `entry` on slot `at`'s queue under the rank and arrival it holds; answered back when the slot does not exist.
pub(crate) fn place_on_slot(at: usize, entry: super::pick::Queued<Ready>) -> Result<(), super::pick::Queued<Ready>> {
    match SHARED.get() {
        Some(schedulers) if at < schedulers.table.len() => {
            schedulers.place(at, entry);
            Ok(())
        }
        _ => Err(entry),
    }
}

/// The process's scheduler slots with `pool`'s runnables on each, none before a mailbox first had mail.
pub(crate) fn slot_rows(pool: u64) -> Vec<super::SlotRow> {
    SHARED.get().map_or_else(Vec::new, |schedulers| schedulers.table.iter().enumerate().map(|(at, slot)| super::SlotRow { slot: at, ..slot.rows(pool) }).collect())
}

/// The scheduler's rows of the kernel's table report: the process's scheduler threads (all zero before a mailbox
/// first had mail).
pub(crate) fn scheduler_tables() -> Vec<(&'static str, usize)> {
    let (slots, threads, queued, stolen) = match SHARED.get() {
        Some(schedulers) => {
            let (threads, queued) = schedulers.counts();
            (schedulers.slots, threads, queued, schedulers.stolen.load(Ordering::Relaxed))
        }
        None => (0, 0, 0, 0),
    };
    let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    vec![
        ("schedulerSlots", slots),
        ("schedulerThreads", threads),
        ("schedulerRunQueue", queued),
        ("schedulerMessagesRun", count(MESSAGES.load(Ordering::Relaxed))),
        ("schedulerStolen", count(stolen)),
        ("schedulerClockTimersArmed", super::clock::Clock::shared().armed()),
    ]
}

/// The process's run-next running totals: turns taken from a thread's run-next slot, and slots that waited one queue
/// turn because the streak was spent.
/// Then the process's queue-to-run legs (by its queue's holder, stolen, from a run-next slot), its threads' idle
/// sleeps and signalled wakes, and how long a signalled thread took to run.
pub(crate) fn run_next_tables() -> Vec<(&'static str, usize)> {
    let idle = Schedulers::new("", 0);
    idle.stopping.store(true, Ordering::Relaxed);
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
    use super::super::Runnable;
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

    /// `x` holds one thread, blocked on a gate inside its message; answers whether `y`, queued behind it on the same
    /// queue, ran before the gate opened.
    fn ran_while_blocked(name: &str, slots: usize) -> (bool, Arc<Schedulers>) {
        let schedulers = Schedulers::start(name, slots);
        let (gate, inside, ran) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let x = {
            let (gate, inside) = (gate.clone(), inside.clone());
            Fake::new("x", 1, move |_, _| {
                inside.store(true, Ordering::SeqCst);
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
        gate.open();
        until("y ran", || ran.load(Ordering::SeqCst));
        (ran_early, schedulers)
    }

    // A message that holds its thread holds its slot: no spare stands in, so on one slot the next message waits for it.
    #[test]
    fn a_message_holding_its_thread_holds_its_slot() {
        let (ran, schedulers) = ran_while_blocked("orb-sched-test-held", 1);
        assert!(!ran, "a message ran beside a held thread on a one-slot scheduler");
        assert_eq!(schedulers.threads(), 1, "a thread was started beside the held one");
        schedulers.stop();
    }

    // An idle queue steals: with one thread held by a message, the other runs what is queued behind it.
    #[test]
    fn an_idle_queue_steals_from_a_busy_one() {
        let (ran, schedulers) = ran_while_blocked("orb-sched-test-steal", 2);
        assert!(ran, "the message queued behind a busy thread was not stolen by the idle one");
        assert!(schedulers.stolen() >= 1, "nothing was counted as stolen");
        assert_eq!(schedulers.threads(), 2, "stealing starts no thread");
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

    struct Named(&'static str);

    impl Runnable for Named {
        fn turn(&self) -> TurnEnd {
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            self.0.to_string()
        }
        fn abandoned(&self) {}
        fn process(&self) -> String {
            self.0.to_string()
        }
    }

    // `sched/submit` take and steal: a named runnable leaves its slot's queue with its rank and arrival, and joins another's.
    #[test]
    fn a_named_runnable_leaves_one_slot_queue_and_joins_another_keeping_its_rank_and_arrival() {
        let (from, to) = (Slot::new(), Slot::new());
        from.push(Queued::new(Arc::new(Named("a")) as Ready, 1));
        from.push(Queued::new(Arc::new(Named("b")) as Ready, 1));
        let taken = from.remove_process(0, "b").expect("b is queued");
        assert_eq!((from.len.load(Ordering::Acquire), taken.rank), (1, 1));
        let arrival = taken.arrival;
        to.push(taken);
        assert_eq!(to.best(), Some((1, arrival)), "the entry kept its arrival");
        assert!(from.remove_process(0, "b").is_none(), "control: b is no longer on the first queue");
        assert!(from.remove_process(0, "zzz").is_none(), "control: an unnamed process takes nothing");
        assert_eq!(from.len.load(Ordering::Acquire), 1);
    }

    struct Pooled(&'static str, u64);

    impl Runnable for Pooled {
        fn turn(&self) -> TurnEnd {
            TurnEnd::Empty
        }
        fn label(&self) -> String {
            self.0.to_string()
        }
        fn abandoned(&self) {}
        fn process(&self) -> String {
            self.0.to_string()
        }
        fn pool(&self) -> u64 {
            self.1
        }
    }

    #[test]
    fn slot_rows_and_takes_are_scoped_to_the_asking_pool() {
        let slot = Slot::new();
        slot.push(Queued::new(Arc::new(Pooled("program", 1)) as Ready, 1));
        slot.push(Queued::new(Arc::new(Pooled("program", 2)) as Ready, 0));
        let rows = slot.rows(1);
        assert_eq!((rows.queued, rows.entries.len(), rows.entries[0].1), (1, 1, 1), "another pool's runnable was listed");
        assert_eq!(slot.remove_process(1, "program").expect("pool 1's is queued").rank, 1, "another pool's runnable was taken");
        assert!(slot.remove_process(1, "program").is_none());
        assert_eq!(slot.len.load(Ordering::Acquire), 1);
    }

    #[test]
    fn control_a_pool_lists_and_takes_its_own_runnables() {
        let slot = Slot::new();
        slot.push(Queued::new(Arc::new(Pooled("program", 2)) as Ready, 1));
        assert_eq!(slot.rows(2).queued, 1);
        assert!(slot.remove_process(2, "program").is_some());
    }
}
