//! Deadline ticks (EXEC-TICK-9): each armed row of a deadline tick holds the instant it is due, read again when a
//! dispatch that stepped the row ends, so the host runs the tick only once a row's instant has come and never polls.
//! A bounded state's tick (`afterEntryMs`, EXEC-TICK-8) is due at its row's entry plus the bound.

use super::*;
use super::resumable::DispatchOutcomes;
use crate::tick_clock::ClockKind;

/// An armed row: the session that owns it (`None` for the program session), its state entity and its entity id.
pub(super) type ArmedRow = (Option<Arc<str>>, String, String);

/// The tick name an armed event (`clock/submit` `arm`) holds in the deadline table: `$armed:<key>`, its row the event.
const ARMED_PREFIX: &str = "$armed:";
const ARMED_ROW: &str = "$armed";

/// What a tick name of the deadline table holds: a tick its trait declares, or the key of an armed event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadlineKey<'a> {
    Declared,
    Armed(&'a str),
}

/// [`ARMED_PREFIX`] is reserved: no declared tick's name begins with it.
fn deadline_key(tick: &str) -> DeadlineKey<'_> {
    tick.strip_prefix(ARMED_PREFIX).map_or(DeadlineKey::Declared, DeadlineKey::Armed)
}

/// The event the row armed under `key` names.
fn armed_event<'a>(key: &str, row: &'a str) -> Result<&'a str, String> {
    row.strip_prefix(ARMED_ROW)
        .and_then(|rest| rest.strip_prefix(':'))
        .ok_or_else(|| format!("clock/table: the deadline armed under {key} names no event: {row}"))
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
    #[cfg(feature = "std")]
    wake: Arc<HostWake>,
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    kept: orbital_core_base::sync::Mutex<KeptClock>,
}

/// What a guest's host takes the due `(trait, tick)` pairs with, in place of the kernel sending each to its own mailbox.
type DueTicks = Vec<(orbital_core_base::value::Shared<String>, orbital_core_base::value::Shared<String>)>;
/// A tick a pass is due to run, named before any of the pass runs.
pub(crate) struct DueName {
    interval: bool,
    trait_name: orbital_core_base::value::Shared<String>,
    tick: orbital_core_base::value::Shared<String>,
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
}

impl Default for Deadlines {
    fn default() -> Self {
        Deadlines {
            instants_failed: Default::default(),
            clock: orbital_core_base::sync::Mutex::new(crate::tick_clock::TickClock::from_programs(&[])),
            #[cfg(feature = "std")]
            wake: Arc::default(),
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            kept: Default::default(),
        }
    }
}

