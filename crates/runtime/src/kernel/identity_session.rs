//! A session's bound identity (EXEC-IDENTITY-1, -3, -4): `identity/sign-in` binds a sealed `Verified`'s subject to the
//! session, `identity/sign-out` clears it, and `@user` for a dispatch in a bound session is the program's `[identity]`
//! row of that subject.

use super::step_effects::push_with_completion;
use crate::effects::frame_delta::FrameIdentity;
use super::*;
use orbital_core_base::sealed::VERIFIED;
use orbital_core_base::viewer::{is_identity_effect, SIGN_IN};

/// What a session's `@user` is once it took part in the identity effects.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum IdentityBinding {
    /// `user` is the session's `@user`: a `[runtime]` identity's row, kept in the binding so it is freed with the
    /// session, or the `[persistent]` identity's row as last read, held until the kernel writes that entity; `None`
    /// reads the persistent row from its store.
    Subject { subject: Arc<str>, user: Option<Value> },
    Anonymous,
}

/// Holds a step's harness identity; dropping it restores the identity the session had.
pub(crate) struct ReplayIdentity {
    identities: Arc<RwLock<HashMap<String, IdentityBinding>>>,
    session: String,
    previous: Option<IdentityBinding>,
}

impl Drop for ReplayIdentity {
    fn drop(&mut self) {
        let mut identities = self.identities.write();
        match self.previous.take() {
            Some(previous) => identities.insert(std::mem::take(&mut self.session), previous),
            None => identities.remove(&self.session),
        };
    }
}

/// The session key of the program session (ticks, boot, hooks).
const PROGRAM_SESSION: &str = "";

/// What one dispatch holds for each session key it has read; `None` as a key is the program session.
#[derive(Default, Clone)]
struct Fixed<T> {
    first: Option<(Option<Arc<str>>, T)>,
    more: Vec<(Option<Arc<str>>, T)>,
}

impl<T> Fixed<T> {
    fn slot(&mut self, key: &str) -> Option<&mut T> {
        self.first
            .iter_mut()
            .chain(self.more.iter_mut())
            .find(|(held, _)| held.as_deref().unwrap_or(PROGRAM_SESSION) == key)
            .map(|(_, binding)| binding)
    }

    fn insert(&mut self, key: Option<Arc<str>>, held: T) {
        match self.first {
            None => self.first = Some((key, held)),
            Some(_) => self.more.push((key, held)),
        }
    }
}

/// A session's locale and theme as one dispatch holds them (EXEC-SEED-1): each read once, the run's own session's when
/// it starts and any other on the run's first read of it, then fixed for the run. The outer `None` is not read yet.
#[derive(Default, Clone)]
struct SessionView {
    locale: Option<Option<Arc<str>>>,
    theme: Option<Option<Arc<str>>>,
}

/// Who one dispatch steps as (EXEC-FIELD-3): each session's `@user` binding read once, the run's own when it starts and
/// any other on the run's first read of it, then fixed for the run, its replays, the units it calls, the runs it starts
/// and the completions of the asks it makes. Only the run's own committed sign-in or sign-out changes it.
#[derive(Default)]
pub(crate) struct RunIdentity {
    bindings: orbital_core_base::sync::Mutex<Fixed<Option<IdentityBinding>>>,
    /// The locale and theme the run reads, fixed like its identity; only the run's own committed `locale/set` and
    /// `theme/set` change them.
    views: orbital_core_base::sync::Mutex<Fixed<SessionView>>,
    /// The session the run steps for: who asked for it, else its own session; `None` is the program session.
    viewer: Option<Arc<str>>,
    /// The last bound user this run read and its roster-stamped copy, so its steps share one stamped value.
    stamped: orbital_core_base::sync::Mutex<Option<(Value, bool, Value)>>,
}

impl std::fmt::Debug for RunIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let held = self.bindings.lock();
        let keys: Vec<&str> = held.first.iter().chain(held.more.iter()).map(|(key, _)| key.as_deref().unwrap_or(PROGRAM_SESSION)).collect();
        f.debug_struct("RunIdentity").field("sessions", &keys).finish()
    }
}

impl RunIdentity {
    /// `key`'s binding for the run: the one it holds, else `live` read now and held from then on.
    fn fixed(&self, key: Option<&Arc<str>>, live: impl FnOnce() -> Option<IdentityBinding>) -> Option<IdentityBinding> {
        let mut held = self.bindings.lock();
        if let Some(binding) = held.slot(key.map_or(PROGRAM_SESSION, |key| &**key)) {
            return binding.clone();
        }
        let binding = live();
        held.insert(key.cloned(), binding.clone());
        binding
    }

    /// The run's own committed sign-in or sign-out of `session`.
    fn commit(&self, session: &str, binding: IdentityBinding) {
        let mut held = self.bindings.lock();
        match held.slot(session) {
            Some(slot) => *slot = Some(binding),
            None => held.insert(Some(Arc::from(session)), Some(binding)),
        }
    }

    /// EXEC-FIELD-4: whether no identity is bound for the session the run steps for, so its `@user` is the anonymous
    /// viewer. The binding the run holds decides (its own committed sign-in or sign-out included), never `@user`.
    pub(crate) fn unbound(&self) -> bool {
        let key = self.viewer.as_deref().unwrap_or(PROGRAM_SESSION);
        let held = self.bindings.lock();
        let binding = held.first.iter().chain(held.more.iter()).find(|(session, _)| session.as_deref().unwrap_or(PROGRAM_SESSION) == key);
        !matches!(binding, Some((_, Some(IdentityBinding::Subject { .. }))))
    }

    /// `key`'s bound locale for the run: the one it holds, else `live` read now and held from then on.
    pub(super) fn fixed_locale(&self, key: Option<&Arc<str>>, live: impl FnOnce() -> Option<Arc<str>>) -> Option<Arc<str>> {
        let name = key.map_or(PROGRAM_SESSION, |key| &**key);
        let mut held = self.views.lock();
        if let Some(Some(locale)) = held.slot(name).map(|view| view.locale.clone()) {
            return locale;
        }
        let locale = live();
        match held.slot(name) {
            Some(view) => view.locale = Some(locale.clone()),
            None => held.insert(key.cloned(), SessionView { locale: Some(locale.clone()), theme: None }),
        }
        locale
    }

