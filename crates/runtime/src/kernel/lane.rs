//! The kernel's one dispatch lane (EXEC-CONC-0/1, G-CROSS-291): a dispatch holds it from its entry to its commit,
//! parked on an unkeyed ask included, and every other dispatch entry waits its turn in arrival order (a ticket
//! queue). Each holding is a [`LaneTurn`]. A call carrying the holder's turn re-enters while the holder runs and is
//! refused ([`KernelError::LaneHeldByParkedDispatch`]) while it is parked: it would otherwise wait on itself. A call
//! carrying no turn waits its FIFO turn, whatever thread it runs on, except an in-place call made on the thread the
//! running holder occupies (a blocking host answering an ask with a nested dispatch), which re-enters. The same holds
//! while the holder is parked and its ask is being answered in place ([`LaneHold::answering`]): a turnless dispatch
//! started on the answering thread is the holder's own nested work and re-enters (G-CROSS-549).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::sync::{Condvar, Mutex};
use std::sync::Arc;
use orbital_core_base::sync::ThreadKey as ThreadId;

use super::KernelError;

/// One holding of the lane: the ticket it was granted. A dispatch hands it to the calls it makes on its own behalf.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LaneTurn(u64);

#[derive(Default)]
struct LaneState {
    next: u64,
    serving: u64,
    held: bool,
    /// The thread running the holder; `None` while the holder is parked on an ask.
    running_on: Option<ThreadId>,
    depth: usize,
    /// The event of the holder while it is parked on an ask.
    parked: Option<String>,
    /// The thread answering the parked holder's ask in place; `None` when no answer is being produced.
    answering_on: Option<ThreadId>,
    /// The entries waiting their turn, by ticket: a release wakes only the one whose turn it is.
    waiting: std::collections::HashMap<u64, Arc<Condvar>>,
    /// How long turns took and waited, for the host's report ([`DispatchLane::turn_stats`]).
    stats: TurnStats,
    held_at: u64,
    parked_at: u64,
    /// Times a waiting entry woke to look at the lane.
    #[cfg(test)]
    wakes: usize,
    /// The thread whose mailbox message was picked to take the lane next: other mailboxes postpone theirs until it has
    /// entered or its message ended.
    reserved: Option<ThreadId>,
}

/// One site class of the lock path (P-058), counted per program as a running total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockPath {
    /// A thread that runs no owner's message (a host's request, worker or timer thread) took an owner kernel's lane.
    HostEntry,
    /// One owner's turn stepped another owner's state under that owner's turn.
    ForeignStep,
    /// A scheduler thread waited for an owner kernel's lane another holder had.
    LaneWait,
    /// A turn that would have called another owner stepped it in place because this thread already held its lane.
    HeldLaneFallback,
}

impl LockPath {
    pub(crate) const ALL: [LockPath; 4] = [LockPath::HostEntry, LockPath::ForeignStep, LockPath::LaneWait, LockPath::HeldLaneFallback];

    pub(crate) fn table(self) -> &'static str {
        match self {
            LockPath::HostEntry => "lockPathHostEntries",
            LockPath::ForeignStep => "lockPathForeignSteps",
            LockPath::LaneWait => "lockPathLaneWaits",
            LockPath::HeldLaneFallback => "lockPathHeldLaneFallbacks",
        }
    }
}

/// Where a [`LockPath::ForeignStep`] came from (P-058 L0), so each later slice proves its own zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForeignStepReason {
    /// A child run of EXEC-CONC-1a.
    Child,
    /// A host's answer run as an owner's mailbox message.
    CompletionRow,
    /// A store frame's message stepping the program's state.
    FrameProgram,
    /// A store frame's message stepping a row another kernel owns.
    FrameRow,
    /// The program's tick pass.
    ProgramTick,
    /// Any other turn on the program's kernel: a host's thread.
    ProgramHost,
    /// Any other turn on a scheduler kernel.
    RowKernel,
    /// A dispatch nested in place (its kernel's lane re-entered).
    Nested,
    /// A store driver's pass run in place on its asker's thread.
    HeldLane,
}

impl ForeignStepReason {
    pub(crate) const ALL: [ForeignStepReason; 9] = [
        ForeignStepReason::Child,
        ForeignStepReason::CompletionRow,
        ForeignStepReason::FrameProgram,
        ForeignStepReason::FrameRow,
        ForeignStepReason::ProgramTick,
        ForeignStepReason::ProgramHost,
        ForeignStepReason::RowKernel,
        ForeignStepReason::Nested,
        ForeignStepReason::HeldLane,
    ];