impl Deadlines {
    pub(super) fn note_instant_failed(&self) {
        self.instants_failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// What a host's own thread sleeps on between passes of the program's clock (P-058 step 11 W7b): rung whenever the next
/// wake may have moved earlier (a program registered, the clock resumed, a deadline armed) or the host's idle test may
/// have changed (an owner's turn ended, a keyed call's key closed). A host sleeps until it rings or the next wake comes.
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

impl RuntimeKernel {
    /// The bell this program's host sleeps on ([`HostWake`]).
    #[cfg(feature = "std")]
    pub fn host_wake(&self) -> Arc<HostWake> {
        Arc::clone(&self.deadlines.wake)
    }

    pub(crate) fn ring_host(&self) {
        #[cfg(feature = "std")]
        self.deadlines.wake.ring();
    }

    /// The next wake may have moved earlier: the host's bell rings, and a clock the kernel keeps is armed again.
    pub(super) fn wake_moved(&self) {
        self.ring_host();
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.arm_kept_clock();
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

    /// Arm the kept clock's one timer for the next wake, unless one is armed no later.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn arm_kept_clock(&self) {
        let now = self.monotonic_ms();
        let Some(wait) = self.next_wake_in_ms(now) else { return };
        let at = now.saturating_add(wait);
        let (kernel, generation) = {
            let mut kept = self.deadlines.kept.lock();
            let Some(kernel) = kept.kernel.clone() else { return };
            if kept.armed.is_some_and(|armed| armed <= at) {
                return;
            }
            kept.armed = Some(at);
            kept.generation += 1;
            (kernel, kept.generation)
        };
        super::scheduler::clock::Clock::shared().after(std::time::Duration::from_millis(wait), move || {
            let Some(kernel) = kernel.upgrade() else { return };
            let hook = {
                let mut kept = kernel.deadlines.kept.lock();
                if kept.generation != generation {
                    return;
                }
                kept.armed = None;
                kept.due.clone()
            };
            let calendar = crate::tick_clock::Calendar::at(kernel.clock_now() as i64);
            let due = kernel.due_ticks_at(kernel.monotonic_ms(), || calendar);
            match hook {
                Some(hook) => hook(due),
                None => {
                    for (trait_name, tick) in due {
                        kernel.send_due_tick(trait_name.as_str(), tick.as_str());
                    }
                }
            }
            kernel.arm_kept_clock();
        });
    }

    /// The declared ticks of every registered program, their phases started again: run when a program is registered.
    pub(super) fn reload_tick_clock(&self) {
        *self.deadlines.clock.lock() = crate::tick_clock::TickClock::from_programs(&self.registered_programs());
        self.wake_moved();
    }

    /// One pass of the program's clock at monotonic `now_ms`, after freeing the sessions gone quiet: what
    /// [`Self::due_tick_names`] names by the kernel's clock. `calendar` is read only when a cron tick reaches its check.
    pub fn due_ticks_at(&self, now_ms: u64, calendar: impl FnMut() -> crate::tick_clock::Calendar) -> DueTicks {
        self.free_quiet_sessions();
        let (mut due, deadlines) = self.due_selection(now_ms, self.clock_now(), calendar, None);
        due.extend(deadlines);
        due
    }

    /// The one fact a host's clock needs: how many milliseconds after monotonic `now_ms` the next [`Self::due_ticks_at`]
    /// can answer anything, the declared ticks, the armed deadlines and a quiet session's expiry alike; `None` while nothing is ever due (no tick
    /// declared, or the clock paused with no deadline armed). A host sleeps until then.
    pub fn next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        let mut clock = self.deadlines.clock.lock();
        let ticks = clock.next_due_in_ms(now_ms);
        let deadline = (!clock.is_paused()).then(|| self.next_deadline_in_ms()).flatten();
        ticks.into_iter().chain(deadline).chain(self.session_lives.next_expiry_in_ms()).min()
    }

    /// How many milliseconds until the next armed deadline tick is due; `None` with none armed. A client's embedded
    /// clock runs its interval ticks itself and adds only this.
    pub fn next_deadline_in_ms(&self) -> Option<u64> {
        self.next_deadline_ms().map(|due| (due - self.clock_now()).max(0.0).ceil() as u64)
    }

    /// The orbital a due `(trait, tick)` is started on: the one that declares the tick, else the one that owns the trait.
    pub fn tick_orbital(&self, trait_name: &str, tick: &str) -> Option<String> {
        self.deadlines.clock.lock().orbital_of(trait_name, tick).map(str::to_string).or_else(|| self.orbital_of_trait(trait_name))
    }

    /// Whether any registered program declares a tick: a host runs its timer only then.
    pub fn declares_ticks(&self) -> bool {
        !self.deadlines.clock.lock().is_empty()
    }

    /// Stop the clock; declared ticks and their phase are kept.
    pub fn tick_pause(&self) {
        self.deadlines.clock.lock().pause();
    }

    /// Restart the clock; the paused span is never counted.
    pub fn tick_resume(&self) {
        self.deadlines.clock.lock().resume();
        self.wake_moved();
    }

    pub fn tick_paused(&self) -> bool {
        self.deadlines.clock.lock().is_paused()
    }
}

impl RuntimeKernel {
    /// Whether `tick` names an armed event and no declared tick.
    pub fn is_armed_tick(&self, tick: &str) -> bool {
        matches!(deadline_key(tick), DeadlineKey::Armed(_))
    }

    /// Arm `event` for `trait_name` at the epoch instant `at` under `key`, held by the process of `session` (`None`: the
    /// program's): the one deadline table fires it, so the host is told its instant as any deadline's. A key armed again
    /// moves; answers whether it replaced one.
    pub(crate) fn arm_event(&self, session: Option<&str>, key: &str, trait_name: &str, event: &str, at: f64) -> Result<bool, String> {
        let table = table_key(session).ok_or_else(|| "the session id is reserved".to_string())?;
        let replaced = self.cancel_event(key);
        self.records.rearm_deadline(&table, trait_name, &format!("{ARMED_PREFIX}{key}"), (ARMED_ROW.to_string(), format!("{ARMED_ROW}:{event}")), Some(at));
        self.wake_moved();
        Ok(replaced)
    }

