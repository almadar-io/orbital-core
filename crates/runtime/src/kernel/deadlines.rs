//! Deadline ticks (EXEC-TICK-9): each armed row of a deadline tick holds the instant it is due, read again when a
//! dispatch that stepped the row ends, so the host runs the tick only once a row's instant has come and never polls.
//! A bounded state's tick (`afterEntryMs`, EXEC-TICK-8) is due at its row's entry plus the bound.

use super::*;
use crate::tick_clock::{ClockKind, DueTicks, TickRef};
use orbital_core_base::value::Shared;

/// An armed row: the session that owns it (`None` for the program session), its state entity and its entity id.
pub(super) type ArmedRow = (Option<Arc<str>>, String, String);

/// The rows one session holds due, each its state entity and entity id.
type SessionRows = (Option<Arc<str>>, Vec<(String, String)>);

/// How an armed event's tick is named where it leaves the table as text (a due tick handed to a host, and handed back).
const ARMED_PREFIX: &str = "$armed:";

/// What the deadline table holds rows for: a tick its trait declares, or an event armed (`clock/submit` `arm`) under a
/// key. [`ARMED_PREFIX`] is reserved: no declared tick's name begins with it. Armed events order first, as their text does.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum DeadlineKey {
    Armed(Shared<String>),
    Declared(Shared<String>),
}

impl DeadlineKey {
    /// Read the text a host hands back ([`Self::spelled`]).
    pub(super) fn parse(tick: &str) -> Self {
        tick.strip_prefix(ARMED_PREFIX).map_or_else(|| Self::Declared(tick.into()), |key| Self::Armed(key.into()))
    }

    pub(super) fn spelled(&self) -> Shared<String> {
        match self {
            Self::Armed(key) => Shared::new(format!("{ARMED_PREFIX}{}", key.as_str())),
            Self::Declared(tick) => tick.clone(),
        }
    }
}

/// A declared tick's name; an armed event's key is only ever built as [`DeadlineKey::Armed`].
impl From<&str> for DeadlineKey {
    fn from(tick: &str) -> Self {
        Self::Declared(tick.into())
    }
}

/// What one armed row of a [`DeadlineKey`] holds: a declared tick's instance, or the event an armed key delivers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DeadlineRow {
    Instance(String, String),
    Event(String),
}

impl From<(String, String)> for DeadlineRow {
    fn from((state_entity, entity_id): (String, String)) -> Self {
        Self::Instance(state_entity, entity_id)
    }
}

/// Why the row held under an armed key delivers nothing, or a declared tick's row steps nothing.
fn misplaced_row(tick: &DeadlineKey, row: &DeadlineRow) -> String {
    match (tick, row) {
        (DeadlineKey::Armed(key), DeadlineRow::Instance(state_entity, entity_id)) => {
            format!("clock/table: the deadline armed under {} names no event: {state_entity}:{entity_id}", key.as_str())
        }
        _ => format!("clock/table: tick {} holds {row:?} for a row", tick.spelled().as_str()),
    }
}

/// One row of the kernel's clock table (`clock/table`): what is armed, when, for which trait.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClockRow {
    pub key: String,
    pub at: f64,
    pub trait_name: String,
    pub kind: ClockKind,
    /// The tick the row fires, or the event for [`ClockKind::Deadline`].
    pub fires: String,
    pub rows: Vec<String>,
    pub session: Option<String>,
}

/// The program's one clock (P-058 step 11 W7b): the declared interval and cron ticks' phases, beside the armed deadline
/// rows each process's record holds, and how many times a deadline tick's `at` failed to evaluate.
pub(crate) struct Deadlines {
    instants_failed: std::sync::atomic::AtomicUsize,
    clock: orbital_core_base::sync::Mutex<crate::tick_clock::TickClock>,
    /// How many times a declared tick was newly allowed to run sooner ([`RuntimeKernel::ticks_may_run_sooner`]), an entry
    /// into a state it runs in included ([`StateEntries`]).
    sooner: Arc<std::sync::atomic::AtomicU64>,
    /// `sooner` as the hosts were last told of it ([`RuntimeKernel::wake_moved`]).
    told: std::sync::atomic::AtomicU64,
    /// How many times the clock was locked, for the tests that pin what a message reads.
    #[cfg(test)]
    clock_reads: std::sync::atomic::AtomicUsize,
    /// How many times a tick's instances were read for their states, for the same tests.
    #[cfg(test)]
    state_reads: std::sync::atomic::AtomicUsize,
    #[cfg(feature = "std")]
    wake: Arc<HostWake>,
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    kept: orbital_core_base::sync::Mutex<KeptClock>,
}

/// The traits with an interval or cron tick that names the states it runs in (EXEC-TICK-1), read once from their
/// declarations when a program registers.
#[derive(Default)]
pub(crate) struct StateTicks(HashMap<String, Arc<TraitDefinition>>);

impl StateTicks {
    pub(super) fn of(definitions: &HashMap<String, Arc<TraitDefinition>>) -> Self {
        Self(definitions.iter().filter(|(_, def)| Self::ticks(def).next().is_some()).map(|(name, def)| (name.clone(), Arc::clone(def))).collect())
    }

    fn ticks(def: &TraitDefinition) -> impl Iterator<Item = &orbital_core_base::schema::types::TickDefinition> {
        def.ticks.iter().flatten().filter(|tick| !tick.is_deadline() && !tick.runs_in_every_state())
    }

    pub(super) fn names(&self, trait_name: &str) -> bool {
        self.0.contains_key(trait_name)
    }

    /// Whether an instance of `trait_name` that went `from` one state `to` another entered one a tick runs in from one it
    /// does not. `None` is an instance no step has made: it is in its trait's initial state.
    fn entered(&self, trait_name: &str, from: Option<&str>, to: Option<&str>) -> bool {
        let Some(def) = self.0.get(trait_name) else { return false };
        let initial = orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(def);
        let runs = |tick: &orbital_core_base::schema::types::TickDefinition, state: Option<&str>| state.or(initial).is_some_and(|state| tick.runs_in(state));
        Self::ticks(def).any(|tick| runs(tick, to) && !runs(tick, from))
    }
}

/// Where the process records note that an instance entered a state a tick runs in: a count, so a step that holds its
/// record's lock takes no other and rings nobody. The end of the run and of the host call compare it
/// ([`RuntimeKernel::sooner_untold`]).
pub(super) struct StateEntries {
    ticks: program_snapshot::TableView<StateTicks>,
    sooner: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for StateEntries {
    fn default() -> Self {
        Self { ticks: program_snapshot::TableView::cell(Arc::default()), sooner: Arc::default() }
    }
}

impl StateEntries {
    pub(super) fn of(program: &program_snapshot::ProgramSlot, deadlines: &Deadlines) -> Self {
        Self { ticks: program_snapshot::TableView::of(program, |p| &p.state_ticks), sooner: Arc::clone(&deadlines.sooner) }
    }

    pub(super) fn ticks(&self) -> Arc<StateTicks> {
        self.ticks.read()
    }

    pub(super) fn note(&self, ticks: &StateTicks, trait_name: &str, from: Option<&str>, to: Option<&str>) {
        if ticks.entered(trait_name, from, to) {
            self.sooner.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// A tick a pass is due to run, named before any of the pass runs.
pub(crate) struct DueName {
    interval: bool,
    trait_name: orbital_core_base::value::Shared<String>,
    tick: DeadlineKey,
}

/// One tick a pass runs, as [`RuntimeKernel::take_due_tick`] took it.
pub(crate) enum DueTick {
    Interval { trait_name: String, tick: String, rows: Vec<String> },
    Armed { trait_name: String, tick: String, events: Vec<(Option<Arc<str>>, String)> },
    Rows { trait_name: String, tick: String, session: Option<Arc<str>>, rows: Vec<(String, String)> },
    /// What of one tick could not be taken: its consumer reports it, and the pass goes on.
    Failed { trait_name: String, tick: String, message: String },
}

/// The armed events taken, each with the session that holds it, and why each row that delivers none could not.
pub(super) type TakenEvents = (Vec<(Option<Arc<str>>, String)>, Vec<String>);

/// What a guest's host takes the due ticks with, in place of the kernel sending each to its own mailbox.
type DueHook = Arc<dyn Fn(DueTicks) + Send + Sync>;

/// The program's clock as the kernel keeps it on a host's scheduler threads ([`RuntimeKernel::keep_clock`]): the kernel
/// it fires for, the instant its one timer is armed for, and that timer's generation (a timer armed again earlier
/// supersedes it). A guest's kernel also keeps the hook its host takes the due ticks with.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
#[derive(Default)]
struct KeptClock {
    kernel: Option<std::sync::Weak<RuntimeKernel>>,
    due: Option<DueHook>,
    armed: Option<u64>,
    generation: u64,
    /// A pass is on the scheduler and has not ended: it is the only one, and arms the next.
    passing: bool,
    /// When the last passes crashed, in monotonic milliseconds.
    crashes: std::collections::VecDeque<u64>,
    /// Timers armed in a row for a wake already due.
    zero_wakes: u32,
}

/// Timers armed in a row at 0 ms before the clock logs what names them (G-ORBITAL-CORE-422).
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
const ZERO_WAKES_LOGGED: u32 = 10_000;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl KeptClock {
    /// How long the clock waits after crashed passes: none while they stay within the restart intensity every supervised
    /// thread has, else until the oldest leaves its window, so a pass that crashes every time neither ends the clock nor spins.
    fn crashed_wait_ms(&mut self, now: u64) -> u64 {
        use crate::os_host::supervise::{MAX_RESTARTS, RESTART_WINDOW};
        let window = u64::try_from(RESTART_WINDOW.as_millis()).unwrap_or(u64::MAX);
        self.crashes.retain(|at| now.saturating_sub(*at) < window);
        if self.crashes.len() < MAX_RESTARTS {
            return 0;
        }
        self.crashes.front().map_or(0, |oldest| oldest.saturating_add(window).saturating_sub(now))
    }
}

/// A kept clock's timer fell due: its pass is sent to the scheduler, unless a later arming replaced it.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(super) fn post_pass(kernel: std::sync::Weak<RuntimeKernel>, generation: u64) {
    let Some(held) = kernel.upgrade() else { return };
    {
        let mut kept = held.deadlines.kept.lock();
        if kept.generation != generation {
            return;
        }
        kept.armed = None;
        kept.passing = true;
    }
    let home = usize::try_from(generation).unwrap_or_default();
    let pass: super::scheduler::Ready = Arc::new(ClockPass { kernel, generation });
    if let Err(pass) = super::scheduler::Schedulers::shared().enqueue(pass, home) {
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "no scheduler thread runs: the clock's pass is dropped");
        pass.abandoned();
    }
}

/// A kept clock's pass on the scheduler: its timer's message.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct ClockPass {
    kernel: std::sync::Weak<RuntimeKernel>,
    generation: u64,
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl super::scheduler::Runnable for ClockPass {
    fn turn(&self) -> super::scheduler::TurnEnd {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.run_clock_pass(self.generation);
        }
        super::scheduler::TurnEnd::Empty
    }

    fn label(&self) -> String {
        "clock".to_string()
    }