    /// `key`'s bound theme key for the run: the one it holds, else `live` read now and held from then on.
    pub(super) fn fixed_theme(&self, key: Option<&Arc<str>>, live: impl FnOnce() -> Option<Arc<str>>) -> Option<Arc<str>> {
        let name = key.map_or(PROGRAM_SESSION, |key| &**key);
        let mut held = self.views.lock();
        if let Some(Some(theme)) = held.slot(name).map(|view| view.theme.clone()) {
            return theme;
        }
        let theme = live();
        match held.slot(name) {
            Some(view) => view.theme = Some(theme.clone()),
            None => held.insert(key.cloned(), SessionView { locale: None, theme: Some(theme.clone()) }),
        }
        theme
    }

    /// The run's own committed `locale/set` of `session`, or the server's answer to its delegated one.
    pub(super) fn commit_locale(&self, session: &str, locale: Option<Arc<str>>) {
        let mut held = self.views.lock();
        match held.slot(session) {
            Some(view) => view.locale = Some(locale),
            None => held.insert(Some(Arc::from(session)), SessionView { locale: Some(locale), theme: None }),
        }
    }

    /// The run's own committed `theme/set` or `theme/clear` of `session`, or the server's answer to its delegated one.
    pub(super) fn commit_theme(&self, session: &str, theme: Option<Arc<str>>) {
        let mut held = self.views.lock();
        match held.slot(session) {
            Some(view) => view.theme = Some(theme),
            None => held.insert(Some(Arc::from(session)), SessionView { locale: None, theme: Some(theme) }),
        }
    }

    /// A persistent identity's row, read once for the subject the run holds.
    fn keep_user(&self, key: Option<&Arc<str>>, subject: &Arc<str>, user: &Value) {
        if let Some(Some(IdentityBinding::Subject { subject: held, user: slot @ None })) = self.bindings.lock().slot(key.map_or(PROGRAM_SESSION, |key| &**key)) {
            if *held == *subject {
                *slot = Some(user.clone());
            }
        }
    }

    /// [`with_roster`] of `user`, built once while `user` (the same allocation) and `roster` stay what this run read.
    fn stamped(&self, user: Value, roster: bool) -> Value {
        let mut held = self.stamped.lock();
        if let Some((from, flag, stamped)) = &*held {
            if *flag == roster && same_object(from, &user) {
                return stamped.clone();
            }
        }
        let stamped = with_roster(user.clone(), roster);
        *held = Some((user, roster, stamped.clone()));
        stamped
    }
}

/// Each thread's run identity while it drives a run, for the kernels that share one session table.
pub(super) type RunIdentities = Arc<RwLock<HashMap<orbital_core_base::sync::ThreadKey, Arc<RunIdentity>>>>;

/// Each keyed ask a parked dispatch made, by its key, with the context of the step that made it: the host answers a
/// parked dispatch's asks outside its drive, where none of it is entered on the thread.
pub(super) type AskIdentities = Arc<RwLock<HashMap<String, Arc<super::viewer_scope::RunContext>>>>;

/// The host keys of deferred asks a parked dispatch's drop ended: a late answer to one is refused, until its terminal
/// answer or its stream's end arrives.
pub(super) type DroppedAsks = Arc<RwLock<std::collections::HashSet<String>>>;

/// The keyed asks a parked dispatch holds its identity for: dropped, when the dispatch resumes or is dropped, they go.
pub(crate) struct AskHold {
    held: AskIdentities,
    keys: Vec<String>,
    /// The deferred asks table, until the dispatch resumes: dropped unresumed, its keyed asks end there too.
    deferred: Option<Arc<RwLock<HashMap<(String, String), Vec<super::keyed_rows::DeferredAsk>>>>>,
    dropped: DroppedAsks,
}

impl AskHold {
    /// The dispatch resumed: its keyed asks go on, their identities let go.
    pub(crate) fn resumed(mut self) {
        self.deferred = None;
    }
}

impl Drop for AskHold {
    fn drop(&mut self) {
        let mut held = self.held.write();
        for key in &self.keys {
            held.remove(key);
        }
        drop(held);
        if let Some(deferred) = self.deferred.take() {
            let ended = super::keyed_rows::end_asks_of_host_keys(&mut deferred.write(), &self.keys);
            self.dropped.write().extend(ended);
        }
    }
}

/// The key of a keyed host ask.
fn ask_key(request: &crate::resumable::IoRequest) -> Option<&str> {
    use crate::resumable::IoRequest;
    match request {
        IoRequest::Os { key, .. } | IoRequest::Substrate { key, .. } | IoRequest::Guest { key, .. } | IoRequest::GuestOpen { key, .. } | IoRequest::CallService { key, .. } => key.as_deref(),
        _ => None,
    }
}

thread_local! {
    /// The run this thread steps, for the effect executor, which holds no kernel: its write rule reads whether the run
    /// is the anonymous viewer's (EXEC-FIELD-4) here, as it reads a program step from its scope.
    static STEPPING: std::cell::RefCell<Option<Arc<RunIdentity>>> = const { std::cell::RefCell::new(None) };
}

impl RunIdentity {
    /// Whether the run this thread steps has no identity bound ([`Self::unbound`]); `false` when no run steps here.
    pub(crate) fn stepping_unbound() -> bool {
        STEPPING.with(|stepping| stepping.borrow().as_ref().is_some_and(|run| run.unbound()))
    }
}

/// A run's identity entered on a thread; dropping it puts back what the thread had.
pub(crate) struct RunIdentityGuard {
    slot: RunIdentities,
    thread: orbital_core_base::sync::ThreadKey,
    outer: Option<Arc<RunIdentity>>,
    stepping: Option<Arc<RunIdentity>>,
}

impl Drop for RunIdentityGuard {
    fn drop(&mut self) {
        let mut held = self.slot.write();
        match self.outer.take() {
            Some(outer) => held.insert(self.thread, outer),
            None => held.remove(&self.thread),
        };
        let stepping = self.stepping.take();
        STEPPING.with(|slot| *slot.borrow_mut() = stepping);
    }
}

/// The program's `[identity]` entity, as the sign-in needs it.
struct IdentityDecl {
    name: String,
    runtime: bool,
    fields: Vec<String>,
}

enum Refusal {
    Suspended,
    Failed { kind: &'static str, error: String },
}

fn refused(kind: &'static str, error: impl Into<String>) -> Refusal {
    Refusal::Failed { kind, error: error.into() }
}

impl RuntimeKernel {
    fn identity_key(&self) -> Arc<str> {
        self.thread_session().unwrap_or_else(|| Arc::from(PROGRAM_SESSION))
    }

    /// The subject this thread's session is signed in as; `None` when it is signed out or never signed in.
    pub fn session_identity(&self) -> Option<Arc<str>> {
        match self.sessions.identities.read().get(&*self.identity_key()) {
            Some(IdentityBinding::Subject { subject, .. }) => Some(Arc::clone(subject)),
            _ => None,
        }
    }

