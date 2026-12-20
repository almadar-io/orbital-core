//! A turn: the kernel and the context its work steps in, held by whoever drives that work and handed down by reference.
//! What a step reads of who it steps for it reads from its turn, never from the thread it happens to run on.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::{Carried, RunContext};
use crate::kernel::viewer_dispatch::ViewerThread;
use crate::kernel::resumable::StepHandle;
use crate::kernel::run_scratch::RunScratch;
use crate::kernel::{identity_session::RunIdentity, IoPort, RuntimeKernel};
use crate::kernel::process::ProcessId;
use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// The contexts a turn entered past its first: inline while the work nests no deeper than a step usually does.
type Nested = smallvec::SmallVec<[Frame; 3]>;

#[derive(Clone)]
struct Frame {
    context: Arc<RunContext>,
    /// The work is a tick's run, never a seed writer's event entry.
    tick: bool,
    /// Nobody awaits the cascade the work steps (EXEC-CONC-11).
    detached: bool,
}

/// The kernel as one piece of work sees it: every kernel method, and the context that work steps in.
pub struct Turn<'k> {
    kernel: &'k RuntimeKernel,
    /// The context the turn was born in.
    first: Frame,
    /// The contexts the work entered since, innermost last.
    frames: RefCell<Nested>,
    /// The process whose message this turn runs; `None` for a turn no mailbox message made.
    process: Option<ProcessId>,
    /// How many units this turn has entered and not yet left.
    units_entered: Cell<usize>,
    /// The turn runs its own process's work in place ([`Turn::run_own`]): an entry it starts is admitted.
    own_run: Cell<bool>,
}

impl std::ops::Deref for Turn<'_> {
    type Target = RuntimeKernel;

    fn deref(&self) -> &RuntimeKernel {
        self.kernel
    }
}

/// A context entered on a turn until it drops.
#[must_use = "a turn steps in an entered context only while its guard is held"]
pub struct TurnFrame<'t> {
    frames: &'t RefCell<Nested>,
    depth: usize,
}

/// A unit entered on a turn until it drops.
pub(crate) struct TurnUnit<'t> {
    frames: &'t RefCell<Nested>,
    entered: &'t Cell<usize>,
    depth: usize,
    kernel: &'t RuntimeKernel,
    scratch: Arc<RunScratch>,
}

impl Drop for TurnUnit<'_> {
    fn drop(&mut self) {
        self.kernel.leave_scratch(&self.scratch);
        self.entered.set(self.entered.get() - 1);
        self.frames.borrow_mut().truncate(self.depth);
    }
}

impl Drop for TurnFrame<'_> {
    fn drop(&mut self) {
        self.frames.borrow_mut().truncate(self.depth);
    }
}

