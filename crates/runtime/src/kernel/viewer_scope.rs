//! Who is viewing: the session, locale, theme, and which rows they may read.

use super::*;

mod turn;
pub use turn::{Turn, TurnFrame};

const SCRATCH_PREFIX: &str = "scratch-";

/// Who a dispatch runs for: the session it was started in and the viewer that asked for it. The run carries it from
/// its start and steps in it wherever and whenever it is driven, so a dispatch resumed on another thread, or by a
/// completion, is still that viewer's (EXEC-DIST-9, EXEC-FIELD-3).
#[derive(Default)]
pub(crate) struct RunContext {
    session: Option<Arc<str>>,
    asker: Option<Arc<str>>,
    /// Taken when the run is first driven, not built.
    carried: std::sync::OnceLock<Carried>,
    /// The run's open peak window, closed with the run (P-049).
    peak: Option<super::dispatch_run::DispatchPeak>,
    /// The host scope open on the thread that started the run ([`RuntimeKernel::open_host_scope`]): a unit the run calls
    /// another owner for has its asks answered there.
    host: Option<super::owners::HostHandle>,
    /// The run steps one unit another owner called this kernel for: it is that owner's dispatch, not one of its own.
    called: bool,
    /// Who the run steps as, fixed when it starts (EXEC-FIELD-3); a called unit steps as its caller. `None` for a context
    /// no run has fixed one for yet.
    identity: Option<Arc<super::identity_session::RunIdentity>>,
    /// The keyed asks the run is parked on, held as its own until it resumes or is dropped.
    asks: Option<super::identity_session::AskHold>,
    /// The run is a program-session step's, or continues one: it steps as the program (EXEC-FIELD-3, EXEC-FIELD-4).
    program_step: bool,
    /// The run steps on the seam, for no viewer: its `@user` is the anonymous viewer (EXEC-IDENTITY-1).
    seam: bool,
    /// The dispatch's one `now` when the context was sent or called (EXEC-QUEUE-4).
    now: f64,
    /// The dispatch's locale when the context was sent or called.
    locale: Option<String>,
    /// The ledger of the step the unit runs in: the asks the unit makes are journaled in it. A context a host keeps, or a
    /// delivery's, holds none; the step that enters it mints its own.
    step: Option<super::resumable::StepHandle>,
    /// What the run writes while it steps; the run owns it, so it follows the run to whichever thread drives it.
    scratch: Arc<super::run_scratch::RunScratch>,
}

impl std::fmt::Debug for RunContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunContext")
            .field("session", &self.session)
            .field("asker", &self.asker)
            .field("carried", &self.carried)
            .field("peak", &self.peak)
            .field("host", &self.host.is_some())
            .field("called", &self.called)
            .field("identity", &self.identity)
            .field("program_step", &self.program_step)
            .field("seam", &self.seam)
            .field("now", &self.now)
            .field("locale", &self.locale)
            .finish()
    }
}

/// The detachment (EXEC-CONC-11) a run steps in.
#[derive(Debug, Clone, Default)]
struct Carried {
    detached: bool,
}

impl RunContext {
    /// The session the run steps in; `None` for the program session.
    pub(crate) fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The session the run steps in, as held; `None` for the program session.
    pub(crate) fn session_held(&self) -> Option<&Arc<str>> {
        self.session.as_ref()
    }

    /// What the run writes while it steps, whichever thread drives it.
    pub(crate) fn run_scratch(&self) -> &Arc<super::run_scratch::RunScratch> {
        &self.scratch
    }

    /// Who asked for the program-session step the run continues; `None` outside one.
    pub(crate) fn asker(&self) -> Option<&Arc<str>> {
        self.asker.as_ref()
    }

    /// Whether the step the run was started from, or resumes, is the program's own.
    pub(crate) fn program_step(&self) -> bool {
        self.program_step
    }

    /// The viewer a program seed of the run steps for: its session, else who asked for it.
    pub(crate) fn viewer(&self) -> Option<Arc<str>> {
        self.session.clone().or_else(|| self.asker.clone())
    }

    /// Fix the run as detached unless it already carries a detachment.
    pub(crate) fn carry_detached(&self) {
        let _ = self.carried.get_or_init(|| Carried { detached: true });
    }

    pub(crate) fn hold_peak(&mut self, peak: super::dispatch_run::DispatchPeak) {
        self.peak = Some(peak);
    }

    pub(crate) fn hold_asks(&mut self, asks: Option<super::identity_session::AskHold>) {
        self.asks = asks;
    }

    pub(crate) fn take_asks(&mut self) -> Option<super::identity_session::AskHold> {
        self.asks.take()
    }

    pub(crate) fn peak_key(&self) -> Option<(usize, u64)> {
        self.peak.as_ref().map(super::dispatch_run::DispatchPeak::key)
    }

    /// A context holding `scratch` and nothing else: building one from [`Default`] would mint a scratch only to drop it.
    pub(crate) fn with_scratch(scratch: Arc<super::run_scratch::RunScratch>) -> Self {
        RunContext {
            session: None,
            asker: None,
            carried: std::sync::OnceLock::new(),
            peak: None,
            host: None,
            called: false,
            identity: None,
            asks: None,
            program_step: false,
            seam: false,
            now: 0.0,
            locale: None,
            step: None,
            scratch,
        }
    }

    /// The context one unit steps in: its session and asker, who the run steps as, and the role of the unit itself.
    pub(crate) fn unit(session: Option<Arc<str>>, asker: Option<Arc<str>>, identity: Option<Arc<super::identity_session::RunIdentity>>, program_step: bool, seam: bool) -> Self {
        RunContext { session, asker, identity, program_step, seam, ..RunContext::default() }
    }

    /// This context as the unit of the step `step` names runs in it.
    pub(crate) fn in_step(self, step: Option<super::resumable::StepHandle>) -> Self {
        RunContext { step, ..self }
    }

    /// The ledger of the step this context's unit runs in.
    pub(crate) fn step(&self) -> Option<&super::resumable::StepHandle> {
        self.step.as_ref()
    }

    /// This context as the run of a unit another owner called this kernel for (`called`) or of a delivery it sent: the
    /// sender's viewer, host scope, step, stamp and locale, with `identity` fixed. A delivery's run is a dispatch of its own,
    /// observed as one.
    pub(crate) fn as_run(&self, called: bool, identity: Arc<super::identity_session::RunIdentity>) -> Self {
        RunContext { carried: std::sync::OnceLock::new(), called, identity: Some(identity), step: None, ..self.copied() }
    }

