//! A controlled schedule (P-058 Phase 0): a kernel that follows one stops at each named point of its run until the
//! schedule lets it pass, so a test decides the order in which several kernels' units interleave and asserts on that
//! order, never on elapsed time. The kernels, their lanes and their tables are the real ones.
//!
//! The recorder (`record`, `recorded`, `note`, `passed`, the kernel's `follow_schedule`) compiles on every target; the
//! gate that parks a kernel at its points on a `Condvar` and the one-slot picking scheduler are native only, since a
//! single-threaded wasm32 host has no thread to park and no run queue to pick from.

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use super::scheduler::{Ready, Runnable, Schedulers, TurnEnd};
use super::RuntimeKernel;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use std::time::Duration;

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
const STUCK: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Points {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    parked: Vec<String>,
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    allowed: Vec<String>,
    /// Labels whose kernels never stop: every point `<label>:…` passes; `program` also lets the host entries' messages to the program mailbox (`pick:program`) pass.
    passing: Vec<String>,
    free: bool,
    passed: Vec<PassedPoint>,
    recorded: Vec<RecordedEntry>,
    /// The mailboxes of the kernels following this schedule run on its one-slot scheduler, each turn picked at `pick:<label>`.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    picking: bool,
    /// The runnables offered at a pick point not yet allowed: held here, on no queue and no thread, until it is.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    held: Vec<(String, Ready)>,
    /// The processes a followed recording runs next, in order: while any remain, a pick passes only the runnable of the first.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    expected: std::collections::VecDeque<String>,
    /// The mailboxes holding a recorded message the recording does not run yet, as `(pool, process, wake)`: each woken when it moves.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    refused: Vec<Refused>,
}

/// One mailbox held back: `(pool, process, wake)`.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
type Refused = (u64, String, Box<dyn FnOnce() + Send>);

pub use super::process::{DispatchTarget, RecordedEntry, RecordedMessage, RecordedWhat};

/// One point a kernel passed: the mailbox it was passed on (`pick` for a pick point) and what was passed there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassedPoint {
    pub mailbox: String,
    pub step: PointStep,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PointStep {
    /// A mailbox message an owner started, and what it names (`<trait>:<event>`, a completion's `<kind>:<key>`, ...).
    Message { kind: &'static str, what: Option<String>, process: String },
    Named(String),
}

impl PassedPoint {
    fn named(mailbox: impl Into<String>, name: impl Into<String>) -> Self {
        PassedPoint { mailbox: mailbox.into(), step: PointStep::Named(name.into()) }
    }
}

/// The text a test allows, awaits and reads a point by.
impl std::fmt::Display for PassedPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.mailbox, self.step)
    }
}

impl std::fmt::Display for PointStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PointStep::Message { kind, what: Some(what), .. } => write!(f, "message:{kind}:{what}"),
            PointStep::Message { kind, what: None, .. } => write!(f, "message:{kind}"),
            PointStep::Named(name) => f.write_str(name),
        }
    }
}

impl RecordedEntry {
    /// What the start of this message passes on its process.
    pub(crate) fn step(&self) -> PointStep {
        let frame = self.process.strip_prefix("store-call:");
        let message = |what: Option<String>| PointStep::Message { kind: self.message().as_str(), what, process: self.process.clone() };
        match (&self.what, frame) {
            (RecordedWhat::Completion { key, kind }, Some(frame)) => PointStep::Named(format!("store-call:{frame}:completion:{}:{key}", kind.unwrap_or_default())),
            (RecordedWhat::Completion { key, kind }, None) => message(Some(format!("{}:{key}", kind.unwrap_or_default()))),
            (RecordedWhat::Continue { key }, Some(frame)) => PointStep::Named(format!("store-call:{frame}:continue:{key}")),
            (RecordedWhat::Pass { key }, _) => PointStep::Named(format!("store-call:{key}:pass")),
            (RecordedWhat::Dispatch(_), _) => message(None),
            (RecordedWhat::Tick { trait_name, tick } | RecordedWhat::DueTick { trait_name, tick }, _) => message(Some(format!("{trait_name}:{tick}"))),
            (RecordedWhat::Deliver { trait_name, event } | RecordedWhat::Call { trait_name, event }, _) => message(Some(format!("{trait_name}:{event}"))),
            (RecordedWhat::Continue { key }, None) | (RecordedWhat::EndSession { key } | RecordedWhat::Drop { key }, _) => message(Some(key.clone())),
            (RecordedWhat::HostRun, _) => message(Some(String::new())),
        }
    }
}