impl RuntimeKernel {
    /// A turn stepping in `context`, detached as the context carries it.
    pub(crate) fn turn(&self, context: Arc<RunContext>) -> Turn<'_> {
        let detached = context.is_detached();
        Turn::born(self, Frame { context, tick: false, detached })
    }

    /// The turn of a viewer's dispatch run as `thread`.
    pub(crate) fn viewer_turn(&self, thread: &ViewerThread) -> Turn<'_> {
        let context = Arc::clone(&thread.context);
        let detached = context.is_detached();
        Turn::born(self, Frame { context, tick: false, detached })
    }

    /// The turn of `process`'s mailbox message: it names its process by value and enters nothing on the thread.
    pub(crate) fn message_turn(&self, process: ProcessId) -> Turn<'_> {
        let context = Arc::new(RunContext::default());
        let mut turn = Turn::born(self, Frame { context, tick: false, detached: false });
        turn.process = Some(process);
        turn
    }

    /// The turn of a message, started from the context it was born with: a dispatch it starts steps at that instant and in
    /// that locale, in a scratch the message's own.
    pub(crate) fn message_context_turn(&self, context: &Arc<RunContext>) -> Turn<'_> {
        *context.run_scratch().dispatch_now.write() = Some(context.now);
        *context.run_scratch().dispatch_locale.write() = context.locale.clone();
        self.turn(Arc::clone(context))
    }

    /// A turn stepping in a copy of `context`.
    pub(crate) fn turn_of(&self, context: &RunContext) -> Turn<'_> {
        self.turn(Arc::new(context.copied()))
    }

    /// A host's turn in `session`: the one place a host names a session; `None` is the program session (P-058 step 11 B3).
    pub fn host_turn(&self, session: Option<&str>) -> Turn<'_> {
        let Some(session) = session else {
            return self.program_turn();
        };
        let context = Arc::new(RunContext { session: Some(Arc::from(session)), ..RunContext::default() });
        Turn::born(self, Frame { context, tick: false, detached: false })
    }

    /// A host's turn in `session` for the dispatch its scope `host` serves: a run it starts carries that scope.
    pub(crate) fn scoped_turn(&self, session: Option<&str>, host: crate::kernel::owners::HostHandle) -> Turn<'_> {
        let mut turn = self.host_turn(session);
        turn.first.context = Arc::new(RunContext { host: Some(host), ..turn.first.context.copied() });
        turn
    }

    /// A host's turn for work an ask asked for: in the asking run's context, carried by the ask, with a scratch of its own; an ask that carries none
    /// is in its asking session (`None` the program session).
    pub fn asked_turn(&self, asker: &crate::resumable::Asker) -> Turn<'_> {
        match (asker.context(), asker.session()) {
            (Some(context), _) => self.turn(Arc::new(context.apart())),
            (None, Some(session)) => self.host_turn(Some(session)),
            (None, None) => self.program_turn(),
        }
    }

    /// A host's turn for a held completion's run: in the context of the run that deferred its ask (EXEC-FIELD-3).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn requester_turn(&self, requester: &crate::os_host::completion::Requester) -> Turn<'_> {
        self.turn(Arc::new(requester.context.apart()))
    }

    /// A host's turn in the program session whose work is detached: nobody awaits its cascade, so its deliveries to other
    /// owners are sent, not called (EXEC-CONC-11).
    pub fn detached_turn(&self) -> Turn<'_> {
        self.program_turn().detached()
    }

    /// A host's turn in the program session, with a fresh scratch (P-058 step 11 port step 2b): a host names the program
    /// session by value, as it names a tab's with [`Self::host_turn`].
    pub fn program_turn(&self) -> Turn<'_> {
        let context = Arc::new(RunContext::default());
        Turn::born(self, Frame { context, tick: false, detached: false })
    }
}

impl<'k> Turn<'k> {
    /// This turn with its work detached: nobody awaits its cascade, so its deliveries to other owners are sent (EXEC-CONC-11).
    pub fn detached(mut self) -> Self {
        let context = &self.first.context;
        self.first.context = Arc::clone(context).stepping_as(context.session.clone(), context.asker.clone(), true);
        self.first.detached = true;
        self
    }

    fn born(kernel: &'k RuntimeKernel, first: Frame) -> Self {
        Turn { kernel, first, frames: RefCell::new(Nested::new()), process: None, units_entered: Cell::new(0), own_run: Cell::new(false) }
    }

