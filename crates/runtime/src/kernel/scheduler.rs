//! Scheduler threads (P-058 Phase 5, EXEC-CONC-9): one fixed set of threads per process runs every owner's and every
//! store frame's mailbox. A thread runs kernel code while it holds one of the scheduler's run-queue slots; a runnable (a
//! mailbox with mail) is on at most one queue, gets one turn (one message) at a time and goes to the back of its queue
//! while it still has mail. A thread whose own queue is empty steals one runnable from another queue's front, spins
//! briefly, then sleeps. A thread that must block inside a message holds a [`Blocking`] guard: it gives its slot up and a
//! spare takes it, so as many threads as there are slots keep running kernel code; when the wait ends the thread finishes
//! its message, then takes a free slot or parks as a spare.

use std::sync::atomic::{AtomicU64, Ordering};

/// Messages a runnable runs per turn before it goes to the back of its queue (owner 2026-11-30 night, R2).
pub(crate) const MESSAGES_PER_TURN: usize = 1;

/// Units of one cascade a scheduler turn runs before it yields at a unit boundary (P5-1b, owner 2026-11-30 night: turns
/// are bounded). The unit is the kernel's atomic step, so state is consistent at every boundary. A viewer's ordinary
/// dispatch, a delivery or a tick is a few to a few dozen units and ends in one turn; only a long cascade (a fan-out, a
/// loop, a tick over many rows) yields. At the box's measured step cost (tens to a few hundred microseconds) 64 units
/// is a few milliseconds, Erlang's slice of about a millisecond within an order of magnitude, while a yield (a lane
/// park, a requeue, a resume) costs microseconds, well under one unit.
pub const UNITS_PER_TURN: usize = 64;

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
}

pub(crate) type Ready = std::sync::Arc<dyn Runnable>;

static MESSAGES: AtomicU64 = AtomicU64::new(0);

/// Count one mailbox message run.
pub(crate) fn note_message() {
    MESSAGES.fetch_add(1, Ordering::Relaxed);
}

/// Why a scheduler thread is blocked inside a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(all(feature = "std", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) enum BlockKind {
    /// A dispatch lane's or a row's turn.
    Lane,
    /// A session's turn kept by its dispatch while that dispatch waits on a call.
    SessionTurn,
    /// A call to another owner waiting for its reply.
    OwnerCall,
    /// A store ask's call waiting for its driver's reply.
    StoreCall,
    /// A mount's lineage settling.
    MountLineage,
    /// A completion waiting for the dispatch that deferred its key.
    AskingDispatch,
    /// An orbital another kernel is loading.
    LazyLoad,
    /// `program/dispatch { reply }` waiting for a guest's reply.
    GuestReply,
    /// A synchronous host ask answered in place.
    HostAsk,
    /// A socket's earlier write.
    SocketWrite,
    /// An inbound request waiting for its late answer.
    InboundAnswer,
    /// A controlled schedule's stop point.
    Schedule,
}

const KINDS: usize = 12;

