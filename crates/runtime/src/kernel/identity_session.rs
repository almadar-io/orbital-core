//! A session's bound identity (EXEC-IDENTITY-1, -3, -4): `identity/sign-in` binds a sealed `Verified`'s subject to the
//! session, `identity/sign-out` clears it, and `@user` for a dispatch in a bound session is the program's `[identity]`
//! row of that subject.

use super::step_effects::push_with_completion;
use crate::effects::frame_delta::FrameIdentity;
use super::*;
use super::call::{CallSlot, Down};
use orbital_core_base::sealed::VERIFIED;
use orbital_core_base::viewer::{is_identity_effect, SIGN_IN};
use serde::Serialize;

/// What a session's `@user` is once it took part in the identity effects.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum IdentityBinding {
    /// `user` is the session's `@user`: a `[runtime]` identity's row, kept in the binding so it is freed with the
    /// session, or the `[persistent]` identity's row as last read, held until the kernel writes that entity; `None`
    /// reads the persistent row from its store.
    Subject { subject: Arc<str>, user: Option<Value> },
    Anonymous,
}

/// Who a dispatch into a hosted guest steps as (G-CROSS-939): the asker's identity in the opener, and whether the
/// asker is the session that opened the guest. It is a value of the dispatch, read when the dispatch is made.
#[derive(Clone, Debug)]
pub struct HostViewer {
    binding: IdentityBinding,
    opener_asks: bool,
}

/// The embedded host's answer about its viewer: `user` is `@user`; `signed_in` is the kernel's fact that the session is
/// bound to a subject, never part of `@user`.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionViewerWire {
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonObject"))]
    pub user: Value,
    pub signed_in: bool,
}

/// Holds a step's harness identity; dropping it restores the identity the session had.
pub(crate) struct ReplayIdentity {
    records: Arc<super::dispatch_scope::ProcessRecords>,
    session: SessionKey,
    previous: Option<IdentityBinding>,
}

impl Drop for ReplayIdentity {
    fn drop(&mut self) {
        self.records.restore_identity(&self.session, self.previous.take());
    }
}

/// What one dispatch holds for each session key it has read.
#[derive(Default, Clone)]
struct Fixed<T> {
    first: Option<(SessionKey, T)>,
    more: Vec<(SessionKey, T)>,
}

impl<T> Fixed<T> {
    fn slot(&mut self, key: &SessionKey) -> Option<&mut T> {
        self.first
            .iter_mut()
            .chain(self.more.iter_mut())
            .find(|(held, _)| held == key)
            .map(|(_, binding)| binding)
    }

    fn insert(&mut self, key: SessionKey, held: T) {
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

#[derive(Clone, Copy)]
pub(super) enum ViewField {
    Locale,
    Theme,
}

impl ViewField {
    fn of(self, view: &mut SessionView) -> &mut Option<Option<Arc<str>>> {
        match self {
            ViewField::Locale => &mut view.locale,
            ViewField::Theme => &mut view.theme,
        }
    }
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
    /// The session the run steps for: who asked for it, else its own session. `None` when that id is reserved: the run
    /// steps as the anonymous viewer and binds nothing.
    viewer: Option<SessionKey>,
    /// Entered for a host's viewer ([`Turn::enter_host_viewer`]): its program-session steps are that viewer's.
    host_viewer: core::sync::atomic::AtomicBool,
    /// The last bound user this run read and its roster-stamped copy, so its steps share one stamped value.
    stamped: orbital_core_base::sync::Mutex<Option<(Value, bool, Value)>>,
}

impl std::fmt::Debug for RunIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let held = self.bindings.lock();
        let keys: Vec<&str> = held.first.iter().chain(held.more.iter()).map(|(key, _)| key.wire()).collect();
        f.debug_struct("RunIdentity").field("sessions", &keys).finish()
    }
}

