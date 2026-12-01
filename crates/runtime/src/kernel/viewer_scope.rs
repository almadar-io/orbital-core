//! Who is viewing: the session, locale, theme, and which rows they may read.

use super::*;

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
    /// Who the run steps as, fixed when it starts (EXEC-FIELD-3); a called unit steps as its caller.
    identity: Arc<super::identity_session::RunIdentity>,
    /// The keyed asks the run is parked on, held as its own until it resumes or is dropped.
    asks: Option<super::identity_session::AskHold>,
    /// The run is a program-session step's, or continues one: it steps as the program (EXEC-FIELD-3, EXEC-FIELD-4).
    program_step: bool,
    /// The run steps on the seam, for no viewer: its `@user` is the anonymous viewer (EXEC-IDENTITY-1).
    seam: bool,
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
            .finish()
    }
}

/// The detachment (EXEC-CONC-10) a run steps in.
#[derive(Debug, Clone, Default)]
struct Carried {
    detached: bool,
}

impl Carried {
    fn of_thread() -> Self {
        Carried { detached: super::owners::DetachedScope::current() }
    }

    fn enter(&self) -> CarriedGuard {
        CarriedGuard {
            _detached: (super::owners::DetachedScope::current() != self.detached).then(|| super::owners::DetachedScope::set(self.detached)),
        }
    }
}

impl RunContext {
    /// Take the detachment from the calling thread now, for a run first driven on another thread.
    /// The session the run steps in; `None` for the program session.
    pub(crate) fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// The session the run steps in, as held; `None` for the program session.
    pub(crate) fn session_held(&self) -> Option<&Arc<str>> {
        self.session.as_ref()
    }

    /// Who asked for the program-session step the run continues; `None` outside one.
    pub(crate) fn asker(&self) -> Option<&Arc<str>> {
        self.asker.as_ref()
    }

    /// The viewer a program seed of the run steps for: its session, else who asked for it.
    pub(crate) fn viewer(&self) -> Option<Arc<str>> {
        self.session.clone().or_else(|| self.asker.clone())
    }

    pub(crate) fn carry_detachment(&self) {
        let _ = self.carried.get_or_init(Carried::of_thread);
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

    /// The context of a unit another owner called this kernel for: the caller's viewer, host scope and step.
    pub(crate) fn called(session: Option<Arc<str>>, asker: Option<Arc<str>>, host: Option<super::owners::HostHandle>, identity: Arc<super::identity_session::RunIdentity>, program_step: bool, seam: bool) -> Self {
        RunContext { session, asker, carried: std::sync::OnceLock::new(), peak: None, host, called: true, identity, asks: None, program_step, seam }
    }

    /// The context of work a thread steps now, detachment included, for a host that resumes it there.
    pub(crate) fn of_thread(session: Option<Arc<str>>, asker: Option<Arc<str>>, identity: Arc<super::identity_session::RunIdentity>, program_step: bool, seam: bool) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried::of_thread());
        RunContext { session, asker, carried, peak: None, host: None, called: false, identity, asks: None, program_step, seam }
    }

    /// The context of work no viewer and no awaiting dispatch asked for: its cascade is nobody's answer (EXEC-CONC-10).
    pub(crate) fn detached() -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(Carried { detached: true });
        RunContext { carried, ..RunContext::default() }
    }

    /// This context as a completion resumes it: stepping in `session` for `asker`, as the step that made the ask did,
    /// with the run's identity, detachment, and the `program_step` and `seam` of that step. It holds no host scope,
    /// peak window or ask: it is a value a host keeps and enters again.
    pub(crate) fn resumed_as(&self, session: Option<Arc<str>>, asker: Option<Arc<str>>, program_step: bool, seam: bool) -> Self {
        let carried = std::sync::OnceLock::new();
        let _ = carried.set(self.carried.get().cloned().unwrap_or_else(Carried::of_thread));
        RunContext { session, asker, carried, peak: None, host: None, called: self.called, identity: Arc::clone(&self.identity), asks: None, program_step: self.program_step || program_step, seam: self.seam || seam }
    }

    /// This context stepping in `session` for `asker`, detached when nobody awaits its cascade (EXEC-CONC-10): itself
    /// when it already does, else a copy that does.
    pub(crate) fn stepping_as(self: &Arc<Self>, session: Option<Arc<str>>, asker: Option<Arc<str>>, detached: bool) -> Arc<Self> {
        if self.session == session && self.asker == asker && self.carried.get().is_some_and(|carried| carried.detached == detached) {
            return Arc::clone(self);
        }
        let mut context = self.resumed_as(session, asker, false, false);
        context.carried = std::sync::OnceLock::from(Carried { detached });
        Arc::new(context)
    }

    pub(crate) fn is_called(&self) -> bool {
        self.called
    }

    /// Who the run steps as.
    pub(crate) fn identity(&self) -> &Arc<super::identity_session::RunIdentity> {
        &self.identity
    }
}