    /// This context as a host's turn for a viewer's dispatch enters it: the viewer, the sending thread's `detached` and who
    /// it stepped as, on no seam and as no program step.
    pub(crate) fn viewer_entry(&self, detached: bool) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried { detached });
        RunContext { carried, host: None, called: false, program_step: false, seam: false, step: None, ..self.copied() }
    }

    /// This context for the completion of an ask this thread's step makes, detachment included.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn for_ask(&self, identity: Arc<super::identity_session::RunIdentity>, detached: bool) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried { detached });
        RunContext { carried, host: None, called: false, identity: Some(identity), step: None, ..self.copied() }
    }

    /// This context with a scratch of its own, holding the stamp and locale the one it had held: a run another thread steps
    /// (a store driver's pass, the first message of its frame) never writes the scratch of the run that asked, whose
    /// other passes step at the same time.
    pub(super) fn with_own_scratch(&mut self) {
        let own = super::run_scratch::RunScratch::default();
        *own.dispatch_now.write() = *self.scratch.dispatch_now.read();
        *own.dispatch_locale.write() = self.scratch.dispatch_locale.read().clone();
        self.scratch = Arc::new(own);
    }

    /// Every field but the run's own peak window and asks, the detachment as it stands.
    fn copied(&self) -> Self {
        let carried = std::sync::OnceLock::new();
        if let Some(held) = self.carried.get() {
            let _ = carried.set(held.clone());
        }
        RunContext {
            session: self.session.clone(),
            asker: self.asker.clone(),
            carried,
            peak: None,
            host: self.host.clone(),
            called: self.called,
            identity: self.identity.clone(),
            asks: None,
            program_step: self.program_step,
            seam: self.seam,
            now: self.now,
            locale: self.locale.clone(),
            step: self.step.clone(),
            scratch: Arc::clone(&self.scratch),
        }
    }

    /// The context of work no viewer and no awaiting dispatch asked for: its cascade is nobody's answer (EXEC-CONC-11).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn detached() -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried { detached: true });
        RunContext { carried, ..RunContext::default() }
    }

    /// This context as a completion resumes it: stepping in `session` for `asker`, as the step that made the ask did,
    /// with the run's identity, detachment (`detached` when the run carries none yet), and the `program_step` and `seam`
    /// of that step. It holds no host scope, peak window or ask: it is a value a host keeps and enters again.
    pub(crate) fn resumed_as(&self, session: Option<Arc<str>>, asker: Option<Arc<str>>, program_step: bool, seam: bool, detached: bool) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(self.carried.get().cloned().unwrap_or(Carried { detached }));
        RunContext { session, asker, carried, peak: None, host: None, called: self.called, identity: self.identity.clone(), asks: None, program_step: self.program_step || program_step, seam: self.seam || seam, now: self.now, locale: self.locale.clone(), step: None, scratch: Arc::clone(&self.scratch) }
    }

    pub(crate) fn seam(&self) -> bool {
        self.seam
    }

    pub(crate) fn now(&self) -> f64 {
        self.now
    }

    pub(crate) fn locale(&self) -> Option<&String> {
        self.locale.as_ref()
    }

    pub(crate) fn host(&self) -> Option<&super::owners::HostHandle> {
        self.host.as_ref()
    }

    /// Whether the work the context carries is detached (EXEC-CONC-11).
    pub(crate) fn is_detached(&self) -> bool {
        self.carried.get().is_some_and(|carried| carried.detached)
    }

    /// This context stepping in `session` for `asker`, detached when nobody awaits its cascade (EXEC-CONC-11): itself
    /// when it already does, else a copy that does.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn stepping_as(self: &Arc<Self>, session: Option<Arc<str>>, asker: Option<Arc<str>>, detached: bool) -> Arc<Self> {
        if self.session == session && self.asker == asker && self.carried.get().is_some_and(|carried| carried.detached == detached) {
            return Arc::clone(self);
        }
        let mut context = self.resumed_as(session, asker, false, false, detached);
        context.carried = std::sync::OnceLock::from(Carried { detached });
        Arc::new(context)
    }

    pub(crate) fn is_called(&self) -> bool {
        self.called
    }

    /// Who the run steps as; `None` for a context no run has fixed one for.
    pub(crate) fn identity(&self) -> Option<&Arc<super::identity_session::RunIdentity>> {
        self.identity.as_ref()
    }
}

/// A frame pushed inside a unit lives as long as its slot does.
type FrameSlot = Arc<()>;

/// A context installed on a thread, with whether it is a tick's run, until its guard drops.
pub(in crate::kernel) struct UnitFrame {
    thread: orbital_core_base::sync::ThreadKey,
    /// The kernel that installed it: one program's kernels share the stack.
    kernel: u64,
    context: Arc<RunContext>,
    /// The unit is a tick's run, never a seed writer's event entry.
    tick: bool,
    /// Nobody awaits the cascade the unit steps (EXEC-CONC-11).
    detached: bool,
    nested: Option<std::sync::Weak<()>>,
    /// A step is running in it ([`RuntimeKernel::enter_unit`]), not only a role the thread steps in.
    unit: bool,
}

/// The contexts installed on the threads of one program's kernels (a program kernel and the owner kernels forked from it),
/// innermost last: what a thread's step reads of who it steps for, and nothing else. Empty between units, when the
/// session a host entered is the only one.
#[derive(Default)]
pub(in crate::kernel) struct UnitStack {
    frames: RwLock<Vec<UnitFrame>>,
    /// The session a host entered on each thread by [`RuntimeKernel::enter_session`], put back by the entry that made it
    /// whichever thread drops it; read only where no context is installed on the thread, to start a run's context.
    host: RwLock<HashMap<orbital_core_base::sync::ThreadKey, Arc<str>>>,
    /// What a thread writes with no unit installed (a host's entry, before its run starts), by thread and kernel.
    entry: orbital_core_base::sync::Mutex<HashMap<(orbital_core_base::sync::ThreadKey, u64), Arc<super::run_scratch::RunScratch>>>,
}

impl UnitStack {
    /// The context of the innermost frame this thread holds, `None` between units.
    pub(in crate::kernel) fn innermost(&self) -> Option<Arc<RunContext>> {
        let frames = self.frames.read();
        let thread = orbital_core_base::sync::current_thread();
        frames.iter().rev().find(|frame| frame.thread == thread && frame.nested.as_ref().map_or(true, |slot| slot.strong_count() > 0)).map(|frame| Arc::clone(&frame.context))
    }