    /// The identity a response's frame delta carries to the client (EXEC-IDENTITY-4); `None` on a client kernel (it
    /// mirrors, never owns) and when a persistent identity's row could not be read now (the next delta carries it).
    pub(super) fn mirrored_identity(&self) -> Option<FrameIdentity> {
        if self.effect_executor.environment().is_client() {
            return None;
        }
        let binding = self.sessions.identities.read().get(&*self.identity_key()).cloned();
        match binding {
            None | Some(IdentityBinding::Anonymous) => Some(FrameIdentity::default()),
            Some(IdentityBinding::Subject { user: Some(user), .. }) => Some(FrameIdentity { user: Some(user) }),
            Some(IdentityBinding::Subject { user: None, .. }) => {
                self.session_user().ok().map(|user| FrameIdentity { user: Some(user) })
            }
        }
    }

    /// A client kernel still waiting for its first identity frame takes the identity the browser kept from an earlier
    /// visit, so a page's first render reads it; the first server frame replaces it (EXEC-IDENTITY-4). `false` when the
    /// kernel is not a pending client, which leaves the held identity as it is.
    pub fn seed_cached_identity(&self, identity: &FrameIdentity) -> bool {
        if !self.identity_pending() {
            return false;
        }
        self.mirror_identity(identity);
        !self.identity_pending()
    }

    /// The identity a client kernel holds, as a frame the browser can keep; `None` while pending or on a server kernel.
    pub fn session_identity_frame(&self) -> Option<FrameIdentity> {
        if !self.effect_executor.environment().is_client() {
            return None;
        }
        match self.sessions.identities.read().get(&*self.identity_key()).cloned()? {
            IdentityBinding::Anonymous => Some(FrameIdentity::default()),
            IdentityBinding::Subject { user, .. } => Some(FrameIdentity { user }),
        }
    }

    /// A client kernel takes the server's bound identity as its own `@user` (EXEC-IDENTITY-4).
    pub(super) fn mirror_identity(&self, identity: &FrameIdentity) {
        let binding = match &identity.user {
            None => IdentityBinding::Anonymous,
            Some(user) => match user.get("id") {
                Some(Value::String(id)) if !id.is_empty() => {
                    IdentityBinding::Subject { subject: Arc::from(id.as_str()), user: Some(user.clone()) }
                }
                _ => {
                    tracing::error!(site = %self.effect_site(), "kernel: a mirrored identity names no `id`; keeping the held one");
                    return;
                }
            },
        };
        // The server's answer to this session's own delegated identity effect: the run in flight steps as it too.
        if let Some(run) = self.run_identity() {
            run.commit(&self.identity_key(), binding.clone());
        }
        self.sessions.identities.write().insert(self.identity_key().to_string(), binding);
    }

    /// Whether this client kernel has not yet been told its session's identity by a server frame; the browser shows
    /// `pending` until then. A server kernel owns its identity and is never pending.
    pub fn identity_pending(&self) -> bool {
        self.effect_executor.environment().is_client() && !self.sessions.identities.read().contains_key(&*self.identity_key())
    }

    fn identity_decl(&self) -> Option<IdentityDecl> {
        let schemas = self.registry.schemas.read();
        schemas.values().find_map(|schema| {
            let def = orbital_core_base::policy::identity_entity_def(schema)?;
            Some(IdentityDecl {
                name: def.name.clone(),
                runtime: def.persistence == Some(Persistence::Runtime),
                fields: def.fields.iter().filter_map(|f| f.name.clone()).collect(),
            })
        })
    }

    /// The `@user.roster` fact [`Self::session_user`] stamps: the program keeps an `[identity]` roster.
    pub(super) fn keeps_roster(&self) -> bool {
        self.registry.schemas.read().values().any(|schema| orbital_core_base::policy::identity_entity_def(schema).is_some())
    }

    /// The session whose identity `@user` reads for a host that reads on this thread with no run entered: who it asks
    /// for, else its own session. A run reads the viewer its identity was fixed for instead (EXEC-FIELD-3).
    fn user_key(&self) -> Arc<str> {
        self.sessions.asker_by_thread.read().get(&orbital_core_base::sync::current_thread()).cloned().unwrap_or_else(|| self.identity_key())
    }

    /// The identity of the run this thread drives, while it drives one.
    pub(crate) fn run_identity(&self) -> Option<Arc<RunIdentity>> {
        self.session_lives.run_identities.read().get(&orbital_core_base::sync::current_thread()).cloned()
    }

    /// A dispatch parked on `requests`, stepping as `context`: each keyed ask is held as made in it until the hold
    /// drops, when the dispatch resumes or is dropped, so its completion resumes in it. `program_step` and `seam` say
    /// what the step that made the asks was.
    pub(crate) fn hold_ask_context(&self, context: &super::viewer_scope::RunContext, program_step: bool, seam: bool, requests: &[crate::resumable::PendingRequest]) -> Option<AskHold> {
        let keys: Vec<String> = requests.iter().filter_map(|pending| ask_key(&pending.request)).map(str::to_string).collect();
        if keys.is_empty() {
            return None;
        }
        let asked = Arc::new(context.resumed_as(context.session_held().cloned(), context.asker().cloned(), program_step, seam));
        let mut held = self.session_lives.ask_identities.write();
        for key in &keys {
            held.insert(key.clone(), Arc::clone(&asked));
        }
        drop(held);
        Some(AskHold { held: Arc::clone(&self.session_lives.ask_identities), keys, deferred: Some(Arc::clone(&self.deferred_asks)), dropped: Arc::clone(&self.session_lives.dropped_asks) })
    }

    /// The context the keyed ask `key` was made in (EXEC-FIELD-3): the step this thread runs, else the parked dispatch
    /// that made it. Its completion resumes in it.
    pub(crate) fn ask_context(&self, key: &str) -> Arc<super::viewer_scope::RunContext> {
        let run = self.run_identity();
        if run.is_none() {
            if let Some(held) = self.session_lives.ask_identities.read().get(key) {
                return Arc::clone(held);
            }
        }
        let (session, asker) = (self.thread_session(), self.thread_asker());
        let identity = run.unwrap_or_else(|| self.starting_identity(asker.as_ref().or(session.as_ref())));
        Arc::new(super::viewer_scope::RunContext::of_thread(session, asker, identity, crate::effects::executor::ProgramStepScope::active(), self.on_seam()))
    }