    fn abandoned(&self) {
        if let Some(kernel) = self.kernel.upgrade() {
            kernel.deadlines.kept.lock().passing = false;
        }
    }
}

impl Default for Deadlines {
    fn default() -> Self {
        Deadlines {
            instants_failed: Default::default(),
            clock: orbital_core_base::sync::Mutex::new(crate::tick_clock::TickClock::from_programs(&[])),
            sooner: Default::default(),
            told: Default::default(),
            #[cfg(test)]
            clock_reads: Default::default(),
            #[cfg(test)]
            state_reads: Default::default(),
            #[cfg(feature = "std")]
            wake: Arc::default(),
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            kept: Default::default(),
        }
    }
}

impl Deadlines {
    /// The clock, locked. Lock order: it is never taken under a process record's lock or the mount ledger's, which its
    /// readers take under it.
    fn clock(&self) -> orbital_core_base::sync::MutexGuard<'_, crate::tick_clock::TickClock> {
        #[cfg(test)]
        self.clock_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.clock.lock()
    }

    pub(super) fn note_instant_failed(&self) {
        self.instants_failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What a host's own thread sleeps on between passes of the program's clock (P-058 step 11 W7b): rung whenever the next
/// wake may have moved earlier (a program registered, the clock resumed, a deadline armed) or the host's idle test may
/// have changed (an owner's turn ended, a keyed call's key closed). A host whose clock the kernel keeps sleeps until it rings;
/// one that posts the kernel's wakes itself sleeps no later than the next.
#[cfg(feature = "std")]
#[derive(Default)]
pub struct HostWake {
    generation: std::sync::Mutex<u64>,
    changed: std::sync::Condvar,
    pokes: std::sync::Mutex<Vec<std::sync::Weak<dyn super::call::Poke + Send + Sync>>>,
}

#[cfg(feature = "std")]
impl HostWake {
    /// `slot` is poked at every ring until it is dropped.
    pub(crate) fn watch(&self, slot: &Arc<dyn super::call::Poke + Send + Sync>) {
        let mut pokes = self.pokes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        pokes.retain(|held| held.strong_count() > 0);
        pokes.push(Arc::downgrade(slot));
    }

    pub fn generation(&self) -> u64 {
        *self.generation.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn ring(&self) {
        *self.generation.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
        self.changed.notify_all();
        let live: Vec<Arc<dyn super::call::Poke + Send + Sync>> = {
            let mut pokes = self.pokes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            pokes.retain(|held| held.strong_count() > 0);
            pokes.iter().filter_map(std::sync::Weak::upgrade).collect()
        };
        for slot in live {
            slot.poke();
        }
    }

    /// Block this host thread until a ring after `seen` or until `within` has passed (`None`: until a ring). A scheduler
    /// thread never sleeps here.
    pub fn sleep(&self, seen: u64, within: Option<std::time::Duration>) {
        let until = within.map(|within| orbital_core_base::time_util::instant_now() + within);
        let mut generation = self.generation.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *generation == seen {
            generation = match until {
                None => self.changed.wait(generation).unwrap_or_else(|poisoned| poisoned.into_inner()),
                Some(until) => {
                    let left = until.saturating_duration_since(orbital_core_base::time_util::instant_now());
                    if left.is_zero() {
                        return;
                    }
                    self.changed.wait_timeout(generation, left).unwrap_or_else(|poisoned| poisoned.into_inner()).0
                }
            };
        }
    }
}

/// The inputs that name the next wake, read from the kernel's tables with no program-suppliable clock read, so it needs
/// no crash guard.
#[derive(Default)]
pub(super) struct WakeWatch {
    armed: Option<f64>,
    /// Every-pass ticks that are due on the next pass: a held one names no wake.
    every_pass: usize,
    expiry_at: Option<i64>,
    published: bool,
    reply_due: Option<f64>,
    sooner: u64,
    /// Where the host keeps the hosted guests' clocks, their wakes are this kernel's too.
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    guests: Vec<(String, WakeWatch)>,
}

impl WakeWatch {
    fn earlier_than(&self, was: &WakeWatch) -> bool {
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        if self.guests.iter().any(|(name, now)| now.earlier_than(was.guests.iter().find(|(held, _)| held == name).map_or(&WakeWatch::default(), |(_, was)| was))) {
            return true;
        }
        self.armed.is_some_and(|at| was.armed.is_none_or(|before| at < before))
            || self.every_pass > was.every_pass
            || self.expiry_at.is_some_and(|at| was.expiry_at.is_none_or(|before| at < before))
            || (self.published && !was.published)
            || self.reply_due.is_some_and(|at| was.reply_due.is_none_or(|before| at < before))
            || self.sooner != was.sooner
    }
}

impl RuntimeKernel {
    pub(super) fn wake_watch(&self) -> WakeWatch {
        WakeWatch {
            #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
            guests: self.hosted_guest_watches(),
            ..self.own_wake_watch()
        }
    }

    fn own_wake_watch(&self) -> WakeWatch {
        WakeWatch {
            armed: self.earliest_armed(),
            every_pass: self.every_pass_due(),
            expiry_at: self.session_lives.earliest_expiry_at_ms(),
            published: self.has_published_live(),
            reply_due: self.earliest_host_reply_due_ms(),
            sooner: self.deadlines.sooner.load(std::sync::atomic::Ordering::Acquire),
            #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
            guests: Vec::new(),
        }
    }

    /// The guests [`Self::guests_next_wake_in_ms`] reads, each by the same inputs.
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    fn hosted_guest_watches(&self) -> Vec<(String, WakeWatch)> {
        let hosted: Vec<(String, Arc<RuntimeKernel>)> =
            self.guests.read().iter().filter(|(_, guest)| guest.host.is_some()).map(|(name, guest)| (name.to_string(), Arc::clone(&guest.kernel))).collect();
        hosted.into_iter().map(|(name, guest)| (name, guest.own_wake_watch())).collect()
    }

    fn every_pass_due(&self) -> usize {
        let clock = self.deadlines.clock();
        if clock.is_paused() {
            return 0;
        }
        clock.count_among(|trait_name, tick| clock.fires_every_pass(trait_name, tick) && self.tick_runs(trait_name, tick) && !self.due_tick_held(trait_name, tick))
    }

    /// Whether a declared tick was allowed to run sooner since the hosts were last told, as a step that entered a state it
    /// runs in notes ([`StateEntries`]).
    pub(super) fn sooner_untold(&self) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        self.deadlines.told.load(Acquire) != self.deadlines.sooner.load(Acquire)
    }

    /// Whether the next wake is named earlier now than when `was` was read.
    pub(super) fn wake_earlier_than(&self, was: &WakeWatch) -> bool {
        self.wake_watch().earlier_than(was)
    }

    /// A declared tick may run sooner: it gained a holder, came on screen, or the clock came back.
    pub(super) fn ticks_may_run_sooner(&self) {
        if self.declares_ticks() {
            self.deadlines.sooner.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        self.wake_moved();
    }

    /// The bell this program's host sleeps on ([`HostWake`]).
    #[cfg(feature = "std")]
    pub fn host_wake(&self) -> Arc<HostWake> {
        Arc::clone(&self.deadlines.wake)
    }

    pub(crate) fn ring_host(&self) {
        #[cfg(feature = "std")]
        self.deadlines.wake.ring();
    }

    /// The next wake may have moved earlier: the host's bell rings and a clock the kernel keeps is armed again. No
    /// clock is read here: an armed row's instant is compared where it is armed ([`Self::tell_armed_since`]).
    pub(super) fn wake_moved(&self) {
        // Read before the bell, so an entry noted while it rings is told of by the next.
        self.deadlines.told.store(self.deadlines.sooner.load(std::sync::atomic::Ordering::Acquire), std::sync::atomic::Ordering::Release);
        self.ring_host();
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.arm_kept_clock();
    }

    pub(super) fn tell_earlier_wake(&self) {
        let _ = self.owner_pool().with_here_queue(|queue| queue.tell_earlier_wake());
    }

    /// The earliest armed instant, read only on a thread whose host would not hear of an earlier one by itself.
    fn armed_watch(&self) -> Option<Option<f64>> {
        let off_call = self.owner_pool().with_here_queue(|queue| !queue.drains_here()) == Some(true);
        off_call.then(|| self.earliest_armed())
    }

    fn earliest_armed(&self) -> Option<f64> {
        (!self.tick_paused()).then(|| self.next_deadline_ms()).flatten()
    }

    /// Tell the hosts when the earliest armed instant is now before the one `watch` read.
    fn tell_armed_since(&self, watch: Option<Option<f64>>) {
        let Some(was) = watch else { return };
        let Some(at) = self.earliest_armed() else { return };
        match was {
            Some(was) if was <= at => {}
            _ => self.tell_earlier_wake(),
        }
    }

    /// Milliseconds on the process's monotonic clock: the `now` the kernel's own clock passes to [`Self::due_ticks_at`],
    /// and the one a host passes when it runs a pass itself, so both read one timeline.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn monotonic_ms(&self) -> u64 {
        orbital_core_base::time_util::monotonic_ns() / 1_000_000
    }

    /// Keep the program's clock in the kernel from now on (P-058 step 11, EXEC-TICK-6): at each instant
    /// [`Self::next_wake_in_ms`] names, the kernel's clock finds the ticks due and sends each to the program's mailbox
    /// ([`Self::send_due_tick`]); no host runs a pass or keeps a timer. Only a kernel whose owners run on scheduler threads
    /// keeps its clock: on the calling-thread scheduler the host posts the wake the kernel names, and a kernel no host
    /// serves has no mailbox to send to. Answers whether the clock is kept.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn keep_clock(self: &Arc<Self>) -> bool {
        if self.owner_pool_on_threads().is_none() {
            return false;
        }
        self.deadlines.kept.lock().kernel = Some(Arc::downgrade(self));
        self.arm_kept_clock();
        true
    }

    /// Keep a guest's clock in its own kernel: the kernel is served here, and each wake hands the due ticks to `due`
    /// (the guest's host) instead of sending them itself. Stopped by [`Self::stop_clock`].
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn keep_guest_clock(self: &Arc<Self>, due: DueHook) {
        self.serve_here();
        {
            let mut kept = self.deadlines.kept.lock();
            kept.kernel = Some(Arc::downgrade(self));
            kept.due = Some(due);
        }
        self.arm_kept_clock();
    }

    /// Stop a kept clock: its armed timer fires nothing and no wake arms another.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn stop_clock(&self) {
        let mut kept = self.deadlines.kept.lock();
        kept.kernel = None;
        kept.due = None;
        kept.armed = None;
        kept.generation += 1;
    }