    /// The scratch of the innermost frame this thread holds, else the one the host's entry on this thread writes on `kernel`.
    pub(in crate::kernel) fn scratch(&self, kernel: u64) -> Arc<super::run_scratch::RunScratch> {
        let own = {
            let frames = self.frames.read();
            let thread = orbital_core_base::sync::current_thread();
            frames.iter().rev().find(|frame| frame.thread == thread && frame.kernel == kernel && frame.nested.as_ref().map_or(true, |slot| slot.strong_count() > 0)).map(|frame| Arc::clone(&frame.context.scratch))
        };
        match own {
            Some(scratch) => scratch,
            None => Arc::clone(self.entry.lock().entry((orbital_core_base::sync::current_thread(), kernel)).or_default()),
        }
    }

    /// The scratch the host's entry on this thread writes on `kernel`.
    pub(in crate::kernel) fn entry_scratch(&self, kernel: u64) -> Arc<super::run_scratch::RunScratch> {
        Arc::clone(self.entry.lock().entry((orbital_core_base::sync::current_thread(), kernel)).or_default())
    }

    /// Every scratch a unit installed now or a host's entry holds on `kernel`.
    pub(in crate::kernel) fn scratches(&self, kernel: u64) -> Vec<Arc<super::run_scratch::RunScratch>> {
        let mut all: Vec<Arc<super::run_scratch::RunScratch>> = Vec::new();
        let held = self.frames.read().iter().filter(|frame| frame.kernel == kernel && frame.nested.as_ref().map_or(true, |slot| slot.strong_count() > 0)).map(|frame| Arc::clone(&frame.context.scratch)).collect::<Vec<_>>();
        let entries = self.entry.lock().iter().filter(|((_, id), _)| *id == kernel).map(|(_, scratch)| Arc::clone(scratch)).collect::<Vec<_>>();
        for scratch in held.into_iter().chain(entries) {
            if !all.iter().any(|seen| Arc::ptr_eq(seen, &scratch)) {
                all.push(scratch);
            }
        }
        all
    }

    /// Whether this thread is running a step on `kernel` now.
    pub(in crate::kernel) fn inside(&self, kernel: u64) -> bool {
        let frames = self.frames.read();
        let thread = orbital_core_base::sync::current_thread();
        frames.iter().any(|frame| frame.unit && frame.kernel == kernel && frame.thread == thread)
    }

    /// Whether any thread is running a step on `kernel` now.
    pub(in crate::kernel) fn running(&self, kernel: u64) -> bool {
        self.frames.read().iter().any(|frame| frame.unit && frame.kernel == kernel)
    }

    /// Whether the innermost frame this thread holds steps detached work; `false` between units.
    pub(in crate::kernel) fn detached(&self) -> bool {
        let frames = self.frames.read();
        let thread = orbital_core_base::sync::current_thread();
        frames.iter().rev().find(|frame| frame.thread == thread && frame.nested.as_ref().map_or(true, |slot| slot.strong_count() > 0)).is_some_and(|frame| frame.detached)
    }

    /// The session of the innermost frame this thread holds, else the one a host entered here; `None` is the program
    /// session.
    pub(in crate::kernel) fn session(&self) -> Option<Arc<str>> {
        match self.innermost() {
            Some(context) => context.session.clone(),
            None => self.host_entry(),
        }
    }

    /// Whether the work this thread steps is on the store seam.
    pub(in crate::kernel) fn seam(&self) -> bool {
        self.innermost().is_some_and(|context| context.seam)
    }

    fn host_entry(&self) -> Option<Arc<str>> {
        self.host.read().get(&orbital_core_base::sync::current_thread()).cloned()
    }

    /// Enter `session` (`None`: no session) as the host's on `thread`; answers what it had entered.
    fn enter_host(&self, thread: orbital_core_base::sync::ThreadKey, session: Option<Arc<str>>) -> Option<Arc<str>> {
        let mut host = self.host.write();
        match session {
            Some(session) => host.insert(thread, session),
            None => host.remove(&thread),
        }
    }
}

/// A unit's context installed on its kernel until the guard drops.
pub(in crate::kernel) struct UnitGuard<'a> {
    stack: &'a UnitStack,
    thread: orbital_core_base::sync::ThreadKey,
    context: Arc<RunContext>,
}

impl Drop for UnitGuard<'_> {
    fn drop(&mut self) {
        let mut frames = self.stack.frames.write();
        if let Some(at) = frames.iter().rposition(|frame| frame.unit && frame.thread == self.thread && Arc::ptr_eq(&frame.context, &self.context)) {
            frames.remove(at);
        }
    }
}

/// A context installed on this thread (a step's role, a store seam, an asker or a session inside a unit) until it drops.
pub(crate) struct FrameGuard {
    slot: FrameSlot,
    stack: Arc<UnitStack>,
}

impl Drop for FrameGuard {
    fn drop(&mut self) {
        let held = {
            let mut frames = self.stack.frames.write();
            frames.iter().rposition(|frame| frame.nested.as_ref().is_some_and(|live| std::ptr::eq(live.as_ptr(), Arc::as_ptr(&self.slot)))).map(|at| frames.remove(at))
        };
        drop(held);
    }
}

/// A step's role as the program's, held until it drops (see [`RuntimeKernel::enter_program_step`]).
pub(crate) type ProgramStepGuard = FrameGuard;

/// What a host entered on this thread: a session, or a frame that changes who the thread steps for. A scratch session's
/// frames go with it.
pub struct SessionEntry {
    held: EntryHeld,
    scratch: Option<(Arc<super::session_life::SessionLives>, String)>,
}

impl SessionEntry {
    /// The id of the scratch session this entry made, for a turn that names it (P-058 step 11 2b).
    pub fn scratch_id(&self) -> Option<&str> {
        self.scratch.as_ref().map(|(_, id)| id.as_str())
    }
}

enum EntryHeld {
    Frame(#[allow(dead_code)] FrameGuard),
    Host { stack: Arc<UnitStack>, thread: orbital_core_base::sync::ThreadKey, outer: Option<Arc<str>> },
}

impl Drop for SessionEntry {
    fn drop(&mut self) {
        if let EntryHeld::Host { stack, thread, outer } = &mut self.held {
            stack.enter_host(*thread, outer.take());
        }
        if let Some((lives, session)) = self.scratch.take() {
            lives.end(&session, false);
        }
    }
}

/// What a drive of a run holds on its thread: its context (detachment included) and host scope; each puts back what the thread
/// had when it drops.
pub struct RunEntry {
    _frame: FrameGuard,
    _host: Option<super::owners::HostScopeTicket>,
}

impl RuntimeKernel {

