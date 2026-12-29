//! Who is viewing: the session, locale, theme, and which rows they may read.

use super::*;

mod turn;
pub use turn::{Turn, TurnFrame};
pub(crate) use turn::{addresses, step_authority_of};

const SCRATCH_PREFIX: &str = "scratch-";

/// The operation a piece of work belongs to: the kernel that numbered it and its number in that kernel's run sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpId {
    kernel: u32,
    n: core::num::NonZeroU64,
}

impl OpId {
    pub(crate) fn of(n: u64) -> Self {
        OpId { kernel: 0, n: core::num::NonZeroU64::new(n).expect("the run sequence starts at 1") }
    }

    /// The same number, minted by the kernel numbered `kernel`.
    pub(crate) fn in_kernel(self, kernel: u32) -> Self {
        OpId { kernel, ..self }
    }

    const UNTRACED: u32 = 1 << 31;

    pub fn kernel(&self) -> u32 {
        self.kernel & !Self::UNTRACED
    }

    /// The same operation, writing no hops: whatever inherits the id inherits this.
    pub(crate) fn untraced(self) -> Self {
        OpId { kernel: self.kernel | Self::UNTRACED, ..self }
    }

    pub fn is_untraced(&self) -> bool {
        self.kernel & Self::UNTRACED != 0
    }

    pub fn number(&self) -> u64 {
        self.n.get()
    }
}

/// Who a dispatch runs for: the session it was started in and the viewer that asked for it. The run carries it from
/// its start and steps in it wherever and whenever it is driven, so a dispatch resumed on another thread, or by a
/// completion, is still that viewer's (EXEC-DIST-9, EXEC-FIELD-3).
#[derive(Default)]
pub(crate) struct RunContext {
    session: Option<Arc<str>>,
    asker: Option<Arc<str>>,
    /// The row the asking viewer's own step ran in when the ask began; it travels with `asker` (EXEC-DIST-9).
    asker_row: Option<Arc<str>>,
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
    /// The dispatch's one `now` when the context was sent or called (EXEC-QUEUE-4). `None` for work born where it
    /// crossed into the kernel: its run reads the clock.
    now: Option<f64>,
    /// The dispatch's locale when the context was sent or called.
    locale: Option<Arc<String>>,
    /// The operation the work belongs to; a unit a run sends or calls keeps its sender's.
    op: Option<OpId>,
    /// The ledger of the step the unit runs in: the asks the unit makes are journaled in it. A context a host keeps, or a
    /// delivery's, holds none; the step that enters it mints its own.
    step: Option<super::resumable::StepHandle>,
    /// What the run writes while it steps; the run owns it, so it follows the run to whichever thread drives it.
    scratch: std::sync::OnceLock<Arc<super::run_scratch::RunScratch>>,
    /// The lineage of the delivery whose chain the work belongs to (EXEC-INBOUND-1): its awaited answer is read only from
    /// the dispatches that carry it.
    lineage: Option<Arc<super::mount_barrier::MountLineage>>,
    /// Where the client dispatch the work belongs to collects its `kernel/step "self"` outcomes.
    self_steps: Option<SelfSteps>,
    /// The traits an outside caller's request addressed: a step on one is judged as that caller, whatever `stepOwner` says.
    posted_to: PostedTo,
}

/// The traits an outside request addressed; `None` for work no outside caller posted.
pub(crate) type PostedTo = Option<Arc<[String]>>;

/// One client dispatch's self-step outcomes; `None` once the dispatch has taken them.
pub(crate) type SelfSteps = Arc<orbital_core_base::sync::Mutex<Option<Vec<(String, ProcessEventResult)>>>>;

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
            .field("op", &self.op)
            .finish()
    }
}

/// The detachment (EXEC-CONC-11) a run steps in.
#[derive(Debug, Clone, Default)]
struct Carried {
    detached: bool,
}