/// The points kernels wait at and the ones a test has let pass.
#[derive(Default)]
pub struct Schedule {
    points: Mutex<Points>,
    moved: Condvar,
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    one_slot: std::sync::OnceLock<Arc<Schedulers>>,
}

/// A mailbox as a picking schedule's picker sees it: each turn is offered at `pick:<label>`; one the schedule does not
/// let pass yet is held by the schedule, its thread free to run another, and queued again once it is allowed.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct Picked {
    schedule: Arc<Schedule>,
    ready: Ready,
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl Runnable for Picked {
    fn turn(&self) -> TurnEnd {
        let held = Arc::new(Picked { schedule: Arc::clone(&self.schedule), ready: Arc::clone(&self.ready) });
        if self.schedule.offer(self.ready.label(), held) {
            self.ready.turn()
        } else {
            TurnEnd::Empty
        }
    }

    fn label(&self) -> String {
        self.ready.label()
    }

    fn abandoned(&self) {
        self.ready.abandoned();
    }

    fn rank(&self) -> u8 {
        self.ready.rank()
    }

    fn process(&self) -> String {
        self.ready.process()
    }

    fn pool(&self) -> u64 {
        self.ready.pool()
    }
}

impl Schedule {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Stop here until `point` is allowed or the schedule runs free.
    fn at(&self, mailbox: String, name: &str) {
        let passed = PassedPoint::named(mailbox, name);
        let point = passed.to_string();
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        let passes = |label: &String| point.strip_prefix(label.as_str()).is_some_and(|rest| rest.starts_with(':')) || (label == "program" && point == "pick:program");
        if points.free || points.passing.iter().any(passes) {
            points.passed.push(passed);
            return;
        }
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        {
            points.passed.push(passed);
        }
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.park(points, point, passed);
    }