    /// Arm the kept clock's one timer for the next wake, unless one is armed no later or a pass is in hand, which arms the
    /// next itself as it ends. The timer only sends the pass to the scheduler (EXEC-CONC-2).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn arm_kept_clock(&self) {
        if self.deadlines.kept.lock().kernel.is_none() {
            return;
        }
        let now = self.monotonic_ms();
        let Some(wait) = self.next_wake_in_ms(now) else { return };
        let (kernel, generation, wait, zero_wakes) = {
            let mut kept = self.deadlines.kept.lock();
            let Some(kernel) = kept.kernel.clone() else { return };
            let wait = wait.max(kept.crashed_wait_ms(now));
            let at = now.saturating_add(wait);
            if kept.passing || kept.armed.is_some_and(|armed| armed <= at) {
                return;
            }
            kept.armed = Some(at);
            kept.generation += 1;
            kept.zero_wakes = if wait == 0 { kept.zero_wakes.saturating_add(1) } else { 0 };
            (kernel, kept.generation, wait, kept.zero_wakes)
        };
        if zero_wakes == ZERO_WAKES_LOGGED {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, passes = zero_wakes, sources = ?self.zero_wake_sources(now), "the kernel's clock is due again after every pass");
        }
        super::scheduler::clock::Clock::shared().after(std::time::Duration::from_millis(wait), super::scheduler::clock::Timer::Pass { kernel, generation });
    }

    /// One pass of the kept clock, as a scheduler's turn: the ticks due go to the guest's host or to the program's mailbox.
    /// A pass that crashes ends alone; the clock is armed again whichever way it ended.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn run_clock_pass(&self, generation: u64) {
        let hook = {
            let kept = self.deadlines.kept.lock();
            (kept.generation == generation).then(|| kept.due.clone())
        };
        if let Some(hook) = hook {
            let ran = super::owners::contained(|| {
                let due = self.due_ticks_at(self.monotonic_ms(), || crate::tick_clock::Calendar::at(self.clock_now() as i64));
                match hook {
                    Some(hook) => hook(due),
                    None => {
                        for TickRef { trait_name, tick } in due {
                            self.send_due_tick(trait_name.as_str(), tick.as_str());
                        }
                    }
                }
            });
            if let Err(cause) = ran {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, cause = %cause, "a pass of the kernel's clock crashed; the clock goes on");
                let now = self.monotonic_ms();
                self.deadlines.kept.lock().crashes.push_back(now);
            }
            // What the pass queued woke its queue's host; a crash it recorded or a hook's ticks queue nothing.
            if !self.owner_pool().threads() {
                self.ring_host();
            }
        }
        self.deadlines.kept.lock().passing = false;
        self.arm_kept_clock();
    }

    /// The declared ticks of every registered program, the lazy ones loaded so far included: run when a program lands.
    pub(super) fn reload_tick_clock(&self) {
        let programs = self.registered_programs();
        self.deadlines.clock().redeclare(&programs);
        self.ticks_may_run_sooner();
    }

    /// One pass of the program's clock at monotonic `now_ms`, after freeing the sessions gone quiet: what
    /// [`Self::due_tick_names`] names by the kernel's clock. `calendar` is read only when a cron tick reaches its check.
    pub fn due_ticks_at(&self, now_ms: u64, calendar: impl FnMut() -> crate::tick_clock::Calendar) -> DueTicks {
        self.free_quiet_sessions();
        self.ticks_due(now_ms, true, calendar)
    }

    /// [`Self::due_ticks_at`] without the quiet sessions' expiry: a browser's frame, whose one session its page ends.
    /// `picture`: the pass is made for a picture the host draws, so its `"frame"` ticks run (EXEC-TICK-11).
    pub(crate) fn ticks_due(&self, now_ms: u64, picture: bool, calendar: impl FnMut() -> crate::tick_clock::Calendar) -> DueTicks {
        let (mut due, deadlines) = self.due_selection(now_ms, picture, || self.clock_now(), calendar, None);
        due.extend(deadlines.into_iter().map(|(trait_name, tick)| TickRef { trait_name, tick: tick.spelled() }));
        due
    }

    /// The one fact a host's clock needs: how many milliseconds after monotonic `now_ms` the next [`Self::due_ticks_at`]
    /// can answer anything, the declared ticks, the armed deadlines and a quiet session's expiry alike; `None` while nothing is ever due (no tick
    /// declared, or the clock paused with no deadline armed). A host sleeps until then.
    pub fn next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.next_tick_in_ms(now_ms)
            .into_iter()
            .chain(self.session_lives.next_expiry_in_ms())
            .min()
    }

    /// [`Self::next_wake_in_ms`] without the quiet sessions' expiry, as [`Self::ticks_due`] passes them: a tick this
    /// kernel does not run, that has no process to step ([`Self::clock_tick_held`]) or none in a state it runs in
    /// ([`Self::tick_in_state`]) names no wake.
    pub(crate) fn next_tick_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.next_tick(now_ms).next_pass_in_ms()
    }

    /// [`Self::next_tick_in_ms`] for a host that draws pictures: a waiting `"frame"` tick apart from the timed ones.
    pub(crate) fn next_tick(&self, now_ms: u64) -> crate::tick_clock::NextDue {
        let mut clock = self.deadlines.clock();
        let mut next = clock.next_due_among(
            now_ms,
            || crate::tick_clock::Calendar::at(self.clock_now() as i64),
            |trait_name, tick| self.clock_tick_held(trait_name, tick),
            |trait_name, tick| self.tick_in_state(trait_name, tick, None),
            |trait_name, tick| self.due_tick_held(trait_name, tick),
        );
        let deadline = (!clock.is_paused()).then(|| self.next_deadline_in_ms()).flatten();
        next.in_ms = next.in_ms.into_iter().chain(deadline).min();
        next
    }

    /// Whether an interval or cron tick has a process to step: it runs here, and a session trait's has a holding session.
    fn clock_tick_held(&self, trait_name: &str, tick: &str) -> bool {
        self.tick_runs(trait_name, tick) && !self.tick_sessions(trait_name).is_some_and(|sessions| sessions.is_empty())
    }

    /// Whether an instance a firing of the interval or cron `tick` steps is in a state the tick runs in (EXEC-TICK-1,
    /// [`TickDefinition::runs_in`]): the one answer the pass, the next wake and `clock/table` read. The instances are the
    /// ones the firing itself steps ([`Self::fired_instance`]): each row's, else each holding session's, else the
    /// program's; under `viewer`, that session's. An instance no step has made yet is in its trait's initial state.
    ///
    /// [`TickDefinition::runs_in`]: orbital_core_base::schema::types::TickDefinition::runs_in
    fn tick_in_state(&self, trait_name: &str, tick: &str, viewer: Option<&str>) -> bool {
        let program = self.program();
        let Some(def) = program.trait_definitions.get(trait_name) else { return true };
        // An undeclared tick is fired, so the start refuses it by name.
        let Some(tick) = def.ticks.iter().flatten().find(|declared| declared.name == tick) else { return true };
        if tick.runs_in_every_state() {
            return true;
        }
        #[cfg(test)]
        self.deadlines.state_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let runs_at_rest = orbital_core_eval::state_machine::core::StateMachineCore::get_trait_initial_state(def).is_some_and(|initial| tick.runs_in(initial));
        let Some(instance) = self.fired_instance(trait_name) else {
            return runs_at_rest || self.records.any_row_in(&self.row_owner(trait_name), trait_name, |state| tick.runs_in(state));
        };
        let holders = match viewer {
            Some(_) if self.owner_class(trait_name) != super::owners::OwnerClass::Shared && !self.program_wide(trait_name) => table_key(viewer).into_iter().collect(),
            Some(_) => vec![SessionKey::Program],
            None => self.tick_sessions(trait_name).unwrap_or_else(|| vec![SessionKey::Program]),
        };
        holders.iter().any(|holder| {
            let held = self.records.read(holder, |record| record.states.get_state(trait_name, Some(instance)).map(|state| tick.runs_in(&state.current_state)));
            held.flatten().unwrap_or(runs_at_rest)
        })
    }

    /// How many declared ticks a browser's clock fires (EXEC-TICK-3).
    pub(crate) fn browser_tick_count(&self) -> usize {
        self.deadlines.clock().count_among(|trait_name, tick| self.browser_fires_tick(trait_name, tick))
    }

    /// The host's report of whether `trait_name`'s rendered output is on screen (its `[visible]` ticks).
    pub(crate) fn set_on_screen(&self, trait_name: &str, on_screen: bool) {
        self.deadlines.clock().set_on_screen(trait_name, on_screen);
        if on_screen {
            self.ticks_may_run_sooner();
        }
    }

    /// A tick no client holds any more starts its interval again from the first pass after it is held.
    pub(super) fn forget_unrun_phases(&self) {
        self.deadlines.clock().forget_phase_of(|trait_name, tick| self.tick_runs(trait_name, tick));
    }

    /// The host's report that its viewer is away or back (EXEC-TICK-4): coming back can move the next wake earlier.
    pub(crate) fn set_away(&self, away: bool) {
        self.deadlines.clock().set_away(away);
        if !away {
            self.ticks_may_run_sooner();
        }
    }

    /// Which of [`Self::next_wake_in_ms`]'s sources name 0 ms at monotonic `now_ms`: a declared tick due, an armed deadline
    /// past its instant, a session past its expiry. The clock logs these when it is due again after every pass.
    pub fn zero_wake_sources(&self, now_ms: u64) -> Vec<String> {
        let mut sources = Vec::new();
        let paused = {
            let clock = self.deadlines.clock();
            for (trait_name, tick, kind, in_ms) in clock.rows(now_ms, |trait_name, tick| self.clock_tick_held(trait_name, tick) && self.tick_in_state(trait_name, tick, None)) {
                if in_ms == 0 && !(clock.fires_every_pass(&trait_name, &tick) && self.due_tick_held(&trait_name, &tick)) {
                    sources.push(format!("{} tick {trait_name}.{tick} is due", kind.as_str()));
                }
            }
            clock.is_paused()
        };
        if !paused {
            let now = self.clock_now();
            for ((trait_name, tick), at) in self.records.next_deadlines() {
                let tick = tick.spelled();
                if at <= now && self.tick_runs(&trait_name, &tick) && !self.due_tick_held(&trait_name, &tick) {
                    sources.push(format!("deadline {trait_name}.{tick} due at {at} (now {now})"));
                }
            }
        }
        for (session, left) in self.session_lives.expiry_waits() {
            if left == 0 {
                sources.push(format!("session {session} past its expiry"));
            }
        }
        sources
    }

    /// How many milliseconds until the next armed deadline tick is due; `None` with none armed.
    pub fn next_deadline_in_ms(&self) -> Option<u64> {
        self.next_deadline_ms().map(|due| (due - self.clock_now()).max(0.0).ceil() as u64)
    }

    /// The orbital a due `(trait, tick)` is started on: the one that declares the tick, else the one that owns the trait.
    pub fn tick_orbital(&self, trait_name: &str, tick: &str) -> Option<String> {
        self.deadlines.clock().orbital_of(trait_name, tick).map(str::to_string).or_else(|| self.orbital_of_trait(trait_name))
    }

    /// Whether any registered program declares a tick: a host runs its timer only then.
    pub fn declares_ticks(&self) -> bool {
        !self.deadlines.clock().is_empty()
    }

    /// Stop the clock; declared ticks and their phase are kept.
    pub fn tick_pause(&self) {
        self.deadlines.clock().pause();
    }

    /// Restart the clock; the paused span is never counted.
    pub fn tick_resume(&self) {
        self.deadlines.clock().resume();
        self.ticks_may_run_sooner();
    }

    pub fn tick_paused(&self) -> bool {
        self.deadlines.clock().is_paused()
    }
}

impl RuntimeKernel {
    /// Whether `tick` names an armed event and no declared tick.
    pub fn is_armed_tick(&self, tick: &str) -> bool {
        tick.starts_with(ARMED_PREFIX)
    }

