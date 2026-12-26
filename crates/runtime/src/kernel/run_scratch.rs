//! What one running unit of a kernel writes while it steps: its dispatch stamp and locale, the trait and frame its call
//! sites are stamped with, the identity, theme, locale and `mem/*` changes it staged, the deliveries and worklist
//! directives it made, and the origin and provisional commit it holds. The run owns its [`RunScratch`] (its context holds
//! it), so it follows the run to whichever thread resumes it and two runs on one kernel share none of it.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::*;

static SCRATCH_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The identity of one run's scratch: every scratch takes the next number, so it names a run in flight whichever kernel,
/// thread or process steps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ScratchId(u64);

impl Default for ScratchId {
    fn default() -> Self {
        Self(SCRATCH_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

/// Whether the run's steps are measured and the planner notices they recorded (EXEC-COST-1); scopes nest.
#[derive(Default)]
pub(crate) struct CostBook {
    open: std::sync::atomic::AtomicU32,
    notices: orbital_core_base::sync::Mutex<Vec<String>>,
}

impl CostBook {
    pub(crate) fn is_open(&self) -> bool {
        self.open.load(std::sync::atomic::Ordering::Relaxed) != 0
    }

    pub(crate) fn open(&self) {
        self.open.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn close(&self) {
        self.open.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record a planner notice for the measured step running; nothing while no scope is open.
    pub(crate) fn notice(&self, code: &str) {
        if self.is_open() {
            self.notices.lock().push(code.to_string());
        }
    }

    pub(crate) fn mark(&self) -> usize {
        self.notices.lock().len()
    }

    pub(crate) fn since(&self, mark: usize) -> Vec<String> {
        let mut notices = self.notices.lock();
        let at = mark.min(notices.len());
        notices.split_off(at)
    }
}

/// The step meters of a kernel's finished runs, for the next run to take: a run never allocates one once the kernel has
/// run (the meter and its name buffers are made once and reset).
#[derive(Default)]
pub(crate) struct MeterPool(orbital_core_base::sync::Mutex<Vec<Arc<orbital_core_eval::evaluator::steps::StepMeter>>>);

impl MeterPool {
    fn take(&self) -> Arc<orbital_core_eval::evaluator::steps::StepMeter> {
        self.0.lock().pop().unwrap_or_default()
    }

    fn give(&self, meter: Arc<orbital_core_eval::evaluator::steps::StepMeter>) {
        if Arc::strong_count(&meter) == 1 {
            meter.reset();
            self.0.lock().push(meter);
        }
    }
}

/// The island runners of a kernel's finished runs of the published set, for the next run to take: a run never builds one
/// once the kernel has run. Spares of an older publication are dropped on the next take.
#[derive(Default)]
pub(crate) struct IslandPool(orbital_core_base::sync::Mutex<PooledIslands>);

#[derive(Default)]
struct PooledIslands {
    generation: u64,
    spare: Vec<orbital_core_eval::evaluator::islands::RunIslands>,
}

impl IslandPool {
    fn take(&self, own: &orbital_core_base::sync::Mutex<Option<orbital_core_eval::evaluator::islands::RunIslands>>) -> HeldIslands {
        use orbital_core_eval::evaluator::islands::RunIslands;
        if let Some(own) = own.lock().clone() {
            return HeldIslands { islands: Some(own), published: 0 };
        }
        let generation = RunIslands::published_generation();
        if generation == 0 {
            return HeldIslands { islands: None, published: 0 };
        }
        let spare = {
            let mut pooled = self.0.lock();
            if pooled.generation != generation {
                pooled.spare.clear();
                pooled.generation = generation;
            }
            pooled.spare.pop()
        };
        HeldIslands { islands: spare.or_else(RunIslands::published), published: generation }
    }

    fn give(&self, islands: orbital_core_eval::evaluator::islands::RunIslands, generation: u64) {
        let mut pooled = self.0.lock();
        if pooled.generation == generation {
            pooled.spare.push(islands);
        }
    }
}

/// A run's islands: the kernel's own install, or a runner of the publication `published` (0 when it is not one).
pub(crate) struct HeldIslands {
    islands: Option<orbital_core_eval::evaluator::islands::RunIslands>,
    published: u64,
}

/// A run's step meter and the pool it goes back to when the run ends.
pub(crate) struct HeldMeter {
    meter: Arc<orbital_core_eval::evaluator::steps::StepMeter>,
    pool: Arc<MeterPool>,
}

#[derive(Default)]
pub(crate) struct RunScratch {
    id: ScratchId,
    /// Whether the run's steps are measured, and the notices they recorded.
    pub(crate) cost: CostBook,
    /// The answerer the run's drive installed for its asks ([`crate::resumable::IoPort::answer_now_in`]), held on the run's
    /// scratch so two drives on one kernel never answer each other's asks.
    pub(crate) answerer: orbital_core_base::sync::Mutex<Option<crate::resumable::NowCall>>,
    /// The call facts of the asks the run makes outside any step, on its scratch for the same reason.
    pub(crate) outside: crate::resumable::Scratch,
    /// Where an introspected run is stepping (`kernel/step`).
    pub(super) position: RwLock<super::kernel_introspect::Position>,
    /// Keyed rows this run settled whose quiet check is pending.
    pub(super) settled_rows: RwLock<Vec<(String, String)>>,
    /// The in-flight dispatch's one `now` stamp; set by the outermost entry, reused by nested steps.
    pub(super) dispatch_now: RwLock<Option<f64>>,
    /// The in-flight dispatch's viewer locale (`EventRequest.locale`), held by a [`LocaleGuard`].
    pub(super) dispatch_locale: RwLock<Option<String>>,
    /// The trait whose effects are running and whether its step is a follow-on of the dispatch: what a `call-service` is
    /// stamped with.
    pub(crate) step_site: RwLock<Option<(String, bool)>>,
    /// The frame the step in `step_site` runs on, for the call sites it creates.
    pub(crate) step_frame: RwLock<Option<String>>,
    /// Where the payload the step in `step_site` was composed with holds rows.
    pub(super) composed_rows: RwLock<Option<Arc<[super::row_gate::RowSite]>>>,
    /// The `let` scope each `render-ui` of the running step ran under, by its position in the step's results.
    pub(super) render_scopes: RwLock<Vec<(usize, orbital_core_eval::evaluator::context::LocalScope)>>,
    /// What the running step's viewer may be shown of the rows it reads; `None` when that is all of them.
    pub(super) drawing: RwLock<Option<Box<super::drawing::Drawing>>>,
    /// The identity change the running step made (session key, binding): applied when the step commits and dropped when
    /// it suspends or fails, so a replayed step starts from the identity the first attempt started from.
    pub(super) identity_change: RwLock<Option<(String, identity_session::IdentityBinding)>>,
    /// The persistent identity rows the running step read for sessions holding none (session, subject, user): held when
    /// the step commits, so a step that suspends replays reading what it read the first time (EXEC-IDENTITY-1).
    pub(super) identity_reads: RwLock<Vec<(super::dispatch_scope::SessionKey, Arc<str>, Value)>>,
    /// The theme change the running step made (session key, bound key or `None` for cleared), settled like `identity_change`.
    pub(super) theme_change: RwLock<Option<(String, Option<Arc<str>>)>>,
    /// The locale the running step bound (session key, locale), settled like `theme_change`.
    pub(super) locale_change: RwLock<Option<(String, Arc<str>)>>,
    /// The step's working copy of the `mem/*` table, cloned from the committed one on its first `mem/*` effect and swapped
    /// in when the step commits (EXEC-METAL-4); shared with the reads the step's expressions make.
    pub(super) mem_change: RwLock<Option<mem_table::MemTable>>,
    /// The `kernel/submit` queue directives the running step staged (event, to the front): applied to the worklist
    /// after the step, dropped when it does not commit.
    pub(super) queue_directives: RwLock<Vec<(String, bool)>>,
    /// What an isolated step asked of the worklist, kept for `kernel/step`'s answer: its caller holds the worklist.
    pub(super) isolated_directives: RwLock<Vec<(String, bool)>>,
    /// The isolated step running now is a `kernel/guards` read: its arm selection answers and no effect runs.
    pub(super) guards_only: RwLock<bool>,
    /// Deliveries a viewer's dispatch made to a trait of an orbital whose every page is a protocol endpoint: taken into the
    /// run after each unit and stepped in the program session once the viewer's own work is done (EXEC-DIST-9).
    pub(super) program_inbox: RwLock<VecDeque<CascadeItem>>,
    /// Deliveries a program-session step made for a viewer (its asker) to a trait that has one instance per session: taken
    /// into the run after each unit and stepped in the asker's session (EXEC-DIST-9, owner ruling 2026-11-25).
    pub(super) asker_inbox: RwLock<VecDeque<(Arc<str>, CascadeItem)>>,
    /// The origin of the dispatch whose unit the run is stepping, `None` between units.
    pub(super) held_origin: RwLock<Option<envelope::Origin>>,
    /// The state a step committed as it suspended on I/O (G-CROSS-259), for the resumable run to carry.
    pub(crate) suspended_commit: RwLock<Option<ProvisionalCommit>>,
    /// The step budget of the units the run enters (EXEC-EVAL-13), taken from the kernel's pool on first use; the contexts
    /// the run builds carry it.
    steps: std::sync::OnceLock<HeldMeter>,
    /// The islands of the units the run enters, taken beside its meter; the contexts the run builds carry them.
    islands: std::sync::OnceLock<(HeldIslands, Arc<IslandPool>)>,
}

impl Drop for RunScratch {
    fn drop(&mut self) {
        if let Some(HeldMeter { meter, pool }) = self.steps.take() {
            pool.give(meter);
        }
        if let Some((HeldIslands { islands: Some(islands), published }, pool)) = self.islands.take() {
            if published != 0 {
                pool.give(islands, published);
            }
        }
    }
}

impl RunScratch {
    /// The run's step meter, taken from `pool` the first time the run asks.
    pub(crate) fn steps(&self, pool: &Arc<MeterPool>) -> &Arc<orbital_core_eval::evaluator::steps::StepMeter> {
        &self.steps.get_or_init(|| HeldMeter { meter: pool.take(), pool: Arc::clone(pool) }).meter
    }

    /// The run's islands, taken from `own` (the kernel's own install) or `pool` the first time the run asks; `None` when the
    /// kernel has none and nothing is published.
    pub(crate) fn islands(
        &self,
        pool: &Arc<IslandPool>,
        own: &orbital_core_base::sync::Mutex<Option<orbital_core_eval::evaluator::islands::RunIslands>>,
    ) -> Option<&orbital_core_eval::evaluator::islands::RunIslands> {
        self.islands.get_or_init(|| (pool.take(own), Arc::clone(pool))).0.islands.as_ref()
    }

    /// The number this run's scratch was born with.
    pub(crate) fn id(&self) -> u64 {
        self.id.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default())
    }

    #[test]
    fn a_finished_run_hands_its_step_meter_to_the_next_and_a_meter_still_held_is_not_reused() {
        let kernel = kernel();
        let first = {
            let turn = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
            let meter = turn.steps();
            let _unit = meter.enter(10, "A", "GO");
            Arc::as_ptr(&meter)
        };
        let turn = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
        let again = turn.steps();
        assert_eq!(Arc::as_ptr(&again), first, "the next run took the meter the finished one left");
        assert_eq!(again.left(), u64::MAX, "the meter came back reset");
        drop(turn);
        let held = {
            let turn = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
            turn.steps()
        };
        let third = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
        assert_ne!(Arc::as_ptr(&third.steps()), Arc::as_ptr(&held), "control: a meter a context still holds is not handed on");
    }

    #[test]
    fn the_island_pool_hands_back_the_own_install_and_none_when_nothing_is_published() {
        let kernel = kernel();
        let turn = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
        assert!(turn.islands().is_none(), "nothing installed or published: no islands");
        drop(turn);
        kernel.install_islands(&[], Box::new(NoRunner)).expect("installs");
        let turn = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
        assert!(turn.islands().is_some(), "the kernel's own install reaches its runs");
        kernel.uninstall_islands();
        let later = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
        assert!(later.islands().is_none(), "control: a run born after the uninstall carries none");
    }

    struct NoRunner;

    impl orbital_core_eval::evaluator::islands::IslandRunner for NoRunner {
        fn run(&self, _key: &str, _input: &[u8], _steps_left: u64, _meter: Option<&Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Option<(Vec<u8>, u64)> {
            None
        }
    }

    #[test]
    fn one_turn_reads_back_the_stamp_and_origin_it_set() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _stamp = turn.hold_stamp(11.0);
        let mut origin = envelope::Origin { seq: 7, ..Default::default() };
        turn.hold_origin(&mut origin);
        assert_eq!(turn.scratch().dispatch_now.read().unwrap(), 11.0);
        assert_eq!(turn.held_dispatch(), Some(7));
    }

    #[test]
    fn two_concurrent_runs_on_one_kernel_keep_their_own_dispatch_stamp_and_origin() {
        let kernel = kernel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let run = |now: f64, seq: u64| {
            let (kernel, barrier) = (Arc::clone(&kernel), Arc::clone(&barrier));
            std::thread::spawn(move || {
                let turn = kernel.turn(Arc::new(viewer_scope::RunContext::default()));
                let stamp = turn.hold_stamp(now);
                let mut origin = envelope::Origin { seq, ..Default::default() };
                turn.hold_origin(&mut origin);
                barrier.wait();
                let seen = (stamp.now, turn.scratch().dispatch_now.read().unwrap(), turn.held_dispatch());
                barrier.wait();
                seen
            })
        };
        let (first, second) = (run(1.0, 1), run(2.0, 2));
        assert_eq!(first.join().unwrap(), (1.0, 1.0, Some(1)));
        assert_eq!(second.join().unwrap(), (2.0, 2.0, Some(2)));
        assert!(kernel.program_turn().scratch().dispatch_now.read().is_none(), "the runs' stamps leaked into a turn born after them");
    }

    #[test]
    fn a_run_that_parks_and_resumes_on_another_thread_keeps_its_stamp_and_origin() {
        let kernel = kernel();
        let context = Arc::new(viewer_scope::RunContext::default());
        let (stamp, origin) = {
            let turn = kernel.turn(Arc::clone(&context));
            let stamp = turn.hold_stamp(5.0);
            let mut origin = envelope::Origin { seq: 9, ..Default::default() };
            turn.hold_origin(&mut origin);
            (stamp, origin)
        };
        let resumed = {
            let kernel = Arc::clone(&kernel);
            std::thread::spawn(move || {
                let turn = kernel.turn(context);
                (turn.scratch().dispatch_now.read().unwrap(), turn.held_dispatch())
            })
            .join()
            .unwrap()
        };
        assert_eq!(resumed, (5.0, Some(9)));
        drop((stamp, origin));
    }
}