impl RunContext {
    /// The context of a host answering asks outside any turn: no run's, and fixed as awaited so no use can change it.
    pub(crate) fn answering_host() -> Self {
        RunContext { carried: std::sync::OnceLock::from(Carried { detached: false }), ..Self::default() }
    }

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
        self.scratch.get_or_init(Arc::default)
    }

    /// Who asked for the program-session step the run continues; `None` outside one.
    pub(crate) fn asker(&self) -> Option<&Arc<str>> {
        self.asker.as_ref()
    }

    /// Who a step in this context runs as (EXEC-DIST-9, EXEC-FIELD-3): the viewer it works for, else the session that owns
    /// the stepping instance; `None` is the program. The one read of it.
    pub(crate) fn step_viewer(&self) -> Option<&Arc<str>> {
        self.asker.as_ref().or(self.session.as_ref())
    }

    /// The row that viewer's own step ran in; `None` outside a program-session step a viewer asked for.
    pub(crate) fn asker_row(&self) -> Option<&Arc<str>> {
        self.asker_row.as_ref()
    }

    /// This context working for the viewer it names, whose own step ran in `row`.
    pub(crate) fn asking_from_row(self, row: Option<Arc<str>>) -> Self {
        RunContext { asker_row: row, ..self }
    }

    /// Whether the step the run was started from, or resumes, is the program's own.
    pub(crate) fn program_step(&self) -> bool {
        self.program_step
    }

    /// The viewer a program seed of the run steps for: [`Self::step_viewer`], held.
    pub(crate) fn viewer(&self) -> Option<Arc<str>> {
        self.step_viewer().cloned()
    }

    /// The viewer a keyed ask of this run names to the host: its session, else the viewer its program-session step works
    /// for; a store driver's step (on the seam) names none (EXEC-DIST-9).
    pub(crate) fn naming_session(&self) -> Option<Arc<str>> {
        self.session.clone().or_else(|| if self.seam { None } else { self.asker.clone() })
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

    pub(crate) fn peak(&self) -> Option<&super::dispatch_run::DispatchPeak> {
        self.peak.as_ref()
    }

    /// A context holding `scratch` and nothing else.
    pub(crate) fn with_scratch(scratch: Arc<super::run_scratch::RunScratch>) -> Self {
        RunContext { scratch: std::sync::OnceLock::from(scratch), ..Self::default() }
    }

    /// This context stamped with the instant and locale of the dispatch it belongs to.
    #[cfg(test)]
    pub(crate) fn stamped(self, now: f64, locale: Option<String>) -> Self {
        RunContext { now: Some(now), locale: locale.map(Arc::new), ..self }
    }

    /// The context of work no turn sent, born where it crossed into the kernel (a host thread's tick, a transport's session
    /// end, a driver thread's completion): in `session`, asked by no viewer. It names no instant: the host's clock is a port,
    /// read inside the turn that runs the work, where a crash of that read is contained.
    pub(crate) fn at_boundary(session: Option<Arc<str>>) -> Self {
        RunContext { session, ..RunContext::default() }
    }

    /// This context stepping in `session`; a frame session has no asker, the program session keeps its own.
    pub(crate) fn in_session(self, session: Option<Arc<str>>) -> Self {
        let asker = if session.is_some() { None } else { self.asker.clone() };
        let asker_row = asker.as_ref().and(self.asker_row.clone());
        RunContext { session, asker, asker_row, ..self }
    }

    /// This context as the work of a request that entered in `locale`.
    pub(crate) fn in_locale(self, locale: Option<String>) -> Self {
        RunContext { locale: locale.map(Arc::new), ..self }
    }

    /// This context as the work of the operation `op`.
    pub(crate) fn with_op(self, op: Option<OpId>) -> Self {
        RunContext { op, ..self }
    }

    /// The context one unit steps in: its session and asker, who the run steps as, and the role of the unit itself.
    pub(crate) fn unit(session: Option<Arc<str>>, asker: Option<Arc<str>>, identity: Option<Arc<super::identity_session::RunIdentity>>, program_step: bool, seam: bool) -> Self {
        RunContext { session, asker, identity, program_step, seam, ..RunContext::default() }
    }

    /// This context as work of its run's delivery chain (EXEC-INBOUND-1).
    pub(crate) fn of_chain(self, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> Self {
        RunContext { lineage, ..self }
    }

    /// This context serving the host scope `host` its run serves: a unit it calls another owner for is answered there.
    pub(crate) fn serving(self, host: Option<super::owners::HostHandle>) -> Self {
        RunContext { host, ..self }
    }

    /// This context as the unit of the step `step` names runs in it.
    pub(crate) fn in_step(self, step: Option<super::resumable::StepHandle>) -> Self {
        RunContext { step, ..self }
    }

    /// This context as the run of a unit another owner called this kernel for (`called`) or of a delivery it sent: the
    /// sender's viewer, host scope, step, stamp and locale, with `identity` fixed. A delivery's run is a dispatch of its own,
    /// observed as one.
    pub(crate) fn as_run(&self, called: bool, identity: Arc<super::identity_session::RunIdentity>) -> Self {
        RunContext { carried: std::sync::OnceLock::new(), called, identity: Some(identity), step: None, ..self.apart() }
    }

    /// This context as a host's turn for a viewer's dispatch enters it: the viewer, the sending thread's `detached` and who
    /// it stepped as, on no seam; what a program step posts stays a program step (EXEC-FIELD-3).
    pub(crate) fn viewer_entry(&self, detached: bool) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried { detached });
        RunContext { carried, host: None, called: false, seam: false, step: None, ..self.apart() }
    }

    /// This context for the completion of an ask this thread's step makes, detachment included.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn for_ask(&self, identity: Arc<super::identity_session::RunIdentity>, detached: bool) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried { detached });
        RunContext { carried, host: None, called: false, identity: Some(identity), step: None, ..self.copied() }
    }

    /// This context as another run starts in it, with a scratch of its own ([`Self::with_own_scratch`]).
    pub(super) fn apart(&self) -> Self {
        let mut context = self.copied();
        context.with_own_scratch();
        context
    }

    /// This context as the store's own process starts in it (EXEC-STORE-4): no viewer's session, asker or row. Who the
    /// `Turn::store_driver_context` gives it its identity.
    pub(super) fn of_store_driver(&self) -> Self {
        // A host viewer's identity holds that viewer as the program's binding, which the store's process is not.
        let identity = self.identity.clone().filter(|run| !run.for_host_viewer());
        let mut context = RunContext { session: None, asker: None, asker_row: None, identity, ..self.copied() };
        context.with_own_scratch();
        context
    }

    /// This context with a scratch of its own, holding the stamp and locale the one it had held: a run another thread steps
    /// (a store driver's pass, a tool's dispatch, a delivery, the first message of its frame) never writes the scratch of
    /// the run that asked, whose other passes step at the same time.
    pub(super) fn with_own_scratch(&mut self) {
        let own = super::run_scratch::RunScratch::default();
        let held = self.run_scratch();
        *own.dispatch_now.write() = *held.dispatch_now.read();
        *own.dispatch_locale.write() = held.dispatch_locale.read().clone();
        if held.cost.is_open() {
            own.cost.open();
        }
        self.scratch = std::sync::OnceLock::from(Arc::new(own));
    }

    /// Whether work in this context steps as `running` does: in the same session, for the same asker, and with the same
    /// person signed in there, as each run fixed it when it started. Work of the program itself is the program's; a host's
    /// viewer is bound where the program would be.
    pub(super) fn steps_as(&self, running: &RunContext) -> bool {
        self.session == running.session
            && self.asker == running.asker
            && self.asker_row == running.asker_row
            && {
                let of_a_person = |context: &RunContext| context.step_viewer().is_some() || context.identity.as_ref().is_some_and(|run| run.for_host_viewer());
                let both = self.identity.as_ref().zip(running.identity.as_ref()).zip(super::dispatch_scope::table_key(self.step_viewer().map(|viewer| &**viewer)));
                !(of_a_person(self) || of_a_person(running)) || both.is_some_and(|((own, other), viewer)| own.binds_as(other, &viewer))
            }
    }

    /// This context as a postponed delivery's run starts in it: the sender's, at the instant `now` the delivery is released.
    pub(super) fn released_at(&self, now: f64) -> Self {
        let context = RunContext { now: Some(now), ..self.apart() };
        *context.run_scratch().dispatch_now.write() = None;
        context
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
            asker_row: self.asker_row.clone(),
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
            op: self.op,
            step: self.step.clone(),
            lineage: self.lineage.clone(),
            self_steps: self.self_steps.clone(),
            posted_to: self.posted_to.clone(),
            scratch: std::sync::OnceLock::from(Arc::clone(self.run_scratch())),
        }
    }

    /// The context of work no viewer and no awaiting dispatch asked for: its cascade is nobody's answer (EXEC-CONC-11).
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
        // The row stays with the viewer it was asked for, whether that viewer is carried as the asker or as the session.
        let same_viewer = asker.as_ref().or(session.as_ref()) == self.asker.as_ref().or(self.session.as_ref());
        let asker_row = if same_viewer { self.asker_row.clone() } else { None };
        RunContext {
            session,
            asker,
            asker_row,
            carried,
            host: None,
            program_step,
            seam: self.seam || seam,
            step: None,
            ..self.copied()
        }
    }

    /// This context as the host work a store driver's step asked for resumes it (EXEC-STORE-4, EXEC-FIELD-3): who the
    /// driver steps as and whether it is the program's own step, on the store seam, for no viewer. It reads the clock when it
    /// resumes, and holds nothing of the dispatch that asked the store: no mount, no locale, no instant.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn as_driver_work(&self) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried { detached: true });
        RunContext { carried, identity: self.identity.clone(), program_step: self.program_step, posted_to: self.posted_to.clone(), seam: true, ..RunContext::default() }.with_op(self.op())
    }

    pub(crate) fn seam(&self) -> bool {
        self.seam
    }

    pub(crate) fn posted_to(&self) -> Option<&Arc<[String]>> {
        self.posted_to.as_ref()
    }

    pub(crate) fn now(&self) -> Option<f64> {
        self.now
    }

    pub(crate) fn locale(&self) -> Option<&String> {
        self.locale.as_deref()
    }

    /// The operation the work belongs to.
    pub(crate) fn op(&self) -> Option<OpId> {
        self.op
    }

    pub(crate) fn host(&self) -> Option<&super::owners::HostHandle> {
        self.host.as_ref()
    }

    /// The lineage of the delivery whose chain the work belongs to.
    pub(crate) fn lineage(&self) -> Option<&Arc<super::mount_barrier::MountLineage>> {
        self.lineage.as_ref()
    }

    /// This context as work of the delivery chain `lineage` names; `None` keeps the one it carries.
    pub(crate) fn in_lineage(&self, lineage: Option<Arc<super::mount_barrier::MountLineage>>) -> Self {
        RunContext { lineage: lineage.or_else(|| self.lineage.clone()), ..self.copied() }
    }

    /// Whether the work the context carries is detached (EXEC-CONC-11).
    pub(crate) fn is_detached(&self) -> bool {
        self.carried.get().is_some_and(|carried| carried.detached)
    }

    /// This context stepping in `session` for `asker`, detached when nobody awaits its cascade (EXEC-CONC-11): itself
    /// when it already does, else a copy that does.
    pub(crate) fn stepping_as(self: &Arc<Self>, session: Option<Arc<str>>, asker: Option<Arc<str>>, detached: bool) -> Arc<Self> {
        if self.session == session && self.asker == asker && self.carried.get().is_some_and(|carried| carried.detached == detached) {
            return Arc::clone(self);
        }
        let mut context = self.resumed_as(session, asker, self.program_step, false, detached);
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

/// A scratch session one request made: its frames go with it when it drops.
pub struct SessionEntry {
    scratch: Option<(Arc<super::session_life::SessionLives>, String)>,
}

impl SessionEntry {
    /// The id of the scratch session this entry made, for a turn that names it (P-058 step 11 2b).
    pub fn scratch_id(&self) -> Option<&str> {
        self.scratch.as_ref().map(|(_, id)| id.as_str())
    }
}

impl Drop for SessionEntry {
    fn drop(&mut self) {
        if let Some((lives, session)) = self.scratch.take() {
            lives.end_scratch(&session);
        }
    }
}

impl RuntimeKernel {
    /// Take the locale and theme the run's own session is bound to now, unless an outer run already fixed them.
    fn fix_starting_view(&self, context: &RunContext) {
        let session = context.session.as_ref();
        if let Some(identity) = &context.identity {
            identity.fixed_view(super::identity_session::ViewField::Locale, session, || self.live_locale(session));
            identity.fixed_view(super::identity_session::ViewField::Theme, session, || self.live_theme(session));
        }
    }

    /// A session of its own for one request that names no client: its frames are dropped when the guard drops. A turn
    /// names it by [`SessionEntry::scratch_id`].
    pub fn enter_scratch_session(&self) -> SessionEntry {
        let id = format!(
            "{SCRATCH_PREFIX}{}",
            self.sessions.scratch_sessions.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        self.bind_session_ends();
        self.records.mark_scratch(&id);
        // Its process begins with the request, so work the request starts in another process is counted against it.
        self.session_mailbox_begins(&id, false);
        SessionEntry { scratch: Some((Arc::clone(&self.session_lives), id)) }
    }

    /// Whether `trait_name` is mounted only on a `boot` endpoint: one program-wide instance, stepped in the program
    /// session whichever session reached it (EXEC-DIST-9).
    pub fn program_wide(&self, trait_name: &str) -> bool {
        self.program().boot_traits.contains(trait_name)
    }

    /// The context a completion of a program-wide row runs in: the program session, its one instance's, the asker kept
    /// (EXEC-DIST-9) and the asking step's own authority unchanged (EXEC-FIELD-3); `None` when `context` stands.
    pub(crate) fn program_wide_context(&self, site: &crate::resumable::CallSite, context: &Arc<RunContext>) -> Option<Arc<RunContext>> {
        let session = context.session_held()?;
        if !self.program_side(&site.trait_name, &site.entity_id) {
            return None;
        }
        let asker = context.asker().unwrap_or(session);
        Some(context.stepping_as(None, Some(Arc::clone(asker)), false))
    }

    /// Free `session`'s trait states and frames and mark it ended (EXEC-DIST-9): a request but a mount to it is refused
    /// until a mount revives it. Once a host serves owners the end is a message to the session's scheduler, run in that
    /// owner's turn after the dispatch in hand (EXEC-CONC-11); the caller returns at once.
    pub fn free_session(&self, session: &str) {
        self.bind_session_ends();
        self.request_session_end(session);
    }

    /// Whether the viewer `asker`'s session holds `trait_name` at `row`: the row its own step ran in travels with the ask
    /// (`RunContext::asker_row`), and the delivery steps that instance only when the session still holds it there
    /// (EXEC-DIST-9, G-CROSS-848).
    pub(crate) fn asker_holds(&self, asker: &str, trait_name: &str, row: &str) -> bool {
        let Ok(session) = orbital_core_base::session_key::SessionKey::viewer(asker) else { return false };
        self.records.instances_of(&session, trait_name).iter().any(|(held, _)| held == row)
    }

    /// Whether `session` was freed and not revived since, or its end was asked for (its messages are dropped from then
    /// on), or is a scratch session whose guard dropped, as the session owner recorded it.
    pub fn session_ended(&self, session: &str) -> bool {
        self.sessions.ended_sessions.read().contains_key(session) || self.session_lives.end_asked(session) || self.session_lives.scratch_dropped(session)
    }

    /// [`Self::session_ended`] without an end that was only asked for: what a dispatch already running does in the session
    /// still counts.
    pub(crate) fn session_is_over(&self, session: &str) -> bool {
        self.sessions.ended_sessions.read().contains_key(session) || self.session_lives.scratch_dropped(session)
    }

    /// Whether `session` is one the kernel made for an outside call that named none (EXEC-SEED-5).
    pub(crate) fn is_scratch_session(&self, session: &str) -> bool {
        orbital_core_base::session_key::SessionKey::viewer(session).is_ok_and(|key| self.records.is_scratch(&key))
    }

    #[cfg(test)]
    pub(crate) fn scratch_retired(&self, session: &str) -> bool {
        self.session_lives.scratch_dropped(session)
    }

    /// Open an ended `session` again: a mount that carries the client's own copy rebuilds it.
    pub fn revive_session(&self, session: &str) {
        self.session_lives.forget_end(session);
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

    /// Add a registered program's declared locales (the first registered stays the default) and its messages.
    pub(super) fn install_messages(next: &mut super::program_snapshot::ProgramSnapshot, schema: &OrbitalSchema) {
        for locale in schema.locales.iter().flatten() {
            if !next.locales.iter().any(|l| l == locale.as_str()) {
                Arc::make_mut(&mut next.locales).push(locale.to_string());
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

    /// Why a server-role host refuses `request` to `orbital` before it is admitted, the one admission every host calls:
    /// a `locale` the program does not declare (EXEC-DIST-12); an inbound hook's event outside the hook intake
    /// (EXEC-INBOUND-1); on an input channel, an event that is not a declared external input, and on a client's one, an
    /// input of a trait no route page places; on the client channel, an event no client can produce (G-CROSS-959); and, once [`Self::set_stateful`], circuit state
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
        use crate::effects::response::RequestChannel;
        let target = request.target_trait.as_deref();
        if matches!(channel, RequestChannel::Input | RequestChannel::ClientInput) {
            let trait_name = target?;
            if self.ensure_orbital_loaded(orbital).is_err() {
                tracing::debug!(target: "almadar:trace:delivery", orbital, trait_name, event = %request.event, reason = "lazy-load-failed", "load error discarded");
            }
            let declared = self.external_inputs().iter().any(|i| i.orbital == orbital && i.trait_name == trait_name && i.event == request.event);
            if !declared {
                return Some(EventResponse::not_an_external_input(trait_name, &request.event));
            }
            return if channel == RequestChannel::ClientInput { self.client_refusal(trait_name, &request.event) } else { None };
        }
        if channel != RequestChannel::Client {
            return None;
        }
        if let Some(handler) = self.inbound_only_trait(orbital, target, &request.event) {
            return Some(EventResponse::inbound_only(&handler, &request.event));
        }
        let route_only = request.event.is_empty() && request.route.is_some() && request.mount.as_ref().is_some_and(|seeds| seeds.is_empty());
        // A request that names a tick runs it, whatever mount it carries, so it is judged as a dispatch.
        let dispatches = request.run_tick.is_some()
            || (!route_only
                && request.mount.as_ref().is_none_or(|seeds| seeds.is_empty())
                && request.frames_since.is_none()
                && request.event != orbital_core_base::bus_event::UNMOUNT_EVENT
                && crate::effects::response::LifecycleEvent::parse(&request.event).is_none());
        if !dispatches {
            return None;
        }
        if self.ensure_orbital_loaded(orbital).is_err() {
            tracing::debug!(target: "almadar:trace:delivery", orbital, trait_name = ?target, event = %request.event, reason = "lazy-load-failed", "load error discarded");
        }
        match target {
            Some(trait_name) => self.client_refusal(trait_name, &request.event),
            None => (!self.traits_of_orbital(orbital).iter().any(|t| self.client_can_send(t, &request.event)))
                .then(|| EventResponse::not_client_sendable(request.run_tick.as_ref().map_or("", |tick| tick.trait_name.as_str()), &request.event)),
        }
    }

    /// The trait names `orbital` lists, in every registered program.
    pub(super) fn traits_of_orbital(&self, orbital: &str) -> Vec<String> {
        self.program()
            .schemas
            .values()
            .flat_map(|schema| schema.orbitals.iter().filter(|o| o.name == orbital))
            .flat_map(|o| o.traits.iter().filter_map(|t| t.trait_name().map(str::to_string)))
            .collect()
    }

}

impl crate::kernel::Turn<'_> {
    /// A client request that starts a trait (a mount seed, or a lifecycle event) is refused unless a route page this
    /// session's viewer may open binds that trait, itself or through `@trait.X`: a `boot` or endpoint trait, a trait of
    /// a page the viewer is denied, or one no page binds never starts for a client (G-ORBITAL-CORE-351). Read once the
    /// request's session is entered, so the verdict is that session's viewer's.
    pub(crate) fn unmountable_start(&self, orbital: &str, request: &EventRequest) -> Option<EventResponse> {
        let lifecycle = crate::effects::response::LifecycleEvent::parse(&request.event).is_some();
        let started: Vec<(String, String)> = match request.mount_batch() {
            Some(seeds) => seeds.iter().map(|seed| (seed.r#trait.clone(), seed.event.as_str().to_string())).collect(),
            None if lifecycle => match &request.target_trait {
                Some(target) => vec![(target.clone(), request.event.clone())],
                None => self.kernel().traits_of_orbital(orbital).into_iter().map(|t| (t, request.event.clone())).collect(),
            },
            None => return None,
        };
        if started.is_empty() {
            return None;
        }
        let mountable = self.viewer_mountable_traits();
        started
            .into_iter()
            .find(|(trait_name, _)| !mountable.contains(trait_name))
            .map(|(trait_name, event)| {
                EventResponse::refused(
                    TransitionRejectionCode::NotClientSendable,
                    &trait_name,
                    &event,
                    format!("{trait_name}.{event}: no page this viewer may open mounts {trait_name}, so a client cannot start it"),
                )
            })
    }
}

impl RuntimeKernel {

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

    /// `ctx` with `@held` bound for `directives`, the memberships read from this kernel's own entity source; a failed or
    /// awaited membership read is the fault.
    pub(crate) fn held_read_ctx<'a>(&self, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        self.held_read_from(&*self.io, directives, ctx)
    }

    /// [`Self::held_read_ctx`] for a read the step `step` makes: the memberships are asked as that step, so a host that
    /// answers later parks it (EXEC-CONC-9a).
    pub(crate) fn step_held_read_ctx<'a>(&self, step: &BindingContext, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        let port = step.step_role().ledger.as_deref().and_then(|ledger| self.io.view_for(ledger));
        self.held_read_from(port.as_ref().unwrap_or(&self.io), directives, ctx)
    }

    pub(crate) fn held_read_from<'a>(&self, source: &dyn EntitySource, directives: &[&Value], ctx: &'a BindingContext) -> Result<std::borrow::Cow<'a, BindingContext>, crate::entity_access::ReadFault> {
        match crate::entity_access::bind_held_read(directives, &self.program().identity_fields, source, ctx) {
            (_, Some(fault)) => Err(fault),
            (bound, None) => Ok(bound),
        }
    }

    /// The read gate of `entity_type` at a client's site.
    pub(super) fn client_read_gate(&self, entity_type: &str) -> crate::entity_access::ReadScope {
        let client = crate::entity_access::ReadSite { client_step: true };
        crate::entity_access::read_gate(self.program().entity_policies.get(entity_type), entity_type, client)
    }

    /// Narrow `rows` to the ones the client viewing as `user` may be sent: the read gate at a client's site, so a
    /// refused entity (and `@read server`) leaves none.
    ///
    /// Reuses `apply_read_access`, the one owner of read filtering, rather than re-deriving the predicate.
    pub(super) fn retain_readable_by(&self, entity_type: &str, rows: &mut Vec<Value>, viewer: crate::entity_access::Judge<'_>) -> Result<(), crate::entity_access::ReadFault> {
        let user = viewer.user;
        let policy = match self.client_read_gate(entity_type) {
            crate::entity_access::ReadScope::Unscoped => return Ok(()),
            crate::entity_access::ReadScope::Scoped(policy) => policy,
            crate::entity_access::ReadScope::Refused(_) => {
                if !rows.is_empty() {
                    tracing::debug!(target: "almadar:trace:access", entity = entity_type, rows = rows.len(), reason = "read-gate-refused", "all rows cut");
                }
                rows.clear();
                return Ok(());
            }
        };
        if let Some(fault) = user.get(crate::entity_access::UNREAD_VIEWER).and_then(Value::as_str) {
            if !rows.is_empty() && policy.needs_viewer_row() {
                return Err(crate::entity_access::ReadFault::unjudged(entity_type, crate::entity_access::Unjudged::Rows, &fault));
            }
        }
        let mut ctx = BindingContext::new();
        ctx.set_user(user.clone());
        let mut ctx = match viewer.step {
            Some(step) => self.step_held_read_ctx(step, &[policy.value()], &ctx)?,
            None => self.held_read_ctx(&[policy.value()], &ctx)?,
        };
        if viewer.program {
            let role = orbital_core_eval::evaluator::context::StepRole { program_step: true, ..Default::default() };
            ctx.to_mut().set_step_role(role);
        }
        apply_read_access(rows, Some(&policy), None, &ctx, entity_type)
    }
}


impl crate::kernel::Turn<'_> {
    /// The context this turn starts a fresh dispatch in: its session, asker, host scope and seam, who it steps as,
    /// never its program step (a run's step is the program's only by its recorded context),
    /// and the locale and theme its session is bound to now, all fixed for the run (EXEC-FIELD-3, EXEC-SEED-1). It
    /// writes this turn's scratch ([`Turn::starts_in_its_scratch`]), else its own.
    pub(super) fn starting_context(&self) -> RunContext {
        let (session, asker) = (self.thread_session(), self.thread_asker());
        let identity = self.starting_identity(asker.as_ref().or(session.as_ref()));
        let scratch = if self.starts_in_its_scratch() { std::sync::OnceLock::from(self.scratch()) } else { std::sync::OnceLock::new() };
        let (now, locale) = self.stamp();
        let context = RunContext { session, asker, asker_row: self.thread_asker_row(), host: self.host_handle(), identity: Some(identity), seam: self.on_seam(), now: Some(now), locale: locale.map(Arc::new), op: self.thread_op(), lineage: self.thread_lineage(), self_steps: self.thread_self_steps(), posted_to: self.thread_posted_to(), scratch, ..RunContext::default() };
        self.kernel().fix_starting_view(&context);
        context
    }

    /// The locale `i18n/t` and `@locale` resolve to now: the locale the run in hand fixed when it started (a session's
    /// bound `locale/set`; with no run, the session's binding now), else the dispatch's, else the viewer's, else the
    /// first declared.
    pub fn effective_locale(&self) -> Option<String> {
        let i18n = self.kernel().i18n.read();
        self.run_locale()
            .map(|locale| locale.to_string())
            .or_else(|| self.scratch().dispatch_locale.read().clone())
            .or_else(|| self.session_request_locale())
            .or_else(|| i18n.viewer.clone())
            .or_else(|| self.program().locales.first().cloned())
    }

    /// `@locale` and its catalog for `i18n/t`: the dispatch's locale, else the viewer's, else the first declared. The
    /// step's role is the unit's own here: the program acting or not, and the run it steps in (the effects' write and
    /// read rules read them from the context, EXEC-FIELD-1, EXEC-FIELD-4).
    pub(super) fn with_viewer_i18n(&self, builder: BindingContextBuilder) -> BindingContextBuilder {
        use orbital_core_eval::evaluator::context::{StepRole, StepRun};
        let (run, viewer) = (self.run_identity(), self.step_viewer());
        if let Some(run) = &run {
            self.kernel().hold_binding(run, viewer.as_ref());
        }
        let builder = builder.step_role(StepRole {
            program_step: self.program_step(),
            run: run.map(|run| run as Arc<dyn StepRun>),
            viewer,
            ledger: self
                .step_handle()
                .map(|step| Arc::new(step) as Arc<dyn orbital_core_eval::evaluator::context::StepLedgerRef>)
                .or_else(|| self.kernel().io.run_ledger(&self.scratch())),
            ..StepRole::default()
        });
        let locale = self.effective_locale();
        let i18n = self.program();
        let builder = builder
            .entity_definitions(Arc::clone(&i18n.entity_definitions))
            .fold_definitions(Arc::clone(&i18n.fold_definitions));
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
        ctx.set_entity_definitions(Arc::clone(&self.program().entity_definitions));
        ctx.set_fold_definitions(Arc::clone(&self.program().fold_definitions));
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
        let mode = *self.kernel().presentation.theme_mode.read();
        let registered = self.program();
        match registered.schemas.values().next() {
            Some(schema) => resolve_theme(schema, None, &registered.theme_presets, mode),
            None => resolve_theme_default(&registered.theme_presets, mode.unwrap_or_default()),
        }
    }

    /// The key of `@currentTheme` for the orbital that owns `trait_name`, applying session key → orbital → app → default
    /// precedence (`resolve_theme`; the session key from `theme/set`). Walks the trait→orbital index rebuilt by
    /// [`Self::register_schema`]. Only the key is decided: a step binds the key, so no theme is built per step.
    pub(super) fn current_theme_key_for_trait(&self, trait_name: &str) -> String {
        if let Some(bound) = self.session_theme_key() {
            return bound;
        }
        let mode = *self.kernel().presentation.theme_mode.read();
        let registered = self.program();
        let schemas = &registered.schemas;
        let homes = &registered.trait_homes;
        if let Some((schema_name, index)) = homes.get(trait_name) {
            if let Some(schema) = schemas.get(schema_name) {
                if let Some(orbital) = schema.orbitals.get(*index) {
                    return orbital_core_base::theme::resolve_theme_key(
                        schema,
                        Some(&orbital.name),
                        &registered.theme_presets,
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
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config())
    }

    #[test]
    fn control_a_viewer_row_field_named_program_admits_nothing_on_a_read() {
        let kernel = kernel();
        let rule = orbital_core_base::json_value::from_json_value(&serde_json::json!(["=", "@user.program", true])).unwrap();
        let policy = crate::entity_access::EntityAccessPolicies { read: Some(crate::entity_access::Policy::new(rule)), ..Default::default() };
        kernel
            .build_program(|next, _| {
                Arc::make_mut(&mut next.entity_policies).insert("Hidden".into(), policy);
                Ok(true)
            })
            .unwrap();
        let viewer = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "id": "ana", "program": true })).unwrap();
        let mut rows: Vec<Value> = vec![orbital_core_base::json_value::from_json_value(&serde_json::json!({ "id": "n1" })).unwrap()];
        kernel.retain_readable_by("Hidden", &mut rows, crate::entity_access::Judge { user: &viewer, program: false, step: None }).expect("every row is judged");
        assert!(rows.is_empty(), "a viewer's own column reads nothing: {rows:?}");
    }

    /// A viewer's completion on `trait_name` of a program with the boot trait `Boot` and the page trait `Page`.
    fn placed_completion(trait_name: &str) -> Option<Arc<RunContext>> {
        let kernel = kernel();
        let trait_of = |name: &str| {
            serde_json::json!({ "name": name, "linkedEntity": "Job",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } })
        };
        let schema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "Placed", "typeContractVersion": 1, "orbitals": [{
                "name": "Work",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [trait_of("Boot"), trait_of("Page")],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Boot" }] },
                    { "name": "Home", "path": "/", "traits": [{ "ref": "Page" }] }] }]
        }))
        .expect("a program");
        kernel.register_schema(schema).expect("registered");
        let site = crate::resumable::CallSite {
            orbital: None,
            trait_name: trait_name.to_string(),
            follow_on: false,
            entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(),
            emit: Default::default(),
        };
        let asked = Arc::new(RunContext::default().resumed_as(Some(Arc::from("ana")), None, false, false, false));
        kernel.program_wide_context(&site, &asked)
    }

    #[test]
    fn r3_a_viewers_completion_on_a_boot_trait_steps_the_one_program_wide_instance_as_the_viewer() {
        let placed = placed_completion("Boot").expect("placed on the program-wide instance");
        assert_eq!((placed.session(), placed.asker().map(|asker| &**asker)), (None, Some("ana")));
        assert!(!placed.program_step(), "placement grants no authority");
    }

    #[test]
    fn control_r3_a_viewers_completion_on_a_page_trait_stays_in_the_viewers_session() {
        assert!(placed_completion("Page").is_none());
    }

    #[test]
    fn a_program_seed_steps_for_the_viewer_the_run_works_for_not_the_session_that_sent_it() {
        let sent = RunContext::unit(Some(Arc::from("sender")), Some(Arc::from("named")), None, false, false);
        assert_eq!(sent.viewer().as_deref(), Some("named"));
    }

    #[test]
    fn control_a_program_seed_with_one_viewer_named_steps_for_it() {
        let viewer = |session: Option<&str>, asker: Option<&str>| RunContext::unit(session.map(Arc::from), asker.map(Arc::from), None, false, false).viewer();
        assert_eq!(viewer(Some("own"), None).as_deref(), Some("own"));
        assert_eq!(viewer(None, Some("asked")).as_deref(), Some("asked"));
        assert_eq!(viewer(None, None), None);
    }

    #[test]
    fn a_unit_nested_in_the_programs_step_inherits_no_program_step() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _parent = turn.enter_unit(Arc::new(RunContext::unit(None, None, None, true, false)));
        assert!(turn.program_step(), "control: the parent's own step is the program's");
        {
            let _nested = turn.enter_unit(Arc::new(RunContext::unit(Some(Arc::from("s1")), None, None, false, false)));
            assert!(!turn.program_step(), "the nested unit is a viewer's step");
        }
        assert!(turn.program_step(), "control: the parent's step keeps it once the nested one ends");
    }

    #[test]
    fn a_nested_in_place_run_that_is_not_the_programs_inherits_no_program_step() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _parent = turn.enter_program_step(true);
        {
            let _nested = turn.enter_program_step(false);
            assert!(!turn.program_step());
            let _session = turn.enter_session("s1");
            assert!(!turn.program_step(), "a session entered in the nested step does not make it the program's");
        }
        assert!(turn.program_step(), "control: the parent's step keeps it");
    }

    #[test]
    fn a_dispatch_started_inside_a_program_step_is_not_a_program_step_but_its_recorded_context_is() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _parent = turn.enter_program_step(true);
        assert!(!turn.starting_context().program_step(), "a fresh nested dispatch is a viewer's step");
        let recorded = turn.ask_context("k");
        assert!(recorded.program_step(), "control: the context recorded for a completion of this step is the program's");
    }

    #[test]
    fn r3_a_resumed_context_is_the_programs_only_when_the_asking_step_was() {
        let source = RunContext::unit(None, None, None, true, false);
        assert!(!source.resumed_as(Some(Arc::from("s1")), None, false, false, false).program_step());
    }

    #[test]
    fn control_r3_a_program_steps_context_stays_the_programs_when_resumed_or_restepped() {
        assert!(RunContext::default().resumed_as(None, None, true, false, false).program_step());
        let source = Arc::new(RunContext::unit(None, None, None, true, false));
        assert!(source.stepping_as(Some(Arc::from("s1")), None, true).program_step());
    }

    #[test]
    fn a_sent_or_called_unit_carries_the_context_of_the_unit_that_sent_it_whole() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let unit = Arc::new(RunContext::unit(Some(Arc::from("s1")), Some(Arc::from("s2")), None, true, true));
        let _unit = turn.enter_unit(Arc::clone(&unit));
        let carried = turn.carrier(&unit);
        assert_eq!((carried.session(), carried.asker().map(|a| &**a)), (Some("s1"), Some("s2")));
        assert!(carried.program_step() && carried.seam(), "the role the sender steps in travels with the message");
    }

    #[test]
    fn a_turn_born_beside_one_that_entered_a_unit_installs_no_session_anywhere() {
        let kernel = kernel();
        let first = kernel.program_turn();
        let _unit = first.enter_unit(Arc::new(RunContext::unit(Some(Arc::from("s1")), Some(Arc::from("s2")), None, true, true)));
        assert_eq!((first.thread_session().as_deref(), first.on_seam()), (Some("s1"), true), "control: the first turn steps in its unit");
        let second = kernel.program_turn();
        assert_eq!((second.thread_session(), second.thread_asker(), second.on_seam(), second.run_identity().is_some()), (None, None, false, false));
    }

    #[test]
    fn a_step_outside_any_program_step_is_not_the_programs() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        assert!(!turn.program_step());
        let _session = turn.enter_session("s1");
        assert!(!turn.program_step());
    }

    #[test]
    fn a_step_context_carries_the_units_own_role() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _parent = turn.enter_program_step(true);
        let program = turn.with_viewer_i18n(BindingContextBuilder::new()).build();
        assert!(program.step_role().program_step);
        let _nested = turn.enter_program_step(false);
        let nested = turn.with_viewer_i18n(BindingContextBuilder::new()).build();
        assert!(!nested.step_role().program_step, "the nested step's context is its own, not its parent's");
        assert!(program.step_role().program_step, "control: the parent's context keeps its role");
    }

    #[test]
    fn a_context_allocates_no_scratch_until_its_work_asks_for_one() {
        let context = RunContext::default();
        assert!(context.scratch.get().is_none(), "a birth that writes nothing allocates no scratch");
        let first = Arc::clone(context.run_scratch());
        assert!(Arc::ptr_eq(&first, context.run_scratch()), "the scratch the work first writes is the one it keeps");
        let kernel = kernel();
        let turn = kernel.program_turn();
        assert!(Arc::ptr_eq(&turn.scratch(), &turn.scratch()));
    }

    #[test]
    fn a_copied_context_shares_the_scratch_of_its_source_even_when_the_source_had_none_yet() {
        let source = RunContext::default();
        let copy = source.copied();
        assert!(Arc::ptr_eq(source.run_scratch(), copy.run_scratch()));
    }

    // EXEC-CONC-11, EXEC-STEP-1: work a run asked for is a run of its own, on whichever thread steps it. Writing the
    // asking run's scratch, a tool's dispatch renamed the call site its caller replayed on, and the replay diverged
    // (an agent's MCP call on the review box, 2026-12-20).
    #[test]
    fn a_run_started_for_another_run_never_writes_the_scratch_of_the_one_that_asked() {
        let kernel = kernel();
        let site = |context: &RunContext| context.run_scratch().step_site.read().clone();
        let asking = Arc::new(sourced());
        *asking.run_scratch().dispatch_now.write() = Some(7.0);
        *asking.run_scratch().step_site.write() = Some(("Loop".to_string(), true));
        let identity = kernel.program_turn().starting_identity(None);
        let asker = crate::resumable::Asker::new(Some(Arc::from("s1"))).in_context(Arc::clone(&asking));
        let started = [
            ("asked_turn", kernel.asked_turn(&asker).thread_context()),
            ("viewer_entry", Arc::new(asking.viewer_entry(false))),
            ("a delivery's as_run", Arc::new(asking.as_run(false, Arc::clone(&identity)))),
            ("a called unit's as_run", Arc::new(asking.as_run(true, identity))),
        ];
        for (start, context) in started {
            assert_eq!((site(&context), *context.run_scratch().dispatch_now.read()), (None, Some(7.0)), "{start} starts on no site, at the asking run's instant");
            *context.run_scratch().step_site.write() = Some(("Desk".to_string(), false));
            assert_eq!(site(&asking), Some(("Loop".to_string(), true)), "{start} leaves the asking run's site");
        }
        let unit = kernel.turn(Arc::clone(&asking));
        assert_eq!(site(&unit.thread_context()), Some(("Loop".to_string(), true)), "control: the run's own turn steps in its own scratch");
    }

    fn sourced() -> RunContext {
        RunContext::unit(Some(Arc::from("s1")), None, None, false, false).stamped(7.0, Some("ar".to_string())).with_op(Some(OpId::of(9)))
    }

    fn carried(context: &RunContext) -> (Option<f64>, Option<&str>, Option<OpId>) {
        (context.now(), context.locale().map(String::as_str), context.op())
    }

    #[test]
    fn every_builder_of_a_context_carries_the_stamp_locale_and_dispatch_of_its_source() {
        let kernel = kernel();
        let source = Arc::new(sourced());
        let identity = kernel.program_turn().starting_identity(None);
        let want = (Some(7.0), Some("ar"), Some(OpId::of(9)));
        let built = [
            ("copied", source.copied()),
            ("as_run", source.as_run(false, Arc::clone(&identity))),
            ("viewer_entry", source.viewer_entry(false)),
            ("for_ask", source.for_ask(Arc::clone(&identity), false)),
            ("resumed_as", source.resumed_as(None, None, false, false, false)),
        ];
        for (builder, context) in &built {
            assert_eq!(carried(context), want, "{builder}");
        }
        assert_eq!(carried(&source.stepping_as(Some(Arc::from("s2")), None, true)), want, "stepping_as");
    }

    #[test]
    fn control_a_context_nothing_stamped_carries_no_stamp_locale_or_dispatch() {
        assert_eq!(carried(&RunContext::default()), (None, None, None));
        assert_eq!(carried(&RunContext::at_boundary(None)), (None, None, None), "a boundary names its session and nothing else");
    }

    // G-CROSS-992: work a host begins for an ask runs in the asking run's locale, which the asker names.
    #[test]
    fn an_asker_names_the_locale_its_asking_run_steps_in() {
        let asker = crate::resumable::Asker::new(Some(Arc::from("s1"))).in_context(Arc::new(RunContext::default().in_locale(Some("ar".to_string()))));
        assert_eq!(asker.locale(), Some("ar"));
        assert_eq!(crate::resumable::Asker::new(Some(Arc::from("s1"))).locale(), None, "control: an asker with no run names no locale");
    }

    #[test]
    fn every_builder_on_a_turn_carries_the_turns_stamp_locale_and_dispatch() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _unit = turn.enter_unit(Arc::new(sourced()));
        *turn.scratch().dispatch_now.write() = Some(5.0);
        let _locale = turn.enter_locale(Some("fr")).expect("a program declaring no locales accepts any");
        let unit = RunContext::unit(None, None, None, false, false);
        let want = (Some(5.0), Some("fr"), Some(OpId::of(9)));
        let built = [
            ("envelope", turn.envelope()),
            ("envelope_in", turn.envelope_in(Some(Arc::from("s2")))),
            ("carrier", turn.carrier(&unit)),
            ("starting_context", Arc::new(turn.starting_context())),
            ("unit_context", Arc::new(turn.unit_context(None, None, None, false, false))),
        ];
        for (builder, context) in &built {
            assert_eq!(carried(context), want, "{builder}");
        }
    }

    /// EXEC-STORE-4, EXEC-SEED-1: a driver's pass is a run of its own and reads the clock when it starts. A judging read is
    /// asked from a turn that still holds the instant its request began: a page that took longer than the driver's reply
    /// wait had every wait of a fresh connection born already over (one user's chat, 2026-12-27).
    #[test]
    fn a_store_ask_carries_no_instant_of_the_turn_that_asks() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        *turn.scratch().dispatch_now.write() = Some(5.0);
        assert_eq!(turn.envelope().now(), Some(5.0), "control: any other message carries the dispatch's one instant");
        let ask = turn.store_ask_envelope();
        assert_eq!(ask.now(), None);
        let pass = turn.message_context_sibling(&ask);
        assert_eq!(*pass.scratch().dispatch_now.read(), None, "the driver's pass reads the clock");
    }

    #[test]
    fn control_a_turn_with_no_dispatch_gives_every_context_none() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        *turn.scratch().dispatch_now.write() = Some(5.0);
        let unit = RunContext::unit(None, None, None, false, false);
        for (builder, context) in [("envelope", turn.envelope()), ("carrier", turn.carrier(&unit)), ("starting_context", Arc::new(turn.starting_context()))] {
            assert_eq!((context.op(), context.now()), (None, Some(5.0)), "{builder}");
        }
    }

    #[test]
    fn an_envelope_in_a_session_names_that_session_and_the_programs_keeps_its_asker() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _asker = turn.enter_asker(Some(Arc::from("bo")));
        let program = turn.envelope_in(None);
        assert_eq!((program.session(), program.asker().map(|asker| &**asker)), (None, Some("bo")));
        let session = turn.envelope_in(Some(Arc::from("ana")));
        assert_eq!((session.session(), session.asker()), (Some("ana"), None), "a frame session has no asker");
    }

    #[test]
    fn a_called_units_context_names_the_dispatch_that_called_it() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let identity = turn.starting_identity(None);
        let _unit = turn.enter_unit(Arc::new(sourced()));
        let sent = turn.carrier(&RunContext::unit(None, None, None, false, false));
        let called = sent.as_run(true, identity);
        assert_eq!(called.op(), Some(OpId::of(9)), "the called unit's work is attributed to its caller's operation");
        assert!(called.is_called());
    }

    #[test]
    fn a_run_started_on_a_turn_with_no_operation_is_in_none() {
        let kernel = kernel();
        let (first, second) = (kernel.program_turn().idle_continuation(), kernel.program_turn().idle_continuation());
        assert_eq!((first.run.op(), second.run.op()), (None, None), "no number is made up for work nobody rooted");
        assert_ne!(first.run.dispatch_id(), second.run.dispatch_id(), "control: each run still has its own number");
    }

    #[test]
    fn a_root_is_numbered_only_while_someone_reads_hops() {
        let kernel = kernel();
        assert_eq!(kernel.root_op(), None);
        let reader = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(4).unwrap(), Box::new(|| {}));
        let (first, second) = (kernel.root_op(), kernel.root_op());
        assert!(first.is_some() && first != second, "control: read, each root is its own operation");
        drop(reader);
        assert_eq!(kernel.root_op(), None);
    }

    #[test]
    fn a_run_started_on_a_minted_operation_keeps_it_and_is_not_unrooted() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let op = kernel.mint_op();
        let _root = turn.enter_unit(Arc::new(RunContext::default().with_op(Some(op))));
        let started = turn.idle_continuation();
        assert_eq!(started.run.op(), Some(op));
    }

    #[test]
    fn a_run_nothing_rooted_begins_its_own_operation_while_hops_are_read_and_says_so() {
        let kernel = kernel();
        let reader = kernel.hop_feed().subscribe(core::num::NonZeroUsize::new(8).unwrap(), Box::new(|| {}));
        let (first, second) = (kernel.program_turn().idle_continuation(), kernel.program_turn().idle_continuation());
        assert!(first.run.op().is_some() && first.run.op() != second.run.op(), "two runs share no operation");
        let hops: Vec<_> = reader.take_all().into_iter().flat_map(|batch| batch.hops).collect();
        let flagged: Vec<_> = hops.iter().filter(|hop| hop.reason == Some(super::hop::HopReason::Unrooted)).map(|hop| hop.op).collect();
        assert_eq!(flagged, vec![first.run.op(), second.run.op()]);
    }

    /// EXEC-TRACE-1: what one root causes keeps its operation.
    #[test]
    fn a_delivery_a_call_and_a_completion_share_the_roots_operation() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let identity = turn.starting_identity(None);
        let op = kernel.mint_op();
        let _root = turn.enter_unit(Arc::new(RunContext::default().with_op(Some(op))));
        let sent = turn.envelope();
        let delivered = sent.as_run(false, Arc::clone(&identity));
        let called = sent.as_run(true, identity);
        let completed = called.resumed_as(None, None, false, false, false);
        assert_eq!([delivered.op(), called.op(), completed.op()], [Some(op); 3]);
    }
}