    /// Arm `event` for `trait_name` at the epoch instant `at` under `key`, held by the process of `session` (`None`: the
    /// program's): the one deadline table fires it, so the host is told its instant as any deadline's. A key armed again
    /// moves; answers whether it replaced one.
    pub(crate) fn arm_event(&self, session: Option<&str>, key: &str, trait_name: &str, event: &str, at: f64) -> Result<bool, String> {
        let table = table_key(session).ok_or_else(|| "the session id is reserved".to_string())?;
        let watch = self.armed_watch();
        let replaced = self.cancel_event(session, key);
        self.records.rearm_deadline(&table, trait_name, DeadlineKey::Armed(key.into()), DeadlineRow::Event(event.to_string()), Some(at));
        self.wake_moved();
        self.tell_armed_since(watch);
        Ok(replaced)
    }

    /// Take off the table the event `session`'s process (`None`: the program's) armed under `key`; answers whether it had.
    pub(crate) fn cancel_event(&self, session: Option<&str>, key: &str) -> bool {
        let Some(table) = table_key(session) else { return false };
        let mut cancelled = false;
        for (process, (trait_name, name), row, _) in self.records.armed_table() {
            if process.session().as_ref() != Some(&table) || !matches!(&name, DeadlineKey::Armed(held) if held.as_str() == key) {
                continue;
            }
            self.records.rearm_deadline(&table, trait_name.as_str(), name, row, None);
            cancelled = true;
        }
        if cancelled {
            self.wake_moved();
        }
        cancelled
    }

    /// Report what of a tick could not be taken, where the pass goes on with the rest.
    pub(super) fn note_take_failed(&self, trait_name: &str, tick: &str, message: &str) {
        self.deadlines.note_instant_failed();
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %trait_name, tick = %tick, error = %message, "a due tick could not be taken");
    }

    /// Take the armed events of `tick` whose instant has come off the table as it fires, each with the session that holds
    /// it: an event fires once, and its key is free to arm again at the same instant.
    pub(super) fn take_due_events(&self, trait_name: &str, tick: &str, now: f64) -> TakenEvents {
        let (mut events, mut failed) = (Vec::new(), Vec::new());
        let held = DeadlineKey::parse(tick);
        if !matches!(held, DeadlineKey::Armed(_)) {
            failed.push(format!("clock/table: {tick} of {trait_name} is no armed event's tick"));
            return (events, failed);
        }
        let mut taken: Vec<(Option<Arc<str>>, DeadlineRow)> = self
            .records
            .take_due_deadlines(trait_name, held.clone(), now, |_| true)
            .into_iter()
            .map(|(session, row)| (session.viewer_arc().cloned(), row))
            .collect();
        taken.sort();
        for (session, row) in taken {
            if let Some(table) = table_key(session.as_deref()) {
                self.records.rearm_deadline(&table, trait_name, held.clone(), row.clone(), None);
            }
            match row {
                DeadlineRow::Event(event) => events.push((session, event)),
                row => failed.push(misplaced_row(&held, &row)),
            }
        }
        (events, failed)
    }

    /// The monotonic `now` the clock's interval phases are read at: this host's own, where the kernel keeps one.
    pub(super) fn clock_monotonic_ms(&self) -> u64 {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        return self.monotonic_ms();
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        0
    }

    /// Everything the clock will fire, by instant (`clock/table`): the declared interval and cron ticks (`interval`,
    /// `cron`), each armed row of a declared deadline tick (`tick`) and each armed event (`deadline`).
    pub(crate) fn clock_rows(&self) -> Result<Vec<ClockRow>, String> {
        let now = self.clock_now();
        let mut rows: Vec<ClockRow> = Vec::new();
        let declared = self.deadlines.clock().rows(self.clock_monotonic_ms(), |trait_name, tick| self.tick_runs(trait_name, tick) && self.tick_in_state(trait_name, tick, None));
        for (trait_name, tick, kind, in_ms) in declared {
            let listed = self.entity_source.list(&self.tick_entity_type(&trait_name)).map_err(|error| format!("clock/table: the rows of {trait_name}'s {tick} tick could not be listed: {error}"))?;
            let covered = self.tick_rows(&trait_name, super::RUNTIME_SINGLETON, &listed).map_err(|error| format!("clock/table: the rows of {trait_name}'s {tick} tick: {error}"))?.into_iter().filter_map(|row| row.entity_id).collect();
            rows.push(ClockRow { key: format!("{trait_name}.{tick}"), at: now + in_ms as f64, trait_name, kind, fires: tick, rows: covered, session: None });
        }
        if !self.tick_paused() {
            for (process, (trait_name, tick), row, at) in self.records.armed_table() {
                let session = process.viewer_arc().map(|viewer| viewer.to_string());
                let (key, kind, fires, covered) = match (&tick, row) {
                    (DeadlineKey::Armed(key), DeadlineRow::Event(event)) => (key.to_string(), ClockKind::Deadline, event, Vec::new()),
                    (DeadlineKey::Declared(name), DeadlineRow::Instance(state_entity, entity_id)) => {
                        if !self.tick_runs(trait_name.as_str(), name.as_str()) || self.due_tick_held(trait_name.as_str(), name.as_str()) {
                            continue;
                        }
                        (format!("{}.{}:{state_entity}:{entity_id}", trait_name.as_str(), name.as_str()), ClockKind::Tick, name.to_string(), vec![entity_id])
                    }
                    (tick, row) => return Err(misplaced_row(tick, &row)),
                };
                rows.push(ClockRow { key, at, trait_name: trait_name.to_string(), kind, fires, rows: covered, session });
            }
        }
        rows.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.key.cmp(&b.key)));
        Ok(rows)
    }

    pub(super) fn fired_rows(&self) -> usize {
        self.records.fired_rows()
    }

    pub(super) fn failed_instants(&self) -> usize {
        self.deadlines.instants_failed.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn armed_rows(&self) -> usize {
        self.records.armed_rows()
    }

    /// Take the rows of `tick` whose instant has come off the table as the tick is dispatched: each fires once at its
    /// instant, and a step re-arms it only for another instant.
    /// `row` names the one row the firing steps: every other due row stays armed.
    /// Answers the rows taken, each with the session that owns it, in row order.
    pub(super) fn take_due_rows(&self, trait_name: &str, tick_name: &str, now: f64, row: Option<&str>) -> Vec<ArmedRow> {
        let mut taken: Vec<ArmedRow> = self
            .records
            .take_due_deadlines(trait_name, tick_name, now, |due| match (row, due) {
                (Some(row), DeadlineRow::Instance(_, id)) => **id == *row,
                _ => true,
            })
            .into_iter()
            .filter_map(|(session, row)| match row {
                DeadlineRow::Instance(state_entity, entity_id) => Some((session.viewer_arc().cloned(), state_entity, entity_id)),
                DeadlineRow::Event(_) => None,
            })
            .collect();
        taken.sort();
        taken
    }

    /// The deadline ticks with a row whose instant has come, by the kernel's clock: a host's tick pass runs each as it
    /// runs an interval tick that is due, and the tick steps only its due rows.
    pub fn due_deadline_ticks(&self) -> DueTicks {
        if !self.records.any_armed() {
            return DueTicks::new();
        }
        self.records.due_deadline_ticks(self.clock_now()).into_iter().map(|(trait_name, tick)| TickRef { trait_name, tick: tick.spelled() }).collect()
    }

    /// The one decision of which ticks are due at monotonic `now_ms` and, for deadline rows, at epoch `deadline_now`: the
    /// interval and cron ticks (their phase advanced), and apart from them each deadline tick with a due row, none while
    /// the clock is paused. `viewer` names the session an interval pass runs in, an ended one stepping nothing.
    fn due_selection(&self, now_ms: u64, picture: bool, deadline_now: impl FnOnce() -> f64, calendar: impl FnMut() -> crate::tick_clock::Calendar, viewer: Option<&str>) -> (DueTicks, std::collections::BTreeSet<super::dispatch_scope::TickKey>) {
        let ended = viewer.is_some_and(|name| self.session_ended(name));
        let (mut interval, paused) = {
            let mut clock = self.deadlines.clock();
            (clock.due_among(now_ms, picture, calendar, |trait_name, tick| self.tick_runs(trait_name, tick), |trait_name, tick| self.tick_in_state(trait_name, tick, viewer)), clock.is_paused())
        };
        let mut deadlines = if paused || !self.records.any_armed() { Default::default() } else { self.records.due_deadline_ticks(deadline_now()) };
        if ended {
            interval.clear();
        }
        let runs = |(trait_name, tick): &super::dispatch_scope::TickKey| self.tick_runs(trait_name, &tick.spelled());
        deadlines.retain(&runs);
        (interval, deadlines)
    }

    /// The ticks [`Self::due_selection`] picks, each to be taken with [`Self::take_due_tick`] as it runs.
    pub(super) fn due_tick_names(&self, now_ms: u64, deadline_now: f64, calendar: impl FnMut() -> crate::tick_clock::Calendar, viewer: Option<&str>) -> impl Iterator<Item = DueName> {
        let (interval, deadlines) = self.due_selection(now_ms, true, || deadline_now, calendar, viewer);
        let interval = interval.into_iter().map(|TickRef { trait_name, tick }| DueName { interval: true, trait_name, tick: DeadlineKey::Declared(tick) });
        interval.chain(deadlines.into_iter().map(|(trait_name, tick)| DueName { interval: false, trait_name, tick }))
    }

    /// Take one tick [`Self::due_tick_names`] named, at the moment it runs: an interval tick's rows as its run lists them, an
    /// armed tick's events and a deadline tick's due rows off the table, by the session that armed them (EXEC-TICK-9).
    pub(super) fn take_due_tick(&self, due: &DueName, deadline_now: f64) -> Vec<DueTick> {
        let (trait_name, tick) = (due.trait_name.to_string(), due.tick.spelled().to_string());
        if due.interval {
            let listed = match self.entity_source.list(&self.tick_entity_type(&trait_name)) {
                Ok(listed) => listed,
                Err(error) => {
                    let message = format!("listing the rows tick {tick} of {trait_name} covers: {error}");
                    return vec![DueTick::Failed { trait_name, tick, message }];
                }
            };
            // A covered row with no id is the singleton's (EXEC-TICK-5), `""` to the host.
            let rows = match self.tick_rows(&trait_name, super::RUNTIME_SINGLETON, &listed) {
                Ok(covered) => covered.into_iter().map(|row| row.entity_id.unwrap_or_default()).collect(),
                Err(error) => {
                    let message = format!("tick {tick} of {trait_name}: {error}");
                    return vec![DueTick::Failed { trait_name, tick, message }];
                }
            };
            return vec![DueTick::Interval { trait_name, tick, rows }];
        }
        if matches!(due.tick, DeadlineKey::Armed(_)) {
            let (events, failed) = self.take_due_events(&trait_name, &tick, deadline_now);
            let mut taken: Vec<DueTick> = failed.into_iter().map(|message| DueTick::Failed { trait_name: trait_name.clone(), tick: tick.clone(), message }).collect();
            // An armed event an earlier tick of the pass cancelled leaves nothing to take, and nothing runs.
            if !events.is_empty() {
                taken.push(DueTick::Armed { trait_name, tick, events });
            }
            return taken;
        }
        let mut by_session: Vec<SessionRows> = Vec::new();
        for (armed, state_entity, row) in self.take_due_rows(&trait_name, &tick, deadline_now, None) {
            match by_session.iter_mut().find(|(held, _)| *held == armed) {
                Some((_, rows)) => rows.push((state_entity, row)),
                None => by_session.push((armed, vec![(state_entity, row)])),
            }
        }
        by_session.into_iter().map(|(session, rows)| DueTick::Rows { trait_name: trait_name.clone(), tick: tick.clone(), session, rows }).collect()
    }

    /// Every tick due at `now_ms`, each taken: the `clock/submit take` answer, decided as a native pass decides it.
    pub(crate) fn take_due_ticks(&self, now_ms: u64, calendar_ms: i64, viewer: Option<&str>) -> Vec<DueTick> {
        let deadline_now = now_ms as f64;
        let names: Vec<DueName> = self.due_tick_names(now_ms, deadline_now, || crate::tick_clock::Calendar::at(calendar_ms), viewer).collect();
        names.iter().flat_map(|name| self.take_due_tick(name, deadline_now)).collect()
    }

    /// The earliest instant an armed row of a tick this kernel runs is due, epoch milliseconds: how long a host's clock
    /// may sleep. A row of a tick it does not run (a mount-scoped tick no client holds) names no wake, or a host would
    /// wake at once forever. A tick whose firing is open, given up, or held back by a full mailbox names none either, and
    /// the clock looks again when that ends (G-ORBITAL-CORE-366).
    pub fn next_deadline_ms(&self) -> Option<f64> {
        self.records
            .next_deadlines()
            .into_iter()
            .filter(|((trait_name, tick), _)| {
                let tick = tick.spelled();
                self.tick_runs(trait_name, &tick) && !self.due_tick_held(trait_name, &tick)
            })
            .map(|(_, at)| at)
            .reduce(f64::min)
    }
}