    /// Step as `identity` from this thread until the guard drops: a run being driven, or a completion of an ask that
    /// run made, which starts its own run as it.
    pub(crate) fn enter_run_identity(&self, identity: Arc<RunIdentity>) -> RunIdentityGuard {
        let thread = orbital_core_base::sync::current_thread();
        let stepping = STEPPING.with(|slot| slot.borrow_mut().replace(Arc::clone(&identity)));
        let outer = self.session_lives.run_identities.write().insert(thread, identity);
        RunIdentityGuard { slot: Arc::clone(&self.session_lives.run_identities), thread, outer, stepping }
    }

    /// Who a dispatch started now for `viewer` (`None`: the program session) steps as: what the run this thread drives
    /// holds (a run started inside another, or a completion), else the session's binding as the table holds it now.
    pub(super) fn starting_identity(&self, viewer: Option<&Arc<str>>) -> Arc<RunIdentity> {
        let outer = self.run_identity();
        let mut fixed = outer.as_ref().map(|outer| outer.bindings.lock().clone()).unwrap_or_default();
        let views = outer.as_ref().map(|outer| outer.views.lock().clone()).unwrap_or_default();
        let key = viewer.map_or(PROGRAM_SESSION, |viewer| &**viewer);
        if fixed.slot(key).is_none() {
            let live = self.sessions.identities.read().get(key).cloned();
            fixed.insert(viewer.cloned(), live);
        }
        Arc::new(RunIdentity { bindings: orbital_core_base::sync::Mutex::new(fixed), views: orbital_core_base::sync::Mutex::new(views), viewer: viewer.cloned(), stamped: Default::default() })
    }

    /// The `@user` of the session this thread dispatches in (EXEC-IDENTITY-1): its bound `[identity]` row (read like any
    /// row, so a store read may suspend the run), else the anonymous viewer.
    pub(super) fn session_user(&self) -> Result<Value, Fault> {
        let roster = self.keeps_roster();
        self.session_user_unstamped().map(|user| self.stamped_user(user, roster))
    }

    /// [`with_roster`] built once: the signed-out viewer's two stamped values are shared, and a bound user's is kept by
    /// the run that reads it.
    fn stamped_user(&self, user: Value, roster: bool) -> Value {
        if same_object(&user, &self.sessions.anonymous) {
            return anonymous_stamped(roster);
        }
        match self.run_identity() {
            Some(run) => run.stamped(user, roster),
            None => with_roster(user, roster),
        }
    }

    fn session_user_unstamped(&self) -> Result<Value, Fault> {
        let asked = self.sessions.asker_by_thread.read().contains_key(&orbital_core_base::sync::current_thread());
        if !asked && self.sessions.seam_threads.read().contains(&orbital_core_base::sync::current_thread()) {
            return Ok(self.sessions.anonymous.clone());
        }
        let run = self.run_identity();
        let binding = match &run {
            // A running dispatch steps as who it started as (EXEC-FIELD-3), whatever the session's table says now.
            Some(run) => {
                let key = run.viewer.as_ref();
                let live = || self.sessions.identities.read().get(key.map_or(PROGRAM_SESSION, |key| &**key)).cloned();
                match run.fixed(key, live) {
                    Some(IdentityBinding::Subject { subject, user: None }) => match live() {
                        Some(IdentityBinding::Subject { subject: held, user: Some(user) }) if held == subject => Some(IdentityBinding::Subject { subject, user: Some(user) }),
                        _ => Some(IdentityBinding::Subject { subject, user: None }),
                    },
                    fixed => fixed,
                }
            }
            None => {
                let bound = self.sessions.identities.read();
                if bound.is_empty() {
                    return Ok(self.sessions.anonymous.clone());
                }
                bound.get(&*self.user_key()).cloned()
            }
        };
        match binding {
            None | Some(IdentityBinding::Anonymous) => Ok(self.sessions.anonymous.clone()),
            Some(IdentityBinding::Subject { user: Some(user), .. }) => Ok(user),
            Some(IdentityBinding::Subject { subject, user: None }) => {
                let Some(decl) = self.identity_decl() else {
                    return Ok(subject_user(&subject, None));
                };
                let found = self.entity_source.find(&decl.name, &subject);
                if self.io.suspended() {
                    return Err(Fault::Suspended);
                }
                let row = found.map_err(KernelError::Internal)?;
                let user = subject_user(&subject, row.as_deref());
                if let (Some(run), true) = (&run, row.is_some()) {
                    run.keep_user(run.viewer.as_ref(), &subject, &user);
                }
                if row.is_some() {
                    let host_key;
                    let key: &str = match &run {
                        Some(run) => run.viewer.as_deref().unwrap_or(PROGRAM_SESSION),
                        None => {
                            host_key = self.user_key();
                            &*host_key
                        }
                    };
                    if let Some(IdentityBinding::Subject { subject: held, user: slot }) = self.sessions.identities.write().get_mut(key) {
                        if *held == subject && slot.is_none() {
                            *slot = Some(user.clone());
                        }
                    }
                }
                Ok(user)
            }
        }
    }

    /// The `@user` of the session this thread is in, for a host that reads on its behalf (row visibility, row
    /// references); a read that cannot be answered in place is an error, never an empty viewer.
    pub fn session_viewer(&self) -> Result<Value, KernelError> {
        self.session_user().map_err(Fault::into_kernel)
    }

    /// The step harness's identity: `user` (its `id` the subject) is the bound identity of this thread's session until
    /// the guard drops. Only `program/step` reaches it, on the replay kernel; no program effect does.
    pub(crate) fn hold_replay_identity(&self, user: Value) -> Result<ReplayIdentity, String> {
        let subject = match user.get("id") {
            Some(Value::String(id)) if !id.is_empty() => Arc::from(id.as_str()),
            _ => return Err("a step identity needs a non-empty `id`".to_string()),
        };
        let session = self.identity_key().to_string();
        let binding = IdentityBinding::Subject { subject, user: Some(user) };
        let previous = self.sessions.identities.write().insert(session.clone(), binding);
        Ok(ReplayIdentity { identities: Arc::clone(&self.sessions.identities), session, previous })
    }

    /// Test only: bind `user` (its `id` the subject) as the identity of this thread's session, as a committed sign-in
    /// would. Production binds only through `identity/sign-in`.
    #[cfg(test)]
    pub(crate) fn bind_test_identity(&self, user: Value) {
        let Some(Value::String(subject)) = user.get("id").cloned() else {
            panic!("a test identity needs an id");
        };
        let binding = IdentityBinding::Subject { subject: Arc::from(subject.as_str()), user: Some(user) };
        self.sessions.identities.write().insert(self.identity_key().to_string(), binding);
    }