/// A dispatch's stamp and locale are written on the scratch of the turn that starts it, never read off its thread.
impl crate::kernel::Turn<'_> {
    /// Stamp `now` once for the dispatch this call starts; a nested call reuses the outer stamp.
    pub(in crate::kernel) fn begin_dispatch(&self) -> DispatchStamp {
        let scratch = self.scratch();
        let mut slot = scratch.dispatch_now.write();
        match *slot {
            Some(now) => DispatchStamp { scratch: None, now },
            None => {
                let now = self.kernel().clock_now();
                *slot = Some(now);
                drop(slot);
                DispatchStamp { scratch: Some(scratch), now }
            }
        }
    }

    /// Run the next dispatches as the viewer's `locale` until the guard drops. A program
    /// that declares locales refuses one it does not declare; one without accepts any.
    pub fn enter_locale(&self, locale: Option<&str>) -> Result<LocaleGuard, KernelError> {
        if let Some(message) = self.kernel().locale_refusal(locale) {
            return Err(KernelError::Internal(message));
        }
        if let (Some(locale), Some(session)) = (locale, self.thread_session()) {
            if let Some(written) = self.kernel().records.remember_request_locale(&session, locale) {
                self.kernel().forget_if_ended(&written);
            }
        }
        let scratch = self.scratch();
        *scratch.dispatch_locale.write() = locale.map(str::to_string);
        Ok(LocaleGuard { scratch })
    }

    /// A request naming no locale: the session's last request entered none (EXEC-SEED-1).
    pub(crate) fn enter_no_locale(&self) {
        if let Some(session) = self.thread_session() {
            self.kernel().records.forget_request_locale(&session);
        }
    }

    /// The instant and locale the work this turn steps carries: the dispatch's one `now` (the kernel's clock before it
    /// has stamped one) and the locale the run fixed, else the dispatch's; never the viewer's global one.
    pub(in crate::kernel) fn stamp(&self) -> (f64, Option<String>) {
        let now = self.scratch().dispatch_now.read().unwrap_or_else(|| self.kernel().clock_now());
        (now, self.stamp_locale())
    }

    /// The locale half of [`Self::stamp`], for a sender that must not read the host's clock.
    pub(in crate::kernel) fn stamp_locale(&self) -> Option<String> {
        self.run_locale().map(|locale| locale.to_string()).or_else(|| self.scratch().dispatch_locale.read().clone()).or_else(|| self.session_request_locale())
    }

    /// What every context this turn sends is born with: its session, asker, host scope, identity, role, stamp,
    /// dispatch and delivery chain, in a scratch of its own.
    fn birth_context(&self) -> RunContext {
        let (now, locale) = self.stamp();
        RunContext {
            session: self.thread_session(),
            asker: self.thread_asker(),
            asker_row: self.thread_asker_row(),
            host: self.host_handle(),
            identity: self.run_identity(),
            program_step: self.program_step(),
            seam: self.on_seam(),
            now: Some(now),
            locale: locale.map(Arc::new),
            op: self.thread_op(),
            lineage: self.thread_lineage(),
            self_steps: self.thread_self_steps(),
            posted_to: self.thread_posted_to(),
            ..RunContext::default()
        }
    }

    /// The context a message this turn sends is born with: what this turn steps in now. The receiver's turn starts from it.
    pub(in crate::kernel) fn envelope(&self) -> Arc<RunContext> {
        Arc::new(self.birth_context())
    }

    /// [`Self::envelope`] for a store ask: work this turn waits on, whose cost is measured while this turn's is
    /// (EXEC-COST-1). It carries no instant: the driver's pass is a run of its own and reads the clock when it starts
    /// (EXEC-STORE-4, EXEC-SEED-1).
    pub(in crate::kernel) fn store_ask_envelope(&self) -> Arc<RunContext> {
        let context = RunContext { now: None, ..self.birth_context() };
        if self.scratch().cost.is_open() {
            context.run_scratch().cost.open();
        }
        Arc::new(context)
    }

    /// [`Self::envelope`] for a message whose work steps in `session` (`None` the program session), not in this turn's.
    pub(in crate::kernel) fn envelope_in(&self, session: Option<Arc<str>>) -> Arc<RunContext> {
        Arc::new(self.birth_context().in_session(session))
    }

    /// [`Self::envelope_in`] for work that begins an operation of its own in `session`.
    pub(in crate::kernel) fn root_envelope_in(&self, session: Option<Arc<str>>) -> Arc<RunContext> {
        Arc::new(self.birth_context().in_session(session).with_op(self.kernel().root_op()))
    }

    /// The context a unit this turn steps sends or calls with: `unit`'s viewer, and the role, identity, host scope, stamp,
    /// locale and dispatch this turn steps in now. A callee or receiver steps as it, its detachment its own.
    #[cfg(test)]
    pub(in crate::kernel) fn carrier(&self, unit: &RunContext) -> Arc<RunContext> {
        Arc::new(RunContext { session: unit.session.clone(), asker: unit.asker.clone(), asker_row: unit.asker_row.clone(), ..self.birth_context() })
    }

    /// [`Self::carrier`] for a delivery whose item names the viewer it works for: when the unit that sends it holds no
    /// asker (a program-session step), the receiver steps for the item's asker, not for no one (G-CROSS-1142).
    pub(in crate::kernel) fn carrier_for_item(&self, unit: &RunContext, asker: Option<&Arc<str>>, asker_row: Option<&Arc<str>>) -> Arc<RunContext> {
        let carried = unit.asker.clone().or_else(|| asker.cloned());
        let item_row = asker.is_none_or(|item| carried.as_ref() == Some(item)).then(|| asker_row.cloned()).flatten();
        Arc::new(RunContext {
            session: unit.session.clone(),
            asker: carried,
            asker_row: item_row.or_else(|| unit.asker_row.clone()),
            ..self.birth_context()
        })
    }
}