    /// Park `point` until it is allowed or the schedule runs free.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn park(&self, mut points: std::sync::MutexGuard<'_, Points>, point: String, passed: PassedPoint) {
        points.parked.push(point.clone());
        self.moved.notify_all();
        loop {
            let allowed = points.allowed.iter().position(|p| *p == point);
            if points.free || allowed.is_some() {
                if let Some(at) = allowed {
                    points.allowed.remove(at);
                }
                if let Some(at) = points.parked.iter().position(|p| *p == point) {
                    points.parked.remove(at);
                }
                points.passed.push(passed);
                self.moved.notify_all();
                return;
            }
            let (next, timed_out) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
            assert!(!timed_out.timed_out(), "the schedule never let `{point}` pass");
        }
    }

    /// Record `point` as passed without stopping: a mailbox message an owner started.
    fn note(&self, point: PassedPoint) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).passed.push(point);
        self.moved.notify_all();
    }

    /// Block until a kernel is stopped at `point`.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn await_at(&self, point: &str) {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        while !points.parked.iter().any(|p| p == point) {
            let (next, timed_out) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
            assert!(!timed_out.timed_out(), "no kernel reached `{point}`");
        }
    }

    /// Block until at least `count` kernels are stopped at once, and answer the points they are stopped at.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn await_parked(&self, count: usize) -> Vec<String> {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        while points.parked.len() < count {
            let (next, timed_out) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
            assert!(!timed_out.timed_out(), "{count} kernels never stopped at once: {:?}", points.parked);
        }
        points.parked.clone()
    }

    /// Block until kernels are stopped at `count` different points at once, and answer every point they are stopped at.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn await_parked_apart(&self, count: usize) -> Vec<String> {
        let apart = |parked: &[String]| parked.iter().collect::<std::collections::BTreeSet<_>>().len();
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        while apart(&points.parked) < count {
            let (next, timed_out) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
            assert!(!timed_out.timed_out(), "{count} kernels never stopped at different points at once: {:?}", points.parked);
        }
        points.parked.clone()
    }

    /// Let the kernel stopped at `point`, or the next one to reach it, pass once.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn allow(&self, point: &str) {
        let released = {
            let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
            points.allowed.push(point.to_string());
            let at = points.held.iter().position(|(held, _)| held == point);
            at.map(|at| points.held.remove(at))
        };
        self.moved.notify_all();
        self.requeue(released);
    }

    /// Let the points of `entries`, a recorded schedule as `sched/recorded` answers it, pass in their recorded order for the
    /// kernel labelled `label`; answers the points it allowed. A completion's kind is not recorded as data, so its point
    /// is spelled without it.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn allow_recorded(&self, label: &str, entries: &[RecordedEntry]) -> Vec<String> {
        let released = {
            let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
            points.expected.extend(entries.iter().map(|entry| entry.process.clone()));
            // A followed recording is gated in the mailboxes: nothing waits at a pick point meanwhile.
            std::mem::take(&mut points.held)
        };
        self.requeue(released);
        entries
            .iter()
            .map(|entry| {
                let point = format!("{label}:{}", entry.point());
                self.allow(&point);
                point
            })
            .collect()
    }

    /// Offer `held` at the pick `point`: `true` when it passes now; else the schedule holds it until `point` is allowed.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn offer(&self, label: String, held: Ready) -> bool {
        let passed = PassedPoint::named("pick", label);
        let point = passed.to_string();
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        let passes = |label: &String| point.strip_prefix(label.as_str()).is_some_and(|rest| rest.starts_with(':')) || (label == "program" && point == "pick:program");
        let allowed = points.allowed.iter().position(|p| *p == point);
        if !points.expected.is_empty() || points.free || points.passing.iter().any(passes) || allowed.is_some() {
            if let Some(at) = allowed {
                points.allowed.remove(at);
            }
            if let Some(at) = points.parked.iter().position(|p| *p == point) {
                points.parked.remove(at);
            }
            points.passed.push(passed);
            self.moved.notify_all();
            return true;
        }
        points.parked.push(point.clone());
        points.held.push((point, held));
        self.moved.notify_all();
        false
    }

    /// The process the followed recording runs next, when any remain.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn expected_front(&self) -> Option<String> {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).expected.front().cloned()
    }

    /// Whether the followed recording lets `process` run a recorded message now; a refusal keeps `wake` until it moves.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn admits(&self, pool: u64, process: &str, wake: impl FnOnce() + Send + 'static) -> bool {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        if points.expected.front().is_none_or(|next| next == process) {
            return true;
        }
        if !points.refused.iter().any(|(of, name, _)| *of == pool && name == process) {
            points.refused.push((pool, process.to_string(), Box::new(wake)));
        }
        false
    }

    /// Forget `process`'s refusal: its mailbox is being looked at again.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn unpark(&self, pool: u64, process: &str) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).refused.retain(|(of, name, _)| *of != pool || name != process);
    }

    /// The processes of `pool` whose recorded messages wait for the recording to move.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn refused(&self, pool: u64) -> Vec<String> {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).refused.iter().filter(|(of, ..)| *of == pool).map(|(_, name, _)| name.clone()).collect()
    }

    /// Queue the held runnables `released` again on the schedule's scheduler.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn requeue(&self, released: impl IntoIterator<Item = (String, Ready)>) {
        for (_, ready) in released {
            if let Err(ready) = self.scheduler().enqueue(ready, 0) {
                ready.abandoned();
            }
        }
    }

    /// Never stop the kernel labelled `label`: its points pass and are recorded.
    pub fn let_pass(&self, label: &str) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).passing.push(label.to_string());
    }

    /// Stop holding anyone: every point passes from now on.
    pub fn run_free(&self) {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        points.free = true;
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let released = std::mem::take(&mut points.held);
        drop(points);
        self.moved.notify_all();
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        self.requeue(released);
    }

    /// The points passed so far, in the order they were passed.
    pub fn passed_points(&self) -> Vec<PassedPoint> {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).passed.clone()
    }

    /// [`Self::passed_points`] as text.
    pub fn passed(&self) -> Vec<String> {
        self.passed_points().iter().map(ToString::to_string).collect()
    }

    /// The messages processes started and ended so far, in the order their turns ended.
    pub fn recorded(&self) -> Vec<RecordedEntry> {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).recorded.clone()
    }

    /// From now on the mailboxes of the kernels following this schedule run on the schedule's one-slot scheduler, the
    /// real scheduler with this schedule as its picker (EXEC-CONC-2, EXEC-CONC-9): every turn waits at `pick:<label>`
    /// (`program`, `scheduler-<n>`, `frame:<key>`) until it is allowed; a free schedule, or `let_pass("pick")`, lets the
    /// scheduler's own pick rule choose (a call before other mail, then the one ready longest).
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn pick_runnables(&self) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).picking = true;
    }

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn picks(&self) -> bool {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).picking
    }

    /// The one-slot scheduler a picking schedule's mailboxes run on, started with the first.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn scheduler(&self) -> &Arc<Schedulers> {
        self.one_slot.get_or_init(|| Schedulers::start("orb-sched-pick", 1))
    }

    /// `ready` as this schedule's picker hands it to its scheduler: each of its turns stops at its pick point.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn picker(self: &Arc<Self>, ready: Ready) -> Ready {
        Arc::new(Picked { schedule: Arc::clone(self), ready })
    }
}

