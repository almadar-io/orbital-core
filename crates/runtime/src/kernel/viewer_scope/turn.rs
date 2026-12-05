//! A turn: the kernel and the context its work steps in, held by whoever drives that work and handed down by reference.
//! What a step reads of who it steps for it reads from its turn, never from the thread it happens to run on.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::{Carried, FrameGuard, RunContext, RunEntry, SessionEntry, UnitGuard};
use crate::kernel::viewer_dispatch::{ViewerThread, ViewerThreadGuard};
use crate::kernel::owners::DetachedScope;
use crate::kernel::resumable::StepHandle;
use crate::kernel::run_scratch::RunScratch;
use crate::kernel::{identity_session::RunIdentity, IoPort, RuntimeKernel};
use std::cell::RefCell;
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
    /// The context the turn was born in; `None` only on a bridged turn.
    first: Option<Frame>,
    /// The contexts the work entered since, innermost last.
    frames: RefCell<Nested>,
    /// Migration only (P-058 step 11): this turn's first context on the thread's frames, for code not yet stepping by its
    /// turn.
    _root: Option<ThreadEntry>,
    /// Migration only (P-058 step 11): built by a caller that holds no turn yet, so it reads what its thread installed.
    bridged: bool,
    /// The process this turn acts as, entered on its thread while the turn lives (P-058 W16); declared last so the
    /// context entered under it is let go first.
    _acting: Option<crate::kernel::run_scratch::Acting>,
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
    /// Migration only (P-058 step 11): the same context on the thread's frames, for code not yet stepping by its turn.
    _thread: ThreadEntry,
}

/// Migration only: what the same entry holds on the thread's frames.
#[allow(dead_code)]
enum ThreadEntry {
    Frame(FrameGuard),
    Run(RunEntry),
    Detached(DetachedScope),
    Session(SessionEntry),
    Viewer(ViewerThreadGuard),
}

/// A unit entered on a turn until it drops.
pub(crate) struct TurnUnit<'t> {
    frames: Option<(&'t RefCell<Nested>, usize)>,
    _thread: UnitGuard<'t>,
}

impl Drop for TurnUnit<'_> {
    fn drop(&mut self) {
        if let Some((frames, depth)) = self.frames {
            frames.borrow_mut().truncate(depth);
        }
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
        let root = ThreadEntry::Frame(self.enter_viewer_context(&context));
        let detached = context.is_detached();
        Turn::born(self, Frame { context, tick: false, detached }, Some(root))
    }

    /// The turn of a viewer's dispatch run as `thread`.
    pub(crate) fn viewer_turn(&self, thread: &ViewerThread) -> Turn<'_> {
        let root = ThreadEntry::Viewer(self.enter_viewer_thread(thread));
        let context = Arc::clone(&thread.context);
        let detached = context.is_detached();
        Turn::born(self, Frame { context, tick: false, detached }, Some(root))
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
        let root = ThreadEntry::Session(self.enter_session(session));
        let context = match self.step.unit.innermost() {
            Some(context) => context,
            None => Arc::new(RunContext { session: self.step.unit.session(), ..RunContext::with_scratch(self.scratch()) }),
        };
        Turn::born(self, Frame { context, tick: self.step_is_tick(), detached: self.thread_detached() }, Some(root))
    }

    /// A host's turn for work an ask asked for: in the asking run's context, carried by the ask; an ask that carries none
    /// is in its asking session (`None` the program session).
    pub fn asked_turn(&self, asker: &crate::resumable::Asker) -> Turn<'_> {
        match (asker.context(), asker.session()) {
            (Some(context), _) => self.turn(Arc::clone(context)),
            (None, Some(session)) => self.host_turn(Some(session)),
            (None, None) => self.program_turn(),
        }
    }

    /// A host's turn for a held completion's run: in the context of the run that deferred its ask (EXEC-FIELD-3).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn requester_turn(&self, requester: &crate::os_host::completion::Requester) -> Turn<'_> {
        self.turn_of(&requester.context)
    }

    /// A host's turn in the program session, whatever session its thread entered (P-058 step 11 port step 2b): a host
    /// names the program session by value, as it names a tab's with [`Self::host_turn`].
    pub fn program_turn(&self) -> Turn<'_> {
        let root = ThreadEntry::Session(self.enter_program_session());
        let context = self.thread_context();
        Turn::born(self, Frame { context, tick: self.step_is_tick(), detached: self.thread_detached() }, Some(root))
    }
}

