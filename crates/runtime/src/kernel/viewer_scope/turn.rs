//! A turn: the kernel and the context its work steps in, held by whoever drives that work and handed down by reference.
//! What a step reads of who it steps for it reads from its turn, never from the thread it happens to run on.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::{Carried, PostedTo, RunContext, SelfSteps};
use orbital_core_base::schema::types::StepOwner;
use crate::kernel::viewer_dispatch::ViewerThread;
use crate::kernel::resumable::StepHandle;
use crate::kernel::run_scratch::RunScratch;
use crate::kernel::{identity_session::RunIdentity, IoPort, RuntimeKernel};
use crate::kernel::process::ProcessId;
use crate::kernel::program_snapshot::ProgramSnapshot;
use core::cell::OnceCell;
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
    /// The frame only names the operation the work belongs to: it enters no run, so it changes nothing a turn decides.
    names_op: bool,
}

/// The program snapshots a turn has read, oldest first: it gains one only after a publish replaced the last.
struct HeldProgram {
    snapshot: Arc<ProgramSnapshot>,
    newer: OnceCell<Box<HeldProgram>>,
}

impl HeldProgram {
    fn of(kernel: &RuntimeKernel) -> Self {
        HeldProgram { snapshot: kernel.program(), newer: OnceCell::new() }
    }
}

/// The kernel as one piece of work sees it: the kernel ([`Turn::kernel`]) and the context that work steps in.
pub struct Turn<'k> {
    kernel: &'k RuntimeKernel,
    /// The program as this turn reads it ([`Turn::program`]), loaded on first read.
    program: OnceCell<HeldProgram>,
    /// The context the turn was born in.
    first: Frame,
    /// The contexts the work entered since, innermost last.
    frames: RefCell<Nested>,
    /// The mailbox message this turn runs; `None` for a turn no mailbox message made.
    mailbox: Option<Arc<crate::kernel::owners::MailboxTurn>>,
    /// The turn is the mailbox message's own, not a turn that carries it: a dispatch it starts steps in a scratch of its own.
    message_born: bool,
    /// The host answer this turn runs inside, when its host named one: a dispatch it sends names that answer.
    answering: Option<crate::kernel::process_drive::Answering>,
    /// The turn runs a dispatch a containment encloses ([`Turn::contain_dispatch`]): a dispatch it starts meanwhile is
    /// nested in that one.
    contained: Cell<bool>,
    /// The dispatch whose unit a panic unwound through while this turn ran it, for the containment to report.
    crashed: Cell<Option<u64>>,
    /// How many units this turn has entered and not yet left.
    units_entered: Cell<usize>,
    /// The turn starts a self step of its own process: an entry it starts is admitted.
    own_run: Cell<bool>,
    /// The dispatch whose rest the runner sent on from the mailbox message this turn runs (P-058 L4), and whether the
    /// message ended parked on a reply.
    rest: Cell<(Option<u64>, bool)>,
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
        Turn::born(self, Frame { context, tick: false, detached, names_op: false })
    }

    /// The turn of a viewer's dispatch run as `thread`.
    pub(crate) fn viewer_turn(&self, thread: &ViewerThread) -> Turn<'_> {
        let context = Arc::clone(&thread.context);
        let detached = context.is_detached();
        Turn::born(self, Frame { context, tick: false, detached, names_op: false })
    }

    /// The turn of `process`'s mailbox message, as a message of no particular kind: it names its process by value and
    /// enters nothing on the thread.
    #[cfg(test)]
    pub(crate) fn message_turn(&self, process: ProcessId) -> Turn<'_> {
        self.mailbox_turn(self.owners.plain_message(process))
    }

    /// The turn of the mailbox message `mailbox` names.
    pub(crate) fn mailbox_turn(&self, mailbox: Arc<crate::kernel::owners::MailboxTurn>) -> Turn<'_> {
        let context = Arc::new(RunContext::default());
        let mut turn = Turn::born(self, Frame { context, tick: false, detached: false, names_op: false });
        turn.mailbox = Some(mailbox);
        turn.message_born = true;
        turn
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
        Turn::born(self, Frame { context, tick: false, detached: false, names_op: false })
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
        let turn = match (asker.context(), asker.session()) {
            (Some(context), _) => self.turn(Arc::new(context.apart())),
            (None, Some(session)) => self.host_turn(Some(session)),
            (None, None) => self.program_turn(),
        };
        match asker.answering() {
            Some(answering) => turn.answering(answering),
            None => turn,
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
        Turn::born(self, Frame { context, tick: false, detached: false, names_op: false })
    }
}

/// Whether the outside request `posted_to` records addressed `trait_name`.
pub(crate) fn addresses(posted_to: Option<&Arc<[String]>>, trait_name: &str) -> bool {
    posted_to.is_some_and(|traits| traits.iter().any(|named| named == trait_name))
}