impl crate::kernel::Turn<'_> {
    /// This process stepped `trait_name` with `result`: its row's deadlines are this process's to read.
    pub(super) fn note_stepped(&self, trait_name: &str, result: &crate::process_result::ProcessEventResult) {
        if self.program().trait_definitions.get(trait_name).is_some_and(|def| def.ticks.iter().flatten().any(|tick| tick.is_deadline())) {
            self.scratch().stepped_rows.write().push((trait_name.to_string(), result.state_entity_id.clone(), result.entity_id.clone()));
        }
    }

    /// Read again the deadlines of every row this process stepped, for each deadline tick of its trait, each in the session
    /// that owns the row: the session this dispatch stepped in, or the program session for a program-wide trait.
    pub(super) fn rearm_deadlines(&self) {
        let stepped = std::mem::take(&mut *self.scratch().stepped_rows.write());
        if stepped.is_empty() {
            return;
        }
        let defs = self.program().trait_definitions.clone();
        let mut touched: Vec<(Arc<TraitDefinition>, String, String)> = Vec::new();
        for (trait_name, state_entity, entity_id) in stepped {
            let Some(def) = defs.get(&trait_name) else { continue };
            if !touched.iter().any(|(d, s, e)| d.name == def.name && (s, e) == (&state_entity, &entity_id)) {
                touched.push((Arc::clone(def), state_entity, entity_id));
            }
        }
        drop(defs);
        if touched.is_empty() {
            return;
        }
        let stepped_in = self.thread_session();
        let now = self.stamp_now();
        let watch = self.kernel().armed_watch();
        for (def, state_entity, entity_id) in touched {
            let session = match self.kernel().owner_class(&def.name) {
                super::owners::OwnerClass::Shared => None,
                _ if self.kernel().program_wide(&def.name) => None,
                _ => stepped_in.clone(),
            };
            let _owner = match &session {
                Some(session) => self.enter_session(session),
                None => self.enter_program_session(),
            };
            let Some(key) = table_key(session.as_deref()) else { continue };
            for tick in def.ticks.iter().flatten().filter(|tick| tick.is_deadline()) {
                let due = self.row_deadline(&def, tick, &state_entity, &entity_id, now);
                self.kernel().records.rearm_deadline(&key, &def.name, tick.name.as_str(), (state_entity.clone(), entity_id.clone()), due);
            }
        }
        self.kernel().wake_moved();
        self.kernel().tell_armed_since(watch);
    }

    /// The instant `tick` is due on a row, or `None` when the row is not armed: its trait is outside the tick's states,
    /// the row holds no state, or its `at` names no instant.
    fn row_deadline(
        &self,
        def: &TraitDefinition,
        tick: &orbital_core_base::schema::types::TickDefinition,
        state_entity: &str,
        entity_id: &str,
        now: f64,
    ) -> Option<f64> {
        let (current_state, entered_at) = self.with_held_state(&def.name, state_entity, |state| (state.current_state.clone(), state.entered_at))?;
        if !tick.runs_in(&current_state) {
            return None;
        }
        let entered = tick.after_entry_ms.map(|bound| (entered_at + bound as i64) as f64);
        let at = match &tick.at {
            Some(at) => {
                let ctx = match self.tick_context(def, &current_state, entity_id, now) {
                    Ok((ctx, _)) => ctx,
                    Err(fault) => {
                        self.kernel().deadlines.note_instant_failed();
                        tracing::error!(
                            target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                            trait_name = %def.name, tick = %tick.name, error = %fault.into_kernel(),
                            "a deadline tick's row context could not be built, so its row is not armed",
                        );
                        return None;
                    }
                };
                Some(self.kernel().instant_of(&def.name, &tick.name, at, &ctx)?)
            }
            None => None,
        };
        match (entered, at) {
            (Some(entered), Some(at)) => Some(entered.max(at)),
            (one, other) => one.or(other),
        }
    }
}