impl RuntimeKernel {
    /// Stop at this kernel's points under `schedule`, each named `<label>:<point>`. The scheduler kernels a served
    /// program runs its owners on follow it too, as `scheduler-<n>`.
    pub fn follow_schedule(&self, schedule: Arc<Schedule>, label: &str) {
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        {
            // A guest's queue is its opener's: following it would drive the opener's processes.
            let own = self.here_runner.get().and_then(|runner| runner.shared_queue()).filter(|_| self.owners.guest_name.read().is_none());
            if let Some(queue) = own {
                queue.follow(self.owners.id(), schedule.clone());
            }
        }
        *self.schedule.write() = Some((schedule, label.to_string()));
        self.owners.note_followed();
        self.store_calls.follow(self.schedule_tap_at(None));
    }

    /// The schedule this kernel follows and the label it goes by in it: the one lookup of it. A kernel that follows none
    /// reads that from its pool's flag, so a message that passes a schedule point or is queued takes no lock for it.
    fn followed(&self) -> Option<(Arc<Schedule>, String)> {
        if !self.owners.follows() {
            return None;
        }
        self.schedule.read().clone()
    }

    /// The schedule this kernel follows.
    pub(super) fn followed_schedule(&self) -> Option<Arc<Schedule>> {
        self.followed().map(|(schedule, _)| schedule)
    }

    /// What the schedule this kernel follows recorded; empty when it follows none. Every host reads it the same way.
    pub fn recorded_schedule(&self) -> Vec<RecordedEntry> {
        self.followed_schedule().map_or_else(Vec::new, |schedule| schedule.recorded())
    }

    /// The label a step goes by in the schedule: the kernel's own for the program, `scheduler-<n>` for the
    /// place of the process it acts as (P-058 W16: one kernel, the place names the scheduler).
    fn schedule_label(&self, own: &str, place: Option<usize>) -> String {
        place.map_or_else(|| own.to_string(), |index| format!("scheduler-{index}"))
    }

    pub(crate) fn schedule_point_at(&self, place: Option<usize>, point: &str) {
        if let Some((schedule, label)) = self.followed() {
            schedule.at(self.schedule_label(&label, place), point);
        }
    }

    /// [`Self::schedule_note`] for the place `place`, whichever this thread acts at.
    pub(crate) fn schedule_note_as(&self, place: Option<usize>, point: &str) {
        if let Some((schedule, label)) = self.followed() {
            schedule.note(PassedPoint::named(self.schedule_label(&label, place), point));
        }
    }