impl RunIdentity {
    /// Whether the run was entered for a host's viewer.
    pub(super) fn for_host_viewer(&self) -> bool {
        self.host_viewer.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// `key`'s binding for the run: the one it holds, else `live` read now and held from then on.
    fn fixed(&self, key: &SessionKey, live: impl FnOnce() -> Option<IdentityBinding>) -> Option<IdentityBinding> {
        let mut held = self.bindings.lock();
        if let Some(binding) = held.slot(key) {
            return binding.clone();
        }
        let binding = live();
        held.insert(key.clone(), binding.clone());
        binding
    }

    /// The run's own committed sign-in or sign-out of `session`.
    fn commit(&self, session: &SessionKey, binding: IdentityBinding) {
        let mut held = self.bindings.lock();
        match held.slot(session) {
            Some(slot) => *slot = Some(binding),
            None => held.insert(session.clone(), Some(binding)),
        }
    }

    /// EXEC-FIELD-4: whether no identity is bound for the session the run steps for, so its `@user` is the anonymous
    /// viewer. The binding the run holds decides (its own committed sign-in or sign-out included), never `@user`.
    pub(crate) fn unbound(&self) -> bool {
        let held = self.bindings.lock();
        let Some(viewer) = &self.viewer else { return true };
        let binding = held.first.iter().chain(held.more.iter()).find(|(session, _)| session == viewer);
        !matches!(binding, Some((_, Some(IdentityBinding::Subject { .. }))))
    }

    /// Whether the run steps for `session`.
    pub(super) fn steps_for(&self, session: &SessionKey) -> bool {
        self.viewer.as_ref() == Some(session)
    }

    /// Whether a session bound as `now` is the identity the run holds for the session it steps for.
    pub(super) fn is_identity_of(&self, now: Option<IdentityBinding>) -> bool {
        fn subject(binding: Option<&IdentityBinding>) -> Option<&str> {
            match binding {
                Some(IdentityBinding::Subject { subject, .. }) => Some(subject),
                Some(IdentityBinding::Anonymous) | None => None,
            }
        }
        let held = self.bindings.lock();
        let own = self.viewer.as_ref().and_then(|viewer| held.first.iter().chain(held.more.iter()).find(|(session, _)| session == viewer));
        subject(own.and_then(|(_, binding)| binding.as_ref())) == subject(now.as_ref())
    }

    /// `key`'s bound locale or theme key for the run: the one it holds, else `live` read now and held from then on.
    pub(super) fn fixed_view(&self, field: ViewField, key: Option<&Arc<str>>, live: impl FnOnce() -> Option<Arc<str>>) -> Option<Arc<str>> {
        let Some(name) = table_key(key.map(|key| &**key)) else { return live() };
        let mut held = self.views.lock();
        if let Some(Some(value)) = held.slot(&name).map(|view| field.of(view).clone()) {
            return value;
        }
        let value = live();
        match held.slot(&name) {
            Some(view) => *field.of(view) = Some(value.clone()),
            None => {
                let mut view = SessionView::default();
                *field.of(&mut view) = Some(value.clone());
                held.insert(name, view);
            }
        }
        value
    }

    /// The run's own committed `locale/set`, `theme/set` or `theme/clear` of `session`, or the server's answer to its
    /// delegated one.
    pub(super) fn commit_view(&self, field: ViewField, session: &SessionKey, value: Option<Arc<str>>) {
        let mut held = self.views.lock();
        match held.slot(session) {
            Some(view) => *field.of(view) = Some(value),
            None => {
                let mut view = SessionView::default();
                *field.of(&mut view) = Some(value);
                held.insert(session.clone(), view);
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

/// Each keyed ask a parked dispatch made, by its key, with the context of the step that made it: the host answers a
/// parked dispatch's asks outside its drive, where none of it is entered on the thread.
pub(super) type AskIdentities = Arc<RwLock<HashMap<String, Arc<super::viewer_scope::RunContext>>>>;

/// The calls of the deferred asks a parked dispatch's drop ended, closed, by host key: a late answer to one is refused at
/// its slot, until its terminal answer or its stream's end arrives. The keys whose host work is still to be cancelled wait
/// beside them.
#[derive(Default)]
pub(super) struct AskCallTable {
    closed: RwLock<HashMap<String, Arc<CallSlot<()>>>>,
    to_cancel: orbital_core_base::sync::Mutex<Vec<String>>,
}

pub(super) type AskCalls = Arc<AskCallTable>;

impl AskCallTable {
    pub(super) fn closed_count(&self) -> usize {
        self.closed.read().len()
    }

    pub(super) fn is_closed(&self, key: &str) -> bool {
        self.closed.read().contains_key(key)
    }

    /// Let the closed call of `key` go; whether there was one.
    pub(super) fn release(&self, key: &str) -> bool {
        self.closed.write().remove(key).is_some()
    }

    pub(super) fn release_session(&self, session: &str) {
        self.closed.write().retain(|key, _| crate::resumable::call_key_session(key) != Some(Some(session)));
    }

    pub(super) fn take_to_cancel(&self) -> Vec<String> {
        std::mem::take(&mut *self.to_cancel.lock())
    }

    fn close(&self, calls: Vec<(String, Arc<CallSlot<()>>)>) {
        let mut closed = self.closed.write();
        let mut to_cancel = self.to_cancel.lock();
        for (key, slot) in calls {
            slot.fill(Err(Down::Cancelled));
            to_cancel.push(key.clone());
            closed.insert(key, slot);
        }
    }
}

/// The keyed asks a parked dispatch holds its identity for: dropped, when the dispatch resumes or is dropped, they go.
pub(crate) struct AskHold {
    held: AskIdentities,
    /// Each ask's call, by its host key.
    asks: Vec<(String, Arc<CallSlot<()>>)>,
    /// Each ask's host key with its trait's row owner: the keyed row process that may hold it.
    row_owners: Vec<(String, String)>,
    /// The deferred asks table, until the dispatch resumes: dropped unresumed, its keyed asks end there too.
    deferred: Option<Arc<super::dispatch_scope::ProcessRecords>>,
    calls: AskCalls,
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
        for (key, _) in &self.asks {
            held.remove(key);
        }
        drop(held);
        if let Some(deferred) = self.deferred.take() {
            let ended = super::keyed_rows::end_asks_of_host_keys(&deferred, &self.row_owners);
            self.calls.close(std::mem::take(&mut self.asks).into_iter().filter(|(key, _)| ended.contains(key)).collect());
        }
    }
}

/// The key of a keyed host ask.
fn ask_key(request: &crate::resumable::IoRequest) -> Option<&str> {
    use crate::resumable::IoRequest;
    match request {
        IoRequest::Os { key, .. } | IoRequest::Substrate { key, .. } | IoRequest::Guest { key, .. } | IoRequest::GuestWork { key, .. } | IoRequest::CallService { key, .. } => key.as_deref(),
        _ => None,
    }
}

impl orbital_core_eval::evaluator::context::StepRun for RunIdentity {
    fn unbound(&self) -> bool {
        RunIdentity::unbound(self)
    }
}

enum Refusal {
    Suspended,
    Failed { kind: &'static str, error: String },
}

fn refused(kind: &'static str, error: impl Into<String>) -> Refusal {
    Refusal::Failed { kind, error: error.into() }
}

impl RuntimeKernel {

    /// The program's `[identity]` entity, as `program` declares it.
    fn identity_def(program: &super::program_snapshot::ProgramSnapshot) -> Option<&EntityDefinition> {
        program.schemas.values().find_map(|schema| orbital_core_base::policy::identity_entity_def(schema))
    }

    /// The `@user.roster` fact [`Self::session_user`] stamps: the program keeps an `[identity]` roster.
    pub(super) fn keeps_roster(&self) -> bool {
        self.program().keeps_roster
    }

    /// The row of a `[runtime]` identity: its declared defaults, `id` the subject, and each declared field a verified
    /// claim of the same name carries. It lives in the session's binding.
    fn runtime_identity_row(&self, decl: &EntityDefinition, subject: &str, verified: &Value) -> Value {
        let mut row = ValueMap::default();
        if let Some(Value::Array(claims)) = verified.get("claims") {
            for claim in claims.view().iter() {
                let (Some(Value::String(claim_name)), Some(value)) = (claim.get("name"), claim.get("value")) else {
                    continue;
                };
                if claim_name.as_str() != "id" && decl.fields.iter().any(|f| f.name.as_deref() == Some(claim_name.as_str())) && !value.is_null() {
                    row.insert(claim_name.to_string().into(), value.clone());
                }
            }
        }
        row.insert("id".into(), Value::string(subject));
        let defaults = self.program().entity_defaults.get(&decl.name).cloned().unwrap_or_default();
        defaults.merged(&SharedEntity::from_value_ref(&Value::object(row))).to_value()
    }
}

impl crate::kernel::Turn<'_> {
    /// The subject this thread's session is signed in as; `None` when it is signed out or never signed in.
    pub fn session_identity(&self) -> Option<Arc<str>> {
        self.kernel().records
            .identity_with(&self.session_key()?, |binding| match binding {
                IdentityBinding::Subject { subject, .. } => Some(Arc::clone(subject)),
                IdentityBinding::Anonymous => None,
            })
            .flatten()
    }

    /// Whether the run this turn steps was entered for a host's viewer, signed in or not.
    pub(super) fn steps_for_host_viewer(&self) -> bool {
        self.run_identity().is_some_and(|run| run.host_viewer.load(core::sync::atomic::Ordering::Relaxed))
    }

    /// The identity a response's frame delta carries to the client (EXEC-IDENTITY-4); `None` on a client kernel (it
    /// mirrors, never owns) and when a persistent identity's row could not be read now (the next delta carries it).
    pub(super) fn mirrored_identity(&self) -> Option<FrameIdentity> {
        if self.kernel().effect_executor.environment().is_client() {
            return None;
        }
        let binding = self.session_key().and_then(|session| self.kernel().records.identity(&session));
        match binding {
            None | Some(IdentityBinding::Anonymous) => Some(FrameIdentity::default()),
            Some(IdentityBinding::Subject { user: Some(user), .. }) => Some(FrameIdentity { user: Some(user) }),
            Some(IdentityBinding::Subject { user: None, .. }) => {
                match self.session_user() {
                    Ok(user) => Some(FrameIdentity { user: Some(user) }),
                    Err(Fault::Suspended) => None,
                    Err(fault) => {
                        tracing::error!(session = ?self.session_key(), error = %fault.into_kernel(), "kernel: the identity row could not be read; the next frame carries it");
                        None
                    }
                }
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
        if !self.kernel().effect_executor.environment().is_client() {
            return None;
        }
        match self.kernel().records.identity(&self.session_key()?)? {
            IdentityBinding::Anonymous => Some(FrameIdentity::default()),
            IdentityBinding::Subject { user, .. } => Some(FrameIdentity { user }),
        }
    }

    /// A client kernel takes the server's bound identity as its own `@user` (EXEC-IDENTITY-4).
    pub(crate) fn mirror_identity(&self, identity: &FrameIdentity) {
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
        let Some(session) = self.session_key() else {
            return;
        };
        // The server's answer to this session's own delegated identity effect: the run in flight steps as it too.
        if let Some(run) = self.run_identity() {
            run.commit(&session, binding.clone());
        }
        self.kernel().records.set_identity(&session, binding);
    }

    /// Whether this client kernel has not yet been told its session's identity by a server frame; the browser shows
    /// `pending` until then. A server kernel owns its identity and is never pending.
    pub fn identity_pending(&self) -> bool {
        self.kernel().effect_executor.environment().is_client() && self.session_key().is_none_or(|session| self.kernel().records.identity_with(&session, |_| ()).is_none())
    }

    /// The session whose identity `@user` reads for a host that reads on this thread with no run entered: who it asks
    /// for, else its own session. A run reads the viewer its identity was fixed for instead (EXEC-FIELD-3).
    fn user_key(&self) -> Option<SessionKey> {
        match self.thread_asker() {
            Some(asker) => table_key(Some(&asker)),
            None => self.session_key(),
        }
    }

    /// A dispatch parked on `requests`, stepping as `context`: each keyed ask is held as made in it until the hold
    /// drops, when the dispatch resumes or is dropped, so its completion resumes in it. `program_step` and `seam` say
    /// what the step that made the asks was.
    pub(crate) fn hold_ask_context(&self, context: &super::viewer_scope::RunContext, program_step: bool, seam: bool, requests: &[crate::resumable::PendingRequest]) -> Option<AskHold> {
        let keys: Vec<String> = requests.iter().filter_map(|pending| ask_key(&pending.request)).map(str::to_string).collect();
        if keys.is_empty() {
            return None;
        }
        let asked = context.resumed_as(context.session_held().cloned(), context.asker().cloned(), program_step, seam, self.thread_detached());
        let row = asked.asker_row().cloned().or_else(|| asked.asker().and(self.thread_asker_row()));
        let asked = Arc::new(asked.asking_from_row(row));
        let mut held = self.kernel().session_lives.ask_identities.write();
        for key in &keys {
            held.insert(key.clone(), Arc::clone(&asked));
        }
        drop(held);
        let row_owners = keys.iter().filter_map(|key| crate::resumable::host_call_parts(key).map(|([_, trait_name, _], _)| (key.clone(), self.kernel().row_owner(trait_name).to_string()))).collect();
        let asks = keys.into_iter().map(|key| { let slot = Arc::new(CallSlot::new(format!("deferred ask {key}"), None)); (key, slot) }).collect();
        Some(AskHold { held: Arc::clone(&self.kernel().session_lives.ask_identities), asks, row_owners, deferred: Some(Arc::clone(&self.kernel().records)), calls: Arc::clone(&self.kernel().session_lives.ask_calls) })
    }

    /// The context the keyed ask `key` was made in (EXEC-FIELD-3): the step this thread runs, else the parked dispatch
    /// that made it. Its completion resumes in it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn ask_context(&self, key: &str) -> Arc<super::viewer_scope::RunContext> {
        let run = self.run_identity();
        if run.is_none() {
            if let Some(held) = self.kernel().session_lives.ask_identities.read().get(key) {
                return Arc::clone(held);
            }
        }
        let context = self.thread_context();
        let identity = run.unwrap_or_else(|| self.starting_identity(context.asker().or(context.session_held())));
        Arc::new(context.for_ask(identity, self.thread_detached()))
    }

    /// Who a dispatch started now for `viewer` (`None`: the program session) steps as: what the run this thread drives
    /// holds (a run started inside another, or a completion), else the session's binding as the table holds it now.
    pub(super) fn starting_identity(&self, viewer: Option<&Arc<str>>) -> Arc<RunIdentity> {
        let outer = self.run_identity();
        let mut fixed = outer.as_ref().map(|outer| outer.bindings.lock().clone()).unwrap_or_default();
        let views = outer.as_ref().map(|outer| outer.views.lock().clone()).unwrap_or_default();
        let key = table_key(viewer.map(|viewer| &**viewer));
        if let Some(key) = &key {
            if fixed.slot(key).is_none() {
                let live = self.kernel().records.identity(key);
                fixed.insert(key.clone(), live);
            }
        }
        let host_viewer = core::sync::atomic::AtomicBool::new(outer.is_some_and(|outer| outer.host_viewer.load(core::sync::atomic::Ordering::Relaxed)));
        Arc::new(RunIdentity { bindings: orbital_core_base::sync::Mutex::new(fixed), views: orbital_core_base::sync::Mutex::new(views), viewer: key, host_viewer, stamped: Default::default() })
    }

    /// Who a hosted guest's run steps as when this turn dispatches into a guest `opener` opened: the identity this
    /// step's asker holds (the run's fixed binding, else the session's now), anonymous when it holds none.
    pub fn host_viewer(&self, opener: Option<&str>) -> HostViewer {
        let who = self.thread_asker().or_else(|| self.thread_session());
        self.kernel().asking_viewer(who.as_deref(), self.run_identity().as_deref(), opener)
    }

    /// Who a mount this turn asks of the guest `opener` opened runs as; `None` when no one asked it, so the guest's
    /// program acts (EXEC-FIELD-3).
    pub(in crate::kernel) fn visitor(&self, opener: Option<&str>) -> Option<HostViewer> {
        let asked = self.thread_asker().is_some() || self.thread_session().is_some() || self.steps_for_host_viewer();
        asked.then(|| self.host_viewer(opener))
    }

    /// Enters a run whose program session steps as `viewer` until the guard drops: the dispatch a hosted guest runs
    /// for its host's viewer. The binding lives in that run's identity and the continuations that carry it, never in
    /// the guest's shared session table, so two viewers dispatching into one guest each read their own `@user`.
    /// A subject the guest's own `identity/sign-in` bound wins only when the asker opened the guest.
    pub fn enter_host_viewer(&self, viewer: &HostViewer) -> TurnFrame<'_> {
        let identity = self.starting_identity(None);
        identity.host_viewer.store(true, core::sync::atomic::Ordering::Relaxed);
        if let Some(program) = table_key(None) {
            identity.commit(&program, self.fixed_viewer(viewer).binding);
        }
        self.enter_run_identity(identity)
    }

    /// `viewer` as a run on this guest kernel holds it, read once when the run starts (EXEC-FIELD-3): entering the
    /// result again, for a later step or the answer's judge, names the same identity whatever signed in or out since.
    pub(super) fn fixed_viewer(&self, viewer: &HostViewer) -> HostViewer {
        let program = viewer.opener_asks.then(|| table_key(None)).flatten();
        let binding = match program.and_then(|program| self.kernel().records.identity(&program)) {
            Some(own @ IdentityBinding::Subject { .. }) => own,
            _ => viewer.binding.clone(),
        };
        HostViewer { binding, opener_asks: false }
    }

    /// The `@user` of the session this thread dispatches in (EXEC-IDENTITY-1): its bound `[identity]` row (read like any
    /// row, so a store read may suspend the run), else the anonymous viewer.
    pub(super) fn session_user(&self) -> Result<Value, Fault> {
        let roster = self.kernel().keeps_roster();
        self.session_user_unstamped().map(|user| self.stamped_user(user, roster))
    }

    /// [`with_roster`] built once: the signed-out viewer's two stamped values are shared, and a bound user's is kept by
    /// the run that reads it.
    fn stamped_user(&self, user: Value, roster: bool) -> Value {
        if same_object(&user, &self.kernel().sessions.anonymous) {
            return self.kernel().sessions.anonymous_stamped[usize::from(roster)].clone();
        }
        match self.run_identity() {
            Some(run) => run.stamped(user, roster),
            None => with_roster(user, roster),
        }
    }

    /// The identity `@user` is read from here, with the session key it is held under.
    fn session_binding(&self) -> (Option<SessionKey>, Option<IdentityBinding>) {
        if self.thread_asker().is_none() && self.on_seam() {
            return (None, None);
        }
        let Some(run) = self.run_identity() else {
            let key = self.user_key();
            let binding = key.as_ref().and_then(|key| self.kernel().records.identity(key));
            return (key, binding);
        };
        // A step working for a viewer (a keyed row that viewer opened, EXEC-DIST-9) reads that viewer, not the run's own.
        let key = self.thread_asker().and_then(|asker| table_key(Some(&asker))).or_else(|| run.viewer.clone());
        // A running dispatch steps as who it started as (EXEC-FIELD-3), whatever the session's table says now.
        let binding = key.as_ref().and_then(|key| run.fixed(key, || self.kernel().records.identity(key)));
        (key, binding)
    }

    fn session_user_unstamped(&self) -> Result<Value, Fault> {
        let (key, binding) = self.session_binding();
        match binding {
            None | Some(IdentityBinding::Anonymous) => Ok(self.kernel().sessions.anonymous.clone()),
            Some(IdentityBinding::Subject { user: Some(user), .. }) => Ok(user),
            Some(IdentityBinding::Subject { subject, .. }) => {
                let program = self.kernel().program();
                let Some(decl) = RuntimeKernel::identity_def(&program) else {
                    return Ok(subject_user(&subject, None));
                };
                let io = self.step_io();
                let found = io.find(&decl.name, &subject);
                if io.suspended() {
                    return Err(Fault::Suspended);
                }
                let row = found.map_err(KernelError::Internal)?;
                let user = subject_user(&subject, row.as_deref());
                if row.is_some() {
                    if let Some(key) = key {
                        // A step that suspends replays reading what it read the first time: the row is held once it commits.
                        if io.in_step() {
                            self.scratch().identity_reads.write().push((key, Arc::clone(&subject), user.clone()));
                        } else {
                            self.hold_identity_read(&key, &subject, &user);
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

    /// [`Self::session_viewer`] with whether a subject is bound, both read from the one binding.
    pub(crate) fn session_viewer_wire(&self) -> Result<SessionViewerWire, KernelError> {
        let user = self.session_viewer()?;
        let signed_in = matches!(self.session_binding().1, Some(IdentityBinding::Subject { .. }));
        Ok(SessionViewerWire { user, signed_in })
    }

    /// The step harness's identity: `user` (its `id` the subject) is the bound identity of this thread's session until
    /// the guard drops. Only `program/step` reaches it, on the replay kernel; no program effect does.
    pub(crate) fn hold_replay_identity(&self, user: Value) -> Result<ReplayIdentity, String> {
        let subject = match user.get("id") {
            Some(Value::String(id)) if !id.is_empty() => Arc::from(id.as_str()),
            _ => return Err("a step identity needs a non-empty `id`".to_string()),
        };
        let session = self.session_key().ok_or_else(|| "the session this step runs in has a reserved id".to_string())?;
        let binding = IdentityBinding::Subject { subject, user: Some(user) };
        let previous = self.kernel().records.set_identity(&session, binding);
        Ok(ReplayIdentity { records: Arc::clone(&self.kernel().records), session, previous })
    }

    /// Test only: bind `user` (its `id` the subject) as the identity of this thread's session, as a committed sign-in
    /// would. Production binds only through `identity/sign-in`.
    #[cfg(test)]
    pub(crate) fn bind_test_identity(&self, user: Value) {
        let Some(Value::String(subject)) = user.get("id").cloned() else {
            panic!("a test identity needs an id");
        };
        let binding = IdentityBinding::Subject { subject: Arc::from(subject.as_str()), user: Some(user) };
        self.kernel().records.set_identity(&self.session_key().expect("a test session is not reserved"), binding);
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
        if self.kernel().effect_executor.environment().is_client() {
            effect_results.push(self.kernel().effect_executor.execute(&resolved, ctx));
            return;
        }
        let Effect::Custom { args, .. } = &resolved else {
            return;
        };
        let named = if name == SIGN_IN { args.get(1) } else { args.first() };
        let target = match named {
            Some(Value::String(session)) => session.to_string(),
            Some(_) => String::new(),
            None => self.session_key().map_or_else(String::new, |session| session.record().to_string()),
        };
        let outcome = if name == SIGN_IN { self.sign_in(args) } else { self.sign_out(args) };
        let routes = emit.clone().unwrap_or_default();
        let (result, completion) = match outcome {
            Err(Refusal::Suspended) => return,
            Ok((subject, session)) => {
                let session = session.record().to_string();
                let payload = object_of([("subject", Value::string(subject)), ("session", Value::string(session))]);
                let completion = routes
                    .success
                    .clone()
                    .map(|event| EffectResult::executed(Effect::Emit { event, payload }));
                (EffectResult::executed(effect.clone()), completion)
            }
            Err(Refusal::Failed { kind, error }) => {
                if routes.failure.is_some() {
                    tracing::debug!(site = %self.effect_site(), effect = %name, kind, error = %error, "kernel: identity effect refused, routed to its failure event");
                } else {
                    tracing::error!(site = %self.effect_site(), effect = %name, kind, error = %error, "kernel: identity effect refused");
                }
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
    fn stage_identity(&self, session: &SessionKey, binding: IdentityBinding) {
        *self.scratch().identity_change.write() = Some((session.record().to_string(), binding));
    }

    /// The session a sign-in or sign-out binds: the one it names, which only a step running in the program session may
    /// name (no client or scratch session entered), else the session the step runs in (EXEC-IDENTITY-3).
    fn bound_session(&self, named: Option<&Value>) -> Result<SessionKey, Refusal> {
        let Some(named) = named else {
            return self.session_key().ok_or_else(|| refused("invalid", "the session this step runs in has a reserved id"));
        };
        let session = match named {
            Value::String(session) => SessionKey::viewer(session).map_err(|reserved| refused("invalid", format!("the session an identity effect names is a viewer id: {reserved}")))?,
            _ => return Err(refused("invalid", "the session an identity effect names is a non-empty string")),
        };
        if self.thread_session().is_some() {
            return Err(refused("not-program-session", "only a program-session step names the session it signs in or out"));
        }
        Ok(session)
    }

    /// End the step: its identity change takes hold when `committed`, and is dropped otherwise.
    pub(super) fn settle_identity(&self, committed: bool) {
        let reads = std::mem::take(&mut *self.scratch().identity_reads.write());
        if committed {
            for (key, subject, user) in &reads {
                self.hold_identity_read(key, subject, user);
            }
        }
        let change = self.scratch().identity_change.write().take();
        if let (true, Some((session, binding))) = (committed, change) {
            let Ok(session) = SessionKey::from_record(&session) else {
                return;
            };
            if let Some(run) = self.run_identity() {
                run.commit(&session, binding.clone());
            }
            self.kernel().records.set_identity(&session, binding);
        }
    }

    /// A persistent identity's row, kept by its session for the runs that start after this one. A run that started with
    /// none held reads the row like any other (its dispatch's read cache answers it after the first ask), so a step
    /// replays the ask it recorded whatever the session has kept since.
    fn hold_identity_read(&self, key: &SessionKey, subject: &Arc<str>, user: &Value) {
        self.kernel().records.identity_mut(key, |binding| {
            if let IdentityBinding::Subject { subject: held, user: slot } = binding {
                if held == subject && slot.is_none() {
                    *slot = Some(user.clone());
                }
            }
        });
    }

    fn sign_in(&self, args: &[Value]) -> Result<(String, SessionKey), Refusal> {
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
        let program = self.kernel().program();
        let decl = RuntimeKernel::identity_def(&program)
            .ok_or_else(|| refused("no-identity", "the program declares no [identity] entity"))?;
        let user = if decl.persistence == Some(Persistence::Runtime) {
            let row = self.kernel().runtime_identity_row(decl, &subject, verified);
            Some(subject_user(&subject, Some(&row)))
        } else {
            let io = self.step_io();
            let found = io.find(&decl.name, &subject);
            if io.suspended() {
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
        self.stage_identity(&session, IdentityBinding::Subject { subject: Arc::from(subject.as_str()), user });
        Ok((subject, session))
    }

    fn sign_out(&self, args: &[Value]) -> Result<(String, SessionKey), Refusal> {
        let session = match args {
            [] => self.bound_session(None)?,
            [session] => self.bound_session(Some(session))?,
            _ => return Err(refused("invalid", "identity/sign-out takes at most the session it signs out")),
        };
        let previous = self.kernel()
            .records
            .identity_with(&session, |binding| match binding {
                IdentityBinding::Subject { subject, .. } => Some(Arc::clone(subject)),
                IdentityBinding::Anonymous => None,
            })
            .flatten();
        self.stage_identity(&session, IdentityBinding::Anonymous);
        Ok((previous.map_or_else(|| orbital_core_base::viewer::ANONYMOUS.to_string(), |subject| subject.to_string()), session))
    }
}

fn object_of<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

impl RuntimeKernel {
    /// Who `who`, asking in `run`, is to a guest `opener` opened from this kernel.
    pub(super) fn asking_viewer(&self, who: Option<&str>, run: Option<&RunIdentity>, opener: Option<&str>) -> HostViewer {
        let key = table_key(who);
        let binding = key.as_ref().and_then(|key| {
            let live = || self.records.identity(key);
            match run {
                Some(run) => run.fixed(key, live),
                None => live(),
            }
        });
        HostViewer {
            binding: binding.unwrap_or(IdentityBinding::Anonymous),
            opener_asks: who.is_some() && key == table_key(opener),
        }
    }

    /// The identity a run in `session` starting now is fixed with (EXEC-FIELD-3), held to judge what it answers.
    pub(super) fn run_start_identity(&self, session: Option<&str>) -> Arc<RunIdentity> {
        let viewer = session.map(Arc::from);
        self.host_turn(session).starting_identity(viewer.as_ref())
    }

    /// The `@user` a step in `session` read: of the identity `held` when its run fixed one, else entered with `entered`
    /// when its host's viewer made it, so a guest's answer is judged for no one else.
    pub(super) fn step_user(&self, entered: Option<&HostViewer>, held: Option<&Arc<RunIdentity>>, session: Option<&str>) -> Result<Value, KernelError> {
        let turn = self.host_turn(session);
        let _as_viewer = entered.map(|viewer| turn.enter_host_viewer(viewer));
        let _as_run = held.map(|run| turn.enter_run_identity(Arc::clone(run)));
        turn.session_viewer()
    }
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

/// [`anonymous_user`] stamped with `roster` false and true.
pub(super) fn anonymous_stamped() -> [Value; 2] {
    [with_roster(anonymous_user(), false), with_roster(anonymous_user(), true)]
}

/// Whether `a` and `b` are the same object allocation.
fn same_object(a: &Value, b: &Value) -> bool {
    matches!((a, b), (Value::Object(a), Value::Object(b)) if orbital_core_base::value::Shared::ptr_eq(a, b))
}

#[cfg(test)]
mod run_identity_tests {
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::RuntimeKernel;
    use crate::kernel::scheduler::{drive, Driven, OnAsk};
    use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart, PostTo, ViewerDispatch, ViewerReply};
    use crate::kernel::Turn;
    use crate::resumable::{DispatchOutcomes, HostAnswered, IoAnswer, IoReply, IoRequest, PendingRequest};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    /// `Page`'s `GO` reads `@user` before and after an unkeyed ask it parks on, then `Echo` reads it in a later step of
    /// the same dispatch; `LOOK` reads it in a dispatch of its own.
    fn asking_page() -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
        let config = crate::config::KernelConfig {
            service_handler: Some(Arc::new(HostAnswered) as Arc<dyn crate::effects::ServiceHandler>),
            ..Default::default()
        };
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.serve_here();
        kernel.answer_calls_by_host();
        kernel.register_schema(from_json_value(&asking_program()).unwrap()).unwrap();
        (kernel, store)
    }

    fn asking_program() -> serde_json::Value {
        json!({ "name": "who", "typeContractVersion": 1, "orbitals": [{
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
            "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }, { "ref": "Echo" }] }] }] })
    }

    fn sign_in_as(kernel: &RuntimeKernel, session: &str, id: &str) {
        let turn = kernel.host_turn(Some(session));
        turn.bind_test_identity(from_json_value(&json!({ "id": id })).unwrap());
    }

    fn field(outcomes: &DispatchOutcomes, trait_name: &str, name: &str) -> Option<String> {
        outcomes.iter().rev().find(|(t, result)| t == trait_name && result.executed).and_then(|(_, result)| {
            serde_json::to_value(result.entity_data.to_value()).ok()?.get(name)?.as_str().map(str::to_string)
        })
    }

    /// A dispatch posted to `ana`'s session and parked on host asks: its reply, the token it was posted under, the
    /// token it parked under and its asks.
    struct Parked {
        reply: ViewerReply,
        token: u64,
        asked: u64,
        requests: Vec<PendingRequest>,
    }

    /// Post `start` as `session`'s message, host asks parked, and wait until it parks or ends: its reply when it ended.
    fn post_parked(kernel: &RuntimeKernel, session: &str, start: DispatchStart) -> Result<Parked, ViewerReply> {
        let token = kernel.host_token().expect("a host-answered kernel has a runner");
        let reply = kernel.host_turn(Some(session)).post_dispatch(ViewerDispatch::new(None, None, start).asked_by_host(token), PostTo::Viewer);
        parked_or_replied(kernel, token, reply)
    }

    fn parked_or_replied(kernel: &RuntimeKernel, token: u64, reply: ViewerReply) -> Result<Parked, ViewerReply> {
        match drive(kernel, token, &reply, &mut |_| OnAsk::Handed).expect("a host drive outside any turn") {
            Driven::Handed(asked) => Ok(Parked { requests: kernel.posted_requests(asked), reply, token, asked }),
            Driven::Replied => Err(reply),
            Driven::Idle => panic!("the posted dispatch neither ended nor asked the host"),
        }
    }

    fn parked_go(kernel: &RuntimeKernel) -> Parked {
        let name = DispatchName::Event { trait_name: "Page".to_string(), event: "GO".to_string() };
        let start = DispatchStart::new(name, |turn: &Turn<'_>| turn.start_dispatch("Page", None, "GO", Value::Null, None, None));
        post_parked(kernel, "ana", start).unwrap_or_else(|_| panic!("GO parks on its ask"))
    }

    /// Answer the parked dispatch's asks (its call, and its rows from the store) until it ends.
    fn finish(kernel: &RuntimeKernel, store: &Arc<dyn EntitySource>, mut parked: Parked) -> DispatchOutcomes {
        loop {
            let replies = parked
                .requests
                .iter()
                .map(|pending| IoReply {
                    id: pending.id,
                    answer: match &pending.request {
                        IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                        other => crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
                    },
                })
                .collect();
            assert!(kernel.answer_posted(parked.asked, replies), "the dispatch was not parked on the host");
            match parked_or_replied(kernel, parked.token, parked.reply) {
                Ok(next) => parked = next,
                Err(reply) => return reply.wait().expect("the dispatch ended"),
            }
        }
    }

    /// `GO` started in `ana`'s session and parked on its call, its store reads answered on the way.
    fn parked_go_at_its_call(kernel: &RuntimeKernel, store: &Arc<dyn EntitySource>) -> Parked {
        let mut parked = parked_go(kernel);
        while !parked.requests.iter().any(|pending| matches!(pending.request, IoRequest::CallService { .. })) {
            let replies = parked
                .requests
                .iter()
                .map(|pending| IoReply { id: pending.id, answer: crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(&pending.request) })
                .collect();
            assert!(kernel.answer_posted(parked.asked, replies), "the dispatch was not parked on the host");
            parked = parked_or_replied(kernel, parked.token, parked.reply).unwrap_or_else(|_| panic!("GO ended before its call"));
        }
        parked
    }

    fn look(kernel: &RuntimeKernel) -> Option<String> {
        let turn = kernel.host_turn(Some("ana"));
        field(&turn.dispatch("Page", None, "LOOK", Value::Null).unwrap(), "Page", "seen")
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

    // EXEC-FIELD-3: a run that started with no held identity row asks the store for it, and asks again when the step
    // replays, although another dispatch kept the row in the session meanwhile (the first visit of a new person, whose
    // requests all start before any has read the row: one of them diverged on its replay, 2026-12-20).
    #[test]
    fn a_step_that_asked_for_its_viewers_row_replays_though_the_session_has_kept_the_row_since() {
        use crate::effects::response::EventRequest;
        use crate::embed::{EmbeddedServer, ServerProgress};
        let mut program = asking_program();
        program["orbitals"].as_array_mut().unwrap().push(json!({
            "name": "People",
            "entity": { "name": "Person", "persistence": "persistent", "identity": true, "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "role", "type": "string" }] },
            "traits": [], "pages": [] }));
        let server = EmbeddedServer::new(from_json_value(&program).unwrap()).unwrap();
        server.start("Home", EventRequest { client_id: Some("ana".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
        let kernel = server.kernel();
        let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
        kernel.records.set_identity(&session, super::IdentityBinding::Subject { subject: Arc::from("u1"), user: None });
        let go = EventRequest { event: "GO".to_string(), target_trait: Some("Page".to_string()), client_id: Some("ana".to_string()), ..Default::default() };
        let mut progress = server.start("Home", go).unwrap();
        let mut asked = Vec::new();
        let response = loop {
            match progress {
                ServerProgress::Done(response) => break response,
                ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
                ServerProgress::Await { flight, requests } => {
                    let replies = requests
                        .iter()
                        .map(|pending| IoReply {
                            id: pending.id,
                            answer: match &pending.request {
                                IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(from_json_value(&json!({ "id": "u1", "role": "owner" })).unwrap())),
                                _ => IoAnswer::Service(Ok(Value::Null)),
                            },
                        })
                        .collect();
                    asked.extend(requests.into_iter().map(|pending| matches!(pending.request, IoRequest::ReadRow { .. })));
                    sign_in_as(kernel, "ana", "u1");
                    progress = server.resume(flight, replies).unwrap_or_else(|refused| panic!("the replayed step diverged: {refused:?}"));
                }
            }
        };
        assert_eq!(asked, [true, false], "GO asked for its viewer's row, then made its call");
        assert!(response.success, "{:?}", response.error);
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
        use crate::resumable::{CallSite, DispatchError};
        use std::sync::Mutex;

        struct Served {
            kernel: Arc<RuntimeKernel>,
            sink: Arc<KernelCompletionSink>,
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
            let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), Default::default());
            kernel.register_schema(schema).unwrap();
            let handles = Arc::new(crate::os_host::OsHandles::default());
            let native = Arc::new(crate::native_host::NativeHost::new(
                store,
                Arc::new(crate::credentials::Credentials::from_env(Default::default())),
                crate::os_host::OsGrants::default(),
                handles.clone(),
            ));
            let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
            let answer: Arc<dyn CompletionAnswerer> = {
                let asked = Arc::clone(&asked);
                crate::os_host::completion::answers(move |ask: &_, request: &IoRequest| match request {
                    IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                        asked.lock().unwrap().push((key.clone(), site.clone()));
                        IoAnswer::ServiceDeferred
                    }
                    other => native.answer(ask, other),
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
            let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
            handles.completions.set_sink(sink.clone());
            Served { kernel, sink, asked, marks, _handles: handles }
        }

        fn ask_in(served: &Served, session: &str) -> (String, CallSite) {
            let turn = served.kernel.host_turn(Some(session));
            let name = DispatchName::Event { trait_name: "View".to_string(), event: "ASK".to_string() };
            let start = DispatchStart::new(name, |turn: &Turn<'_>| turn.start_dispatch("View", None, "ASK", Value::Null, None, None));
            turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait().expect("ASK ran to its end");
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

        /// More dropped asks than the 1024 the table once kept.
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
            let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
            kernel.serve_here();
            kernel.answer_calls_by_host();
            kernel.register_schema(schema).unwrap();
            (kernel, store)
        }

        /// `GO` posted as `session`'s message, driven to its keyed call and dropped there: the ask's key.
        fn dropped_in(kernel: &RuntimeKernel, store: &Arc<dyn EntitySource>, session: &str) -> String {
            let name = DispatchName::Event { trait_name: "Keyed".to_string(), event: "GO".to_string() };
            let start = DispatchStart::new(name, |turn: &Turn<'_>| turn.start_dispatch("Keyed", None, "GO", Value::Null, None, None));
            let mut parked = post_parked(kernel, session, start).unwrap_or_else(|_| panic!("GO ended before its call"));
            loop {
                let key = parked.requests.iter().find_map(|pending| match &pending.request {
                    IoRequest::CallService { key: Some(key), .. } => Some(key.clone()),
                    _ => None,
                });
                if let Some(key) = key {
                    kernel.drop_posted(parked.asked);
                    kernel.settle_host_work();
                    return key;
                }
                let replies = parked
                    .requests
                    .iter()
                    .map(|pending| IoReply { id: pending.id, answer: crate::resumable::BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(&pending.request) })
                    .collect();
                assert!(kernel.answer_posted(parked.asked, replies), "the dispatch was not parked on the host");
                parked = parked_or_replied(kernel, parked.token, parked.reply).unwrap_or_else(|_| panic!("GO ended before its call"));
            }
        }

        fn late_answer_refused(kernel: &RuntimeKernel, key: &str) -> bool {
            let site = CallSite { orbital: Some("Asks".into()), trait_name: "Keyed".into(), follow_on: false, entity_id: crate::process_result::RUNTIME_SINGLETON.into(), emit: Default::default() };
            kernel.refused_route(&site, key, "DONE").is_some()
        }

        /// Waits survey D3: past the dropped-ask bound, the late answer of every dropped ask, the first one dropped
        /// included, is still refused; none is forgotten to make room.
        #[test]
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

        /// EXEC-DIST-9: a kernel with no host binding `SessionPending` still releases a dropped ask when its session ends.
        #[test]
        fn a_dropped_ask_is_released_when_its_session_ends() {
            let (kernel, store) = keyed_asker();
            dropped_in(&kernel, &store, "s0");
            assert_eq!(kernel.dropped_ask_count(), 1, "control: the ask was recorded");
            kernel.free_session("s0");
            assert_eq!(kernel.dropped_ask_count(), 0, "the ended session's dropped ask is still held");
        }

        #[test]
        fn control_a_dropped_ask_stays_while_another_session_ends() {
            let (kernel, store) = keyed_asker();
            dropped_in(&kernel, &store, "s0");
            kernel.free_session("s1");
            assert_eq!(kernel.dropped_ask_count(), 1);
        }
    }
}

#[cfg(test)]
mod unbound_viewer_tests {
    use super::with_roster;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::{RuntimeKernel, Turn};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    fn kernel() -> Arc<RuntimeKernel> {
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
        let turn = kernel.host_turn(Some(session));
        let run = turn.starting_identity(Some(&Arc::from(session)));
        let _entered = turn.enter_run_identity(run.clone());
        (run.unbound(), turn.session_viewer().expect("a user"))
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
        assert!(kernel.host_turn(Some("s1")).run_identity().is_none(), "a turn born after the run's guard dropped steps no run identity");
    }

    #[test]
    fn control_a_bound_subject_whose_id_is_anonymous_is_not_unbound() {
        let kernel = kernel();
        {
            let turn = kernel.host_turn(Some("s1"));
            turn.bind_test_identity(from_json_value(&json!({ "id": "anonymous", "role": "anonymous" })).unwrap());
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
            let turn = kernel.host_turn(Some("s1"));
            turn.bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        }
        let turn = kernel.host_turn(Some("s1"));
        let _entered = turn.enter_run_identity(turn.starting_identity(Some(&Arc::from("s1"))));
        let first = turn.session_viewer().expect("a user");
        let second = turn.session_viewer().expect("a user");
        assert_eq!(first.get("id"), Some(&Value::string("u1")));
        assert_eq!(first.get("roster"), Some(&Value::Bool(true)));
        assert!(super::same_object(&first, &second), "each step stamped its own copy: {first:?}");
    }

    #[test]
    fn two_host_viewers_dispatching_into_one_guest_each_read_their_own_user() {
        let (host, guest) = (kernel(), kernel());
        host.host_turn(Some("s1")).bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        host.host_turn(Some("s2")).bind_test_identity(from_json_value(&json!({ "id": "u2" })).unwrap());
        let (first, second) = (host.host_turn(Some("s1")).host_viewer(Some("s1")), host.host_turn(Some("s2")).host_viewer(Some("s2")));
        let turn = guest.program_turn();
        let id = |turn: &Turn<'_>| turn.session_viewer().expect("a user").get("id").cloned();
        let _as_first = turn.enter_host_viewer(&first);
        assert_eq!(id(&turn), Some(Value::string("u1")));
        {
            let _as_second = turn.enter_host_viewer(&second);
            assert_eq!(id(&turn), Some(Value::string("u2")));
        }
        assert_eq!(id(&turn), Some(Value::string("u1")), "the inner run's viewer did not replace the outer run's");
    }

    #[test]
    fn control_a_host_viewer_leaves_the_guests_shared_session_signed_out() {
        let (host, guest) = (kernel(), kernel());
        host.host_turn(Some("s1")).bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        let viewer = host.host_turn(Some("s1")).host_viewer(Some("s1"));
        drop(guest.program_turn().enter_host_viewer(&viewer));
        let turn = guest.program_turn();
        let _entered = turn.enter_run_identity(turn.starting_identity(None));
        assert_eq!(turn.session_viewer().expect("a user").get("id"), Some(&Value::string("anonymous")));
    }

    #[test]
    fn control_a_host_session_with_no_identity_hands_the_anonymous_viewer() {
        let (host, guest) = (kernel(), kernel());
        guest.program_turn().bind_test_identity(from_json_value(&json!({ "id": "p" })).unwrap());
        let viewer = host.host_turn(Some("s2")).host_viewer(Some("s1"));
        let turn = guest.program_turn();
        let _as_viewer = turn.enter_host_viewer(&viewer);
        assert_eq!(turn.session_viewer().expect("a user").get("id"), Some(&Value::string("anonymous")));
    }
}

#[cfg(test)]
mod refusal_log_tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::{FetchEmit, RuntimeEnvironment};
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;
    use std::sync::Mutex;

    struct Levels(Arc<Mutex<Vec<tracing::Level>>>);

    impl tracing::Subscriber for Levels {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            self.0.lock().unwrap().push(*event.metadata().level());
        }
    }

    fn refused_sign_in(emit: Option<FetchEmit>) -> Vec<tracing::Level> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, Default::default());
        kernel
            .register_schema(
                from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                    "name": "People",
                    "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [] }] }))
                .unwrap(),
            )
            .unwrap();
        let effect = Effect::Custom { name: SIGN_IN.to_string(), args: vec![Value::string("not a Verified")], key: None, emit };
        let levels = Arc::new(Mutex::new(Vec::new()));
        tracing::subscriber::with_default(Levels(levels.clone()), || {
            let turn = kernel.host_turn(Some("s1"));
            let mut results = Vec::new();
            turn.exec_identity(&effect, &BindingContext::new(), &mut results);
        });
        let seen = levels.lock().unwrap().clone();
        seen
    }

    #[test]
    fn a_refusal_the_asking_trait_routes_to_its_failure_event_logs_below_error() {
        let routed = FetchEmit { failure: Some("SIGN_IN_FAILED".to_string()), ..FetchEmit::default() };
        let seen = refused_sign_in(Some(routed));
        assert!(!seen.is_empty(), "the refusal is still logged");
        assert!(seen.iter().all(|level| *level != tracing::Level::ERROR), "{seen:?}");
    }

    #[test]
    fn control_a_refusal_nothing_routes_still_logs_as_an_error() {
        let seen = refused_sign_in(None);
        assert!(seen.contains(&tracing::Level::ERROR), "{seen:?}");
    }

    struct UnreadableStore;

    impl EntitySource for UnreadableStore {
        fn read(&self, _: &str, _: &str) -> Result<Arc<Value>, String> {
            Err("store down".to_string())
        }
        fn write(&self, _: &str, _: &str, _: &Value) -> Result<Value, String> {
            Err("store down".to_string())
        }
        fn create(&self, _: &str, _: &Value) -> Result<Value, String> {
            Err("store down".to_string())
        }
        fn delete(&self, _: &str, _: &str) -> Result<(), String> {
            Err("store down".to_string())
        }
        fn clear(&self) {}
        fn count(&self) -> Result<usize, String> {
            Err("store down".to_string())
        }
        fn list(&self, _: &str) -> Result<Vec<Arc<Value>>, String> {
            Err("store down".to_string())
        }
    }

    fn mirrored(store: Arc<dyn EntitySource>) -> (Option<FrameIdentity>, Vec<tracing::Level>) {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default());
        kernel
            .register_schema(
                from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                    "name": "People",
                    "entity": { "name": "Person", "identity": true, "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [] }] }))
                .unwrap(),
            )
            .unwrap();
        let levels = Arc::new(Mutex::new(Vec::new()));
        let identity = tracing::subscriber::with_default(Levels(levels.clone()), || {
            let turn = kernel.program_turn();
            let session = turn.session_key().expect("the program session");
            kernel.records.set_identity(&session, IdentityBinding::Subject { subject: "u1".into(), user: None });
            turn.mirrored_identity()
        });
        let seen = levels.lock().unwrap().clone();
        (identity, seen)
    }

    #[test]
    fn an_identity_row_that_cannot_be_read_is_logged_as_an_error() {
        let (identity, seen) = mirrored(Arc::new(UnreadableStore));
        assert!(identity.is_none());
        assert!(seen.contains(&tracing::Level::ERROR), "{seen:?}");
    }

    #[test]
    fn control_a_readable_identity_is_mirrored_and_logs_no_error() {
        let (identity, seen) = mirrored(Arc::new(InMemoryEntityCache::new()));
        assert!(identity.is_some_and(|identity| identity.user.is_some()));
        assert!(!seen.contains(&tracing::Level::ERROR), "{seen:?}");
    }
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn a_locale_and_a_theme_are_each_read_once_and_changed_only_by_their_own_commit() {
        let run = RunIdentity::default();
        let key: Arc<str> = "s".into();
        let session = table_key(Some("s")).expect("a plain session id");
        let read = |field, live: &str| run.fixed_view(field, Some(&key), || Some(live.into()));

        assert_eq!(read(ViewField::Locale, "en").as_deref(), Some("en"));
        assert_eq!(read(ViewField::Theme, "dark").as_deref(), Some("dark"));
        assert_eq!(read(ViewField::Locale, "fr").as_deref(), Some("en"));

        run.commit_view(ViewField::Theme, &session, None);
        assert_eq!(read(ViewField::Theme, "light"), None);
        assert_eq!(read(ViewField::Locale, "fr").as_deref(), Some("en"));
    }

    #[test]
    fn a_commit_before_any_read_leaves_the_other_field_unread() {
        let run = RunIdentity::default();
        let key: Arc<str> = "s".into();
        let session = table_key(Some("s")).expect("a plain session id");
        run.commit_view(ViewField::Locale, &session, Some("ar".into()));

        assert_eq!(run.fixed_view(ViewField::Locale, Some(&key), || None).as_deref(), Some("ar"));
        assert_eq!(run.fixed_view(ViewField::Theme, Some(&key), || Some("dark".into())).as_deref(), Some("dark"));
    }
}