struct CarriedGuard {
    _detached: Option<super::owners::DetachedScope>,
}

/// The scopes a drive of a run holds on its thread; each puts back what the thread had when it drops.
pub struct ContextGuard {
    _viewer: Option<(SessionGuard, AskerGuard)>,
    _carried: CarriedGuard,
    _host: Option<super::owners::HostScopeTicket>,
    _identity: super::identity_session::RunIdentityGuard,
    _seam: Option<SeamGuard>,
    _program_step: Option<crate::effects::executor::ProgramStepScope>,
}

impl RuntimeKernel {
    /// The context the calling thread starts a dispatch in: its session, asker, host scope and step, who it steps as,
    /// and the locale and theme its session is bound to now, all fixed for the run (EXEC-FIELD-3, EXEC-SEED-1).
    pub(super) fn starting_context(&self) -> RunContext {
        let (session, asker) = (self.thread_session(), self.thread_asker());
        let identity = self.starting_identity(asker.as_ref().or(session.as_ref()));
        let (program_step, seam) = (crate::effects::executor::ProgramStepScope::active(), self.on_seam());
        let context = RunContext { session, asker, carried: std::sync::OnceLock::new(), peak: None, host: self.current_host_scope(), called: false, identity, asks: None, program_step, seam };
        self.fix_starting_view(&context);
        context
    }

    /// Take the locale and theme the run's own session is bound to now, unless an outer run already fixed them.
    fn fix_starting_view(&self, context: &RunContext) {
        let session = context.session.as_ref();
        context.identity.fixed_locale(session, || self.live_locale(session));
        context.identity.fixed_theme(session, || self.live_theme(session));
    }

    /// Step in `context` from this thread until the guard drops. A thread already in it (the one that started the
    /// dispatch and drives it straight on) enters nothing.
    pub(crate) fn enter_context(&self, context: &RunContext) -> ContextGuard {
        let carried = context.carried.get_or_init(Carried::of_thread).enter();
        let viewer = (self.thread_session() != context.session || self.thread_asker() != context.asker).then(|| {
            let session = match &context.session {
                Some(session) => self.enter_session(session),
                None => self.enter_program_session(),
            };
            (session, self.enter_asker(context.asker.clone()))
        });
        let host = context.host.clone().map(|handle| self.open_host_scope(handle));
        let identity = self.enter_run_identity(Arc::clone(&context.identity));
        let seam = context.seam.then(|| self.enter_store_seam());
        let program_step = context.program_step.then(crate::effects::executor::ProgramStepScope::enter);
        ContextGuard { _viewer: viewer, _carried: carried, _host: host, _identity: identity, _seam: seam, _program_step: program_step }
    }

    /// Dispatch in `session` from this thread until the guard drops (EXEC-DIST-9): the frames this thread's dispatches
    /// read and write are that session's.
    pub fn enter_session(&self, session: &str) -> SessionGuard {
        let thread = orbital_core_base::sync::current_thread();
        let outer = self.sessions.session_by_thread.write().insert(thread, Arc::from(session));
        SessionGuard { slot: Arc::clone(&self.sessions.session_by_thread), thread, outer, scratch: None }
    }