    /// Record the start of the mailbox message `entry` at the place `place`.
    pub(crate) fn schedule_message_as(&self, place: Option<usize>, entry: &RecordedEntry) {
        if let Some((schedule, label)) = self.followed() {
            schedule.note(PassedPoint { mailbox: self.schedule_label(&label, place), step: entry.step() });
        }
    }


    /// The means to record points in the schedule this kernel follows, for a call slot that lands on another thread;
    /// `None` when it follows none.
    pub(crate) fn schedule_tap_at(&self, place: Option<usize>) -> Option<ScheduleTap> {
        self.followed().map(|(schedule, label)| ScheduleTap { label: self.schedule_label(&label, place), schedule })
    }
}

impl crate::kernel::Turn<'_> {
    pub(crate) fn schedule_point(&self, point: &str) {
        self.kernel().schedule_point_at(self.owner_index(), point);
    }

    /// Record `<label>:<point>` in the schedule this kernel follows, without stopping there.
    pub(crate) fn schedule_note(&self, point: &str) {
        if let Some(tap) = self.schedule_tap() {
            tap.note(point);
        }
    }

    pub(crate) fn schedule_tap(&self) -> Option<ScheduleTap> {
        self.kernel().schedule_tap_at(self.owner_index())
    }
}

/// A followed schedule and the label its kernel goes by there.
#[derive(Clone)]
pub(crate) struct ScheduleTap {
    schedule: Arc<Schedule>,
    label: String,
}

impl ScheduleTap {
    pub(crate) fn note(&self, point: &str) {
        self.schedule.note(PassedPoint::named(self.label.clone(), point));
    }