    /// Take the locale and theme the run's own session is bound to now, unless an outer run already fixed them.
    fn fix_starting_view(&self, context: &RunContext) {
        let session = context.session.as_ref();
        if let Some(identity) = &context.identity {
            identity.fixed_locale(session, || self.live_locale(session));
            identity.fixed_theme(session, || self.live_theme(session));
        }
    }

    /// The turn of the work this thread steps, read from the thread's installed frames. Migration only (P-058 step 11,
    /// W1 and W2): deleted with the thread table.
    pub fn turn_here(&self) -> Turn<'_> {
        Turn::of_thread(self)
    }

    /// The context this thread steps in: the innermost one installed on it, else a bare one holding the session a host
    /// entered.
    pub(crate) fn thread_context(&self) -> Arc<RunContext> {
        self.step.unit.innermost().unwrap_or_else(|| Arc::new(RunContext { session: self.step.unit.session(), ..RunContext::with_scratch(self.scratch()) }))
    }

    /// The context a unit this thread steps sends or calls with: `unit`'s viewer, and the role, identity, host scope, stamp
    /// and locale this thread steps in now. A callee or receiver steps as it, its detachment its own thread's.
    pub(super) fn carrier(&self, unit: &RunContext) -> Arc<RunContext> {
        Arc::new(RunContext {
            session: unit.session.clone(),
            asker: unit.asker.clone(),
            host: self.current_host_scope(),
            identity: self.run_identity(),
            program_step: self.program_step(),
            seam: self.on_seam(),
            now: self.scratch().dispatch_now.read().unwrap_or_else(|| self.clock_now()),
            locale: self.scratch().dispatch_locale.read().clone(),
            ..RunContext::default()
        })
    }

    /// Install `context` on this thread, on the seam too when the thread already steps there, until the slot drops.
    fn push_context(&self, context: Arc<RunContext>, tick: bool, detached: bool) -> FrameGuard {
        let context = if !context.seam && self.step.unit.seam() { Arc::new(RunContext { seam: true, ..context.copied() }) } else { context };
        let slot: FrameSlot = Arc::default();
        let mut stack = self.step.unit.frames.write();
        stack.retain(|held| held.nested.as_ref().map_or(true, |live| live.strong_count() > 0));
        stack.push(UnitFrame { thread: orbital_core_base::sync::current_thread(), kernel: self.step.scratches.kernel(), context, tick, detached, nested: Some(Arc::downgrade(&slot)), unit: false });
        drop(stack);
        FrameGuard { slot, stack: Arc::clone(&self.step.unit) }
    }

    /// Install what this thread steps in now, changed by `change`, until the guard drops.
    fn enter_changed(&self, tick: bool, change: impl FnOnce(&mut RunContext)) -> FrameGuard {
        self.enter_changed_as(tick, self.thread_detached(), change)
    }

    fn enter_changed_as(&self, tick: bool, detached: bool, change: impl FnOnce(&mut RunContext)) -> FrameGuard {
        let mut context = self.thread_context().copied();
        change(&mut context);
        self.push_context(Arc::new(context), tick, detached)
    }

    /// Whether the work this thread steps is detached: nobody awaits its cascade (EXEC-CONC-11).
    pub(crate) fn thread_detached(&self) -> bool {
        self.step.unit.detached()
    }

    /// Step detached work from this thread until the guard drops: its deliveries to other owners are sent, not awaited.
    pub fn enter_detached(&self) -> super::owners::DetachedScope {
        super::owners::DetachedScope::of(self.enter_changed_as(false, true, |_| {}))
    }

    /// Step in `context` from this thread until the guard drops.
    pub(crate) fn enter_context(&self, context: &RunContext) -> RunEntry {
        let detached = context.carried.get_or_init(|| Carried { detached: self.thread_detached() }).detached;
        let host = context.host.clone().map(|handle| self.open_host_scope(handle));
        let frame = self.push_context(Arc::new(context.copied()), false, detached);
        RunEntry { _frame: frame, _host: host }
    }

    /// Install a viewer's dispatch's context on this thread until the guard drops.
    pub(crate) fn enter_viewer_context(&self, context: &Arc<RunContext>) -> FrameGuard {
        self.push_context(Arc::clone(context), false, context.is_detached())
    }

    /// The context of a unit this thread is about to enter ([`RunContext::unit`]), holding the scratch of the run it steps in
    /// already, so entering it builds no second context.
    pub(crate) fn unit_context(&self, session: Option<Arc<str>>, asker: Option<Arc<str>>, identity: Option<Arc<super::identity_session::RunIdentity>>, program_step: bool, seam: bool) -> RunContext {
        match self.step.unit.innermost() {
            Some(outer) => RunContext { session, asker, identity, program_step, seam, ..RunContext::with_scratch(Arc::clone(&outer.scratch)) },
            None => RunContext::unit(session, asker, identity, program_step, seam),
        }
    }