/// Program authority of a step of `trait_name`, the one rule every reader calls: a trait an outside request addressed is
/// judged as that caller; else its declared `stepOwner` decides; else what the turn recorded.
pub(crate) fn step_authority_of(posted_to: Option<&Arc<[String]>>, trait_name: Option<&str>, declared: Option<StepOwner>, recorded: bool) -> bool {
    if trait_name.is_some_and(|trait_name| addresses(posted_to, trait_name)) {
        return false;
    }
    declared.map_or(recorded, |owner| owner == StepOwner::Program)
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
        Turn { kernel, program: OnceCell::new(), first, frames:RefCell::new(Nested::new()), mailbox: None, message_born: false, answering: None, contained: Cell::new(false), crashed: Cell::new(None), units_entered: Cell::new(0), own_run: Cell::new(false), rest: Cell::new((None, false)) }
    }

    /// This turn as the work of the mailbox message `mailbox`.
    pub(crate) fn in_message(mut self, mailbox: Option<Arc<crate::kernel::owners::MailboxTurn>>) -> Self {
        self.mailbox = mailbox;
        self
    }

    /// This turn as work its host does while it answers `ask`: a dispatch it sends names that answer.
    pub fn answering(mut self, ask: &crate::kernel::process_drive::Answering) -> Self {
        self.answering = Some(ask.clone());
        self
    }

    /// The host answer this turn runs inside.
    pub(crate) fn answered(&self) -> Option<&crate::kernel::process_drive::Answering> {
        self.answering.as_ref()
    }

    /// The mailbox message this turn runs.
    pub(crate) fn mailbox(&self) -> Option<&Arc<crate::kernel::owners::MailboxTurn>> {
        self.mailbox.as_ref()
    }

    /// `turn`, a turn of another run, as the work of this turn's message and answer.
    pub fn carrying<'o>(&self, mut turn: Turn<'o>) -> Turn<'o> {
        turn.mailbox = self.mailbox.clone();
        turn.answering = self.answering.clone();
        turn.contained.set(self.contained.get());
        turn
    }

    /// A turn of the same message and answer stepping in `context`: work this turn hands to a turn of its own.
    pub(crate) fn sibling(&self, context: Arc<RunContext>) -> Turn<'k> {
        let detached = context.is_detached();
        let mut turn = Turn::born(self.kernel, Frame { context, tick: false, detached, names_op: false });
        turn.mailbox = self.mailbox.clone();
        turn.answering = self.answering.clone();
        turn.contained.set(self.contained.get());
        turn
    }

    /// A turn of the same message and answer in the program session.
    pub(crate) fn program_sibling(&self) -> Turn<'k> {
        self.sibling(Arc::new(RunContext::default()))
    }

    /// A turn of the same message and answer stepping in `context` when it carries one, else in the program session.
    pub(crate) fn message_context_sibling(&self, context: &Arc<RunContext>) -> Turn<'k> {
        *context.run_scratch().dispatch_now.write() = context.now;
        *context.run_scratch().dispatch_locale.write() = context.locale().cloned();
        self.sibling(Arc::clone(context))
    }

    /// Record that a panic unwound through a unit of `dispatch` this turn ran, for its containment to report.
    pub(crate) fn note_crash(&self, dispatch: u64) {
        match &self.mailbox {
            Some(mailbox) => mailbox.note_crash(dispatch),
            None => self.crashed.set(Some(dispatch)),
        }
    }

    /// A guard that, dropped while a panic unwinds, names `dispatch` as the one whose host answer it was.
    pub(crate) fn answer_unwound(&self, dispatch: u64) -> AnswerUnwound<'_, 'k> {
        AnswerUnwound(self, dispatch)
    }

    /// The dispatch a panic unwound through, taken.
    pub(crate) fn take_crash(&self) -> Option<u64> {
        match &self.mailbox {
            Some(mailbox) => mailbox.take_crash(),
            None => self.crashed.take(),
        }
    }

    /// Mark this turn as running a contained dispatch until the guard drops; `None` when it already does.
    pub(crate) fn contain(&self) -> Option<Containing<'_>> {
        (!self.contained.replace(true)).then_some(Containing(&self.contained))
    }

    /// Whether this turn runs a dispatch a containment encloses.
    pub(crate) fn contained(&self) -> bool {
        self.contained.get()
    }

    /// The kernel this turn runs on.
    pub fn kernel(&self) -> &'k RuntimeKernel {
        self.kernel
    }

    /// The program this turn reads: loaded once, and again only after a publish replaced what it holds, so a lazy
    /// orbital loaded in the middle of the turn, by this turn or another, is seen. An earlier borrow stays on its snapshot.
    pub(crate) fn program(&self) -> &Arc<ProgramSnapshot> {
        let mut held = self.program.get_or_init(|| HeldProgram::of(self.kernel));
        while held.snapshot.is_superseded() {
            held = held.newer.get_or_init(|| Box::new(HeldProgram::of(self.kernel)));
        }
        &held.snapshot
    }

    /// This turn's work as it steps on `other`, a kernel of the same program: the same context, on that kernel.
    pub(crate) fn on<'o>(&self, other: &'o RuntimeKernel) -> Turn<'o> {
        let frame = self.innermost(Frame::clone);
        let mut turn = Turn::born(other, frame);
        turn.mailbox = self.mailbox.clone();
        turn.answering = self.answering.clone();
        turn.contained.set(self.contained.get());
        turn
    }

    /// The mailbox message this turn runs leaves the dispatch `dispatch` as its rest, parked on a reply when `parked`.
    pub(crate) fn note_rest(&self, dispatch: u64, parked: bool) {
        self.rest.set((Some(dispatch), parked));
    }

    /// The mailbox message this turn runs ended parked on a store call's reply.
    pub(crate) fn note_store_call_parked(&self) {
        self.rest.set((self.rest.get().0, true));
    }

    /// The rest the message this turn ran left, and whether it ended parked.
    pub(crate) fn rest(&self) -> (Option<u64>, bool) {
        self.rest.get()
    }

    /// The process this turn acts as: the one whose message it runs.
    pub(crate) fn acting(&self) -> Option<ProcessId> {
        self.own_mailbox().map(|mailbox| mailbox.process.clone())
    }

    /// Admit a dispatch entry on this turn: the kernel's rule ([`RuntimeKernel::admit_entry`]), and always for the turn's
    /// own work run in place.
    pub(crate) fn admit_entry(&self) -> Result<(), crate::kernel::KernelError> {
        if self.own_run.get() {
            return Ok(());
        }
        if self.inside_unit() && !self.nested_here() {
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
        self.frames.borrow().iter().any(|frame| !frame.names_op) || self.units_entered.get() > 0
    }

    /// Whether a dispatch this turn starts writes the scratch this turn steps in: a host's turn is born in the run it
    /// starts; a mailbox message's turn starts each run apart, unless it entered a frame or unit of a run.
    pub(in crate::kernel) fn starts_in_its_scratch(&self) -> bool {
        !self.message_born || self.entered_past_birth()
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
        frames.push(Frame { context, tick, detached, names_op: false });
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
        frames.push(Frame { context, tick: false, detached, names_op: false });
        self.units_entered.set(self.units_entered.get() + 1);
        TurnUnit { frames: &self.frames, entered: &self.units_entered, depth, kernel: self.kernel, scratch }
    }

    /// The context of a unit this turn is about to enter ([`RunContext::unit`]), holding the scratch of the run it steps in.
    pub(crate) fn unit_context(&self, session: Option<Arc<str>>, asker: Option<Arc<str>>, identity: Option<Arc<RunIdentity>>, program_step: bool, seam: bool) -> RunContext {
        let (now, locale) = self.stamp();
        RunContext { session, asker, identity, program_step, seam, now: Some(now), locale: locale.map(Arc::new), op: self.thread_op(), self_steps: self.thread_self_steps(), posted_to: self.thread_posted_to(), ..RunContext::with_scratch(self.scratch()) }
    }

    /// The traits the outside request this work serves addressed.
    pub(crate) fn thread_posted_to(&self) -> PostedTo {
        self.innermost(|frame| frame.context.posted_to.clone())
    }

    /// This turn as the work of an outside caller's request addressed to `posted_to`; `None` leaves it as it is.
    pub fn posted_to(mut self, posted_to: Option<Arc<[String]>>) -> Self {
        if posted_to.is_some() {
            self.first.context = Arc::new(RunContext { posted_to, ..self.first.context.copied() });
        }
        self
    }

    /// [`Self::posted_to`] until the guard drops.
    pub(crate) fn enter_posted_to(&self, posted_to: Arc<[String]>) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.posted_to = Some(posted_to))
    }

    /// Whether a step of `trait_name` holds program authority ([`step_authority_of`]).
    pub(crate) fn step_authority(&self, trait_name: Option<&str>, declared: Option<StepOwner>, recorded: bool) -> bool {
        step_authority_of(self.thread_posted_to().as_ref(), trait_name, declared, recorded)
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

    /// The operation the work this turn steps belongs to.
    pub(crate) fn thread_op(&self) -> Option<super::OpId> {
        self.innermost(|frame| frame.context.op())
    }

    /// The delivery chain the work this turn steps belongs to (EXEC-INBOUND-1).
    pub(crate) fn thread_lineage(&self) -> Option<Arc<crate::kernel::mount_barrier::MountLineage>> {
        self.innermost(|frame| frame.context.lineage.clone())
    }

    /// Where the client dispatch this turn works for collects its self steps.
    pub(crate) fn thread_self_steps(&self) -> Option<SelfSteps> {
        self.innermost(|frame| frame.context.self_steps.clone())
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

    /// The context a store driver's run starts in for the ask `asking` makes: the store's own process (EXEC-STORE-4),
    /// whose `@user` is the program with no viewer, whoever asked.
    pub(in crate::kernel) fn store_driver_context(&self, asking: &RunContext) -> RunContext {
        RunContext { identity: Some(self.store_driver_identity()), ..asking.of_store_driver() }
    }

    /// Step detached work until the guard drops: its deliveries to other owners are sent, not awaited.
    pub fn enter_detached(&self) -> TurnFrame<'_> {
        self.enter_changed_as(false, true, |_| {})
    }

    /// Step as the program (`true`) or not (`false`) until the guard drops.
    pub(crate) fn enter_program_step(&self, program_step: bool) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.program_step = program_step)
    }

    /// Collect the self steps of runs started until the guard drops into `steps`.
    pub(crate) fn enter_collecting(&self, steps: SelfSteps) -> TurnFrame<'_> {
        self.enter_changed(false, |context| context.self_steps = Some(steps))
    }

    /// Step as a tick's run until the guard drops.
    pub(crate) fn enter_tick_step(&self) -> TurnFrame<'_> {
        self.enter_changed(true, |_| {})
    }

    /// Step as the run of a tick no session owns until the guard drops (EXEC-DIST-9).
    pub(crate) fn enter_viewerless_tick_step(&self, program_step: bool) -> TurnFrame<'_> {
        self.enter_changed(true, |context| {
            context.program_step = program_step;
            context.seam = true;
        })
    }

    /// Step as work of the operation `op` until the guard drops.
    pub fn enter_op(&self, op: super::OpId) -> TurnFrame<'_> {
        let (tick, detached) = (self.step_is_tick(), self.thread_detached());
        let mut context = self.thread_context().copied();
        context.op = Some(op);
        let mut frames = self.frames.borrow_mut();
        let depth = frames.len();
        frames.push(Frame { context: Arc::new(context), tick, detached, names_op: true });
        TurnFrame { frames: &self.frames, depth }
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
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config())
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
        let turn = kernel.message_turn(ProcessId::viewer("s"));
        assert_eq!(turn.acting(), Some(ProcessId::viewer("s")));
        assert!(!turn.inside_unit());
        {
            let _unit = turn.enter_unit(Arc::new(super::super::RunContext::unit(None, None, None, false, false)));
            assert!(turn.inside_unit());
        }
        assert!(!turn.inside_unit());
        assert!(kernel.host_turn(None).acting().is_none(), "control: a turn no message made acts as no process");
    }

    // A thread running a message does not make the turns it builds that message's: only a turn born of it carries it.
    #[test]
    fn a_turn_acts_as_its_message_whatever_thread_builds_it() {
        use crate::kernel::process::ProcessId;
        let kernel = kernel();
        let message = kernel.message_turn(ProcessId::viewer("s"));
        let mailbox = message.mailbox().cloned();
        let on_other = std::thread::scope(|scope| scope.spawn(|| kernel.program_turn().in_message(mailbox).acting()).join().unwrap());
        assert_eq!(on_other, Some(ProcessId::viewer("s")), "the identity travels with the turn");
        assert!(kernel.program_turn().acting().is_none(), "control: a fresh turn on the thread that built the message turn acts as nobody");
    }

    #[test]
    fn a_turn_holds_one_program_until_a_publish_replaces_it() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let first = Arc::clone(turn.program());
        assert!(Arc::ptr_eq(&first, turn.program()));
        kernel.publish_program(first.next());
        assert!(!Arc::ptr_eq(&first, turn.program()), "a turn missed a publish made while it ran");
        assert!(Arc::ptr_eq(turn.program(), &kernel.program()));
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

/// Held while a host answers a dispatch's ask: a panic unwinding through it names that dispatch as the crashed one.
pub(crate) struct AnswerUnwound<'t, 'k>(&'t Turn<'k>, u64);

impl Drop for AnswerUnwound<'_, '_> {
    fn drop(&mut self) {
        if crate::kernel::dispatch_run::unwinding() {
            self.0.note_crash(self.1);
        }
    }
}

/// A turn running a contained dispatch; dropping it ends the containment.
pub(crate) struct Containing<'t>(&'t Cell<bool>);

impl Drop for Containing<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// A turn running its own process's work in place; dropping it puts back what the turn had.
pub(crate) struct OwnRun<'t>(&'t Cell<bool>, bool);

impl Drop for OwnRun<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}