    pub(crate) fn table(self) -> &'static str {
        match self {
            ForeignStepReason::Child => "lockPathForeignChild",
            ForeignStepReason::CompletionRow => "lockPathForeignCompletionRow",
            ForeignStepReason::FrameProgram => "lockPathForeignFrameProgram",
            ForeignStepReason::FrameRow => "lockPathForeignFrameRow",
            ForeignStepReason::ProgramTick => "lockPathForeignProgramTick",
            ForeignStepReason::ProgramHost => "lockPathForeignProgramHost",
            ForeignStepReason::RowKernel => "lockPathForeignRowKernel",
            ForeignStepReason::Nested => "lockPathForeignNested",
            ForeignStepReason::HeldLane => "lockPathForeignHeldLane",
        }
    }
}

/// A program's lock path counts, one running total per [`LockPath`] and one per [`ForeignStepReason`].
#[derive(Default)]
pub(crate) struct LockPathCounts([std::sync::atomic::AtomicU64; 4], [std::sync::atomic::AtomicU64; 9]);

impl LockPathCounts {
    pub(crate) fn note(&self, site: LockPath) {
        self.0[site as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn count(&self, site: LockPath) -> u64 {
        self.0[site as usize].load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A foreign step, counted in the total and under its reason.
    pub(crate) fn note_foreign(&self, reason: ForeignStepReason) {
        self.note(LockPath::ForeignStep);
        self.1[reason as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn foreign_count(&self, reason: ForeignStepReason) -> u64 {
        self.1[reason as usize].load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// What one lane's turns cost: entries, the ones that waited, and nanoseconds waited, held, and held while parked on
/// an ask (all zero where the host has no monotonic clock).
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct TurnStats {
    pub(crate) entries: u64,
    pub(crate) waits: u64,
    pub(crate) waited_ns: u64,
    pub(crate) held_ns: u64,
    pub(crate) parked_ns: u64,
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) fn clock_ns() -> u64 {
    orbital_core_base::time_util::monotonic_ns()
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
pub(crate) fn clock_ns() -> u64 {
    0
}

#[derive(Default)]
pub(crate) struct DispatchLane {
    state: Mutex<LaneState>,
    /// Told, outside the lane's lock, each time the lane is left free with nobody waiting.
    freed: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Set on an owner kernel's lane: where its entries and waits on the lock path are counted.
    counts: std::sync::OnceLock<Arc<LockPathCounts>>,
}

impl DispatchLane {
    /// Count this owner kernel's lane's host entries and scheduler waits in `counts`.
    pub(crate) fn count_lock_path(&self, counts: Arc<LockPathCounts>) {
        let _ = self.counts.set(counts);
    }

    fn note(&self, site: LockPath) {
        if let Some(counts) = self.counts.get() {
            counts.note(site);
        }
    }

    /// Hold the lane, when it is free now, for the mailbox message this thread is about to run, so another mailbox's
    /// message does not take it first; never waits. Ends at this thread's next entry or at [`Self::unreserve`].
    pub(crate) fn try_reserve(&self) -> bool {
        let mut s = self.state.lock();
        if s.held || !s.waiting.is_empty() || s.serving != s.next || s.reserved.is_some() {
            return false;
        }
        s.reserved = Some(orbital_core_base::sync::current_thread());
        true
    }

    /// The message this thread reserved the lane for has ended: a reservation it never took is given up, and the
    /// mailboxes it postponed are told the lane is free.
    pub(crate) fn unreserve(&self) {
        let mut s = self.state.lock();
        if s.reserved != Some(orbital_core_base::sync::current_thread()) {
            return;
        }
        s.reserved = None;
        let free = !s.held && s.waiting.is_empty();
        drop(s);
        if free {
            self.tell_freed();
        }
    }

    fn take_reservation(s: &mut LaneState) {
        if s.reserved == Some(orbital_core_base::sync::current_thread()) {
            s.reserved = None;
        }
    }

    /// Run `freed` each time the lane is left free with nobody waiting (an owner's mailbox holding work that waits for it).
    pub(crate) fn on_free(&self, freed: Box<dyn Fn() + Send + Sync>) {
        let _ = self.freed.set(freed);
    }

    fn tell_freed(&self) {
        if let Some(freed) = self.freed.get() {
            freed();
        }
    }

    /// Whether a dispatch is running on the lane now (held and not parked on an ask), or one waits for its turn.
    pub(crate) fn running(&self) -> bool {
        let s = self.state.lock();
        (s.held && s.parked.is_none()) || !s.waiting.is_empty()
    }

    /// Whether the calling thread holds the lane: `Some(true)` when it runs the outermost turn, `Some(false)` when it holds
    /// a re-entered turn or answers the parked holder's ask in place, `None` when it holds none.
    pub(crate) fn holder_here(&self) -> Option<bool> {
        let s = self.state.lock();
        let here = Some(orbital_core_base::sync::current_thread());
        if !s.held {
            return None;
        }
        if s.running_on == here {
            return Some(s.depth == 1);
        }
        (s.parked.is_some() && s.answering_on == here).then_some(false)
    }

    /// How many entries wait for their turn now.
    pub(crate) fn waiting(&self) -> usize {
        self.state.lock().waiting.len()
    }

    /// What this lane's turns have cost so far.
    pub(crate) fn turn_stats(&self) -> TurnStats {
        self.state.lock().stats
    }

    /// Whether no dispatch holds the lane, running or parked, none waits for it and no mailbox message is picked to take it.
    pub(crate) fn free(&self) -> bool {
        let s = self.state.lock();
        !s.held && s.waiting.is_empty() && s.reserved.is_none()
    }

    /// Take the lane only when it is free now; never waits.
    pub(crate) fn try_enter(self: &Arc<Self>) -> Option<LaneGuard> {
        let mut s = self.state.lock();
        if s.held || !s.waiting.is_empty() || s.serving != s.next {
            return None;
        }
        Self::take_reservation(&mut s);
        if !super::scheduler::on_scheduler_thread() {
            self.note(LockPath::HostEntry);
        }
        let ticket = s.next;
        s.next += 1;
        s.stats.entries += 1;
        s.held_at = clock_ns();
        s.held = true;
        s.running_on = Some(orbital_core_base::sync::current_thread());
        s.depth = 1;
        Some(LaneGuard {
            lane: Some(self.clone()),
            turn: LaneTurn(ticket),
            outer: true,
        })
    }

    /// Take the lane in arrival order, or re-enter it as the holder `turn` names.
    pub(crate) fn enter(
        self: &Arc<Self>,
        turn: Option<LaneTurn>,
    ) -> Result<LaneGuard, KernelError> {
        let mut s = self.state.lock();
        if s.held {
            let holder = LaneTurn(s.serving);
            let here = Some(orbital_core_base::sync::current_thread());
            if turn.is_none() && s.parked.is_some() && s.answering_on == here {
                s.depth += 1;
                return Ok(LaneGuard {
                    lane: Some(self.clone()),
                    turn: holder,
                    outer: false,
                });
            }
            let in_place = turn.is_none() && s.running_on == here;
            if turn == Some(holder) || in_place {
                if let Some(event) = &s.parked {
                    return Err(KernelError::LaneHeldByParkedDispatch {
                        ticket: holder.0,
                        event: event.clone(),
                    });
                }
                s.depth += 1;
                return Ok(LaneGuard {
                    lane: Some(self.clone()),
                    turn: holder,
                    outer: false,
                });
            }
        }
        let ticket = s.next;
        s.next += 1;
        if s.held || s.serving != ticket {
            let since = clock_ns();
            let turn = Arc::new(Condvar::default());
            if super::scheduler::on_scheduler_thread() {
                self.note(LockPath::LaneWait);
            }
            s.waiting.insert(ticket, turn.clone());
            let _blocked = super::scheduler::Blocking::enter(super::scheduler::BlockKind::Lane);
            while s.held || s.serving != ticket {
                turn.wait(&mut s);
                #[cfg(test)]
                {
                    s.wakes += 1;
                }
            }
            s.waiting.remove(&ticket);
            s.stats.waits += 1;
            s.stats.waited_ns += clock_ns().saturating_sub(since);
        }
        Self::take_reservation(&mut s);
        if !super::scheduler::on_scheduler_thread() {
            self.note(LockPath::HostEntry);
        }
        s.stats.entries += 1;
        s.held_at = clock_ns();
        s.held = true;
        s.running_on = Some(orbital_core_base::sync::current_thread());
        s.depth = 1;
        Ok(LaneGuard {
            lane: Some(self.clone()),
            turn: LaneTurn(ticket),
            outer: true,
        })
    }

    fn release(&self, s: &mut LaneState) {
        let now = clock_ns();
        s.stats.held_ns += now.saturating_sub(s.held_at);
        if s.parked.is_some() {
            s.stats.parked_ns += now.saturating_sub(s.parked_at);
        }
        s.held = false;
        s.running_on = None;
        s.depth = 0;
        s.parked = None;
        s.answering_on = None;
        s.serving += 1;
        if let Some(next) = s.waiting.get(&s.serving) {
            next.notify_one();
        }
    }
}

/// A hold on the lane under one turn; dropping the outermost one releases it.
pub(crate) struct LaneGuard {
    lane: Option<Arc<DispatchLane>>,
    turn: LaneTurn,
    outer: bool,
}

impl LaneGuard {
    pub(crate) fn turn(&self) -> LaneTurn {
        self.turn
    }

    pub(crate) fn is_outermost(&self) -> bool {
        self.outer
    }

    /// The dispatch parked on an ask: keep the lane for it, detached from any thread. A re-entered guard has
    /// nothing of its own to keep (its holder still runs), so it only steps out. `event` names the parked dispatch.
    pub(crate) fn park(mut self, event: String) -> Option<LaneHold> {
        let lane = self.lane.take()?;
        let mut s = lane.state.lock();
        if self.outer && s.depth == 1 {
            s.parked = Some(event);
            s.parked_at = clock_ns();
            s.running_on = None;
            s.depth = 0;
            drop(s);
            Some(LaneHold {
                lane: Some(lane),
                turn: self.turn,
            })
        } else {
            s.depth -= 1;
            None
        }
    }
}

impl Drop for LaneGuard {
    fn drop(&mut self) {
        let Some(lane) = self.lane.take() else { return };
        let mut s = lane.state.lock();
        s.depth -= 1;
        if s.depth == 0 && s.parked.is_none() {
            lane.release(&mut s);
            let free = s.waiting.is_empty();
            drop(s);
            if free {
                lane.tell_freed();
            }
        }
    }
}

/// The lane held by a parked dispatch; resuming binds it to the resuming call, dropping it (an abandoned
/// continuation) releases it.
pub struct LaneHold {
    lane: Option<Arc<DispatchLane>>,
    turn: LaneTurn,
}

impl LaneHold {
    pub(crate) fn turn(&self) -> LaneTurn {
        self.turn
    }

    /// The parked dispatch's ask is being answered on this thread until the scope drops.
    pub(crate) fn answering(&self) -> Option<AnsweringScope> {
        let lane = self.lane.clone()?;
        let here = orbital_core_base::sync::current_thread();
        lane.state.lock().answering_on = Some(here);
        Some(AnsweringScope { lane, thread: here })
    }

    pub(crate) fn resume(mut self) -> LaneGuard {
        let lane = self.lane.take().expect("a parked lane hold");
        let mut s = lane.state.lock();
        s.running_on = Some(orbital_core_base::sync::current_thread());
        s.depth = 1;
        if s.parked.is_some() {
            s.stats.parked_ns += clock_ns().saturating_sub(s.parked_at);
        }
        s.parked = None;
        s.answering_on = None;
        drop(s);
        LaneGuard {
            lane: Some(lane),
            turn: self.turn,
            outer: true,
        }
    }
}

/// The span in which one thread answers a parked dispatch's ask in place.
pub(crate) struct AnsweringScope {
    lane: Arc<DispatchLane>,
    thread: ThreadId,
}

impl Drop for AnsweringScope {
    fn drop(&mut self) {
        let mut s = self.lane.state.lock();
        if s.answering_on == Some(self.thread) {
            s.answering_on = None;
        }
    }
}

impl Drop for LaneHold {
    fn drop(&mut self) {
        let Some(lane) = self.lane.take() else { return };
        let mut s = lane.state.lock();
        lane.release(&mut s);
        let free = s.waiting.is_empty();
        drop(s);
        if free {
            lane.tell_freed();
        }
    }
}

/// The keys of keyed calls whose asking dispatch is parked without the lane, each with the number of open parks.
/// A completion for such a key waits here until the asking dispatch has ended (EXEC-CONC-1), as a completion for a
/// key a host deferred waits on the dispatch that deferred it.
#[derive(Default)]
pub(crate) struct KeyedParks {
    open: Mutex<std::collections::HashMap<String, usize>>,
    changed: Condvar,
    /// Told when a parked dispatch's keys settle: completions postponed on them may run.
    settled: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl KeyedParks {
    pub(crate) fn on_settled(&self, settled: Box<dyn Fn() + Send + Sync>) {
        let _ = self.settled.set(settled);
    }

    /// Whether a parked dispatch is waiting on `key`.
    pub(crate) fn is_open(&self, key: &str) -> bool {
        self.open.lock().contains_key(key)
    }

    pub(crate) fn hold(self: &Arc<Self>, keys: Vec<String>) -> KeyedHold {
        let mut open = self.open.lock();
        for key in &keys {
            *open.entry(key.clone()).or_insert(0) += 1;
        }
        KeyedHold { parks: self.clone(), keys }
    }

    pub(crate) fn open_count(&self) -> usize {
        self.open.lock().len()
    }

    /// Block until no parked dispatch is waiting on `key`.
    pub(crate) fn wait_settled(&self, key: &str) {
        let mut open = self.open.lock();
        let mut blocked = None;
        while open.contains_key(key) {
            blocked.get_or_insert_with(|| super::scheduler::Blocking::enter(super::scheduler::BlockKind::AskingDispatch));
            self.changed.wait(&mut open);
        }
    }
}

/// The keyed calls one parked dispatch is waiting on; dropping it (the dispatch ended, was re-parked or abandoned)
/// lets their completions run.
pub struct KeyedHold {
    parks: Arc<KeyedParks>,
    keys: Vec<String>,
}

impl Drop for KeyedHold {
    fn drop(&mut self) {
        {
            let mut open = self.parks.open.lock();
            for key in &self.keys {
                if let Some(count) = open.get_mut(key) {
                    *count -= 1;
                    if *count == 0 {
                        open.remove(key);
                    }
                }
            }
            self.parks.changed.notify_all();
        }
        if let (false, Some(settled)) = (self.keys.is_empty(), self.parks.settled.get()) {
            settled();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lane_counts_its_turns_the_ones_that_waited_and_the_time_held_waited_and_parked() {
        let lane = Arc::new(DispatchLane::default());
        let holder = lane.enter(None).unwrap();
        let waiter = {
            let lane = lane.clone();
            std::thread::spawn(move || drop(lane.enter(None).unwrap()))
        };
        while lane.state.lock().waiting.is_empty() {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        let hold = holder.park("ASK".into()).expect("the outermost guard parks");
        std::thread::sleep(std::time::Duration::from_millis(10));
        drop(hold.resume());
        waiter.join().unwrap();
        let t = lane.turn_stats();
        assert_eq!((t.entries, t.waits), (2, 1), "{t:?}");
        assert!(t.waited_ns >= 25_000_000, "the second entry waited through the hold: {t:?}");
        assert!(t.held_ns >= 30_000_000, "held time covers the first turn, its wait and its park: {t:?}");
        assert!((10_000_000..t.held_ns).contains(&t.parked_ns), "parked time is the park alone: {t:?}");
    }

    #[test]
    fn control_an_uncontended_lane_counts_entries_and_no_waits() {
        let lane = Arc::new(DispatchLane::default());
        for _ in 0..3 {
            drop(lane.enter(None).unwrap());
        }
        let t = lane.turn_stats();
        assert_eq!((t.entries, t.waits, t.waited_ns, t.parked_ns), (3, 0, 0, 0), "{t:?}");
    }

    /// `n` entries queue behind a held lane, each taking the next ticket in order; returns the order they ran in and
    /// the wake-ups the lane caused.
    fn queue_behind_a_holder(n: usize) -> (Vec<usize>, usize) {
        let lane = Arc::new(DispatchLane::default());
        let holder = lane.enter(None).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut threads = Vec::new();
        for i in 0..n {
            let (entry_lane, order) = (lane.clone(), order.clone());
            threads.push(std::thread::spawn(move || {
                let entered = entry_lane.enter(None).unwrap();
                order.lock().push(i);
                drop(entered);
            }));
            while lane.state.lock().next < (i + 2) as u64 {
                std::thread::yield_now();
            }
        }
        drop(holder);
        threads.into_iter().for_each(|t| t.join().unwrap());
        let wakes = lane.state.lock().wakes;
        let order = order.lock().clone();
        (order, wakes)
    }

    #[test]
    fn queued_entries_take_the_lane_in_arrival_order() {
        let (order, _) = queue_behind_a_holder(12);
        assert_eq!(order, (0..12).collect::<Vec<_>>());
    }

    #[test]
    fn a_release_wakes_only_the_entry_whose_turn_it_is() {
        let (_, wakes) = queue_behind_a_holder(24);
        assert!(wakes <= 24 * 2, "{wakes} wake-ups for 24 queued entries: every release woke every waiter");
    }

    #[test]
    fn control_an_entry_that_arrives_after_the_release_runs_without_waiting() {
        let lane = Arc::new(DispatchLane::default());
        drop(lane.enter(None).unwrap());
        let late = lane.enter(None).unwrap();
        assert!(late.is_outermost());
        assert_eq!(lane.state.lock().wakes, 0);
    }
}