    /// Record `entry`; when its kernel `follows` the recording and it is the one expected, the next is, and whoever was
    /// refused looks again.
    pub(crate) fn record(&self, entry: RecordedEntry, follows: bool) {
        let mut points = self.schedule.points.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let woken = if follows && points.expected.front() == Some(&entry.process) {
            points.expected.pop_front();
            std::mem::take(&mut points.refused)
        } else {
            Vec::new()
        };
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let _ = follows;
        points.recorded.push(entry);
        drop(points);
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        for (.., wake) in woken {
            wake();
        }
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn program() -> Arc<RuntimeKernel> {
        let schema = from_json_value(&json!({ "name": "owners", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [{ "name": "Line", "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }], "transitions": [
                    { "from": "idle", "to": "done", "event": "WORK", "effects": [["set", "@entity.n", 1]] }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }] }] }))
        .unwrap();
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default());
        kernel.register_schema(schema).unwrap();
        kernel
    }

    /// A mailbox of one message with a rank of its own, for the pick rule.
    struct Ranked {
        name: &'static str,
        rank: u8,
        work: Box<dyn Fn(&str) + Send + Sync>,
    }

    impl super::super::scheduler::Runnable for Ranked {
        fn turn(&self) -> TurnEnd {
            (self.work)(self.name);
            TurnEnd::Empty
        }

        fn label(&self) -> String {
            self.name.to_string()
        }

        fn abandoned(&self) {}

        fn rank(&self) -> u8 {
            self.rank
        }
    }

    /// A free picking schedule runs `held` first and holds its thread until `late` are all ready; answers the order they
    /// ran in after it.
    fn order_a_free_schedule_runs(late: [(&'static str, u8); 3]) -> Vec<String> {
        let schedule = Schedule::new();
        schedule.pick_runnables();
        schedule.run_free();
        let order: Arc<Mutex<Vec<String>>> = Arc::default();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let first: Ready = {
            let (order, started, held) = (order.clone(), started.clone(), Mutex::new(held));
            Arc::new(Ranked {
                name: "held",
                rank: 1,
                work: Box::new(move |name| {
                    order.lock().unwrap().push(name.to_string());
                    started.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = held.lock().unwrap().recv();
                }),
            })
        };
        assert!(schedule.scheduler().enqueue(schedule.picker(first), 0).is_ok());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "the held mailbox never ran");
            std::thread::sleep(Duration::from_millis(1));
        }
        for (name, rank) in late {
            let order = order.clone();
            let late: Ready = Arc::new(Ranked { name, rank, work: Box::new(move |name| order.lock().unwrap().push(name.to_string())) });
            assert!(schedule.scheduler().enqueue(schedule.picker(late), 0).is_ok());
        }
        release.send(()).unwrap();
        while order.lock().unwrap().len() < 4 {
            assert!(std::time::Instant::now() < deadline, "the ready mailboxes never all ran");
            std::thread::sleep(Duration::from_millis(1));
        }
        let ran = order.lock().unwrap().clone();
        ran
    }

    #[test]
    fn a_free_picking_schedule_runs_a_call_before_other_ready_mailboxes() {
        assert_eq!(order_a_free_schedule_runs([("first", 1), ("second", 1), ("call", 0)]), ["held", "call", "first", "second"]);
    }

    #[test]
    fn control_a_free_picking_schedule_runs_equal_ranks_in_arrival_order() {
        assert_eq!(order_a_free_schedule_runs([("first", 1), ("second", 1), ("third", 1)]), ["held", "first", "second", "third"]);
    }

    fn work(kernel: Arc<RuntimeKernel>, row: &'static str) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            kernel.program_turn().dispatch("Line", Some(row), "WORK", from_json_value(&json!({})).unwrap()).unwrap();
        })
    }

    #[test]
    fn a_passed_message_keeps_its_mailbox_kind_and_what_apart_whatever_the_label_holds() {
        let kernel = program();
        let schedule = Schedule::new();
        schedule.run_free();
        kernel.follow_schedule(schedule.clone(), "a:message:b");
        work(kernel, "row").join().unwrap();
        assert_eq!(schedule.passed_points()[0], PassedPoint { mailbox: "a:message:b".to_string(), step: PointStep::Message { kind: "dispatch", what: None, process: "program".to_string() } });
    }

    #[test]
    fn a_completions_key_stays_whole_in_what_the_message_names() {
        let entry = RecordedEntry::of("program".to_string(), RecordedWhat::Completion { key: "a:b".to_string(), kind: Some("complete") });
        assert_eq!(entry.step(), PointStep::Message { kind: "completion", what: Some("complete:a:b".to_string()), process: "program".to_string() });
        assert_eq!(PassedPoint { mailbox: "program".to_string(), step: entry.step() }.to_string(), "program:message:completion:complete:a:b");
    }

    #[test]
    fn control_a_frames_completion_is_a_named_point_not_a_message() {
        let entry = RecordedEntry::of("store-call:f".to_string(), RecordedWhat::Completion { key: "k".to_string(), kind: Some("complete") });
        assert_eq!(entry.step(), PointStep::Named("store-call:f:completion:complete:k".to_string()));
    }

    #[test]
    fn a_host_runs_point_names_an_empty_what() {
        let entry = RecordedEntry::of("program".to_string(), RecordedWhat::HostRun);
        assert_eq!(PassedPoint { mailbox: "program".to_string(), step: entry.step() }.to_string(), "program:message:host-run:");
    }

    #[test]
    fn a_kernel_stops_at_its_points_until_they_are_allowed_and_the_order_is_recorded() {
        let kernel = program();
        let schedule = Schedule::new();
        kernel.follow_schedule(schedule.clone(), "k");
        let ran = work(kernel.clone(), "row");
        schedule.await_at("k:unit-begin");
        assert_eq!(kernel.program_turn().get_state("Line", Some("row")).map(|s| s.current_state), None, "the step has not run while its unit is held");
        schedule.allow("k:unit-begin");
        schedule.await_at("k:guard-begin");
        schedule.allow("k:guard-begin");
        schedule.await_at("k:guard-end");
        schedule.allow("k:guard-end");
        schedule.await_at("k:unit-end");
        schedule.run_free();
        ran.join().unwrap();
        assert_eq!(schedule.passed()[..5], ["k:message:dispatch", "k:unit-begin", "k:guard-begin", "k:guard-end", "k:unit-end"].map(str::to_string));
        assert_eq!(kernel.program_turn().get_state("Line", Some("row")).map(|s| s.current_state).as_deref(), Some("done"));
    }
}