    /// `identity/sign-in` and `identity/sign-out`: a client kernel delegates them to the server (EXEC-IDENTITY-4), a
    /// server kernel runs them here. The recorded effect names its bindings, never the credential it resolved.
    pub(super) fn exec_identity(&self, effect: &Effect, ctx: &BindingContext, effect_results: &mut Vec<EffectResult>) {
        let Effect::Custom { name, emit, .. } = effect else {
            return;
        };
        debug_assert!(is_identity_effect(name));
        let Some(resolved) = resolved_custom_or_failed(effect, ctx, effect_results) else {
            return;
        };
        if self.effect_executor.environment().is_client() {
            effect_results.push(self.effect_executor.execute(&resolved, ctx));
            return;
        }
        let Effect::Custom { args, .. } = &resolved else {
            return;
        };
        let named = if name == SIGN_IN { args.get(1) } else { args.first() };
        let target = match named {
            Some(Value::String(session)) => session.to_string(),
            Some(_) => String::new(),
            None => self.identity_key().to_string(),
        };
        let outcome = if name == SIGN_IN { self.sign_in(args) } else { self.sign_out(args) };
        let routes = emit.clone().unwrap_or_default();
        let (result, completion) = match outcome {
            Err(Refusal::Suspended) => return,
            Ok((subject, session)) => {
                let session = if &*session == PROGRAM_SESSION { String::new() } else { session.to_string() };
                let payload = object_of([("subject", Value::string(subject)), ("session", Value::string(session))]);
                let completion = routes
                    .success
                    .clone()
                    .map(|event| EffectResult::executed(Effect::Emit { event, payload }));
                (EffectResult::executed(effect.clone()), completion)
            }
            Err(Refusal::Failed { kind, error }) => {
                tracing::error!(site = %self.effect_site(), effect = %name, kind, error = %error, "kernel: identity effect refused");
                let payload = object_of([("error", Value::string(error.as_str())), ("kind", Value::string(kind)), ("session", Value::string(target))]);
                let completion = routes
                    .failure
                    .clone()
                    .map(|event| EffectResult::executed(Effect::Emit { event, payload }));
                (EffectResult::failed(effect.clone(), &error), completion)
            }
        };
        push_with_completion(effect_results, result, completion);
    }

    /// The running step's identity change: it takes hold when the step commits ([`Self::commit_identity`]), so a step
    /// that suspends and replays starts from the identity it started from.
    fn stage_identity(&self, session: Arc<str>, binding: IdentityBinding) {
        *self.step.identity_change.write() = Some((session.to_string(), binding));
    }

    /// The session a sign-in or sign-out binds: the one it names, which only a step running in the program session may
    /// name (no client or scratch session entered), else the session the step runs in (EXEC-IDENTITY-3).
    fn bound_session(&self, named: Option<&Value>) -> Result<Arc<str>, Refusal> {
        let Some(named) = named else {
            return Ok(self.identity_key());
        };
        let session = match named {
            Value::String(session) if !session.is_empty() => Arc::<str>::from(session.as_str()),
            _ => return Err(refused("invalid", "the session an identity effect names is a non-empty string")),
        };
        if self.thread_session().is_some() {
            return Err(refused("not-program-session", "only a program-session step names the session it signs in or out"));
        }
        Ok(session)
    }

    /// End the step: its identity change takes hold when `committed`, and is dropped otherwise.
    pub(super) fn settle_identity(&self, committed: bool) {
        let change = self.step.identity_change.write().take();
        if let (true, Some((session, binding))) = (committed, change) {
            if let Some(run) = self.run_identity() {
                run.commit(&session, binding.clone());
            }
            self.sessions.identities.write().insert(session, binding);
        }
    }

    fn sign_in(&self, args: &[Value]) -> Result<(String, Arc<str>), Refusal> {
        let (verified, named) = match args {
            [value] if value.is_sealed_as(VERIFIED) => (value, None),
            [value, session] if value.is_sealed_as(VERIFIED) => (value, Some(session)),
            _ => {
                return Err(refused(
                    "unsealed",
                    "identity/sign-in accepts only a Verified, which only jws/verify makes",
                ))
            }
        };
        let session = self.bound_session(named)?;
        let subject = match verified.get("subject") {
            Some(Value::String(subject)) if !subject.is_empty() => subject.to_string(),
            _ => return Err(refused("unsealed", "the Verified names no subject")),
        };
        let decl = self
            .identity_decl()
            .ok_or_else(|| refused("no-identity", "the program declares no [identity] entity"))?;
        let user = if decl.runtime {
            let row = self.runtime_identity_row(&decl, &subject, verified);
            Some(subject_user(&subject, Some(&row)))
        } else {
            let found = self.entity_source.find(&decl.name, &subject);
            if self.io.suspended() {
                return Err(Refusal::Suspended);
            }
            match found {
                Ok(Some(row)) => Some(subject_user(&subject, Some(&row))),
                Ok(None) => {
                    return Err(refused("no-identity", format!("{} has no row for subject {subject}", decl.name)));
                }
                Err(error) => return Err(refused("store", error)),
            }
        };
        self.stage_identity(Arc::clone(&session), IdentityBinding::Subject { subject: Arc::from(subject.as_str()), user });
        Ok((subject, session))
    }

    fn sign_out(&self, args: &[Value]) -> Result<(String, Arc<str>), Refusal> {
        let session = match args {
            [] => self.bound_session(None)?,
            [session] => self.bound_session(Some(session))?,
            _ => return Err(refused("invalid", "identity/sign-out takes at most the session it signs out")),
        };
        let previous = match self.sessions.identities.read().get(&*session) {
            Some(IdentityBinding::Subject { subject, .. }) => Some(Arc::clone(subject)),
            _ => None,
        };
        self.stage_identity(Arc::clone(&session), IdentityBinding::Anonymous);
        Ok((previous.map_or_else(|| orbital_core_base::viewer::ANONYMOUS.to_string(), |subject| subject.to_string()), session))
    }