#[cfg_attr(not(all(feature = "std", not(target_arch = "wasm32"))), allow(dead_code))]
impl BlockKind {
    pub(crate) const ALL: [BlockKind; KINDS] = [
        BlockKind::Lane,
        BlockKind::SessionTurn,
        BlockKind::OwnerCall,
        BlockKind::StoreCall,
        BlockKind::MountLineage,
        BlockKind::AskingDispatch,
        BlockKind::LazyLoad,
        BlockKind::GuestReply,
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
            BlockKind::Lane => "schedulerBlockedLane",
            BlockKind::SessionTurn => "schedulerBlockedSessionTurn",
            BlockKind::OwnerCall => "schedulerBlockedOwnerCall",
            BlockKind::StoreCall => "schedulerBlockedStoreCall",
            BlockKind::MountLineage => "schedulerBlockedMountLineage",
            BlockKind::AskingDispatch => "schedulerBlockedAskingDispatch",
            BlockKind::LazyLoad => "schedulerBlockedLazyLoad",
            BlockKind::GuestReply => "schedulerBlockedGuestReply",
            BlockKind::HostAsk => "schedulerBlockedHostAsk",
            BlockKind::SocketWrite => "schedulerBlockedSocketWrite",
            BlockKind::InboundAnswer => "schedulerBlockedInboundAnswer",
            BlockKind::Schedule => "schedulerBlockedSchedule",
        }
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
        let entered = Blocking { held: threads::block(kind) };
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
pub(crate) use threads::{on_scheduler_thread, scheduler_tables, Schedulers};

/// Whether the calling thread is one of the process's scheduler threads.
#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn on_scheduler_thread() -> bool {
    false
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod threads {
    use super::{BlockKind, Ready, TurnEnd, KINDS, MESSAGES};
    use crate::os_host::supervise::{self, Exit, Supervised};
    use orbital_core_base::logging::ns::RUNTIME_KERNEL;
    use orbital_core_base::sync::{Condvar, Mutex, MutexGuard};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};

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
    }

    struct State {
        queues: Vec<VecDeque<Ready>>,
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

        fn steal(&mut self, home: usize) -> Option<Ready> {
            let slots = self.queues.len();
            (1..slots).map(|step| (home + step) % slots).find_map(|from| self.queues[from].pop_front())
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
    }

    static SHARED: OnceLock<Arc<Schedulers>> = OnceLock::new();

    thread_local! {
        static ON: RefCell<Option<(Arc<Schedulers>, u64)>> = const { RefCell::new(None) };
        static DEPTH: Cell<usize> = const { Cell::new(0) };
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
        schedulers.block(id, kind);
        Held { counted: true, released: Some((schedulers, id)) }
    }

    /// Whether the calling thread is one of the process's scheduler threads.
    pub(crate) fn on_scheduler_thread() -> bool {
        ON.with(|on| on.borrow().is_some())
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
                state: Mutex::new(State { queues: (0..slots).map(|_| VecDeque::new()).collect(), holders: vec![None; slots], workers: Vec::new(), next_id: 0, stopping: false }),
                left: Condvar::new(),
                queued: AtomicUsize::new(0),
                stolen: AtomicU64::new(0),
                capped: AtomicU64::new(0),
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

        /// Put `ready` at the back of the queue `home` names; answered back when no scheduler thread runs.
        pub(crate) fn enqueue(self: &Arc<Self>, ready: Ready, home: usize) -> Result<(), Ready> {
            let mut state = self.state.lock();
            if state.stopping || state.workers.is_empty() {
                return Err(ready);
            }
            let home = home % self.slots;
            state.queues[home].push_back(ready);
            self.queued.fetch_add(1, Ordering::AcqRel);
            self.kick(&mut state, home);
            Ok(())
        }

        fn spawn(self: &Arc<Self>, state: &mut State, slot: Option<usize>) -> bool {
            let id = state.next_id;
            state.next_id += 1;
            state.workers.push(Worker { id, slot, released: None, sleeping: false, blocked: None, in_hand: None, wake: Arc::new(Condvar::new()) });
            if let Some(slot) = slot {
                state.holders[slot] = Some(id);
            }
            let name = format!("{}-{id}", self.name);
            let supervised = name.clone();
            let schedulers = Arc::clone(self);
            let spawned = std::thread::Builder::new().name(name).spawn(move || {
                let runs = Arc::clone(&schedulers);
                let ended = supervise::supervise(&supervised, move || runs.run(id));
                schedulers.ended(id, ended);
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
                            let idle = wake.wait_for(&mut state, SPARE_IDLE).timed_out();
                            let at = state.at(id)?;
                            state.workers[at].sleeping = false;
                            if idle && state.workers[at].slot.is_none() && !state.stopping {
                                self.leave(&mut state, id);
                                return None;
                            }
                            continue;
                        }
                    },
                };
                let mut taken = state.queues[slot].pop_front();
                if taken.is_none() {
                    taken = state.steal(slot);
                    if taken.is_some() {
                        self.stolen.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if let Some(ready) = taken {
                    self.queued.fetch_sub(1, Ordering::AcqRel);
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
                wake.wait(&mut state);
                if let Some(at) = state.at(id) {
                    state.workers[at].sleeping = false;
                }
            }
        }

        fn spin(&self) {
            let until = Instant::now() + SPIN_BEFORE_SLEEP;
            while self.queued.load(Ordering::Acquire) == 0 && Instant::now() < until {
                std::hint::spin_loop();
            }
        }

        /// A turn ended: a runnable with more mail goes to the back of the queue it was taken from.
        fn after(self: &Arc<Self>, id: u64, ready: Ready, slot: usize, end: TurnEnd) {
            let mut state = self.state.lock();
            let holds = match state.at(id) {
                Some(at) => {
                    state.workers[at].in_hand = None;
                    state.workers[at].slot
                }
                None => None,
            };
            if end == TurnEnd::More {
                state.queues[slot].push_back(ready);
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
                state.workers[at].wake.notify_one();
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
                worker.wake.notify_one();
                let id = worker.id;
                state.holders[slot] = Some(id);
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
        ];
        rows.extend(BlockKind::ALL.iter().map(|kind| (kind.table(), blocked[kind.index()])));
        rows
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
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

    /// `x` holds one thread, blocked on a gate inside its message (`compensated` says whether through [`Blocking`]); answers
    /// whether `y`, queued behind it on the same queue, ran before the gate opened.
    fn ran_while_blocked(name: &str, slots: usize, compensated: bool) -> (bool, Arc<Schedulers>) {
        let schedulers = Schedulers::start(name, slots);
        let (gate, inside, ran) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let x = {
            let (gate, inside) = (gate.clone(), inside.clone());
            Fake::new("x", 1, move |_, _| {
                inside.store(true, Ordering::SeqCst);
                let _blocked = compensated.then(|| Blocking::enter(BlockKind::OwnerCall));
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
            assert_eq!(schedulers.blocked(BlockKind::OwnerCall), 1, "the blocked thread is counted under its kind");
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
        until("the wait is no longer counted", || schedulers.blocked(BlockKind::OwnerCall) == 0);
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