    /// Run one unit in `context`, its session and asker: what `thread_session` and `thread_asker` answer until the guard
    /// drops, whatever session the host entered on this thread. A unit that is not the program's is not, whatever unit it
    /// runs inside.
    pub(in crate::kernel) fn enter_unit(&self, context: Arc<RunContext>) -> UnitGuard<'_> {
        let outer = self.step.unit.innermost().map(|outer| Arc::clone(&outer.scratch));
        let seam = !context.seam && self.step.unit.seam();
        let inherits = outer.as_ref().is_some_and(|outer| !Arc::ptr_eq(outer, &context.scratch));
        let context = if seam || inherits { Arc::new(RunContext { seam: seam || context.seam, scratch: outer.unwrap_or_else(|| Arc::clone(&context.scratch)), ..context.copied() }) } else { context };
        let detached = self.thread_detached();
        let thread = orbital_core_base::sync::current_thread();
        self.step.unit.frames.write().push(UnitFrame { thread, kernel: self.step.scratches.kernel(), context: Arc::clone(&context), tick: false, detached, nested: None, unit: true });
        UnitGuard { stack: &self.step.unit, thread, context }
    }

    /// The ledger of the step this thread's unit runs in; `None` between units.
    pub(crate) fn step_handle(&self) -> Option<super::resumable::StepHandle> {
        self.step.unit.innermost().and_then(|context| context.step().cloned())
    }

    /// The port as the step this thread's unit runs in sees it: what the kernel reads and writes inside a step goes through
    /// it, so it is journaled into that step. Between units it is the port outside any step.
    pub(crate) fn step_io(&self) -> IoPort {
        self.io.view(self.step_handle())
    }

    /// Whether the step this kernel runs on this thread is the program's own, on no viewer's behalf (EXEC-FIELD-1,
    /// EXEC-FIELD-4). A step is that or not by its own frame; none is inherited from the step it runs inside.
    pub(crate) fn program_step(&self) -> bool {
        self.step.unit.innermost().is_some_and(|context| context.program_step)
    }

    /// Step as the program (`true`) or not (`false`) from this thread until the guard drops, whatever the step it
    /// runs inside was.
    pub(crate) fn enter_program_step(&self, program_step: bool) -> ProgramStepGuard {
        self.enter_changed(false, |context| context.program_step = program_step)
    }

    /// Whether the step this kernel runs on this thread is a tick's, by its own frame.
    pub(crate) fn step_is_tick(&self) -> bool {
        let frames = self.step.unit.frames.read();
        let thread = orbital_core_base::sync::current_thread();
        frames.iter().rev().find(|frame| frame.thread == thread && frame.nested.as_ref().map_or(true, |slot| slot.strong_count() > 0)).is_some_and(|frame| frame.tick)
    }

    /// Step as a tick's run from this thread until the guard drops.
    pub(crate) fn enter_tick_step(&self) -> ProgramStepGuard {
        self.enter_changed(true, |_| {})
    }

    /// Dispatch in `session` from this thread until the guard drops (EXEC-DIST-9): the frames this thread's dispatches
    /// read and write are that session's. Inside a unit it changes the unit's session instead; outside one it is the
    /// host's entry, the one place a thread names a session.
    pub fn enter_session(&self, session: &str) -> SessionEntry {
        if self.step.unit.innermost().is_some() {
            let session: Arc<str> = Arc::from(session);
            return SessionEntry { held: EntryHeld::Frame(self.enter_changed(false, |context| context.session = Some(session))), scratch: None };
        }
        let thread = orbital_core_base::sync::current_thread();
        let outer = self.step.unit.enter_host(thread, Some(Arc::from(session)));
        SessionEntry { held: EntryHeld::Host { stack: Arc::clone(&self.step.unit), thread, outer }, scratch: None }
    }

    /// A session of its own for one request that names no client: its frames are dropped when the guard drops.
    pub fn enter_scratch_session(&self) -> SessionEntry {
        let id = format!(
            "{SCRATCH_PREFIX}{}",
            self.sessions.scratch_sessions.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        self.bind_session_ends();
        self.view_records.mark_scratch(&id);
        let mut guard = self.enter_session(&id);
        guard.scratch = Some((Arc::clone(&self.session_lives), id));
        guard
    }

    /// Whether `trait_name` is mounted only on a `boot` endpoint: one program-wide instance, stepped in the program
    /// session whichever session reached it (EXEC-DIST-9).
    pub fn program_wide(&self, trait_name: &str) -> bool {
        self.program().boot_traits.contains(trait_name)
    }

    /// Step in the program session from this thread until the guard drops: the deliveries a viewer's dispatch made to
    /// the server's traits run on their one program-wide instance (EXEC-DIST-9).
    pub(crate) fn enter_program_session(&self) -> SessionEntry {
        SessionEntry { held: EntryHeld::Frame(self.enter_changed(self.step_is_tick(), |context| context.session = None)), scratch: None }
    }

    /// Who asked for the work this thread runs (EXEC-FIELD-3): the session it is in, else the viewer the program-session
    /// step it runs works for. `None` for work no viewer asked for (a store driver's run, a tick, a sign-in step).
    pub fn asking_session(&self) -> Option<Arc<str>> {
        self.thread_session().or_else(|| self.thread_asker())
    }

    /// The viewer the program-session step this thread runs works for, when one asked for it.
    pub(super) fn thread_asker(&self) -> Option<Arc<str>> {
        self.step.unit.innermost().and_then(|context| context.asker.clone())
    }

    /// Who asked for the program-session step this thread runs until the guard drops: `Some` for a delivery a viewer's
    /// dispatch made to a program-wide trait, `None` for work no viewer asked for (a store driver's run, a tick).
    pub(crate) fn enter_asker(&self, asker: Option<Arc<str>>) -> FrameGuard {
        self.enter_changed(false, |context| context.asker = asker)
    }

    /// Step work that belongs to no viewer from this thread until the guard drops: a store driver's run (EXEC-STORE-4) or
    /// a program-session tick (EXEC-IDENTITY-1); its `@user` is the anonymous viewer.
    pub(super) fn enter_store_seam(&self) -> FrameGuard {
        self.enter_changed(false, |context| context.seam = true)
    }

    /// Step as `identity` from this thread until the guard drops: a run being driven, or a completion of an ask that
    /// run made, which starts its own run as it.
    pub(crate) fn enter_run_identity(&self, identity: Arc<super::identity_session::RunIdentity>) -> FrameGuard {
        self.enter_changed(false, |context| context.identity = Some(identity))
    }

    /// The session of the unit this kernel is running, else the one the host entered on this thread; `None` is the
    /// program session (ticks, boot, hooks, in-program asks).
    pub fn thread_session(&self) -> Option<Arc<str>> {
        self.step.unit.session()
    }

    /// Whether the work this thread steps is on the store seam (EXEC-STORE-4, EXEC-IDENTITY-1).
    pub(crate) fn on_seam(&self) -> bool {
        self.step.unit.seam()
    }

    /// Free `session`'s trait states and frames and mark it ended (EXEC-DIST-9): a request but a mount to it is refused
    /// until a mount revives it. Once a host serves owners the end is a message to the session's scheduler, run in that
    /// owner's turn after the dispatch in hand (EXEC-CONC-11); the caller returns at once.
    pub fn free_session(&self, session: &str) {
        self.bind_session_ends();
        self.request_session_end(session);
    }

    /// Whether `session` was freed and not revived since, or its end was asked for (its messages are dropped from then
    /// on), or is a scratch session whose guard dropped: a scratch id is never reused, so it needs no ended mark.
    pub fn session_ended(&self, session: &str) -> bool {
        self.sessions.ended_sessions.read().contains_key(session) || self.session_lives.end_asked(session) || self.scratch_dropped(session)
    }

    /// Whether `session` is a scratch id this kernel issued whose guard has dropped.
    fn scratch_dropped(&self, session: &str) -> bool {
        let Some(digits) = session.strip_prefix(SCRATCH_PREFIX) else { return false };
        let canonical = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) && (digits == "0" || !digits.starts_with('0'));
        let issued = canonical
            && digits.parse::<u64>().is_ok_and(|n| n < self.sessions.scratch_sessions.load(std::sync::atomic::Ordering::Relaxed));
        issued && !self.view_records.scratch_live(session)
    }

    /// Open an ended `session` again: a mount that carries the client's own copy rebuilds it.
    pub fn revive_session(&self, session: &str) {
        self.sessions.ended_sessions.write().remove(session);
    }

    /// The sessions that hold a frame now, the program session excluded.
    pub fn frame_sessions(&self) -> Vec<String> {
        let mut sessions: Vec<String> = Vec::new();
        self.records.each(|key, record| {
            if let (Some(session), false) = (key.viewer_id(), record.frames.is_empty()) {
                sessions.push(session.to_string());
            }
        });
        sessions.sort();
        sessions.dedup();
        sessions
    }

    /// The dispatch clock: the configured one, else the wall clock.
    pub fn clock_now(&self) -> f64 {
        match &self.config.clock {
            Some(clock) => clock(),
            None => orbital_core_base::time_util::now_millis_f64(),
        }
    }

    /// Stamp `now` once for the dispatch this call starts; a nested call reuses the outer stamp.
    pub(super) fn begin_dispatch(&self) -> DispatchStamp {
        let scratch = self.scratch();
        let mut slot = scratch.dispatch_now.write();
        match *slot {
            Some(now) => DispatchStamp { scratch: None, now },
            None => {
                let now = self.clock_now();
                *slot = Some(now);
                drop(slot);
                DispatchStamp { scratch: Some(scratch), now }
            }
        }
    }

    /// Add a registered program's declared locales (the first registered stays the default) and its messages.
    pub(super) fn install_messages(next: &mut super::program_snapshot::ProgramSnapshot, schema: &OrbitalSchema) {
        for locale in schema.locales.iter().flatten() {
            if !next.locales.contains(locale) {
                Arc::make_mut(&mut next.locales).push(locale.clone());
            }
        }
        for (locale, messages) in schema.messages.iter().flatten() {
            Arc::make_mut(Arc::make_mut(&mut next.catalogs).entry(locale.clone()).or_default())
                .extend(messages.iter().map(|(key, text)| (key.clone(), text.clone())));
        }
    }

    /// The viewer's locale for a dispatch that names none (a client kernel paints its page's language); `None` is the
    /// first declared. A locale the program does not declare is refused, as at admission (EXEC-DIST-12).
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), KernelError> {
        if let Some(message) = self.locale_refusal(locale.as_deref()) {
            return Err(KernelError::Internal(message));
        }
        self.i18n.write().viewer = locale;
        Ok(())
    }

    /// The page's locale ([`Self::set_viewer_locale`]), as the legs a client posts carry it.
    pub fn viewer_locale(&self) -> Option<String> {
        self.i18n.read().viewer.clone()
    }

    /// Run the next dispatches as the viewer's `locale` until the guard drops. A program
    /// that declares locales refuses one it does not declare; one without accepts any.
    pub fn enter_locale(&self, locale: Option<&str>) -> Result<LocaleGuard, KernelError> {
        if let Some(message) = self.locale_refusal(locale) {
            return Err(KernelError::Internal(message));
        }
        let scratch = self.scratch();
        *scratch.dispatch_locale.write() = locale.map(str::to_string);
        Ok(LocaleGuard { scratch })
    }

    /// Why `locale` cannot be a viewer's: the program declares locales and this is not one of them.
    pub fn locale_refusal(&self, locale: Option<&str>) -> Option<String> {
        let locale = locale?;
        let i18n = self.program();
        (!i18n.locales.is_empty() && !i18n.locales.iter().any(|l| l == locale)).then(|| {
            format!(
                "locale \"{locale}\" is not one of the program's declared locales [{}]",
                i18n.locales.join(", ")
            )
        })
    }

    /// This host holds the circuit state: a client's copy of it (`traits` / `entityByTrait`) is taken only on a
    /// delegated leg, a request that names a `targetTrait` or carries a mount, and any other request carrying one is
    /// refused with `client-circuit-state-refused` (EXEC-DIST-11). A stateless host (EXEC-DIST-5) leaves this off: its
    /// client's copy is the state.
    pub fn set_stateful(&self, stateful: bool) {
        self.settings.stateful.store(stateful, std::sync::atomic::Ordering::SeqCst);
    }

    /// No browser runs this kernel's `[client]` traits (a guest session): it delivers to them and runs them itself
    /// instead of leaving them to a browser (EXEC-ENDPOINT-3a).
    pub fn set_runs_client_traits(&self, runs: bool) {
        self.settings.runs_client_traits.store(runs, std::sync::atomic::Ordering::SeqCst);
        self.effect_executor.set_asks_viewer(runs);
    }

    pub fn runs_client_traits(&self) -> bool {
        self.settings.runs_client_traits.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Name the one trait whose `persist create` skips the `@create` policy: the seed writer a guest's opener declared.
    pub fn set_seed_writer(&self, trait_name: Option<String>) {
        *self.settings.seed_writer.lock() = trait_name;
    }

    pub(crate) fn is_seed_writer(&self, trait_name: &str) -> bool {
        self.settings.seed_writer.lock().as_deref() == Some(trait_name)
    }

    /// Why a server-role host refuses `request` to `orbital` before it is admitted, the one admission every host calls:
    /// a `locale` the program does not declare (EXEC-DIST-12); an inbound hook's event outside the hook intake
    /// (EXEC-INBOUND-1); on the input channel, an event that is not a declared external input; on the client channel, an
    /// event no client can produce and no declared input (G-CROSS-959); and, once [`Self::set_stateful`], circuit state
    /// on a request that is not a delegated leg (EXEC-DIST-11). A host strips and checks nothing itself.
    pub fn refusal(&self, orbital: &str, request: &EventRequest, channel: crate::effects::response::RequestChannel) -> Option<EventResponse> {
        if let Some(message) = self.locale_refusal(request.locale.as_deref()) {
            return Some(EventResponse::refused_request(TransitionRejectionCode::LocaleNotDeclared, &request.event, message));
        }
        if let Some(refused) = self.channel_refusal(orbital, request, channel) {
            return Some(refused);
        }
        if !self.settings.stateful.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let carries = request.traits.is_some() || request.entity_by_trait.is_some();
        let delegated = request.target_trait.is_some() || request.mount.as_ref().is_some_and(|seeds| !seeds.is_empty());
        (carries && !delegated).then(|| {
            EventResponse::refused_request(
                TransitionRejectionCode::ClientCircuitStateRefused,
                &request.event,
                format!(
                    "{}: a server holds its own circuit state; carried traits/entityByTrait are accepted only on a delegated leg (a targetTrait or a mount)",
                    request.event
                ),
            )
        })
    }

    /// What `channel` may not send. A mount, a frames read and a lifecycle event dispatch nothing a client chose; a
    /// lazy orbital is loaded first, so its traits are in the table.
    fn channel_refusal(&self, orbital: &str, request: &EventRequest, channel: crate::effects::response::RequestChannel) -> Option<EventResponse> {
        let target = request.target_trait.as_deref();
        if channel == crate::effects::response::RequestChannel::Input {
            let trait_name = target?;
            let _ = self.ensure_orbital_loaded(orbital);
            let declared = self.external_inputs().iter().any(|i| i.orbital == orbital && i.trait_name == trait_name && i.event == request.event);
            return (!declared).then(|| EventResponse::not_an_external_input(trait_name, &request.event));
        }
        if channel != crate::effects::response::RequestChannel::Client {
            return None;
        }
        if let Some(handler) = self.inbound_only_trait(orbital, target, &request.event) {
            return Some(EventResponse::inbound_only(&handler, &request.event));
        }
        let route_only = request.event.is_empty() && request.route.is_some() && request.mount.as_ref().is_some_and(|seeds| seeds.is_empty());
        let dispatches = !route_only
            && request.mount.as_ref().is_none_or(|seeds| seeds.is_empty())
            && request.frames_since.is_none()
            && request.event != orbital_core_base::bus_event::UNMOUNT_EVENT
            && crate::effects::response::LifecycleEvent::parse(&request.event).is_none();
        if !dispatches {
            return None;
        }
        let _ = self.ensure_orbital_loaded(orbital);
        match target {
            Some(trait_name) => self.client_refusal(trait_name, &request.event),
            None => (!self.traits_of_orbital(orbital).iter().any(|t| self.client_can_send(t, &request.event)))
                .then(|| EventResponse::not_client_sendable("", &request.event)),
        }
    }

    /// The trait names `orbital` lists, in every registered program.
    fn traits_of_orbital(&self, orbital: &str) -> Vec<String> {
        self.program()
            .schemas
            .values()
            .flat_map(|schema| schema.orbitals.iter().filter(|o| o.name == orbital))
            .flat_map(|o| o.traits.iter().filter_map(|t| t.trait_name().map(str::to_string)))
            .collect()
    }

    /// Set the kernel's tracked light/dark toggle. Overrides the mode
    /// encoded in a declared theme's key suffix on every subsequent
    /// `@currentTheme` resolution (`resolve_theme`'s `requested_mode`).
    pub fn set_theme_mode(&self, mode: ThemeMode) {
        *self.presentation.theme_mode.write() = Some(mode);
    }

    /// Get the kernel's tracked light/dark toggle, defaulting to `Light`
    /// when no explicit mode was ever set. External-facing convenience
    /// (status/introspection); theme RESOLUTION uses the raw `Option`
    /// directly (below) so an unset toggle still lets `resolve_theme` honor
    /// a declared theme key's own `-light`/`-dark` suffix instead of this
    /// default silently overriding it.
    pub fn get_theme_mode(&self) -> ThemeMode {
        self.presentation.theme_mode.read().unwrap_or_default()
    }

    /// Narrow `rows` to the ones `user` may read, using the entity's declared `@read` policy.
    ///
    /// Reuses `apply_read_access`, the one owner of read filtering, rather than re-deriving the predicate.
    pub fn retain_readable_by(&self, entity_type: &str, rows: &mut Vec<Value>, user: &Value) {
        let policy = crate::entity_access::read_gate(self.program().entity_policies.get(entity_type), entity_type, crate::entity_access::ReadSite::VIEWER)
            .policy()
            .cloned();
        if policy.is_none() {
            return;
        }
        let mut ctx = BindingContext::new();
        ctx.set_user(user.clone());
        apply_read_access(rows, policy.as_ref(), None, &ctx, entity_type);
    }

    /// Whether `viewer` may read the row a live item carries: the `@read` policy of the entity the emitting trait is
    /// bound to (the JS twin: `isRowVisibleToViewer`). An item whose entity does not resolve, or whose entity declares no
    /// policy, is visible to everyone.
    pub fn live_item_visible_to(
        &self,
        item: &crate::effects::LiveBroadcastItem,
        viewer: &Value,
    ) -> bool {
        let Some(entity) = item
            .source
            .r#trait
            .as_deref()
            .and_then(|t| self.linked_entity_of(t))
        else {
            return true;
        };
        let row = match &item.payload {
            Some(Value::Object(fields)) => Value::Object(fields.clone()),
            _ => Value::object(ValueMap::default()),
        };
        let mut rows = vec![row];
        self.retain_readable_by(&entity, &mut rows, viewer);
        !rows.is_empty()
    }
}