impl<'k> Turn<'k> {
    fn born(kernel: &'k RuntimeKernel, first: Frame, root: Option<ThreadEntry>) -> Self {
        Turn { kernel, first: Some(first), frames: RefCell::new(Nested::new()), _root: root, bridged: false, _acting: None }
    }

    /// Migration only: a turn built from what a thread's installed frames say.
    pub(super) fn of_thread(kernel: &'k RuntimeKernel) -> Self {
        Turn { kernel, first: None, frames: RefCell::new(Nested::new()), _root: None, bridged: true, _acting: None }
    }

    /// The kernel this turn runs on.
    pub fn kernel(&self) -> &'k RuntimeKernel {
        self.kernel
    }

    /// This turn's work as it steps on `other`, a kernel of the same program: the same context, on that kernel.
    pub(crate) fn on<'o>(&self, other: &'o RuntimeKernel) -> Turn<'o> {
        if self.bridged {
            return other.turn_here();
        }
        let frame = self.innermost(Frame::clone);
        if std::ptr::eq(other, self.kernel) {
            return Turn::born(other, frame, None);
        }
        let root = ThreadEntry::Frame(other.push_context(Arc::clone(&frame.context), frame.tick, frame.detached));
        Turn::born(other, frame, Some(root))
    }

    /// This turn's work as `process` steps it, on the same kernel (P-058 W16): the same context, entered under that
    /// process, so the step's frames and scratch are the process's, as a scheduler kernel's were.
    pub(crate) fn acting_as(&self, process: crate::kernel::process::ProcessId) -> Turn<'k> {
        let acting = Some(self.kernel.act_as(process));
        if self.bridged {
            let mut turn = self.kernel.turn_here();
            turn._acting = acting;
            return turn;
        }
        let frame = self.innermost(Frame::clone);
        let root = ThreadEntry::Frame(self.kernel.push_context(Arc::clone(&frame.context), frame.tick, frame.detached));
        let mut turn = Turn::born(self.kernel, frame, Some(root));
        turn._acting = acting;
        turn
    }

    fn innermost<R>(&self, read: impl FnOnce(&Frame) -> R) -> R {
        if self.bridged {
            let kernel = self.kernel;
            return read(&Frame { context: kernel.thread_context(), tick: kernel.step_is_tick(), detached: kernel.thread_detached() });
        }
        let frames = self.frames.borrow();
        read(frames.last().or(self.first.as_ref()).expect("a turn always holds a context"))
    }

    fn push(&self, context: Arc<RunContext>, tick: bool, detached: bool) -> TurnFrame<'_> {
        let context = if !context.seam && self.on_seam() { Arc::new(RunContext { seam: true, ..context.copied() }) } else { context };
        let thread = ThreadEntry::Frame(self.kernel.push_context(Arc::clone(&context), tick, detached));
        self.push_entered(context, tick, detached, thread)
    }

    /// Hold `context` as this turn's innermost, `thread` being the same entry on the thread's frames.
    fn push_entered(&self, context: Arc<RunContext>, tick: bool, detached: bool, thread: ThreadEntry) -> TurnFrame<'_> {
        let mut frames = self.frames.borrow_mut();
        let depth = frames.len();
        frames.push(Frame { context, tick, detached });
        TurnFrame { frames: &self.frames, depth, _thread: thread }
    }

    /// Step a unit in `context` until the guard drops: it writes the scratch of the run it is inside and steps on the seam
    /// when that run does.
    pub(crate) fn enter_unit(&self, context: Arc<RunContext>) -> TurnUnit<'_> {
        let detached = self.thread_detached();
        let thread = self.kernel.enter_unit(context);
        if self.bridged {
            return TurnUnit { frames: None, _thread: thread };
        }
        let mut frames = self.frames.borrow_mut();
        let depth = frames.len();
        frames.push(Frame { context: Arc::clone(&thread.context), tick: false, detached });
        TurnUnit { frames: Some((&self.frames, depth)), _thread: thread }
    }

    /// The context this turn steps in now.
    pub(crate) fn thread_context(&self) -> Arc<RunContext> {
        if self.bridged {
            return self.kernel.thread_context();
        }
        self.innermost(|frame| Arc::clone(&frame.context))
    }

    /// The session this turn steps in; `None` is the program session.
    pub fn thread_session(&self) -> Option<Arc<str>> {
        if self.bridged {
            return self.kernel.thread_session();
        }
        self.innermost(|frame| frame.context.session.clone())
    }

    /// The viewer the program-session step this turn runs works for, when one asked for it.
    pub(crate) fn thread_asker(&self) -> Option<Arc<str>> {
        if self.bridged {
            return self.kernel.thread_asker();
        }
        self.innermost(|frame| frame.context.asker.clone())
    }

    /// Who asked for the work this turn runs: the session it is in, else the viewer its program-session step works for.
    pub fn asking_session(&self) -> Option<Arc<str>> {
        self.thread_session().or_else(|| self.thread_asker())
    }

    /// Whether the work this turn steps is on the store seam (EXEC-STORE-4, EXEC-IDENTITY-1).
    pub(crate) fn on_seam(&self) -> bool {
        if self.bridged {
            return self.kernel.on_seam();
        }
        self.innermost(|frame| frame.context.seam)
    }

    /// Whether the work this turn steps is detached: nobody awaits its cascade (EXEC-CONC-11).
    pub(crate) fn thread_detached(&self) -> bool {
        if self.bridged {
            return self.kernel.thread_detached();
        }
        self.innermost(|frame| frame.detached)
    }

    /// Whether the step this turn runs is the program's own, on no viewer's behalf (EXEC-FIELD-1, EXEC-FIELD-4).
    pub(crate) fn program_step(&self) -> bool {
        if self.bridged {
            return self.kernel.program_step();
        }
        self.innermost(|frame| frame.context.program_step)
    }

    /// Whether the step this turn runs is a tick's.
    pub(crate) fn step_is_tick(&self) -> bool {
        if self.bridged {
            return self.kernel.step_is_tick();
        }
        self.innermost(|frame| frame.tick)
    }

    /// The identity of the run this turn drives.
    pub(crate) fn run_identity(&self) -> Option<Arc<RunIdentity>> {
        if self.bridged {
            return self.kernel.run_identity();
        }
        self.innermost(|frame| frame.context.identity.clone())
    }

    /// The ledger of the step this turn's unit runs in.
    pub(crate) fn step_handle(&self) -> Option<StepHandle> {
        if self.bridged {
            return self.kernel.step_handle();
        }
        self.innermost(|frame| frame.context.step.clone())
    }

    /// The port as the step this turn's unit runs in sees it.
    pub(crate) fn step_io(&self) -> IoPort {
        self.kernel.io.view(self.step_handle())
    }

    /// What the work this turn steps writes while it runs.
    pub(crate) fn scratch(&self) -> Arc<RunScratch> {
        if self.bridged {
            return self.kernel.scratch();
        }
        self.innermost(|frame| Arc::clone(&frame.context.scratch))
    }

    /// Step in this turn's context changed by `change` until the guard drops.
    /// Migration only: a bridged turn enters on its thread exactly as the kernel did; it reads the thread back.
    fn bridged_entry(&self, entry: ThreadEntry) -> TurnFrame<'_> {
        TurnFrame { frames: &self.frames, depth: self.frames.borrow().len(), _thread: entry }
    }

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
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Run(self.kernel.enter_context(context)));
        }
        let detached = context.carried.get_or_init(|| Carried { detached: self.thread_detached() }).detached;
        let thread = ThreadEntry::Run(self.kernel.enter_context(context));
        self.push_entered(Arc::new(context.copied()), false, detached, thread)
    }

    /// Step detached work until the guard drops: its deliveries to other owners are sent, not awaited.
    pub fn enter_detached(&self) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Detached(self.kernel.enter_detached()));
        }
        self.enter_changed_as(false, true, |_| {})
    }

    /// Step as the program (`true`) or not (`false`) until the guard drops.
    pub(crate) fn enter_program_step(&self, program_step: bool) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Frame(self.kernel.enter_program_step(program_step)));
        }
        self.enter_changed(false, |context| context.program_step = program_step)
    }

    /// Step as a tick's run until the guard drops.
    pub(crate) fn enter_tick_step(&self) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Frame(self.kernel.enter_tick_step()));
        }
        self.enter_changed(true, |_| {})
    }

    /// Step in `session` until the guard drops (EXEC-DIST-9).
    pub fn enter_session(&self, session: &str) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Session(self.kernel.enter_session(session)));
        }
        let session: Arc<str> = Arc::from(session);
        self.enter_changed(false, |context| context.session = Some(session))
    }

    /// Step in the program session until the guard drops (EXEC-DIST-9).
    pub(crate) fn enter_program_session(&self) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Session(self.kernel.enter_program_session()));
        }
        self.enter_changed(false, |context| context.session = None)
    }

    /// Who asked for the program-session step this turn runs, until the guard drops.
    pub(crate) fn enter_asker(&self, asker: Option<Arc<str>>) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Frame(self.kernel.enter_asker(asker)));
        }
        self.enter_changed(false, |context| context.asker = asker)
    }

    /// Step work that belongs to no viewer until the guard drops (EXEC-STORE-4, EXEC-IDENTITY-1).
    pub(crate) fn enter_store_seam(&self) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Frame(self.kernel.enter_store_seam()));
        }
        self.enter_changed(false, |context| context.seam = true)
    }

    /// Step as `identity` until the guard drops.
    pub(crate) fn enter_run_identity(&self, identity: Arc<RunIdentity>) -> TurnFrame<'_> {
        if self.bridged {
            return self.bridged_entry(ThreadEntry::Frame(self.kernel.enter_run_identity(identity)));
        }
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

    // P-058 step 11, one identity: a turn steps in the context it was given, whatever its thread entered after, and two
    // turns on one thread keep their own.
    #[test]
    fn a_turn_reads_its_own_context_whatever_its_thread_entered() {
        let kernel = kernel();
        let (a, b) = (kernel.host_turn(Some("a")), kernel.host_turn(Some("b")));
        let _host = kernel.enter_session("entered-on-the-thread");
        assert_eq!(b.thread_session().as_deref(), Some("b"), "a turn read a session its thread entered after its birth");
        assert_eq!(a.thread_session().as_deref(), Some("a"), "one turn read another's session");
    }

    // P-058 step 11 port step 2b: a program turn steps in the program session even on a thread that entered a tab's.
    #[test]
    fn a_program_turn_steps_in_the_program_session_whatever_its_thread_entered() {
        let kernel = kernel();
        let _host = kernel.enter_session("entered-on-the-thread");
        let program = kernel.program_turn();
        assert!(program.thread_session().is_none(), "a program turn read the session its thread entered");
        assert_eq!(kernel.host_turn(Some("b")).thread_session().as_deref(), Some("b"), "control: a tab's turn names its own");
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
