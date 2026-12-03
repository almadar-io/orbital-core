//! A controlled schedule (P-058 Phase 0): a kernel that follows one stops at each named point of its run until the
//! schedule lets it pass, so a test decides the order in which several kernels' units interleave and asserts on that
//! order, never on elapsed time. The kernels, their lanes and their tables are the real ones.

use super::scheduler::{BlockKind, Blocking};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
use super::scheduler::{Ready, Runnable, Schedulers, TurnEnd};
use super::RuntimeKernel;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

const STUCK: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Points {
    parked: Vec<String>,
    allowed: Vec<String>,
    /// Labels whose kernels never stop: every point `<label>:…` passes; `program` also lets the host entries' messages to the program mailbox (`pick:program`) pass.
    passing: Vec<String>,
    free: bool,
    passed: Vec<String>,
    recorded: Vec<RecordedEntry>,
    /// The mailboxes of the kernels following this schedule run on its one-slot scheduler, each turn picked at `pick:<label>`.
    picking: bool,
}

/// One message a process started, as the `.lolo` kernel replays it (G-CROSS-981): the recorded-schedule format of the
/// host twins (`twin.schema.json`, `recordedEntry`). The message's schedule point is spelled from it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedEntry {
    pub process: String,
    pub message: &'static str,
    #[serde(rename = "trait", skip_serializing_if = "Option::is_none")]
    pub trait_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tick: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// A completion's kind, spelled in its point only.
    #[serde(skip)]
    pub completion: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub units: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,
}

impl RecordedEntry {
    pub(crate) fn of(process: String, message: &'static str) -> Self {
        RecordedEntry { process, message, trait_name: None, event: None, tick: None, key: None, completion: None, units: None, parked: None }
    }

    /// The schedule point that records this message's start on its process.
    pub(crate) fn point(&self) -> String {
        let text = |field: &Option<String>| field.clone().unwrap_or_default();
        let (trait_name, event, tick, key) = (text(&self.trait_name), text(&self.event), text(&self.tick), text(&self.key));
        let frame = self.process.strip_prefix("frame:");
        match (self.message, frame) {
            ("completion", Some(frame)) => format!("frame:{frame}:completion:{}:{key}", self.completion.unwrap_or_default()),
            ("completion", None) => format!("message:completion:{}:{key}", self.completion.unwrap_or_default()),
            ("continue", Some(frame)) => format!("frame:{frame}:continue:{key}"),
            ("pass", _) => format!("frame:{key}:pass"),
            ("dispatch", _) => "message:dispatch".to_string(),
            ("tick" | "due-tick", _) => format!("message:{}:{trait_name}:{tick}", self.message),
            ("deliver" | "call", _) => format!("message:{}:{trait_name}:{event}", self.message),
            (message, _) => format!("message:{message}:{key}"),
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

/// A mailbox as a picking schedule's picker sees it: each turn waits at `pick:<label>` until the schedule lets it pass.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct Picked {
    schedule: Arc<Schedule>,
    ready: Ready,
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl Runnable for Picked {
    fn turn(&self) -> TurnEnd {
        self.schedule.at(format!("pick:{}", self.ready.label()));
        self.ready.turn()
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
}

impl Schedule {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Stop here until `point` is allowed or the schedule runs free.
    fn at(&self, point: String) {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        let passes = |label: &String| point.strip_prefix(label.as_str()).is_some_and(|rest| rest.starts_with(':')) || (label == "program" && point == "pick:program");
        if points.free || points.passing.iter().any(passes) {
            points.passed.push(point);
            return;
        }
        let _blocked = Blocking::enter(BlockKind::Schedule);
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
                points.passed.push(point);
                self.moved.notify_all();
                return;
            }
            let (next, timed_out) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
            assert!(!timed_out.timed_out(), "the schedule never let `{point}` pass");
        }
    }

    /// Record `point` as passed without stopping: a mailbox message an owner started.
    fn note(&self, point: String) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).passed.push(point);
        self.moved.notify_all();
    }

    /// Block until a kernel is stopped at `point`.
    pub fn await_at(&self, point: &str) {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        while !points.parked.iter().any(|p| p == point) {
            let (next, timed_out) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
            assert!(!timed_out.timed_out(), "no kernel reached `{point}`");
        }
    }

    /// Block until at least `count` kernels are stopped at once, and answer the points they are stopped at.
    pub fn await_parked(&self, count: usize) -> Vec<String> {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        while points.parked.len() < count {
            let (next, timed_out) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
            assert!(!timed_out.timed_out(), "{count} kernels never stopped at once: {:?}", points.parked);
        }
        points.parked.clone()
    }