impl crate::kernel::Turn<'_> {
    /// The context the calling thread starts a fresh dispatch in: its session, asker, host scope and seam, who it steps as,
    /// never its program step (a run's step is the program's only by its recorded context),
    /// and the locale and theme its session is bound to now, all fixed for the run (EXEC-FIELD-3, EXEC-SEED-1).
    pub(super) fn starting_context(&self) -> RunContext {
        let (session, asker) = (self.thread_session(), self.thread_asker());
        let identity = self.starting_identity(asker.as_ref().or(session.as_ref()));
        let scratch = if self.step.unit.innermost().is_some() { self.scratch() } else { Arc::default() };
        let context = RunContext { session, asker, host: self.current_host_scope(), identity: Some(identity), seam: self.on_seam(), ..RunContext::with_scratch(scratch) };
        self.fix_starting_view(&context);
        context
    }

    /// The locale `i18n/t` and `@locale` resolve to now: the locale the run in hand fixed when it started (a session's
    /// bound `locale/set`; with no run, the session's binding now), else the dispatch's, else the viewer's, else the
    /// first declared.
    pub fn effective_locale(&self) -> Option<String> {
        let i18n = self.i18n.read();
        self.run_locale()
            .map(|locale| locale.to_string())
            .or_else(|| self.scratch().dispatch_locale.read().clone())
            .or_else(|| i18n.viewer.clone())
            .or_else(|| self.program().locales.first().cloned())
    }

    /// `@locale` and its catalog for `i18n/t`: the dispatch's locale, else the viewer's, else the first declared. The
    /// step's role is the unit's own here: the program acting or not, and the run it steps in (the effects' write and
    /// read rules read them from the context, EXEC-FIELD-1, EXEC-FIELD-4).
    pub(super) fn with_viewer_i18n(&self, builder: BindingContextBuilder) -> BindingContextBuilder {
        use orbital_core_eval::evaluator::context::{StepRole, StepRun};
        let builder = builder.step_role(StepRole {
            program_step: self.program_step(),
            run: self.run_identity().map(|run| run as Arc<dyn StepRun>),
            ledger: self.step_handle().map(|step| Arc::new(step) as Arc<dyn orbital_core_eval::evaluator::context::StepLedgerRef>),
            ..StepRole::default()
        });
        let locale = self.effective_locale();
        let i18n = self.program();
        match locale {
            Some(locale) => {
                let messages = i18n.catalogs.get(&locale).cloned().unwrap_or_default();
                builder
                    .locale(Value::string(locale))
                    .messages_shared(messages)
                    .catalogs(Arc::clone(&i18n.catalogs))
            }
            None => builder,
        }
    }

    /// [`Self::with_viewer_i18n`] for a context already built (a repaint reusing a recorded render's scope).
    pub(super) fn apply_viewer_i18n(&self, ctx: &mut BindingContext) {
        if let Some(locale) = self.effective_locale() {
            let i18n = self.program();
            let messages = i18n.catalogs.get(&locale).cloned().unwrap_or_default();
            ctx.set_i18n(Value::string(locale), messages, Arc::clone(&i18n.catalogs));
        }
    }

    /// Resolve the app-level `@currentTheme` (orbital precedence not
    /// applied — see [`Self::current_theme_key_for_trait`] for the
    /// per-trait resolution `process_event`/`process_tick` bind into
    /// render-ui). Snapshot-facing: the FFI's `orbital_kernel_snapshot`
    /// surfaces this as `"theme"`.
    pub fn resolved_theme(&self) -> ResolvedTheme {
        if let Some(bound) = self.session_resolved_theme() {
            return bound;
        }
        let mode = *self.presentation.theme_mode.read();
        match self.program().schemas.values().next() {
            Some(schema) => resolve_theme(schema, None, &self.program().theme_presets, mode),
            None => resolve_theme_default(&self.program().theme_presets, mode.unwrap_or_default()),
        }
    }

    /// The key of `@currentTheme` for the orbital that owns `trait_name`, applying session key → orbital → app → default
    /// precedence (`resolve_theme`; the session key from `theme/set`). Walks the trait→orbital index rebuilt by
    /// [`Self::register_schema`]. Only the key is decided: a step binds the key, so no theme is built per step.
    pub(super) fn current_theme_key_for_trait(&self, trait_name: &str) -> String {
        if let Some(bound) = self.session_theme_key() {
            return bound;
        }
        let mode = *self.presentation.theme_mode.read();
        let registered = self.program();
        let schemas = &registered.schemas;
        let homes = &registered.trait_homes;
        if let Some((schema_name, index)) = homes.get(trait_name) {
            if let Some(schema) = schemas.get(schema_name) {
                if let Some(orbital) = schema.orbitals.get(*index) {
                    return orbital_core_base::theme::resolve_theme_key(
                        schema,
                        Some(&orbital.name),
                        &self.program().theme_presets,
                        mode,
                    );
                }
            }
        }
        orbital_core_base::theme::resolve_theme_default_key(&self.program().theme_presets, mode.unwrap_or_default())
    }
}