    /// The kernel this turn runs on.
    pub fn kernel(&self) -> &'k RuntimeKernel {
        self.kernel
    }

    /// This turn's work as it steps on `other`, a kernel of the same program: the same context, on that kernel.
    pub(crate) fn on<'o>(&self, other: &'o RuntimeKernel) -> Turn<'o> {
        let frame = self.innermost(Frame::clone);
        Turn::born(other, frame)
    }

    /// The process this turn acts as: the one whose message it runs, else the one its thread acts as.
    pub(crate) fn acting(&self) -> Option<ProcessId> {
        self.process.clone().or_else(|| self.kernel.acting())
    }

    /// Admit a dispatch entry on this turn: the kernel's rule ([`RuntimeKernel::admit_entry`]), and always for the turn's
    /// own work run in place.
    pub(crate) fn admit_entry(&self) -> Result<(), crate::kernel::KernelError> {
        if self.own_run.get() {
            return Ok(());
        }
        if self.inside_unit() && !self.kernel.nested_here() {
            return Err(crate::kernel::KernelError::Internal("an entry on a thread running a step on this kernel is refused: a dispatch is a message to its process, never a run in place".to_string()));
        }
        Ok(())
    }

    /// Whether this turn runs a step on its kernel: a unit it entered itself.
    pub(crate) fn inside_unit(&self) -> bool {
        self.units_entered.get() > 0
    }

    /// Whether this turn entered a frame or a unit past its birth.
    pub(in crate::kernel) fn entered_past_birth(&self) -> bool {
        !self.frames.borrow().is_empty() || self.units_entered.get() > 0
    }

    /// Whether a dispatch this turn starts writes the scratch this turn steps in: a host's turn is born in the run it
    /// starts; a mailbox message's turn starts each run apart, unless it entered a frame or unit of a run.
    pub(in crate::kernel) fn starts_in_its_scratch(&self) -> bool {
        self.process.is_none() || self.entered_past_birth()
    }

    /// Mark this turn as running its own process's work in place until the guard drops.
    pub(crate) fn own_run(&self) -> OwnRun<'_> {
        OwnRun(&self.own_run, self.own_run.replace(true))
    }

    fn innermost<R>(&self, read: impl FnOnce(&Frame) -> R) -> R {
        let frames = self.frames.borrow();
        read(frames.last().unwrap_or(&self.first))
    }

    fn push(&self, context: Arc<RunContext>, tick: bool, detached: bool) -> TurnFrame<'_> {
        let context = if !context.seam && self.on_seam() { Arc::new(RunContext { seam: true, ..context.copied() }) } else { context };
        self.push_entered(context, tick, detached)
    }

    /// Hold `context` as this turn's innermost.
    fn push_entered(&self, context: Arc<RunContext>, tick: bool, detached: bool) -> TurnFrame<'_> {
        let mut frames = self.frames.borrow_mut();
        let depth = frames.len();
        frames.push(Frame { context, tick, detached });
        TurnFrame { frames: &self.frames, depth }
    }

    /// Step a unit in `context` until the guard drops: it writes the scratch of the run it is inside and steps on the seam
    /// when that run does.
    pub(crate) fn enter_unit(&self, context: Arc<RunContext>) -> TurnUnit<'_> {
        let detached = self.thread_detached();
        let outer = self.scratch();
        let seam = !context.seam && self.on_seam();
        let inherits = !Arc::ptr_eq(&outer, context.run_scratch());
        let context = if seam || inherits { Arc::new(RunContext { seam: seam || context.seam, scratch: std::sync::OnceLock::from(outer), ..context.copied() }) } else { context };
        let scratch = Arc::clone(context.run_scratch());
        self.kernel.enter_scratch(&scratch);
        let mut frames = self.frames.borrow_mut();
        let depth = frames.len();
        frames.push(Frame { context, tick: false, detached });
        self.units_entered.set(self.units_entered.get() + 1);
        TurnUnit { frames: &self.frames, entered: &self.units_entered, depth, kernel: self.kernel, scratch }
    }

    /// The context of a unit this turn is about to enter ([`RunContext::unit`]), holding the scratch of the run it steps in.
    pub(crate) fn unit_context(&self, session: Option<Arc<str>>, asker: Option<Arc<str>>, identity: Option<Arc<RunIdentity>>, program_step: bool, seam: bool) -> RunContext {
        let (now, locale) = self.stamp();
        RunContext { session, asker, identity, program_step, seam, now, locale, route: self.thread_route(), dispatch: self.thread_dispatch(), ..RunContext::with_scratch(self.scratch()) }
    }

    /// The context this turn steps in now.
    pub(crate) fn thread_context(&self) -> Arc<RunContext> {
        self.innermost(|frame| Arc::clone(&frame.context))
    }

    /// The session this turn steps in; `None` is the program session.
    pub fn thread_session(&self) -> Option<Arc<str>> {
        self.innermost(|frame| frame.context.session.clone())
    }

    /// The viewer a keyed ask of this turn names to the host: its session, else the viewer its program-session step works
    /// for; none on the store seam (EXEC-DIST-9).
    pub(crate) fn naming_session(&self) -> Option<Arc<str>> {
        self.innermost(|frame| frame.context.naming_session())
    }

    /// The page route the work this turn steps runs for, when a dispatch opened one.
    pub(crate) fn thread_route(&self) -> Option<Arc<super::RouteFacts>> {
        self.innermost(|frame| frame.context.route.clone())
    }

    /// The dispatch the work this turn steps belongs to.
    pub(crate) fn thread_dispatch(&self) -> Option<super::DispatchRef> {
        self.innermost(|frame| frame.context.dispatch)
    }

    /// The delivery chain the work this turn steps belongs to (EXEC-INBOUND-1).
    pub(crate) fn thread_lineage(&self) -> Option<Arc<crate::kernel::mount_barrier::MountLineage>> {
        self.innermost(|frame| frame.context.lineage.clone())
    }

    /// The viewer the program-session step this turn runs works for, when one asked for it.
    pub(crate) fn thread_asker(&self) -> Option<Arc<str>> {
        self.innermost(|frame| frame.context.asker.clone())
    }

    /// The row that viewer's own step ran in, carried with [`Self::thread_asker`].
    pub(crate) fn thread_asker_row(&self) -> Option<Arc<str>> {
        self.innermost(|frame| frame.context.asker_row.clone())
    }

    /// Who asked for the work this turn runs: the session it is in, else the viewer its program-session step works for.
    pub fn asking_session(&self) -> Option<Arc<str>> {
        self.thread_session().or_else(|| self.thread_asker())
    }

    /// Whether the work this turn steps is on the store seam (EXEC-STORE-4, EXEC-IDENTITY-1).
    pub(crate) fn on_seam(&self) -> bool {
        self.innermost(|frame| frame.context.seam)
    }

    /// Whether the work this turn steps is detached: nobody awaits its cascade (EXEC-CONC-11).
    pub(crate) fn thread_detached(&self) -> bool {
        self.innermost(|frame| frame.detached)
    }

    /// Whether the step this turn runs is the program's own, on no viewer's behalf (EXEC-FIELD-1, EXEC-FIELD-4).
    pub(crate) fn program_step(&self) -> bool {
        self.innermost(|frame| frame.context.program_step)
    }

    /// Whether the step this turn runs is a tick's.
    pub(crate) fn step_is_tick(&self) -> bool {
        self.innermost(|frame| frame.tick)
    }

    /// The identity of the run this turn drives.
    pub(crate) fn run_identity(&self) -> Option<Arc<RunIdentity>> {
        self.innermost(|frame| frame.context.identity.clone())
    }

    /// The ledger of the step this turn's unit runs in.
    pub(crate) fn step_handle(&self) -> Option<StepHandle> {
        self.innermost(|frame| frame.context.step.clone())
    }

    /// The host scope the work this turn steps serves, when its host named one.
    pub(crate) fn host_handle(&self) -> Option<crate::kernel::owners::HostHandle> {
        self.innermost(|frame| frame.context.host.clone())
    }

    /// The port as the step this turn's unit runs in sees it.
    pub(crate) fn step_io(&self) -> IoPort {
        self.kernel.io.view_in(self.step_handle(), self.scratch())
    }

    /// What the work this turn steps writes while it runs.
    pub(crate) fn scratch(&self) -> Arc<RunScratch> {
        self.innermost(|frame| Arc::clone(frame.context.run_scratch()))
    }

    /// Step in this turn's context changed by `change` until the guard drops.
    fn enter_changed_as(&self, tick: bool, detached: bool, change: impl FnOnce(&mut RunContext)) -> TurnFrame<'_> {
        let mut context = self.thread_context().copied();
        change(&mut context);
        self.push(Arc::new(context), tick, detached)
    }

    fn enter_changed(&self, tick: bool, change: impl FnOnce(&mut RunContext)) -> TurnFrame<'_> {
        self.enter_changed_as(tick, self.thread_detached(), change)
    }

    /// Step in `context` until the guard drops.
    pub(crate) fn enter_context(&self, context: &RunContext) -> TurnFrame<'_> {
        let detached = context.carried.get_or_init(|| Carried { detached: self.thread_detached() }).detached;
        self.push_entered(Arc::new(context.copied()), false, detached)
    }

    /// Step in this turn's context as the unit of the step `step` names until the guard drops.
    pub(crate) fn enter_in_step(&self, step: Option<StepHandle>) -> TurnFrame<'_> {
        let context = self.thread_context().copied().in_step(step);
        self.enter_context(&context)
    }

    /// Step detached work until the guard drops: its deliveries to other owners are sent, not awaited.
    pub fn enter_detached(&self) -> TurnFrame<'_> {
        self.enter_changed_as(false, true, |_| {})
    }

    /// Step as the program (`true`) or not (`false`) until the guard drops.
    pub(crate) fn enter_program_step(&self, program_step: bool) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.program_step = program_step)
    }

    /// Step the work of the page route `route` opened until the guard drops.
    pub(crate) fn enter_route(&self, route: Option<Arc<super::RouteFacts>>) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.route = route)
    }

    /// Step as a tick's run until the guard drops.
    pub(crate) fn enter_tick_step(&self) -> TurnFrame<'_> {
        self.enter_changed(true, |_| {})
    }

    /// Step in `session` until the guard drops (EXEC-DIST-9).
    pub fn enter_session(&self, session: &str) -> TurnFrame<'_> {
        let session: Arc<str> = Arc::from(session);
        self.enter_changed(false, |context| context.session = Some(session))
    }

    /// Serve the dispatch of the host scope `host` until the guard drops: a run started meanwhile carries it.
    pub(crate) fn serving(&self, host: Option<crate::kernel::owners::HostHandle>) -> Option<TurnFrame<'_>> {
        host.map(|host| self.enter_changed(false, |context| context.host = Some(host)))
    }

    /// Step as work of the delivery chain `lineage` until the guard drops (EXEC-INBOUND-1).
    pub(crate) fn in_lineage(&self, lineage: Option<Arc<crate::kernel::mount_barrier::MountLineage>>) -> Option<TurnFrame<'_>> {
        lineage.map(|lineage| self.enter_changed(false, |context| context.lineage = Some(lineage)))
    }

    /// Step in the program session until the guard drops (EXEC-DIST-9).
    pub(crate) fn enter_program_session(&self) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.session = None)
    }

    /// Who asked for the program-session step this turn runs, until the guard drops.
    pub(crate) fn enter_asker(&self, asker: Option<Arc<str>>) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.asker = asker)
    }

    /// The row the asking viewer's own step ran in, until the guard drops.
    pub(crate) fn enter_asker_row(&self, row: Option<Arc<str>>) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.asker_row = row)
    }

    /// Step work that belongs to no viewer until the guard drops (EXEC-STORE-4, EXEC-IDENTITY-1).
    pub(crate) fn enter_store_seam(&self) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.seam = true)
    }

    /// Step as `identity` until the guard drops.
    pub(crate) fn enter_run_identity(&self, identity: Arc<RunIdentity>) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.identity = Some(identity))
    }
}