    /// The row of a `[runtime]` identity: its declared defaults, `id` the subject, and each declared field a verified
    /// claim of the same name carries. It lives in the session's binding.
    fn runtime_identity_row(&self, decl: &IdentityDecl, subject: &str, verified: &Value) -> Value {
        let mut row = ValueMap::default();
        if let Some(Value::Array(claims)) = verified.get("claims") {
            for claim in claims.iter() {
                let (Some(Value::String(claim_name)), Some(value)) = (claim.get("name"), claim.get("value")) else {
                    continue;
                };
                if claim_name.as_str() != "id" && decl.fields.iter().any(|f| f == claim_name.as_str()) && !value.is_null() {
                    row.insert(claim_name.to_string().into(), value.clone());
                }
            }
        }
        row.insert("id".into(), Value::string(subject));
        let defaults = self.registry.entity_defaults.read().get(&decl.name).cloned().unwrap_or_default();
        defaults.merged(&SharedEntity::from_value_ref(&Value::object(row))).to_value()
    }
}

fn object_of<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

/// The anonymous viewer's `@user`.
pub(super) fn anonymous_user() -> Value {
    orbital_core_base::viewer::anonymous_user()
}

/// `@user` for `subject`: its row's fields, `id` the subject; the subject alone when it has no row.
fn subject_user(subject: &str, row: Option<&Value>) -> Value {
    let mut user = match row {
        Some(Value::Object(fields)) => (**fields).clone(),
        _ => ValueMap::default(),
    };
    user.insert("id".into(), Value::string(subject));
    Value::object(user)
}

/// `user` with the kernel's `roster` fact: whether the program keeps an `[identity]` roster.
fn with_roster(user: Value, roster: bool) -> Value {
    match &user {
        Value::Object(fields) => {
            let mut map = (**fields).clone();
            map.insert("roster".into(), Value::Bool(roster));
            Value::object(map)
        }
        _ => user,
    }
}

/// [`anonymous_user`] stamped with `roster`, built once per process.
fn anonymous_stamped(roster: bool) -> Value {
    static STAMPED: std::sync::OnceLock<[Value; 2]> = std::sync::OnceLock::new();
    STAMPED.get_or_init(|| [with_roster(anonymous_user(), false), with_roster(anonymous_user(), true)])[usize::from(roster)].clone()
}

/// Whether `a` and `b` are the same object allocation.
fn same_object(a: &Value, b: &Value) -> bool {
    matches!((a, b), (Value::Object(a), Value::Object(b)) if orbital_core_base::value::Shared::ptr_eq(a, b))
}

#[cfg(test)]
mod run_identity_tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::RuntimeKernel;
    use crate::resumable::{DispatchOutcomes, HostAnswered, IoAnswer, IoReply, IoRequest, PendingRequest, Progress};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    /// `Page`'s `GO` reads `@user` before and after an unkeyed ask it parks on, then `Echo` reads it in a later step of
    /// the same dispatch; `LOOK` reads it in a dispatch of its own.
    fn asking_page() -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
        let schema = from_json_value(&json!({ "name": "who", "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" },
                { "name": "before", "type": "string" }, { "name": "after", "type": "string" }, { "name": "later", "type": "string" }, { "name": "seen", "type": "string" }] },
            "traits": [
                { "name": "Page", "linkedEntity": "View", "emits": [{ "event": "NEXT", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }], "transitions": [
                      { "from": "idle", "to": "asked", "event": "GO", "effects": [["set", "@entity.before", "@user.id"], ["call-service", "svc", "work", {}], ["set", "@entity.after", "@user.id"], ["emit", "NEXT", {}]] },
                      { "from": "asked", "to": "asked", "event": "LOOK", "effects": [["set", "@entity.seen", "@user.id"]] }] } },
                { "name": "Echo", "linkedEntity": "View",
                  "listens": [{ "event": "NEXT", "triggers": "NEXT", "source": { "kind": "orbital", "orbital": "Home", "trait": "Page" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "NEXT", "effects": [["set", "@entity.later", "@user.id"]] }] } }],
            "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }, { "ref": "Echo" }] }] }] }))
        .unwrap();
        let config = crate::config::KernelConfig {
            service_handler: Some(Arc::new(HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..Default::default()
        };
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
        kernel.register_schema(schema).unwrap();
        (kernel, store)
    }

    fn sign_in_as(kernel: &RuntimeKernel, session: &str, id: &str) {
        let _session = kernel.enter_session(session);
        kernel.bind_test_identity(from_json_value(&json!({ "id": id })).unwrap());
    }

    fn field(outcomes: &DispatchOutcomes, trait_name: &str, name: &str) -> Option<String> {
        outcomes.iter().rev().find(|(t, result)| t == trait_name && result.executed).and_then(|(_, result)| {
            serde_json::to_value(result.entity_data.to_value()).ok()?.get(name)?.as_str().map(str::to_string)
        })
    }

    type Parked = (crate::resumable::DispatchContinuation, Vec<PendingRequest>);

    fn parked_go(kernel: &RuntimeKernel) -> Parked {
        let _session = kernel.enter_session("ana");
        match kernel.start_dispatch("Page", None, "GO", Value::Null, None, None).unwrap() {
            Progress::Await { continuation, requests } => (continuation, requests),
            Progress::Done(_) => panic!("GO parks on its ask"),
        }
    }

    /// Answer the parked dispatch's asks (its call, and its rows from the store) until it ends.
    fn finish(kernel: &RuntimeKernel, store: &Arc<dyn EntitySource>, (mut continuation, mut requests): Parked) -> DispatchOutcomes {
        loop {
            let replies = requests
                .iter()
                .map(|pending| IoReply {
                    id: pending.id,
                    answer: match &pending.request {
                        IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                        other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
                    },
                })
                .collect();
            match kernel.resume(continuation, replies).expect("resumed") {
                Progress::Done(outcomes) => return outcomes,
                Progress::Await { continuation: next, requests: more } => {
                    continuation = next;
                    requests = more;
                }
            }
        }
    }

    /// `GO` started in `ana`'s session and parked on its call, its store reads answered on the way.
    fn parked_go_at_its_call(kernel: &RuntimeKernel, store: &Arc<dyn EntitySource>) -> Parked {
        let (mut continuation, mut requests) = parked_go(kernel);
        while !requests.iter().any(|pending| matches!(pending.request, IoRequest::CallService { .. })) {
            let replies = requests
                .iter()
                .map(|pending| IoReply { id: pending.id, answer: crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(&pending.request) })
                .collect();
            match kernel.resume(continuation, replies).expect("resumed") {
                Progress::Await { continuation: next, requests: more } => {
                    continuation = next;
                    requests = more;
                }
                Progress::Done(_) => panic!("GO ended before its call"),
            }
        }
        (continuation, requests)
    }

    fn look(kernel: &RuntimeKernel) -> Option<String> {
        let _session = kernel.enter_session("ana");
        field(&kernel.dispatch("Page", None, "LOOK", Value::Null).unwrap(), "Page", "seen")
    }

    // EXEC-FIELD-3: a dispatch parked on an ask is resumed as who it started as, though the session signed in as someone
    // else meanwhile: the replayed step and a later step of the dispatch read the identity it started with.
    #[test]
    fn a_dispatch_resumed_after_its_session_changed_identity_steps_as_who_it_started_as() {
        let (kernel, store) = asking_page();
        sign_in_as(&kernel, "ana", "u1");
        let parked = parked_go_at_its_call(&kernel, &store);
        sign_in_as(&kernel, "ana", "u2");
        let outcomes = finish(&kernel, &store, parked);
        assert_eq!(field(&outcomes, "Page", "before").as_deref(), Some("u1"), "the replayed step read the session's new identity");
        assert_eq!(field(&outcomes, "Page", "after").as_deref(), Some("u1"), "the step after the ask read the session's new identity");
        assert_eq!(field(&outcomes, "Echo", "later").as_deref(), Some("u1"), "a later step of the dispatch read the session's new identity");
        assert_eq!(look(&kernel).as_deref(), Some("u2"), "a dispatch started after the change does not read the new identity");
    }

    // Control: with no change the dispatch steps as the one identity throughout.
    #[test]
    fn control_a_dispatch_resumed_with_no_identity_change_steps_as_its_session_throughout() {
        let (kernel, store) = asking_page();
        sign_in_as(&kernel, "ana", "u1");
        let parked = parked_go_at_its_call(&kernel, &store);
        let outcomes = finish(&kernel, &store, parked);
        assert_eq!(field(&outcomes, "Page", "before").as_deref(), Some("u1"));
        assert_eq!(field(&outcomes, "Page", "after").as_deref(), Some("u1"));
        assert_eq!(field(&outcomes, "Echo", "later").as_deref(), Some("u1"));
        assert_eq!(look(&kernel).as_deref(), Some("u1"));
    }

    // A viewer's `View` asks a keyed `os/wait` on `ASK`; its completion `DONE` reads `@user` into `mark`.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    mod completions {
        use super::*;
        use crate::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
        use crate::resumable::{drive_blocking, CallSite, DispatchError};
        use std::sync::Mutex;

        struct Served {
            kernel: Arc<RuntimeKernel>,
            sink: Arc<KernelCompletionSink>,
            answer: Arc<CompletionAnswerer>,
            asked: Arc<Mutex<Vec<(String, CallSite)>>>,
            marks: Arc<Mutex<Vec<String>>>,
            _handles: Arc<crate::os_host::OsHandles>,
        }

        fn served() -> Served {
            let schema = from_json_value(&json!({ "name": "who-asked", "typeContractVersion": 1, "orbitals": [{
                "name": "Ui",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "mark", "type": "string", "default": "" }] },
                "traits": [{ "name": "View", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "waiting" }], "transitions": [
                        { "from": "idle", "to": "waiting", "event": "ASK", "effects": [["os/wait", 7, { "key": "w", "emit": { "success": "DONE" } }]] },
                        { "from": "waiting", "to": "idle", "event": "DONE", "effects": [["set", "@entity.mark", "@user.id"]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }] }] }))
            .unwrap();
            let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
            let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default()));
            kernel.register_schema(schema).unwrap();
            let handles = Arc::new(crate::os_host::OsHandles::default());
            let native = Arc::new(crate::native_host::NativeHost::new(
                store,
                Arc::new(crate::credentials::Credentials::from_env(Default::default())),
                crate::os_host::OsGrants::default(),
                handles.clone(),
                Arc::new(|_: Option<&CallSite>, _: Value| {}),
            ));
            let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
            let answer: Arc<CompletionAnswerer> = {
                let asked = Arc::clone(&asked);
                Arc::new(move |request: &IoRequest| match request {
                    IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                        asked.lock().unwrap().push((key.clone(), site.clone()));
                        IoAnswer::ServiceDeferred
                    }
                    other => native.answer(other),
                })
            };
            let marks: Arc<Mutex<Vec<String>>> = Arc::default();
            let done: Arc<CompletionDone> = {
                let marks = Arc::clone(&marks);
                Arc::new(move |_: &CallSite, event: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>| {
                    if let (true, Ok(outcomes)) = (event == "DONE", &result) {
                        if let Some(mark) = field(outcomes, "View", "mark") {
                            marks.lock().unwrap().push(mark);
                        }
                    }
                })
            };
            let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), Arc::clone(&answer), done));
            handles.completions.set_sink(sink.clone());
            Served { kernel, sink, answer, asked, marks, _handles: handles }
        }

        fn ask_in(served: &Served, session: &str) -> (String, CallSite) {
            let _viewer = served.kernel.enter_session(session);
            let scope = served.sink.begin_dispatch_for(Some(session));
            let inner = Arc::clone(&served.answer);
            let answer = |request: &IoRequest| scope.answer(&*inner, request);
            let started = served.kernel.start_dispatch("View", None, "ASK", Value::Null, None, None).expect("ASK started");
            drive_blocking(&served.kernel, started, &answer).expect("ASK ran to its end");
            drop(scope);
            served.asked.lock().unwrap().last().cloned().expect("the viewer's View deferred its ask")
        }

        fn completed_mark(served: &Served, (key, site): (String, CallSite)) -> String {
            let sink = Arc::clone(&served.sink);
            std::thread::spawn(move || sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()))).join().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                if let Some(mark) = served.marks.lock().unwrap().last().cloned() {
                    return mark;
                }
                assert!(std::time::Instant::now() < deadline, "the completion never ran");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }

        // EXEC-FIELD-3: the completion of an ask a dispatch made runs as who that dispatch stepped as, though the session
        // signed in as someone else before the completion came.
        #[test]
        fn a_completion_runs_as_the_dispatch_that_made_its_ask_after_the_session_changed_identity() {
            let served = served();
            sign_in_as(&served.kernel, "ana", "u1");
            let asked = ask_in(&served, "ana");
            sign_in_as(&served.kernel, "ana", "u2");
            assert_eq!(completed_mark(&served, asked), "u1", "the completion read the session's new identity");
        }

        // Control: with no change the completion runs as the session's one identity.
        #[test]
        fn control_a_completion_with_no_identity_change_runs_as_the_session() {
            let served = served();
            sign_in_as(&served.kernel, "ana", "u1");
            let asked = ask_in(&served, "ana");
            assert_eq!(completed_mark(&served, asked), "u1");
        }
    }

    // The keyed asks of parked dispatches dropped unresumed, whose late answers are refused (EXEC-QUEUE-10, EXEC-CONC-9a).
    mod dropped_asks {
        use super::*;
        use crate::resumable::CallSite;

        /// One more dropped ask than `DROPPED_ASKS` (1024, `completion_route.rs`) keeps.
        const PAST_THE_BOUND: usize = 1_025;

        /// `Keyed`, a viewer's trait, parks `GO` on a keyed service call.
        fn keyed_asker() -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
            let schema = from_json_value(&json!({ "name": "asks", "typeContractVersion": 1, "orbitals": [{
                "name": "Asks",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Keyed", "linkedEntity": "Job",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }], "transitions": [
                        { "from": "idle", "to": "asked", "event": "GO", "effects": [["call-service", "svc", "work", {}, { "key": "k1", "emit": { "success": "DONE" } }]] },
                        { "from": "asked", "to": "idle", "event": "DONE" }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Keyed" }] }] }] }))
            .unwrap();
            let config = crate::config::KernelConfig {
                service_handler: Some(Arc::new(HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
                ..Default::default()
            };
            let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
            let kernel = Arc::new(RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config));
            kernel.register_schema(schema).unwrap();
            (kernel, store)
        }

        /// `GO` started in `session`, driven to its keyed call and dropped there: the ask's key.
        fn dropped_in(kernel: &RuntimeKernel, store: &Arc<dyn EntitySource>, session: &str) -> String {
            let _session = kernel.enter_session(session);
            let mut progress = kernel.start_dispatch("Keyed", None, "GO", Value::Null, None, None).unwrap();
            loop {
                let Progress::Await { continuation, requests } = progress else { panic!("GO ended before its call") };
                let key = requests.iter().find_map(|pending| match &pending.request {
                    IoRequest::CallService { key: Some(key), .. } => Some(key.clone()),
                    _ => None,
                });
                if let Some(key) = key {
                    drop(continuation);
                    return key;
                }
                let replies = requests
                    .iter()
                    .map(|pending| IoReply { id: pending.id, answer: crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(&pending.request) })
                    .collect();
                progress = kernel.resume(continuation, replies).expect("resumed");
            }
        }

        fn late_answer_refused(kernel: &RuntimeKernel, key: &str) -> bool {
            let site = CallSite { orbital: Some("Asks".into()), trait_name: "Keyed".into(), follow_on: false, entity_id: crate::process_result::RUNTIME_SINGLETON.into(), emit: Default::default() };
            kernel.refused_route(&site, key, "DONE").is_some()
        }

        /// Waits survey D3: past the dropped-ask bound, the late answer of every dropped ask, the first one dropped
        /// included, is still refused; none is forgotten to make room.
        #[test]
        #[ignore = "G-ORBITAL-CORE-284: red until P-058 removes the defect"]
        fn a_late_answer_to_the_first_dropped_ask_is_refused_past_the_dropped_ask_bound() {
            let (kernel, store) = keyed_asker();
            let keys: Vec<String> = (0..PAST_THE_BOUND).map(|n| dropped_in(&kernel, &store, &format!("s{n}"))).collect();
            assert_eq!(keys.iter().collect::<std::collections::HashSet<_>>().len(), PAST_THE_BOUND, "the dropped asks' keys are not distinct");
            assert_eq!(kernel.dropped_ask_count(), PAST_THE_BOUND, "not every dropped ask was recorded");
            let first = keys[0].clone();
            let accepted: Vec<String> = keys.into_iter().filter(|key| !late_answer_refused(&kernel, key)).collect();
            assert!(accepted.is_empty(), "late answers accepted for dropped asks {accepted:?} (the first dropped was {first})");
        }

        /// Control: one dropped ask's late answer is refused.
        #[test]
        fn control_a_late_answer_to_one_dropped_ask_is_refused() {
            let (kernel, store) = keyed_asker();
            let key = dropped_in(&kernel, &store, "s0");
            assert_eq!(kernel.dropped_ask_count(), 1);
            assert!(late_answer_refused(&kernel, &key));
        }
    }
}

#[cfg(test)]
mod unbound_viewer_tests {
    use super::{with_roster, RunIdentity};
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::RuntimeKernel;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    fn kernel() -> RuntimeKernel {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
        kernel
            .register_schema(from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "People",
                "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [] }] }))
            .unwrap())
            .unwrap();
        kernel
    }

    /// Whether a run started now in `session` steps unbound, and the `@user` it reads.
    fn stepping(kernel: &RuntimeKernel, session: &str) -> (bool, Value) {
        let _session = kernel.enter_session(session);
        let run = kernel.starting_identity(Some(&Arc::from(session)));
        let _entered = kernel.enter_run_identity(run);
        (RunIdentity::stepping_unbound(), kernel.session_viewer().expect("a user"))
    }

    /// EXEC-FIELD-4: the signed-out viewer is the run's declared fact; the `@user` value it reads is a copy (stamped with
    /// the roster, or copied again), so no reading of the value could say it.
    #[test]
    fn a_signed_out_run_is_unbound_whatever_copy_of_its_user_it_reads() {
        let kernel = kernel();
        let (unbound, user) = stepping(&kernel, "s1");
        assert!(unbound, "no identity is bound for s1");
        assert_eq!(user.get("roster"), Some(&Value::Bool(true)), "the user read is the roster-stamped copy: {user:?}");
        let rebuilt = with_roster(user.clone(), true);
        assert_eq!(rebuilt.get("id"), Some(&Value::string("anonymous")));
        assert!(!RunIdentity::stepping_unbound(), "no run steps on this thread once the run's guard dropped");
    }

    #[test]
    fn control_a_bound_subject_whose_id_is_anonymous_is_not_unbound() {
        let kernel = kernel();
        {
            let _session = kernel.enter_session("s1");
            kernel.bind_test_identity(from_json_value(&json!({ "id": "anonymous", "role": "anonymous" })).unwrap());
        }
        let (unbound, user) = stepping(&kernel, "s1");
        assert!(!unbound, "s1 is bound to a subject, whatever its id: {user:?}");
    }

    #[test]
    fn consecutive_runs_of_a_signed_out_session_read_one_shared_stamped_user() {
        let kernel = kernel();
        let (_, first) = stepping(&kernel, "s1");
        let (_, second) = stepping(&kernel, "s1");
        assert_eq!(first.get("roster"), Some(&Value::Bool(true)));
        assert!(super::same_object(&first, &second), "each run stamped its own copy: {first:?}");
    }

    #[test]
    fn steps_of_a_bound_run_read_one_shared_stamped_user() {
        let kernel = kernel();
        {
            let _session = kernel.enter_session("s1");
            kernel.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        }
        let _session = kernel.enter_session("s1");
        let _entered = kernel.enter_run_identity(kernel.starting_identity(Some(&Arc::from("s1"))));
        let first = kernel.session_viewer().expect("a user");
        let second = kernel.session_viewer().expect("a user");
        assert_eq!(first.get("id"), Some(&Value::string("u1")));
        assert_eq!(first.get("roster"), Some(&Value::Bool(true)));
        assert!(super::same_object(&first, &second), "each step stamped its own copy: {first:?}");
    }
}