#[cfg(all(test, feature = "std"))]
mod clock_tests {
    use super::*;
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn registered(ticks: serde_json::Value) -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::config::KernelConfig::default());
        let program = serde_json::json!({ "name": "clock", "typeContractVersion": 1, "orbitals": [{
            "name": "Clock",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Pulse", "linkedEntity": "Beat",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": ticks }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        kernel
    }

    fn noon() -> crate::tick_clock::Calendar {
        crate::tick_clock::Calendar::at(43_200_000)
    }

    /// Fire `beat` under `guard` and take what the kernel published.
    fn published_by_a_fired_tick(guard: bool) -> usize {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 3600000, "runsInBackground": true, "guard": ["=", 1, if guard { 1 } else { 2 }], "effects": [["log", "tick"]] }]));
        kernel.collect_published_live();
        let (sent, fired) = kernel.fire_due_tick("Pulse", "beat", None);
        assert_eq!(sent, crate::kernel::owners::DueTickSent::Sent);
        fired.expect("the firing answers").expect("the firing ends");
        kernel.take_published_live().len()
    }

    // EXEC-TICK-7: a tick itself is not relayed; only what it emits is delivered.
    #[test]
    fn a_server_tick_fired_in_process_is_relayed_no_more() {
        assert_eq!(published_by_a_fired_tick(true), 0);
    }

    #[test]
    fn a_server_tick_that_did_not_fire_relays_nothing() {
        assert_eq!(published_by_a_fired_tick(false), 0);
    }

    // P-058 step 11 W7b: a registered program's declared ticks are on its kernel's one clock, which names the next wake
    // and answers what is due, so no host keeps a clock of its own.
    #[test]
    fn a_registered_programs_ticks_are_on_its_kernels_clock_which_names_the_next_wake() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        assert!(kernel.declares_ticks());
        assert_eq!(kernel.next_wake_in_ms(0), Some(0), "a tick no pass has captured is due on the next pass");
        assert!(kernel.due_ticks_at(0, noon).is_empty(), "the first pass only captures the clock");
        assert_eq!(kernel.next_wake_in_ms(400), Some(600));
        assert_eq!(kernel.due_ticks_at(1000, noon), [TickRef { trait_name: "Pulse".into(), tick: "beat".into() }]);
        assert_eq!(kernel.tick_orbital("Pulse", "beat").as_deref(), Some("Clock"));
    }

    // G-ORBITAL-CORE-532: a held every-pass tick names no wake, or the kept clock is due again after every pass.
    #[test]
    fn a_held_every_pass_tick_names_no_wake_until_it_is_handed_back() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": "frame", "runsInBackground": true, "effects": [["log", "tick"]] }]));
        assert_eq!(kernel.next_wake_in_ms(0), Some(0), "control: a frame tick is due on every pass");
        assert!(kernel.hand_tick_out("Pulse", "beat"));
        assert_eq!(kernel.next_wake_in_ms(0), None, "a held frame tick named a wake");
        assert!(kernel.zero_wake_sources(0).is_empty());
        kernel.tick_handed_back("Pulse", "beat");
        assert_eq!(kernel.next_wake_in_ms(0), Some(0), "handed back: the wake is named again");
    }

    // Control: a held interval tick keeps its instant, so its passes still count the coalesced firings.
    #[test]
    fn control_a_held_interval_tick_still_names_its_wake() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        assert!(kernel.due_ticks_at(0, noon).is_empty());
        assert!(kernel.hand_tick_out("Pulse", "beat"));
        assert_eq!(kernel.next_wake_in_ms(400), Some(600));
    }

    // G-ORBITAL-CORE-432: `$` names are the kernel's own rows in the deadline table, so no declared tick takes an armed
    // event's name.
    #[test]
    fn a_declared_tick_named_as_an_armed_event_is_refused() {
        let program = |tick: &str| {
            orbital_core_base::json_value::from_json_value::<orbital_core_base::schema::types::TickDefinition>(&serde_json::json!({ "name": tick, "interval": 1000, "effects": [["log", "tick"]] }))
        };
        assert!(program("beat").is_ok(), "control");
        let error = program(&format!("{ARMED_PREFIX}k")).expect_err("a declared tick took an armed event's name");
        assert!(error.to_string().contains("does not start with `$`"), "{error}");
    }

    // Control: a program that declares no tick has no wake and nothing due.
    #[test]
    fn control_a_program_declaring_no_tick_names_no_wake() {
        let kernel = registered(serde_json::json!([]));
        assert!(!kernel.declares_ticks());
        assert_eq!(kernel.next_wake_in_ms(0), None);
        assert!(kernel.due_ticks_at(5000, noon).is_empty());
    }

    // P-058 step 11 W7b: a host sleeping on its kernel's bell with no wake named wakes when the clock is resumed, with
    // no timer of its own.
    #[test]
    fn a_host_sleeping_on_the_bell_wakes_when_the_kernel_rings_it() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        let bell = kernel.host_wake();
        kernel.tick_pause();
        let seen = bell.generation();
        let (woke, wakes) = std::sync::mpsc::channel();
        let sleeper = std::thread::spawn({
            let bell = Arc::clone(&bell);
            move || {
                bell.sleep(seen, None);
                woke.send(()).unwrap();
            }
        });
        assert!(wakes.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "nothing rang yet");
        kernel.tick_resume();
        wakes.recv_timeout(std::time::Duration::from_secs(5)).expect("resuming the clock rings the bell");
        sleeper.join().unwrap();
    }

    // P-058 step 11 port step 2: on the calling-thread scheduler the kernel starts no thread, so it keeps no clock (its
    // host posts the wake the kernel names); a kernel no host serves has no mailbox to send a due tick to.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn control_a_kernel_on_the_calling_thread_or_unserved_keeps_no_clock() {
        let kernel = Arc::new(registered(serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }])));
        assert!(!kernel.keep_clock(), "unserved");
        kernel.serve_here();
        assert!(!kernel.keep_clock(), "served on the calling thread");
    }

    // EXEC-CONC-3: a tick the clock's pass queues on a calling-thread kernel tells the host to drain.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_tick_a_kept_clock_queues_on_a_calling_thread_kernel_wakes_its_host() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 200, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        let held = Arc::downgrade(&kernel);
        kernel.keep_guest_clock(Arc::new(move |ticks| {
            if let Some(kernel) = held.upgrade() {
                for TickRef { trait_name, tick } in ticks {
                    kernel.send_due_tick(trait_name.as_str(), tick.as_str());
                }
            }
        }));
        let (told, woken) = std::sync::mpsc::channel();
        let told = std::sync::Mutex::new(told);
        kernel.on_landed(Arc::new(move || {
            let _ = told.lock().unwrap().send(());
        }));
        assert!(woken.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the queued tick woke no host");
        kernel.stop_clock();
    }

    // A guest's kernel keeps its own clock: a served-here kernel hands its due ticks to the host's hook at the wake it names.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_served_here_guest_kernel_keeps_a_clock_that_hands_its_due_ticks_to_the_host() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 20, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        let (sent, due) = std::sync::mpsc::channel();
        let sent = std::sync::Mutex::new(sent);
        kernel.keep_guest_clock(Arc::new(move |ticks| {
            for tick in ticks {
                let _ = sent.lock().unwrap().send(tick);
            }
        }));
        let tick = due.recv_timeout(std::time::Duration::from_secs(5)).expect("the kept clock fires the declared tick");
        assert_eq!(tick, TickRef { trait_name: "Pulse".into(), tick: "beat".into() });
        kernel.stop_clock();
    }

    /// `kernel`'s kept clock with a hook that runs `first` at its first pass and sends each later pass's ticks.
    #[cfg(not(target_arch = "wasm32"))]
    fn kept_with_a_first_pass(first: impl FnOnce() + Send + 'static) -> (Arc<RuntimeKernel>, std::sync::mpsc::Receiver<usize>) {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 20, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        let (sent, due) = std::sync::mpsc::channel();
        let (sent, first) = (std::sync::Mutex::new(sent), orbital_core_base::sync::Mutex::new(Some(first)));
        kernel.keep_guest_clock(Arc::new(move |ticks| {
            if ticks.is_empty() {
                return;
            }
            let first = first.lock().take();
            match first {
                Some(first) => first(),
                None => {
                    let _ = sent.lock().unwrap().send(ticks.len());
                }
            }
        }));
        (kernel, due)
    }

    // G-ORBITAL-CORE-422: a pass of the kept clock that crashes ends that pass and not the clock, whose ticks would stay due
    // with nothing left to fire them.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_kept_clock_whose_pass_crashed_fires_its_next_tick() {
        let (kernel, due) = kept_with_a_first_pass(|| panic!("the host took the due ticks and crashed"));
        assert!(due.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the clock ended with its crashed pass");
        kernel.stop_clock();
    }

    // G-ORBITAL-CORE-422: a timer's job only sends a message (EXEC-CONC-2), so one kernel's pass that is held up holds no
    // other kernel's clock.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_pass_held_up_in_one_kernel_holds_no_other_kernels_clock() {
        let (entered, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (stuck, _due) = kept_with_a_first_pass(move || {
            entered.send(()).unwrap();
            let _ = released.recv_timeout(std::time::Duration::from_secs(20));
        });
        held.recv_timeout(std::time::Duration::from_secs(5)).expect("the first kernel's pass began");
        let (other, due) = kept_with_a_first_pass(|| {});
        let fired = due.recv_timeout(std::time::Duration::from_secs(3));
        drop(release);
        stuck.stop_clock();
        other.stop_clock();
        assert!(fired.is_ok(), "one kernel's held pass stopped another kernel's clock");
    }

    // Control: a pass in hand is one pass: the kernel's clock starts no second while the first is held up.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn control_a_kept_clock_runs_one_pass_at_a_time() {
        let (entered, held) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (kernel, due) = kept_with_a_first_pass(move || {
            entered.send(()).unwrap();
            let _ = released.recv_timeout(std::time::Duration::from_secs(20));
        });
        held.recv_timeout(std::time::Duration::from_secs(5)).expect("the first pass began");
        kernel.wake_moved();
        assert!(due.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "a second pass ran beside the first");
        drop(release);
        assert!(due.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the clock goes on once the pass ends");
        kernel.stop_clock();
    }

    // Control: a stopped clock fires no more and a wake arms nothing.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn control_a_stopped_guest_clock_fires_no_more() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 20, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        let (sent, due) = std::sync::mpsc::channel();
        let sent = std::sync::Mutex::new(sent);
        kernel.keep_guest_clock(Arc::new(move |ticks| {
            for tick in ticks {
                let _ = sent.lock().unwrap().send(tick);
            }
        }));
        due.recv_timeout(std::time::Duration::from_secs(5)).expect("the kept clock fires before it is stopped");
        kernel.stop_clock();
        while due.recv_timeout(std::time::Duration::from_millis(100)).is_ok() {}
        kernel.wake_moved();
        assert!(due.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "a stopped clock fires nothing");
    }

    /// An instance row under an armed key: the one row that delivers no event.
    fn garbled() -> (String, String) {
        ("garbled".to_string(), "garbled".to_string())
    }

    #[test]
    fn a_declared_tick_named_armed_is_not_read_as_an_armed_event() {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        let row = ("Pulse".to_string(), "r1".to_string());
        kernel.records.rearm_deadline(&table, "Pulse", DeadlineKey::Declared("$armed:k".into()), row, Some(1.0));
        assert!(!kernel.cancel_event(None, "k"), "a declared tick was cancelled as the event armed under k");
        let rows = kernel.clock_rows().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].kind, rows[0].fires.as_str()), (ClockKind::Tick, "$armed:k"));
    }

    #[test]
    fn control_a_deadline_key_reads_back_from_its_text() {
        for (key, text) in [(DeadlineKey::Armed("k:1".into()), "$armed:k:1"), (DeadlineKey::Declared("beat".into()), "beat")] {
            assert_eq!(key.spelled().as_str(), text);
            assert_eq!(DeadlineKey::parse(text), key);
        }
    }

    #[test]
    fn an_armed_row_naming_no_event_fails_the_clock_table() {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        kernel.records.rearm_deadline(&table, "Pulse", DeadlineKey::Armed("k".into()), garbled(), Some(1.0));
        let error = kernel.clock_rows().expect_err("a row with no event is not listed as an event named nothing");
        assert!(error.contains("garbled"), "{error}");
    }

    #[test]
    fn control_an_armed_event_is_listed_with_its_event() {
        let kernel = registered(serde_json::json!([]));
        kernel.arm_event(None, "k", "Pulse", "DONE", 1.0).unwrap();
        let rows = kernel.clock_rows().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].key.as_str(), rows[0].kind, rows[0].fires.as_str()), ("k", ClockKind::Deadline, "DONE"));
    }

    #[test]
    fn control_each_clock_kind_keeps_its_text() {
        let kinds = [ClockKind::Interval, ClockKind::Cron, ClockKind::Tick, ClockKind::Deadline];
        assert_eq!(kinds.map(ClockKind::as_str), ["interval", "cron", "tick", "deadline"]);
    }

    #[test]
    fn an_armed_row_naming_no_event_fails_take_due_events() {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        let tick = format!("{ARMED_PREFIX}k");
        kernel.records.rearm_deadline(&table, "Pulse", DeadlineKey::parse(&tick), garbled(), Some(1.0));
        let (events, failed) = kernel.take_due_events("Pulse", &tick, 2.0);
        assert!(events.is_empty());
        assert!(failed.len() == 1 && failed[0].contains("garbled"), "{failed:?}");
        assert_eq!(kernel.take_due_events("Pulse", &tick, 2.0), (Vec::new(), Vec::new()), "the bad row does not stay due");
    }

    #[test]
    fn control_a_due_armed_event_is_taken_with_its_event() {
        let kernel = registered(serde_json::json!([]));
        kernel.arm_event(None, "k", "Pulse", "DONE", 1.0).unwrap();
        let taken = kernel.take_due_events("Pulse", &format!("{ARMED_PREFIX}k"), 2.0);
        assert_eq!(taken, (vec![(None, "DONE".to_string())], Vec::new()));
    }

    fn rows_a_and_b_due() -> Arc<RuntimeKernel> {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        for id in ["a", "b"] {
            kernel.records.rearm_deadline(&table, "Pulse", DeadlineKey::Declared("beat".into()), (id.to_string(), id.to_string()), Some(1.0));
        }
        kernel
    }

    fn taken_ids(kernel: &RuntimeKernel, row: Option<&str>) -> Vec<String> {
        kernel.take_due_rows("Pulse", "beat", 2.0, row).into_iter().map(|(_, _, id)| id).collect()
    }

    #[test]
    fn a_firing_that_names_a_row_takes_that_rows_deadline_alone() {
        let kernel = rows_a_and_b_due();
        assert_eq!(taken_ids(&kernel, Some("a")), ["a"]);
        assert_eq!(taken_ids(&kernel, Some("b")), ["b"]);
    }

    #[test]
    fn control_a_firing_that_names_no_row_takes_every_due_row() {
        assert_eq!(taken_ids(&rows_a_and_b_due(), None), ["a", "b"]);
    }

    fn described(taken: Vec<DueTick>) -> Vec<String> {
        taken
            .into_iter()
            .map(|due| match due {
                DueTick::Armed { events, .. } => format!("armed {}", events.iter().map(|(_, event)| event.as_str()).collect::<Vec<_>>().join(",")),
                DueTick::Failed { message, .. } => format!("failed {message}"),
                DueTick::Interval { tick, .. } | DueTick::Rows { tick, .. } => format!("other {tick}"),
            })
            .collect()
    }

    #[test]
    fn a_bad_armed_row_does_not_lose_the_ticks_due_beside_it() {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        kernel.records.rearm_deadline(&table, "Pulse", DeadlineKey::Armed("a".into()), garbled(), Some(1.0));
        kernel.arm_event(None, "b", "Pulse", "DONE", 1.0).unwrap();
        let taken = described(kernel.take_due_ticks(1000, 1000, None));
        assert_eq!(taken.len(), 2, "{taken:?}");
        assert!(taken[0].starts_with("failed ") && taken[0].contains("garbled"), "{taken:?}");
        assert_eq!(taken[1], "armed DONE");
    }

    #[test]
    fn control_two_good_armed_rows_are_both_taken() {
        let kernel = registered(serde_json::json!([]));
        kernel.arm_event(None, "a", "Pulse", "FIRST", 1.0).unwrap();
        kernel.arm_event(None, "b", "Pulse", "DONE", 1.0).unwrap();
        assert_eq!(described(kernel.take_due_ticks(1000, 1000, None)), ["armed FIRST", "armed DONE"]);
    }

    #[test]
    fn a_clock_take_past_a_bad_row_answers_only_its_ticks_and_counts_the_failure() {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        kernel.records.rearm_deadline(&table, "Pulse", DeadlineKey::Armed("a".into()), garbled(), Some(1.0));
        kernel.arm_event(None, "b", "Pulse", "DONE", 1.0).unwrap();
        let before = kernel.failed_instants();
        let take = crate::kernel::owners::ClockCommand::Take { now: 1000.0, session: None };
        let Ok(Value::Object(answer)) = kernel.clock_command(&take, None) else { panic!("the take answers a record") };
        assert_eq!(answer.keys().map(|key| key.to_string()).collect::<Vec<_>>(), ["ticks"]);
        assert!(matches!(answer.get("ticks"), Some(Value::Array(ticks)) if ticks.len() == 1), "{answer:?}");
        assert_eq!(kernel.failed_instants() - before, 1);
    }

    #[test]
    fn a_due_tick_whose_every_row_is_bad_fails_and_counts_it() {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        let tick = format!("{ARMED_PREFIX}k");
        kernel.records.rearm_deadline(&table, "Pulse", DeadlineKey::parse(&tick), garbled(), Some(1.0));
        let before = kernel.failed_instants();
        assert!(kernel.program_turn().start_dispatch_tick("Pulse", None, &tick).is_err());
        assert_eq!(kernel.failed_instants() - before, 1);
    }

    fn beating_and_armed(session: Option<&str>) -> Arc<RuntimeKernel> {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        kernel.arm_event(session, "k", "Pulse", "DONE", 1.0).unwrap();
        assert!(kernel.due_ticks_at(0, noon).iter().all(|due| due.tick.as_str() != "beat"), "the first pass only captures the clock");
        kernel
    }

    fn named(kernel: &RuntimeKernel, viewer: Option<&str>) -> DueTicks {
        kernel.due_tick_names(1000, kernel.clock_now(), noon, viewer).map(|due| TickRef { trait_name: due.trait_name, tick: due.tick.spelled() }).collect()
    }

    // EXEC-TICK-6: both entries answer one selection, paused or not, and after a session ended.
    #[test]
    fn exec_tick_6_due_ticks_at_equals_due_tick_names_projection() {
        let running = beating_and_armed(None).due_ticks_at(1000, noon);
        assert_eq!(running.len(), 2, "{running:?}");
        assert_eq!(running, named(&beating_and_armed(None), None));

        let (one, other) = (beating_and_armed(None), beating_and_armed(None));
        one.tick_pause();
        other.tick_pause();
        assert_eq!(one.due_ticks_at(1000, noon), named(&other, None));

        let (one, other) = (beating_and_armed(Some("s1")), beating_and_armed(Some("s1")));
        one.free_session("s1");
        other.free_session("s1");
        assert!(one.session_ended("s1"));
        assert_eq!(one.due_ticks_at(1000, noon), named(&other, None));
    }

    /// A kernel whose clock panics on every read once `unreadable` is set, its interval tick captured.
    fn unreadable_clock() -> (Arc<RuntimeKernel>, Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let unreadable = Arc::new(AtomicBool::new(false));
        let clock: crate::config::DispatchClock = {
            let unreadable = Arc::clone(&unreadable);
            Arc::new(move || {
                assert!(!unreadable.load(Ordering::SeqCst), "the clock was read");
                1_000.0
            })
        };
        let config = crate::config::KernelConfig { clock: Some(clock), ..Default::default() };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
        let program = serde_json::json!({ "name": "clock", "typeContractVersion": 1, "orbitals": [{
            "name": "Clock",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Pulse", "linkedEntity": "Beat",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        assert!(kernel.ticks_due(0, true, noon).is_empty(), "the first pass only captures the clock");
        (kernel, unreadable)
    }

    #[test]
    fn a_tick_pass_with_nothing_armed_reads_no_clock() {
        let (kernel, unreadable) = unreadable_clock();
        unreadable.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(kernel.ticks_due(1000, true, noon).len(), 1);
    }

    #[test]
    fn control_a_tick_pass_with_an_armed_deadline_reads_the_clock() {
        let (kernel, unreadable) = unreadable_clock();
        kernel.arm_event(None, "k", "Pulse", "DONE", 1.0).unwrap();
        unreadable.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| kernel.ticks_due(1000, true, noon))).is_err());
    }

    // EXEC-CONC-2: a paused clock selects no deadline tick, and keeps the row for the resume.
    #[test]
    fn a_paused_clock_names_no_deadline_tick() {
        let kernel = beating_and_armed(None);
        kernel.tick_pause();
        assert!(named(&kernel, None).is_empty());
        assert!(kernel.take_due_ticks(1000, 1000, None).is_empty());
        kernel.tick_resume();
        assert_eq!(named(&kernel, None).len(), 1, "control: the armed row is still due");
    }

    /// A mounted `[visible]` tick a host drives with its own times, captured by a pass at `at`, on a kernel keeping no clock.
    fn host_driven(at: u64) -> Arc<RuntimeKernel> {
        let kernel = registered(serde_json::json!([{ "name": "seen", "interval": 1000, "whileVisible": true, "effects": [["log", "tick"]] }]));
        kernel.mount_client("c", "Clock", ["Pulse"]);
        assert!(kernel.due_ticks_at(at, noon).is_empty(), "the first pass only captures the clock");
        kernel
    }

    // EXEC-TICK-4: a kernel that keeps no clock reads its host's times only, so a moved wake leaves the phase alone.
    #[test]
    fn a_kernel_keeping_no_clock_leaves_a_ticks_phase_when_its_wake_moves() {
        let at = 10_000_000_000;
        let kernel = host_driven(at);
        kernel.set_away(true);
        kernel.set_away(false);
        assert!(kernel.due_ticks_at(at + 400, noon).is_empty(), "the kernel's own time entered the host's timeline");
        assert_eq!(kernel.next_wake_in_ms(at + 400), Some(600));
        assert_eq!(kernel.due_ticks_at(at + 1000, noon).len(), 1);
    }

    #[test]
    fn control_a_host_driven_tick_never_away_fires_at_its_interval() {
        let at = 10_000_000_000;
        let kernel = host_driven(at);
        kernel.wake_moved();
        assert!(kernel.due_ticks_at(at + 400, noon).is_empty());
        assert_eq!(kernel.next_wake_in_ms(at + 400), Some(600));
        assert_eq!(kernel.due_ticks_at(at + 1000, noon).len(), 1);
    }

    #[test]
    fn a_trait_back_on_screen_moves_the_wake() {
        let kernel = registered(serde_json::json!([]));
        let bell = kernel.host_wake();
        let seen = bell.generation();
        kernel.set_on_screen("Pulse", true);
        assert_ne!(bell.generation(), seen);
    }

    #[test]
    fn control_a_trait_going_off_screen_moves_no_wake() {
        let kernel = registered(serde_json::json!([]));
        let bell = kernel.host_wake();
        let seen = bell.generation();
        kernel.set_on_screen("Pulse", false);
        assert_eq!(bell.generation(), seen);
    }

    /// Runs `ran` on a served, hooked kernel with a deadline tick, and answers how often the hook was told; with
    /// `armed` the row is armed before the hook is registered.
    fn told_across_a_door(armed: bool, ran: &'static str) -> usize {
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = RuntimeKernel::new(
                RuntimeEnvironment::Server,
                Arc::new(InMemoryEntityCache::new()),
                crate::config::KernelConfig { clock: Some(Arc::new(|| 1_800_000_000_000.0)), ..crate::config::KernelConfig::default() },
            );
            let program = serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
                "traits": [{ "name": "Timer", "linkedEntity": "Item",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }], "transitions": [
                        { "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] },
                        { "from": "armed", "to": "armed", "event": "PING" }
                    ] },
                    "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["set", "@entity.dueAt", null]] }] }] }] });
            kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
            kernel.serve_here();
            if armed {
                kernel.host_turn(None).dispatch("Timer", None, "ARM", orbital_core_base::value::Value::Null).unwrap();
                kernel.settle_host_work();
            }
            let tells = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let into = Arc::clone(&tells);
            kernel.on_landed(Arc::new(move || {
                into.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            {
                let _call = kernel.host_drain();
                kernel.host_turn(None).dispatch("Timer", None, ran, orbital_core_base::value::Value::Null).unwrap();
                kernel.settle_host_work();
                assert_eq!(tells.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing is told while the call is in progress");
            }
            let _ = answered.send(tells.load(std::sync::atomic::Ordering::SeqCst));
        });
        answer.recv_timeout(std::time::Duration::from_secs(5)).expect("the door did not end")
    }

    #[test]
    fn a_wake_armed_during_a_draining_door_is_told_when_the_door_leaves() {
        assert_eq!(told_across_a_door(false, "ARM"), 1);
    }

    #[test]
    fn control_a_draining_door_that_moves_no_wake_earlier_tells_nothing() {
        assert_eq!(told_across_a_door(true, "PING"), 0);
    }

    #[test]
    fn control_a_hookless_hosts_door_drains_and_its_next_ask_names_the_wake() {
        let kernel = registered(serde_json::json!([]));
        kernel.serve_here();
        let (ran, done) = std::sync::mpsc::channel();
        {
            let _call = kernel.host_drain();
            kernel.arm_event(None, "soon", "Pulse", "GO", kernel.clock_now() + 60_000.0).unwrap();
            kernel.post_host_run(None, false, Box::new(move |_| {
                let _ = ran.send(());
            }));
        }
        assert_eq!(done.try_recv(), Ok(()), "the leaving door ran what it queued");
        assert!(kernel.next_wake_in_ms(0).is_some());
    }

    /// Runs `before` on a served kernel holding a frame tick, registers a hook, runs `during` inside one host door, and
    /// answers what `during` answered beside how often the door's end told the hook.
    fn told_after<T: Send + 'static>(before: impl FnOnce(&Arc<RuntimeKernel>) + Send + 'static, during: impl FnOnce(&Arc<RuntimeKernel>) -> T + Send + 'static) -> (T, usize) {
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = registered(serde_json::json!([{ "name": "beat", "interval": "frame", "runsInBackground": true, "effects": [["log", "tick"]] }]));
            kernel.serve_here();
            assert!(kernel.hand_tick_out("Pulse", "beat"));
            before(&kernel);
            let tells = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let into = Arc::clone(&tells);
            kernel.on_landed(Arc::new(move || {
                into.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            let registered = tells.load(std::sync::atomic::Ordering::SeqCst);
            let ran = {
                let _call = kernel.host_drain();
                during(&kernel)
            };
            let _ = answered.send((ran, tells.load(std::sync::atomic::Ordering::SeqCst) - registered));
        });
        answer.recv_timeout(std::time::Duration::from_secs(5)).expect("the door did not end")
    }

    /// A session past its expiry whose own host run still waits in its mailbox.
    fn busy_expired_session(kernel: &Arc<RuntimeKernel>) {
        kernel.set_unconnected_session_expiry(Some(std::time::Duration::from_millis(1)));
        drop(kernel.program_turn().admit_request(Some("tab-a"), true, false).expect("a mount sets a fresh session up"));
        kernel.post_host_run(Some("tab-a"), false, Box::new(|_| {}));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // EXEC-DIST-9, EXEC-TICK-7: a busy expired session names no wake until its work ends.
    #[test]
    fn a_busy_expired_session_that_becomes_free_is_told_when_the_door_leaves() {
        let (wakes, tells) = told_after(busy_expired_session, |kernel| {
            let busy = kernel.next_wake_in_ms(0);
            kernel.settle_host_work();
            (busy, kernel.next_wake_in_ms(0))
        });
        assert_eq!(wakes, (None, Some(0)), "the session's run held its expiry back, and its end freed it");
        assert_eq!(tells, 1);
    }

    #[test]
    fn a_held_every_pass_tick_that_is_released_is_told_when_the_door_leaves() {
        let (_, tells) = told_after(|_| {}, |kernel| kernel.tick_handed_back("Pulse", "beat"));
        assert_eq!(tells, 1);
    }

    #[test]
    fn control_a_door_that_changes_no_wake_source_tells_nobody() {
        let (wake, tells) = told_after(busy_expired_session, |kernel| kernel.next_wake_in_ms(0));
        assert_eq!(wake, None);
        assert_eq!(tells, 0);
    }

    /// Park a keyed call's host-woken reply wait on `kernel`.
    fn park_host_reply(kernel: &Arc<RuntimeKernel>) {
        let wanted = crate::resumable::GuestReply { events: Vec::new(), field: "key".to_string(), value: orbital_core_base::value::Value::string("k".to_string()), timeout_ms: 60_000 };
        let gate = kernel.hold_reply(kernel, "k1", wanted);
        assert!(kernel.answer_host_wait(&gate, Ok(orbital_core_base::value::Value::Null), Box::new(|_| {})).is_none(), "the wait is parked");
    }

    #[test]
    fn a_host_reply_timeout_armed_in_a_door_is_told_when_the_door_leaves() {
        let (_, tells) = told_after(|_| {}, park_host_reply);
        assert_eq!(tells, 1);
    }

    #[test]
    fn a_host_reply_timeout_armed_off_a_door_is_told_at_once() {
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let kernel = registered(serde_json::json!([]));
            kernel.serve_here();
            let tells = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let into = Arc::clone(&tells);
            kernel.on_landed(Arc::new(move || {
                into.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            let before = tells.load(std::sync::atomic::Ordering::SeqCst);
            park_host_reply(&kernel);
            let _ = answered.send(tells.load(std::sync::atomic::Ordering::SeqCst) - before);
        });
        assert_eq!(answer.recv_timeout(std::time::Duration::from_secs(5)), Ok(1));
    }

    // Control: a wait parked before a door is no earlier wake when the door leaves.
    #[test]
    fn control_a_door_after_a_parked_host_reply_wait_tells_nobody() {
        let (_, tells) = told_after(park_host_reply, |_| {});
        assert_eq!(tells, 0);
    }

    // Control: a sleep that names its next wake returns once it comes, with nothing rung.
    #[test]
    fn control_a_sleep_with_a_named_wake_returns_when_it_comes() {
        let kernel = registered(serde_json::json!([]));
        let bell = kernel.host_wake();
        let started = std::time::Instant::now();
        bell.sleep(bell.generation(), Some(std::time::Duration::from_millis(30)));
        assert!(started.elapsed() >= std::time::Duration::from_millis(30));
    }

    /// `Main`'s `Ticker0` to `Ticker39`, each with a frame tick of `busy` it is not in, and `Plain`, which has none.
    fn many_idle_tickers() -> crate::embed::EmbeddedServer {
        let machine = serde_json::json!({
            "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
            "transitions": [{ "from": "idle", "to": "busy", "event": "GO" }, { "from": "idle", "to": "idle", "event": "STAY" }]
        });
        let tick = serde_json::json!([{ "name": "beat", "interval": "frame", "runsInBackground": true, "appliesTo": ["busy"], "effects": [["log", "tick"]] }]);
        let mut traits: Vec<serde_json::Value> = (0..40).map(|n| serde_json::json!({ "name": format!("Ticker{n}"), "linkedEntity": "Beat", "stateMachine": machine, "ticks": tick })).collect();
        traits.push(serde_json::json!({ "name": "Plain", "linkedEntity": "Beat", "stateMachine": machine }));
        let program = serde_json::json!({ "name": "clock", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": traits.iter().map(|t| serde_json::json!({ "ref": t["name"] })).collect::<Vec<_>>() }],
            "traits": traits }] });
        let server = crate::embed::EmbeddedServer::new(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        assert_eq!(server.next_wake_in_ms(0), None, "every ticker is idle");
        server
    }

    /// What one `event` to `trait_name` read of the clock and of the ticks' instances, and the entries the hosts were told of.
    fn read_by(server: &crate::embed::EmbeddedServer, trait_name: &str, event: &str) -> (usize, usize, u64) {
        let kernel = server.kernel();
        let count = |at: &std::sync::atomic::AtomicUsize| at.load(std::sync::atomic::Ordering::SeqCst);
        let told = || kernel.deadlines.told.load(std::sync::atomic::Ordering::SeqCst);
        let (clock, states, before) = (count(&kernel.deadlines.clock_reads), count(&kernel.deadlines.state_reads), told());
        let request = crate::effects::response::EventRequest { event: event.into(), target_trait: Some(trait_name.into()), ..Default::default() };
        assert!(matches!(server.start("Main", request), Ok(crate::embed::ServerProgress::Done(response)) if response.success));
        (count(&kernel.deadlines.clock_reads) - clock, count(&kernel.deadlines.state_reads) - states, told() - before)
    }

    // EXEC-CONC-2: a message costs nothing for the ticks out of their states, however many there are.
    #[test]
    fn a_message_reads_neither_the_clock_nor_an_instance_for_ticks_out_of_their_state() {
        let server = many_idle_tickers();
        assert_eq!(read_by(&server, "Plain", "GO"), (0, 0, 0), "a trait with no such tick");
        assert_eq!(read_by(&server, "Ticker0", "STAY"), (0, 0, 0), "a step that enters no state its tick runs in");
    }

    // EXEC-TICK-1, EXEC-TICK-6: the step that enters the state tells the hosts, and reads no clock to know it.
    #[test]
    fn control_a_step_into_a_ticks_state_tells_the_hosts() {
        let server = many_idle_tickers();
        assert_eq!(read_by(&server, "Ticker0", "GO"), (0, 0, 1));
        assert_eq!(server.next_wake_in_ms(1), Some(0));
    }

    // EXEC-TICK-6: a clock asleep with nothing due fires once a step enters the tick's state: only that step wakes it.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_step_that_enters_a_ticks_state_wakes_a_clock_with_nothing_due() {
        let server = many_idle_tickers();
        let kernel = server.kernel().self_ref.read().as_ref().and_then(std::sync::Weak::upgrade).expect("a served kernel");
        let (sent, due) = std::sync::mpsc::channel();
        let sent = std::sync::Mutex::new(sent);
        kernel.keep_guest_clock(Arc::new(move |ticks| {
            for tick in ticks {
                let _ = sent.lock().unwrap().send(tick.trait_name.to_string());
            }
        }));
        read_by(&server, "Ticker7", "STAY");
        assert!(due.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "control: a step that enters nothing");
        read_by(&server, "Ticker7", "GO");
        assert_eq!(due.recv_timeout(std::time::Duration::from_secs(5)).as_deref(), Ok("Ticker7"));
        kernel.stop_clock();
    }

    // EXEC-TICK-1: whether some row of a keyed trait is in a tick's state is known at the first that is.
    #[test]
    fn a_keyed_ticks_state_is_answered_by_the_first_row_in_it() {
        let kernel = registered(serde_json::json!([]));
        let def = kernel.program().trait_definitions.get("Pulse").cloned().unwrap();
        for n in 0..50 {
            let row = format!("r{n}");
            kernel.records.write_instance(&ProcessId::row("Pulse", &row), "Pulse", &row, |states| states.commit_transition(&def, Some(&row), "busy", 0)).unwrap();
            kernel.records.write_instance(&ProcessId::row("Other", &row), "Other", &row, |states| states.insert_state(TraitState::with_entity("Other", "busy", &row, Value::Null, 0)));
        }
        let read = |state: &str| {
            let before = kernel.records.rows_read();
            (kernel.records.any_row_in("Pulse", "Pulse", |held| held == state), kernel.records.rows_read() - before)
        };
        assert_eq!(read("busy"), (true, 1));
        assert_eq!(read("idle"), (false, 50), "control: none is, so its own rows are read, and no other trait's");
    }

    // Every way an instance's state changes tells of an entry, and none of a change that enters nothing.
    #[test]
    fn every_change_of_an_instances_state_notes_an_entry_into_a_ticks_state() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": "frame", "runsInBackground": true, "appliesTo": ["idle"], "effects": [["log", "tick"]] }]));
        let def = kernel.program().trait_definitions.get("Pulse").cloned().unwrap();
        let (records, home) = (&kernel.records, ProcessId::Program);
        let at = |state: &str| TraitState::with_entity("Pulse", state, "r", Value::Null, 0);
        let noted = |change: &dyn Fn()| {
            let before = kernel.deadlines.sooner.load(std::sync::atomic::Ordering::SeqCst);
            change();
            kernel.deadlines.sooner.load(std::sync::atomic::Ordering::SeqCst) - before
        };
        let leave = || records.restore_instances(&home, &[at("gone")]);
        let commit = |from: &str| ProvisionalCommit { trait_name: "Pulse".into(), entity_id: "r".into(), from: at(from), to: "gone".into(), entity_before: SharedEntity::null(), process: Some(home.clone()), step: 1 };
        let step = |to: &str| records.write_instance(&home, "Pulse", "r", |states| states.commit_transition(&def, Some("r"), to, 0)).unwrap();

        assert_eq!(noted(&leave), 0, "a restore into a state it does not run in");
        assert_eq!(noted(&|| step("idle")), 1, "a step");
        assert_eq!(noted(&|| step("idle")), 0, "control: a step that stays in the state");
        leave();
        assert_eq!(noted(&|| records.unmove_commit(home.borrowed(), &commit("idle"))), 1, "an undone step");
        leave();
        assert_eq!(noted(&|| records.commit_replayed_in(home.borrowed(), &commit("gone"), "idle", 0)), 1, "a replayed step");
        leave();
        assert_eq!(noted(&|| records.reset_trait_in(home.borrowed(), &def, "r", 0)), 1, "a reset");
        leave();
        assert_eq!(noted(&|| records.remove_state(home.borrowed(), "Pulse", "r")), 1, "a removal: it is at rest again");
        leave();
        assert_eq!(noted(&|| records.drop_instances_of_traits(&SessionKey::Program, &["Pulse".to_string()])), 1, "a registration that drops it");
        leave();
        assert_eq!(noted(&|| records.restore_instances(&home, &[at("idle")])), 1, "a restored snapshot");
        leave();
        assert_eq!(noted(&|| records.restore_instances(&home, &[])), 1, "a snapshot that never held it");
        leave();
        assert_eq!(noted(&|| drop(records.drop_process(home.borrowed()))), 1, "its record's end");
    }
}