#[cfg(test)]
mod program_step_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default())
    }

    #[test]
    fn a_unit_nested_in_the_programs_step_inherits_no_program_step() {
        let kernel = kernel();
        let _parent = kernel.enter_unit(Arc::new(RunContext::unit(None, None, None, true, false)));
        assert!(kernel.program_step(), "control: the parent's own step is the program's");
        {
            let _nested = kernel.enter_unit(Arc::new(RunContext::unit(Some(Arc::from("s1")), None, None, false, false)));
            assert!(!kernel.program_step(), "the nested unit is a viewer's step");
        }
        assert!(kernel.program_step(), "control: the parent's step keeps it once the nested one ends");
    }

    #[test]
    fn a_nested_in_place_run_that_is_not_the_programs_inherits_no_program_step() {
        let kernel = kernel();
        let _parent = kernel.enter_program_step(true);
        {
            let _nested = kernel.enter_program_step(false);
            assert!(!kernel.program_step());
            let _session = kernel.enter_session("s1");
            assert!(!kernel.program_step(), "a session entered in the nested step does not make it the program's");
        }
        assert!(kernel.program_step(), "control: the parent's step keeps it");
    }

    #[test]
    fn a_dispatch_started_inside_a_program_step_is_not_a_program_step_but_its_recorded_context_is() {
        let kernel = kernel();
        let _parent = kernel.enter_program_step(true);
        assert!(!kernel.program_turn().starting_context().program_step(), "a fresh nested dispatch is a viewer's step");
        let recorded = kernel.program_turn().ask_context("k");
        assert!(recorded.program_step(), "control: the context recorded for a completion of this step is the program's");
    }

    #[test]
    fn a_sent_or_called_unit_carries_the_context_of_the_unit_that_sent_it_whole() {
        let kernel = kernel();
        let unit = Arc::new(RunContext::unit(Some(Arc::from("s1")), Some(Arc::from("s2")), None, true, true));
        let _unit = kernel.enter_unit(Arc::clone(&unit));
        let carried = kernel.carrier(&unit);
        assert_eq!((carried.session(), carried.asker().map(|a| &**a)), (Some("s1"), Some("s2")));
        assert!(carried.program_step() && carried.seam(), "the role the sender steps in travels with the message");
    }

    #[test]
    fn a_dispatch_on_a_thread_that_never_entered_a_session_installs_no_session_anywhere() {
        let kernel = kernel();
        assert_eq!((kernel.thread_session(), kernel.thread_asker(), kernel.on_seam(), kernel.run_identity().is_some()), (None, None, false, false));
    }

    #[test]
    fn a_step_outside_any_program_step_is_not_the_programs() {
        let kernel = kernel();
        assert!(!kernel.program_step());
        let _session = kernel.enter_session("s1");
        assert!(!kernel.program_step());
    }

    #[test]
    fn a_step_context_carries_the_units_own_role() {
        let kernel = kernel();
        let _parent = kernel.enter_program_step(true);
        let program = kernel.program_turn().with_viewer_i18n(BindingContextBuilder::new()).build();
        assert!(program.step_role().program_step);
        let _nested = kernel.enter_program_step(false);
        let nested = kernel.program_turn().with_viewer_i18n(BindingContextBuilder::new()).build();
        assert!(!nested.step_role().program_step, "the nested step's context is its own, not its parent's");
        assert!(program.step_role().program_step, "control: the parent's context keeps its role");
    }
}