#[cfg(test)]
mod tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::RuntimeKernel;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::Arc;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default())
    }

    // P-058 step 11, one identity: a turn steps in the context it was given, whatever another turn on its thread entered
    // after, and two turns on one thread keep their own.
    #[test]
    fn a_turn_reads_its_own_context_whatever_another_turn_entered() {
        let kernel = kernel();
        let (a, b) = (kernel.host_turn(Some("a")), kernel.host_turn(Some("b")));
        let other = kernel.host_turn(Some("entered-by-another-turn"));
        let _entered = other.enter_session("entered-deeper");
        assert_eq!(b.thread_session().as_deref(), Some("b"), "a turn read a session another turn entered after its birth");
        assert_eq!(a.thread_session().as_deref(), Some("a"), "one turn read another's session");
    }

    // P-058 step 11 port step 2b: a program turn steps in the program session even beside a turn that entered a tab's.
    #[test]
    fn a_program_turn_steps_in_the_program_session_whatever_another_turn_entered() {
        let kernel = kernel();
        let tab = kernel.host_turn(Some("entered-by-another-turn"));
        let _entered = tab.enter_session("entered-deeper");
        let program = kernel.program_turn();
        assert!(program.thread_session().is_none(), "a program turn read the session another turn entered");
        assert!(!program.step_is_tick() && !program.thread_detached(), "a program turn is born with a fresh context");
        assert_eq!(kernel.host_turn(Some("b")).thread_session().as_deref(), Some("b"), "control: a tab's turn names its own");
    }

    // D1: a turn is inside a unit only when it entered one itself; a second turn on the thread is not, and it reads the unit's scratch
    // only through the unit's own turn.
    #[test]
    fn a_turn_is_inside_a_unit_only_when_it_entered_one_itself() {
        let kernel = kernel();
        let (inside, beside) = (kernel.host_turn(None), kernel.host_turn(None));
        assert!(!inside.inside_unit() && !inside.entered_past_birth());
        let unit = inside.enter_unit(Arc::new(inside.unit_context(None, None, None, false, false)));
        assert!(inside.inside_unit() && inside.entered_past_birth());
        assert!(!beside.inside_unit() && beside.admit_entry().is_ok(), "a turn born on the thread of a running unit is not inside it");
        assert!(inside.admit_entry().is_err(), "a turn inside a unit it entered admits no entry in place");
        drop(unit);
        assert!(!inside.inside_unit() && inside.admit_entry().is_ok());
    }

    // A unit entered on a turn writes the scratch of the run it is inside and steps on the seam when that run does.
    #[test]
    fn a_unit_entered_on_a_turn_inherits_its_scratch_and_seam() {
        let kernel = kernel();
        let turn = kernel.host_turn(Some("s"));
        let outer = turn.scratch();
        let _seam = turn.enter_store_seam();
        let _unit = turn.enter_unit(Arc::new(super::super::RunContext::unit(None, None, None, false, false)));
        assert!(Arc::ptr_eq(&turn.scratch(), &outer), "a unit wrote a scratch of its own");
        assert!(turn.on_seam(), "a unit inside a seam run left the seam");
    }

    // A message's turn names its process and reads inside-a-unit from itself, not from its thread.
    #[test]
    fn a_message_turn_carries_its_process_and_its_unit_flag() {
        use crate::kernel::process::ProcessId;
        let kernel = kernel();
        let turn = kernel.message_turn(ProcessId::Session("s".to_string()));
        assert_eq!(turn.acting(), Some(ProcessId::Session("s".to_string())));
        assert!(!turn.inside_unit());
        {
            let _unit = turn.enter_unit(Arc::new(super::super::RunContext::unit(None, None, None, false, false)));
            assert!(turn.inside_unit());
        }
        assert!(!turn.inside_unit());
        assert!(kernel.host_turn(None).acting().is_none(), "control: a turn no message made reads its thread");
    }

    // Control: what a turn enters is its own, innermost last, and is put back when the guard drops.
    #[test]
    fn control_a_context_entered_on_a_turn_holds_until_its_guard_drops() {
        let kernel = kernel();
        let turn = kernel.host_turn(Some("outer"));
        assert!(!turn.program_step() && !turn.on_seam() && !turn.thread_detached());
        {
            let _inner = turn.enter_session("inner");
            let _seam = turn.enter_store_seam();
            let _program = turn.enter_program_step(true);
            assert_eq!(turn.thread_session().as_deref(), Some("inner"));
            assert!(turn.on_seam() && turn.program_step());
            let _session = turn.enter_program_session();
            assert!(turn.thread_session().is_none() && turn.on_seam(), "a context entered on the seam left it");
        }
        assert_eq!(turn.thread_session().as_deref(), Some("outer"));
        assert!(!turn.program_step() && !turn.on_seam());
    }
}

/// A turn running its own process's work in place; dropping it puts back what the turn had.
pub(crate) struct OwnRun<'t>(&'t Cell<bool>, bool);

impl Drop for OwnRun<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}