    /// A session of its own for one request that names no client: its frames are dropped when the guard drops.
    pub fn enter_scratch_session(&self) -> SessionGuard {
        let id = format!(
            "{SCRATCH_PREFIX}{}",
            self.sessions.scratch_sessions.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        self.view_records.mark_scratch(&id);
        let mut guard = self.enter_session(&id);
        guard.scratch = Some((self.session_tables(), Arc::clone(&self.view_records), id));
        guard
    }

    /// Whether `trait_name` is mounted only on a `boot` endpoint: one program-wide instance, stepped in the program
    /// session whichever session reached it (EXEC-DIST-9).
    pub fn program_wide(&self, trait_name: &str) -> bool {
        self.registry.boot_traits.read().contains(trait_name)
    }

    /// Step in the program session from this thread until the guard drops: the deliveries a viewer's dispatch made to
    /// the server's traits run on their one program-wide instance (EXEC-DIST-9).
    pub(crate) fn enter_program_session(&self) -> SessionGuard {
        let thread = orbital_core_base::sync::current_thread();
        let outer = self.sessions.session_by_thread.write().remove(&thread);
        SessionGuard { slot: Arc::clone(&self.sessions.session_by_thread), thread, outer, scratch: None }
    }

    /// The viewer the program-session step this thread runs works for, when one asked for it.
    pub(super) fn thread_asker(&self) -> Option<Arc<str>> {
        self.sessions.asker_by_thread.read().get(&orbital_core_base::sync::current_thread()).cloned()
    }

    /// Who asked for the program-session step this thread runs until the guard drops: `Some` for a delivery a viewer's
    /// dispatch made to a program-wide trait, `None` for work no viewer asked for (a store driver's run, a tick).
    pub(crate) fn enter_asker(&self, asker: Option<Arc<str>>) -> AskerGuard {
        let thread = orbital_core_base::sync::current_thread();
        let mut askers = self.sessions.asker_by_thread.write();
        let outer = match asker {
            Some(session) => askers.insert(thread, session),
            None => askers.remove(&thread),
        };
        AskerGuard { slot: Arc::clone(&self.sessions.asker_by_thread), thread, outer }
    }

    /// Step work that belongs to no viewer from this thread until the guard drops: a store driver's run (EXEC-STORE-4) or
    /// a program-session tick (EXEC-IDENTITY-1); its `@user` is the anonymous viewer.
    pub(super) fn enter_store_seam(&self) -> SeamGuard {
        let thread = orbital_core_base::sync::current_thread();
        let entered = self.sessions.seam_threads.write().insert(thread);
        SeamGuard { slot: Arc::clone(&self.sessions.seam_threads), thread, entered }
    }

    /// The tables a session's instances live in, for whatever frees one.
    pub(super) fn session_tables(&self) -> SessionTables {
        SessionTables {
            frames: Arc::clone(&self.frames),
            carried: Arc::clone(&self.carried_rows),
            states: Arc::clone(&self.state_manager),
            renders: Arc::clone(&self.renders),
            composed: Arc::clone(&self.composed_callsite),
            deadlines: Arc::clone(&self.deadlines),
            repaint_seen: Arc::clone(&self.repaint_seen),
            deferred_asks: Arc::clone(&self.deferred_asks),
            removed_rows: Arc::clone(&self.removed_rows),
            identities: Arc::clone(&self.sessions.identities),
            themes: Arc::clone(&self.sessions.themes),
            locales: Arc::clone(&self.sessions.locales),
            pages: Arc::clone(&self.sessions.pages),
            mounts: Arc::clone(&self.mount.read().sessions),
            #[cfg(feature = "wire-drivers")]
            sockets: Arc::clone(&self.tls),
        }
    }

    /// The session this thread entered; `None` is the program session (ticks, boot, hooks, in-program asks).
    pub fn thread_session(&self) -> Option<Arc<str>> {
        self.sessions.session_by_thread
            .read()
            .get(&orbital_core_base::sync::current_thread())
            .cloned()
    }

    /// Free `session`'s trait states and frames and mark it ended (EXEC-DIST-9): a request but a mount to it is refused
    /// until a mount revives it. Once a host serves owners the end is a message to the session's scheduler, run in that
    /// owner's turn after the dispatch in hand (EXEC-CONC-10); the caller returns at once.
    pub fn free_session(&self, session: &str) {
        if !self.request_session_end(session) {
            self.forget_session_deadlines(session);
        }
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
        let mut sessions: Vec<String> = self
            .frames
            .read()
            .keys()
            .filter_map(|(_, eid)| eid.split_once(SESSION_SEPARATOR).map(|(_, s)| s.to_string()))
            .collect();
        sessions.sort();
        sessions.dedup();
        sessions
    }

    /// The dispatch clock: the configured one, else the wall clock.
    pub(crate) fn clock_now(&self) -> f64 {
        match &self.config.clock {
            Some(clock) => clock(),
            None => orbital_core_base::time_util::now_millis_f64(),
        }
    }

    /// Stamp `now` once for the dispatch this call starts; a nested call reuses the outer stamp.
    pub(super) fn begin_dispatch(&self) -> DispatchStamp {
        let mut slot = self.step.dispatch_now.write();
        match *slot {
            Some(now) => DispatchStamp { slot: None, now },
            None => {
                let now = self.clock_now();
                *slot = Some(now);
                DispatchStamp {
                    slot: Some(Arc::clone(&self.step.dispatch_now)),
                    now,
                }
            }
        }
    }

    /// Add a registered program's declared locales (the first registered stays the default) and its messages.
    pub(super) fn install_messages(&self, schema: &OrbitalSchema) {
        let mut i18n = self.i18n.write();
        for locale in schema.locales.iter().flatten() {
            if !i18n.locales.contains(locale) {
                i18n.locales.push(locale.clone());
            }
        }
        for (locale, messages) in schema.messages.iter().flatten() {
            Arc::make_mut(Arc::make_mut(&mut i18n.catalogs).entry(locale.clone()).or_default())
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

    /// Run the next dispatches as the viewer's `locale` until the guard drops. A program
    /// that declares locales refuses one it does not declare; one without accepts any.
    pub fn enter_locale(&self, locale: Option<&str>) -> Result<LocaleGuard, KernelError> {
        if let Some(message) = self.locale_refusal(locale) {
            return Err(KernelError::Internal(message));
        }
        *self.step.dispatch_locale.write() = locale.map(str::to_string);
        Ok(LocaleGuard {
            slot: Arc::clone(&self.step.dispatch_locale),
        })
    }

    /// Why `locale` cannot be a viewer's: the program declares locales and this is not one of them.
    pub fn locale_refusal(&self, locale: Option<&str>) -> Option<String> {
        let locale = locale?;
        let i18n = self.i18n.read();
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
        self.stateful.store(stateful, std::sync::atomic::Ordering::SeqCst);
    }

    /// No browser runs this kernel's `[client]` traits (a guest session): it delivers to them and runs them itself
    /// instead of leaving them to a browser (EXEC-ENDPOINT-3a).
    pub fn set_runs_client_traits(&self, runs: bool) {
        self.runs_client_traits.store(runs, std::sync::atomic::Ordering::SeqCst);
        self.effect_executor.set_asks_viewer(runs);
    }

    pub fn runs_client_traits(&self) -> bool {
        self.runs_client_traits.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Name the one trait whose `persist create` skips the `@create` policy: the seed writer a guest's opener declared.
    pub fn set_seed_writer(&self, trait_name: Option<String>) {
        *self.seed_writer.lock() = trait_name;
    }

    pub(crate) fn is_seed_writer(&self, trait_name: &str) -> bool {
        self.seed_writer.lock().as_deref() == Some(trait_name)
    }

    /// Why a server-role host refuses `request` before it is admitted, the one admission every host calls: a `locale`
    /// the program does not declare (EXEC-DIST-12), and, once [`Self::set_stateful`], circuit state on a request that
    /// is not a delegated leg (EXEC-DIST-11). A host strips and checks nothing itself.
    pub fn refusal(&self, request: &EventRequest) -> Option<EventResponse> {
        if let Some(message) = self.locale_refusal(request.locale.as_deref()) {
            return Some(EventResponse::refused_request(TransitionRejectionCode::LocaleNotDeclared, &request.event, message));
        }
        if !self.stateful.load(std::sync::atomic::Ordering::SeqCst) {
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

    /// The locale `i18n/t` and `@locale` resolve to now: the locale the run in hand fixed when it started (a session's
    /// bound `locale/set`; with no run, the session's binding now), else the dispatch's, else the viewer's, else the
    /// first declared.
    pub fn effective_locale(&self) -> Option<String> {
        let i18n = self.i18n.read();
        self.run_locale()
            .map(|locale| locale.to_string())
            .or_else(|| self.step.dispatch_locale.read().clone())
            .or_else(|| i18n.viewer.clone())
            .or_else(|| i18n.locales.first().cloned())
    }

    /// `@locale` and its catalog for `i18n/t`: the dispatch's locale, else the viewer's, else the first declared.
    pub(super) fn with_viewer_i18n(&self, builder: BindingContextBuilder) -> BindingContextBuilder {
        let locale = self.effective_locale();
        let i18n = self.i18n.read();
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
        match self.registry.schemas.read().values().next() {
            Some(schema) => resolve_theme(schema, None, &self.presentation.theme_presets.read(), mode),
            None => resolve_theme_default(&self.presentation.theme_presets.read(), mode.unwrap_or_default()),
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
        let schemas = self.registry.schemas.read();
        let homes = self.registry.trait_homes.read();
        if let Some((schema_name, index)) = homes.get(trait_name) {
            if let Some(schema) = schemas.get(schema_name) {
                if let Some(orbital) = schema.orbitals.get(*index) {
                    return orbital_core_base::theme::resolve_theme_key(
                        schema,
                        Some(&orbital.name),
                        &self.presentation.theme_presets.read(),
                        mode,
                    );
                }
            }
        }
        orbital_core_base::theme::resolve_theme_default_key(&self.presentation.theme_presets.read(), mode.unwrap_or_default())
    }

    /// Narrow `rows` to the ones `user` may read, using the entity's declared `@read` policy.
    ///
    /// Reuses `apply_read_access`, the one owner of read filtering, rather than re-deriving the predicate.
    pub fn retain_readable_by(&self, entity_type: &str, rows: &mut Vec<Value>, user: &Value) {
        let policy = self
            .registry.entity_policies
            .read()
            .get(entity_type)
            .and_then(|p| p.read.clone());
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
