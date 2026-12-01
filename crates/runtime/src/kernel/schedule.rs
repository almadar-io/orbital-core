//! A controlled schedule (P-058 Phase 0): a kernel that follows one stops at each named point of its run until the
//! schedule lets it pass, so a test decides the order in which several kernels' units interleave and asserts on that
//! order, never on elapsed time. The kernels, their lanes and their tables are the real ones.

use super::scheduler::{BlockKind, Blocking, Ready, TurnEnd};
use super::RuntimeKernel;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

const STUCK: Duration = Duration::from_secs(30);
/// How long the picking thread of a schedule with nothing ready waits before it ends; the next offer starts another.
const PICKER_IDLE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Points {
    parked: Vec<String>,
    allowed: Vec<String>,
    /// Labels whose kernels never stop: every point `<label>:…` passes.
    passing: Vec<String>,
    free: bool,
    passed: Vec<String>,
    /// Mailboxes of the kernels following this schedule run by its one picking thread, in the order picked.
    picking: bool,
    ready: VecDeque<Ready>,
    picker: bool,
}

impl Points {
    fn passes(&self, point: &str) -> bool {
        self.free || self.passing.iter().any(|label| point.strip_prefix(label.as_str()).is_some_and(|rest| rest.starts_with(':')))
    }
}

/// The points kernels wait at and the ones a test has let pass.
#[derive(Default)]
pub struct Schedule {
    points: Mutex<Points>,
    moved: Condvar,
}

impl Schedule {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Stop here until `point` is allowed or the schedule runs free.
    fn at(&self, point: String) {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        if points.free || points.passing.iter().any(|label| point.strip_prefix(label.as_str()).is_some_and(|rest| rest.starts_with(':'))) {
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

    /// From now on the mailboxes of the kernels following this schedule run on one thread, one turn at a time, in the
    /// order the test picks: every ready mailbox waits at `pick:<label>` (`program`, `scheduler-<n>`, `frame:<key>`)
    /// until one is allowed; a free schedule, or `let_pass("pick")`, picks the one ready longest.
    pub fn pick_runnables(&self) {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).picking = true;
    }

    pub(crate) fn picks(&self) -> bool {
        self.points.lock().unwrap_or_else(PoisonError::into_inner).picking
    }

    /// A mailbox with mail, for the picking thread, which starts if none runs.
    pub(crate) fn offer(self: &Arc<Self>, ready: Ready) {
        let start = {
            let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
            points.ready.push_back(ready);
            !std::mem::replace(&mut points.picker, true)
        };
        self.moved.notify_all();
        if start {
            let schedule = Arc::clone(self);
            if let Err(error) = std::thread::Builder::new().name("orb-sched-pick".to_string()).spawn(move || schedule.run_picks()) {
                self.points.lock().unwrap_or_else(PoisonError::into_inner).picker = false;
                tracing::error!(%error, "a controlled schedule's picking thread could not start");
            }
        }
    }

    fn run_picks(&self) {
        while let Some(ready) = self.next_pick() {
            if ready.turn() == TurnEnd::More {
                self.points.lock().unwrap_or_else(PoisonError::into_inner).ready.push_back(ready);
            }
        }
    }

    /// The ready mailbox the test picks next; `None` once nothing has been ready for [`PICKER_IDLE`].
    fn next_pick(&self) -> Option<Ready> {
        let mut points = self.points.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if points.ready.is_empty() {
                let (next, waited) = self.moved.wait_timeout(points, PICKER_IDLE).unwrap_or_else(PoisonError::into_inner);
                points = next;
                if waited.timed_out() && points.ready.is_empty() {
                    points.picker = false;
                    return None;
                }
                continue;
            }
            let offered: Vec<String> = points.ready.iter().map(|ready| format!("pick:{}", ready.label())).collect();
            let chosen = if points.passes(&offered[0]) { Some(0) } else { offered.iter().position(|point| points.allowed.contains(point)) };
            let parked: Vec<String> = points.parked.iter().filter(|point| point.starts_with("pick:")).cloned().collect();
            if let Some(at) = chosen {
                points.parked.retain(|point| !point.starts_with("pick:"));
                if let Some(allowed) = points.allowed.iter().position(|point| *point == offered[at]) {
                    points.allowed.remove(allowed);
                }
                points.passed.push(offered[at].clone());
                self.moved.notify_all();
                return points.ready.remove(at);
            }
            if parked != offered {
                points.parked.retain(|point| !point.starts_with("pick:"));
                points.parked.extend(offered);
                self.moved.notify_all();
            }
            let (next, _) = self.moved.wait_timeout(points, STUCK).unwrap_or_else(PoisonError::into_inner);
            points = next;
        }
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

    /// How many dispatches wait for this kernel's lane now: what a test waits on to know a second dispatch has reached
    /// the lane while the first is held at a point.
    pub fn dispatches_waiting(&self) -> usize {
        self.lane.waiting()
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

    fn work(kernel: Arc<RuntimeKernel>, row: &'static str) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            kernel.dispatch("Line", Some(row), "WORK", from_json_value(&json!({})).unwrap()).unwrap();
        })
    }

    /// Two kernels, each stopped inside a unit of its own dispatch; answers what `a` reads as the dispatch whose unit
    /// it is running before and after `b` began its unit.
    fn origin_seen_by_a_around_bs_unit(a: Arc<RuntimeKernel>, b: Arc<RuntimeKernel>) -> (Option<u64>, Option<u64>) {
        let schedule = Schedule::new();
        a.follow_schedule(schedule.clone(), "a");
        b.follow_schedule(schedule.clone(), "b");
        let ran_a = work(a.clone(), "row-a");
        schedule.await_at("a:unit-begin");
        let before = a.held_dispatch();
        let ran_b = work(b.clone(), "row-b");
        schedule.await_at("b:unit-begin");
        let after = a.held_dispatch();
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
        assert_eq!(kernel.get_state("Line", Some("row")).map(|s| s.current_state), None, "the step has not run while its unit is held");
        schedule.allow("k:unit-begin");
        schedule.await_at("k:guard-begin");
        schedule.allow("k:guard-begin");
        schedule.await_at("k:guard-end");
        schedule.allow("k:guard-end");
        schedule.await_at("k:unit-end");
        schedule.run_free();
        ran.join().unwrap();
        assert_eq!(schedule.passed()[..4], ["k:unit-begin", "k:guard-begin", "k:guard-end", "k:unit-end"].map(str::to_string));
        assert_eq!(kernel.get_state("Line", Some("row")).map(|s| s.current_state).as_deref(), Some("done"));
    }
}