    /// Let the kernel stopped at `point`, or the next one to reach it, pass once.
    pub fn allow(&self, point: &str) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).allowed.push(point.to_string());
        self.moved.notify_all();
    }

    /// Never stop the kernel labelled `label`: its points pass and are recorded.
    pub fn let_pass(&self, label: &str) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).passing.push(label.to_string());
    }

    /// Stop holding anyone: every point passes from now on.
    pub fn run_free(&self) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).free = true;
        self.moved.notify_all();
    }

    /// The points passed so far, in the order they were passed.
    pub fn passed(&self) -> Vec<String> {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).passed.clone()
    }

    /// The messages processes started and ended so far, in the order their turns ended.
    pub fn recorded(&self) -> Vec<RecordedEntry> {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).recorded.clone()
    }

    /// From now on the mailboxes of the kernels following this schedule run on the schedule's one-slot scheduler, the
    /// real scheduler with this schedule as its picker (EXEC-CONC-2, EXEC-CONC-9): every turn waits at `pick:<label>`
    /// (`program`, `scheduler-<n>`, `frame:<key>`) until it is allowed; a free schedule, or `let_pass("pick")`, lets the
    /// scheduler's own pick rule choose (a call before other mail, then the one ready longest).
    pub fn pick_runnables(&self) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).picking = true;
    }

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
        *self.schedule.write() = Some((schedule.clone(), label.to_string()));
        self.store_calls.follow(self.schedule_tap());
        self.schedulers_follow(&schedule);
    }

    /// The schedule this kernel follows, for the scheduler kernels made after it began to.
    pub(super) fn followed_schedule(&self) -> Option<Arc<Schedule>> {
        self.schedule.read().as_ref().map(|(schedule, _)| schedule.clone())
    }

    /// Label this kernel for `schedule` without reaching its schedulers (it is one).
    pub(super) fn follow_as_scheduler(&self, schedule: Arc<Schedule>, index: usize) {
        *self.schedule.write() = Some((schedule, format!("scheduler-{index}")));
    }

    pub(crate) fn schedule_point(&self, point: &str) {
        let followed = self.schedule.read().clone();
        if let Some((schedule, label)) = followed {
            schedule.at(format!("{label}:{point}"));
        }
    }

    /// Record `<label>:<point>` in the schedule this kernel follows, without stopping there.
    pub(crate) fn schedule_note(&self, point: &str) {
        if let Some(tap) = self.schedule_tap() {
            tap.note(point);
        }
    }

    /// The means to record points in the schedule this kernel follows, for a call slot that lands on another thread;
    /// `None` when it follows none.
    pub(crate) fn schedule_tap(&self) -> Option<ScheduleTap> {
        self.schedule.read().clone().map(|(schedule, label)| ScheduleTap { schedule, label })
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
        self.schedule.note(format!("{}:{point}", self.label));
    }

    pub(crate) fn record(&self, entry: RecordedEntry) {
        self.schedule.points.lock().unwrap_or_else(PoisonError::into_inner).recorded.push(entry);
    }
}

#[cfg(test)]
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
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default()));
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
            kernel.host_turn(None).dispatch("Line", Some(row), "WORK", from_json_value(&json!({})).unwrap()).unwrap();
        })
    }

    /// Two kernels, each stopped inside a unit of its own dispatch; answers what `a` reads as the dispatch whose unit
    /// it is running before and after `b` began its unit.
    fn origin_seen_by_a_around_bs_unit(a: Arc<RuntimeKernel>, b: Arc<RuntimeKernel>) -> (Option<u64>, Option<u64>) {
        let held = |kernel: &RuntimeKernel| match kernel.held_dispatches().as_slice() {
            [one] => Some(*one),
            [] => None,
            many => panic!("one unit runs on the kernel, yet it holds {} origins", many.len()),
        };
        let schedule = Schedule::new();
        a.follow_schedule(schedule.clone(), "a");
        b.follow_schedule(schedule.clone(), "b");
        let ran_a = work(a.clone(), "row-a");
        schedule.await_at("a:unit-begin");
        let before = held(&a);
        let ran_b = work(b.clone(), "row-b");
        schedule.await_at("b:unit-begin");
        let after = held(&a);
        schedule.run_free();
        ran_a.join().unwrap();
        ran_b.join().unwrap();
        (before, after)
    }

    #[test]
    fn an_owners_unit_keeps_its_dispatch_origin_while_another_owner_steps() {
        let program = program();
        let (before, after) = origin_seen_by_a_around_bs_unit(Arc::new(program.owner_kernel()), Arc::new(program.owner_kernel()));
        assert!(before.is_some(), "a unit in flight holds its dispatch's origin");
        assert_eq!(after, before, "another owner's unit replaced the origin of the unit this owner is running");
    }

    #[test]
    fn control_two_programs_never_share_a_dispatch_origin() {
        let (before, after) = origin_seen_by_a_around_bs_unit(program(), program());
        assert!(before.is_some());
        assert_eq!(after, before);
    }

    #[test]
    fn a_kernel_stops_at_its_points_until_they_are_allowed_and_the_order_is_recorded() {
        let kernel = program();
        let schedule = Schedule::new();
        kernel.follow_schedule(schedule.clone(), "k");
        let ran = work(kernel.clone(), "row");
        schedule.await_at("k:unit-begin");
        assert_eq!(kernel.host_turn(None).get_state("Line", Some("row")).map(|s| s.current_state), None, "the step has not run while its unit is held");
        schedule.allow("k:unit-begin");
        schedule.await_at("k:guard-begin");
        schedule.allow("k:guard-begin");
        schedule.await_at("k:guard-end");
        schedule.allow("k:guard-end");
        schedule.await_at("k:unit-end");
        schedule.run_free();
        ran.join().unwrap();
        assert_eq!(schedule.passed()[..4], ["k:unit-begin", "k:guard-begin", "k:guard-end", "k:unit-end"].map(str::to_string));
        assert_eq!(kernel.host_turn(None).get_state("Line", Some("row")).map(|s| s.current_state).as_deref(), Some("done"));
    }
}