    /// Take `key`'s armed event off the table; answers whether one was armed.
    pub(crate) fn cancel_event(&self, key: &str) -> bool {
        let mut cancelled = false;
        for (process, (trait_name, name), row, _) in self.records.armed_table() {
            if deadline_key(&name) != DeadlineKey::Armed(key) {
                continue;
            }
            if let Some(session) = process.session() {
                self.records.rearm_deadline(&session, trait_name.as_str(), name.as_str(), row, None);
                cancelled = true;
            }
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
        let DeadlineKey::Armed(key) = deadline_key(tick) else {
            failed.push(format!("clock/table: {tick} of {trait_name} is no armed event's tick"));
            return (events, failed);
        };
        for (session, state_entity, entity_id) in self.take_due_rows(trait_name, tick, now) {
            if let Some(table) = table_key(session.as_deref()) {
                self.records.rearm_deadline(&table, trait_name, tick, (state_entity, entity_id.clone()), None);
            }
            match armed_event(key, &entity_id) {
                Ok(event) => events.push((session, event.to_string())),
                Err(message) => failed.push(message),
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
        for (trait_name, tick, kind, in_ms) in self.deadlines.clock.lock().rows(self.clock_monotonic_ms()) {
            let listed = self.entity_source.list(&self.tick_entity_type(&trait_name)).map_err(|error| format!("clock/table: the rows of {trait_name}'s {tick} tick could not be listed: {error}"))?;
            let covered = self.tick_rows(&trait_name, super::RUNTIME_SINGLETON, &listed).into_iter().filter_map(|row| row.entity_id).collect();
            rows.push(ClockRow { key: format!("{trait_name}.{tick}"), at: now + in_ms as f64, trait_name, kind, fires: tick, rows: covered, session: None });
        }
        if !self.tick_paused() {
            for (process, (trait_name, tick), (state_entity, entity_id), at) in self.records.armed_table() {
                let session = process.viewer_arc().map(|viewer| viewer.to_string());
                let (key, kind, fires, covered) = match deadline_key(&tick) {
                    DeadlineKey::Armed(key) => {
                        let event = armed_event(key, &entity_id)?;
                        (key.to_string(), ClockKind::Deadline, event.to_string(), Vec::new())
                    }
                    DeadlineKey::Declared if self.tick_runs(trait_name.as_str(), tick.as_str()) && !self.due_tick_held(trait_name.as_str(), tick.as_str()) => (format!("{}.{}:{state_entity}:{entity_id}", trait_name.as_str(), tick.as_str()), ClockKind::Tick, tick.to_string(), vec![entity_id]),
                    DeadlineKey::Declared => continue,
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
    /// Answers the rows taken, each with the session that owns it, in row order.
    pub(super) fn take_due_rows(&self, trait_name: &str, tick_name: &str, now: f64) -> Vec<ArmedRow> {
        let mut taken: Vec<ArmedRow> = self
            .records
            .take_due_deadlines(trait_name, tick_name, now)
            .into_iter()
            .map(|(session, (state_entity, entity_id))| (session.viewer_arc().cloned(), state_entity, entity_id))
            .collect();
        taken.sort();
        taken
    }

    /// The deadline ticks with a row whose instant has come, by the kernel's clock: a host's tick pass runs each as it
    /// runs an interval tick that is due, and the tick steps only its due rows.
    pub fn due_deadline_ticks(&self) -> DueTicks {
        self.records.due_deadline_ticks(self.clock_now()).into_iter().collect()
    }

    /// The one decision of which ticks are due at monotonic `now_ms` and, for deadline rows, at epoch `deadline_now`: the
    /// interval and cron ticks (their phase advanced), and apart from them each deadline tick with a due row, none while
    /// the clock is paused. `viewer` names the session an interval pass runs in, an ended one stepping nothing.
    fn due_selection(&self, now_ms: u64, deadline_now: f64, calendar: impl FnMut() -> crate::tick_clock::Calendar, viewer: Option<&str>) -> (DueTicks, std::collections::BTreeSet<super::dispatch_scope::TickKey>) {
        let ended = viewer.is_some_and(|name| self.session_ended(name));
        let (mut interval, paused) = {
            let mut clock = self.deadlines.clock.lock();
            (clock.due(now_ms, calendar), clock.is_paused())
        };
        let mut deadlines = if paused { Default::default() } else { self.records.due_deadline_ticks(deadline_now) };
        if ended {
            interval.clear();
        }
        let runs = |(trait_name, tick): &super::dispatch_scope::TickKey| self.tick_runs(trait_name, tick);
        interval.retain(&runs);
        deadlines.retain(&runs);
        (interval, deadlines)
    }

    /// The ticks [`Self::due_selection`] picks, each to be taken with [`Self::take_due_tick`] as it runs.
    pub(super) fn due_tick_names(&self, now_ms: u64, deadline_now: f64, calendar: impl FnMut() -> crate::tick_clock::Calendar, viewer: Option<&str>) -> impl Iterator<Item = DueName> {
        let (interval, deadlines) = self.due_selection(now_ms, deadline_now, calendar, viewer);
        let interval = interval.into_iter().map(|(trait_name, tick)| DueName { interval: true, trait_name, tick });
        interval.chain(deadlines.into_iter().map(|(trait_name, tick)| DueName { interval: false, trait_name, tick }))
    }

    /// Take one tick [`Self::due_tick_names`] named, at the moment it runs: an interval tick's rows as its run lists them, an
    /// armed tick's events and a deadline tick's due rows off the table, by the session that armed them (EXEC-TICK-9).
    pub(super) fn take_due_tick(&self, due: &DueName, deadline_now: f64) -> Vec<DueTick> {
        let (trait_name, tick) = (due.trait_name.to_string(), due.tick.to_string());
        if due.interval {
            let listed = match self.entity_source.list(&self.tick_entity_type(&trait_name)) {
                Ok(listed) => listed,
                Err(error) => {
                    let message = format!("listing the rows tick {tick} of {trait_name} covers: {error}");
                    return vec![DueTick::Failed { trait_name, tick, message }];
                }
            };
            // A covered row with no id is the singleton's (EXEC-TICK-5), `""` to the host.
            let rows = self.tick_rows(&trait_name, super::RUNTIME_SINGLETON, &listed).into_iter().map(|row| row.entity_id.unwrap_or_default()).collect();
            return vec![DueTick::Interval { trait_name, tick, rows }];
        }
        if self.is_armed_tick(&tick) {
            let (events, failed) = self.take_due_events(&trait_name, &tick, deadline_now);
            let mut taken: Vec<DueTick> = failed.into_iter().map(|message| DueTick::Failed { trait_name: trait_name.clone(), tick: tick.clone(), message }).collect();
            // An armed event an earlier tick of the pass cancelled leaves nothing to take, and nothing runs.
            if !events.is_empty() {
                taken.push(DueTick::Armed { trait_name, tick, events });
            }
            return taken;
        }
        let mut by_session: Vec<(Option<Arc<str>>, Vec<(String, String)>)> = Vec::new();
        for (armed, state_entity, row) in self.take_due_rows(&trait_name, &tick, deadline_now) {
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
            .filter(|((trait_name, tick), _)| self.tick_runs(trait_name, tick) && !self.due_tick_held(trait_name, tick))
            .map(|(_, at)| at)
            .reduce(f64::min)
    }
}

impl crate::kernel::Turn<'_> {
    /// Read again the deadlines of every row `outcomes` stepped, for each deadline tick of its trait, each in the session
    /// that owns the row: the session this dispatch stepped in, or the program session for a program-wide trait.
    pub(super) fn rearm_deadlines(&self, outcomes: &DispatchOutcomes) {
        let defs = self.kernel().program().trait_definitions.clone();
        let mut touched: Vec<(Arc<TraitDefinition>, String, String)> = Vec::new();
        for (trait_name, result) in outcomes {
            let Some(def) = defs.get(trait_name) else { continue };
            if !def.ticks.iter().flatten().any(|tick| tick.is_deadline()) {
                continue;
            }
            let row = (result.state_entity_id.clone(), result.entity_id.clone());
            if !touched.iter().any(|(d, s, e)| d.name == def.name && (s, e) == (&row.0, &row.1)) {
                touched.push((Arc::clone(def), row.0, row.1));
            }
        }
        drop(defs);
        if touched.is_empty() {
            return;
        }
        let stepped_in = self.thread_session();
        let stepped_for = stepped_in.clone().or_else(|| self.thread_asker());
        let now = self.stamp_now();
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
                self.kernel().records.rearm_deadline(&key, &def.name, &tick.name, (state_entity.clone(), entity_id.clone()), due);
            }
            // A program-session row armed by a step that worked for a viewer fires working for that viewer (EXEC-FIELD-3).
            if session.is_none() {
                self.kernel().records.deadline_armed_for(&key, &def.name, (state_entity, entity_id), stepped_for.clone());
            }
        }
        self.kernel().wake_moved();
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
        if tick.applies_to.as_ref().is_some_and(|states| !states.is_empty() && !states.contains(&current_state)) {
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

    // P-058 step 11 W7b: a registered program's declared ticks are on its kernel's one clock, which names the next wake
    // and answers what is due, so no host keeps a clock of its own.
    #[test]
    fn a_registered_programs_ticks_are_on_its_kernels_clock_which_names_the_next_wake() {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        assert!(kernel.declares_ticks());
        assert_eq!(kernel.next_wake_in_ms(0), Some(0), "a tick no pass has captured is due on the next pass");
        assert!(kernel.due_ticks_at(0, noon).is_empty(), "the first pass only captures the clock");
        assert_eq!(kernel.next_wake_in_ms(400), Some(600));
        assert_eq!(kernel.due_ticks_at(1000, noon), [(orbital_core_base::value::Shared::from("Pulse"), orbital_core_base::value::Shared::from("beat"))]);
        assert_eq!(kernel.tick_orbital("Pulse", "beat").as_deref(), Some("Clock"));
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
        assert_eq!(tick, (orbital_core_base::value::Shared::from("Pulse"), orbital_core_base::value::Shared::from("beat")));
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

    #[test]
    fn an_armed_row_naming_no_event_fails_the_clock_table() {
        let kernel = registered(serde_json::json!([]));
        let table = table_key(None).unwrap();
        kernel.records.rearm_deadline(&table, "Pulse", &format!("{ARMED_PREFIX}k"), (ARMED_ROW.to_string(), "garbled".to_string()), Some(1.0));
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
        kernel.records.rearm_deadline(&table, "Pulse", &tick, (ARMED_ROW.to_string(), "garbled".to_string()), Some(1.0));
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
        kernel.records.rearm_deadline(&table, "Pulse", &format!("{ARMED_PREFIX}a"), (ARMED_ROW.to_string(), "garbled".to_string()), Some(1.0));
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
        kernel.records.rearm_deadline(&table, "Pulse", &format!("{ARMED_PREFIX}a"), (ARMED_ROW.to_string(), "garbled".to_string()), Some(1.0));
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
        kernel.records.rearm_deadline(&table, "Pulse", &tick, (ARMED_ROW.to_string(), "garbled".to_string()), Some(1.0));
        let before = kernel.failed_instants();
        assert!(kernel.program_turn().start_dispatch_tick("Pulse", None, &tick).is_err());
        assert_eq!(kernel.failed_instants() - before, 1);
    }

    fn beating_and_armed(session: Option<&str>) -> Arc<RuntimeKernel> {
        let kernel = registered(serde_json::json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "tick"]] }]));
        kernel.arm_event(session, "k", "Pulse", "DONE", 1.0).unwrap();
        assert!(kernel.due_ticks_at(0, noon).iter().all(|(_, tick)| tick.as_str() != "beat"), "the first pass only captures the clock");
        kernel
    }

    fn named(kernel: &RuntimeKernel, viewer: Option<&str>) -> DueTicks {
        kernel.due_tick_names(1000, kernel.clock_now(), noon, viewer).map(|due| (due.trait_name, due.tick)).collect()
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

    // Control: a sleep that names its next wake returns once it comes, with nothing rung.
    #[test]
    fn control_a_sleep_with_a_named_wake_returns_when_it_comes() {
        let kernel = registered(serde_json::json!([]));
        let bell = kernel.host_wake();
        let started = std::time::Instant::now();
        bell.sleep(bell.generation(), Some(std::time::Duration::from_millis(30)));
        assert!(started.elapsed() >= std::time::Duration::from_millis(30));
    }
}
