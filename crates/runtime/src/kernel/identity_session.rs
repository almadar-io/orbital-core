//! A session's bound identity (EXEC-IDENTITY-1, -3, -4): `identity/sign-in` binds a sealed `Verified`'s subject to the
//! session, `identity/sign-out` clears it, and `@user` for a dispatch in a bound session is the program's `[identity]`
//! row of that subject.

use super::step_effects::push_with_completion;
use crate::effects::frame_delta::FrameIdentity;
use super::*;
use super::call::{CallSlot, Down};
use super::session_grant::Act;
use crate::entity_access::UNREAD_VIEWER;
use orbital_core_base::schema::types::StepOwner;
use orbital_core_base::sealed::VERIFIED;
use orbital_core_base::session_key::PROGRAM_WIRE;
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
    /// A run's own, never a session's: its start could not read the subject's row, and a read of that viewer in the run
    /// fails with why. Behind a pointer so the binding does not grow.
    Unread(Arc<UnreadRow>),
}

#[derive(Debug, PartialEq)]
pub(super) struct UnreadRow {
    entity: String,
    subject: Arc<str>,
    error: String,
    /// The store answered and holds no row: a step runs and fails only where it reads `@user` beyond its id.
    missing: bool,
}

impl IdentityBinding {
    /// The subject bound, whether or not its row was read.
    pub(super) fn subject(&self) -> Option<&Arc<str>> {
        match self {
            IdentityBinding::Subject { subject, .. } => Some(subject),
            IdentityBinding::Unread(row) => Some(&row.subject),
            IdentityBinding::Anonymous => None,
        }
    }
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
    /// Entered for a host's viewer ([`Turn::enter_host_viewer`]): its program-session steps are that viewer's.
    host_viewer: core::sync::atomic::AtomicBool,
    /// The last bound user this run read, the roster and `program` flags, and its stamped copy, so its steps share one value.
    stamped: orbital_core_base::sync::Mutex<Option<(Value, bool, bool, Value)>>,
    /// The identity entity's write count when this identity was made (EXEC-IDENTITY-1).
    identity_writes: u32,
    /// The write count just before this run asked its store for a subject's row: what a row a sign-in read is held
    /// against, so the run's own earlier write of that row does not make its sign-in stale. A replayed ask keeps the
    /// count of the ask it replays.
    row_asks: orbital_core_base::sync::Mutex<Vec<(Box<str>, u32)>>,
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

    /// Holds `user`, read from `subject`'s identity row (or its absence), in the run's binding of `session` when that
    /// still names `subject` and holds no row: the first read is the run's (EXEC-FIELD-3).
    fn hold_row(&self, session: &SessionKey, subject: &str, user: &Value) {
        if let Some(Some(IdentityBinding::Subject { subject: held, user: slot @ None })) = self.bindings.lock().slot(session) {
            if &**held == subject {
                *slot = Some(user.clone());
            }
        }
    }

    /// Holds, in place of `session`'s unread binding of `subject`, why the run's start could not read its row.
    fn hold_unread(&self, session: &SessionKey, subject: &Arc<str>, entity: &str, error: String, missing: bool) {
        if let Some(Some(binding)) = self.bindings.lock().slot(session) {
            if matches!(binding, IdentityBinding::Subject { subject: held, user: None } if held == subject) {
                *binding = IdentityBinding::Unread(Arc::new(UnreadRow { entity: entity.to_string(), subject: Arc::clone(subject), error, missing }));
            }
        }
    }

    /// Whether `session` is bound to a subject with no row held; `None` when the run holds no binding for it yet.
    fn row_missing(&self, session: &SessionKey) -> Option<bool> {
        let held = self.bindings.lock();
        let (_, binding) = held.first.iter().chain(held.more.iter()).find(|(key, _)| key == session)?;
        Some(matches!(binding, Some(IdentityBinding::Subject { user: None, .. })))
    }

    /// The run's own committed sign-in or sign-out of `session`.
    /// Notes that `subject`'s row is asked of its store now, with `writes` identity writes counted before the ask.
    fn note_row_ask(&self, subject: &str, writes: u32) {
        let mut asks = self.row_asks.lock();
        match asks.iter_mut().find(|(asked, _)| &**asked == subject) {
            Some(ask) => ask.1 = writes,
            None => asks.push((subject.into(), writes)),
        }
    }

    /// The write count the row this run read for `subject` is held against: the count before its ask, else the run's.
    fn row_read_since(&self, subject: &str) -> u32 {
        self.row_asks.lock().iter().find(|(asked, _)| &**asked == subject).map_or(self.identity_writes, |ask| ask.1)
    }

    fn commit(&self, session: &SessionKey, binding: IdentityBinding) {
        let mut held = self.bindings.lock();
        match held.slot(session) {
            Some(slot) => *slot = Some(binding),
            None => held.insert(session.clone(), Some(binding)),
        }
    }

    /// EXEC-FIELD-4: whether no identity is bound for the step's viewer (`None`: the program), so its `@user` is the
    /// anonymous viewer. The binding the run holds decides (its own committed sign-in or sign-out included), never `@user`.
    pub(crate) fn unbound(&self, viewer: Option<&str>) -> bool {
        if viewer == Some(PROGRAM_WIRE) {
            return true;
        }
        let wire = viewer.unwrap_or(PROGRAM_WIRE);
        let held = self.bindings.lock();
        let binding = held.first.iter().chain(held.more.iter()).find(|(session, _)| session.wire() == wire);
        binding.and_then(|(_, binding)| binding.as_ref()?.subject()).is_none()
    }

    /// Whether the run holds a binding of `session`.
    pub(super) fn holds(&self, session: &SessionKey) -> bool {
        let held = self.bindings.lock();
        held.first.iter().chain(held.more.iter()).any(|(held, _)| held == session)
    }

    /// Whether this run and `other` hold the same subject for `session`, or both none; a run that read no binding of it knows neither.
    pub(super) fn binds_as(&self, other: &RunIdentity, session: &SessionKey) -> bool {
        let held = |run: &RunIdentity| run.bindings.lock().slot(session).map(|binding| binding.as_ref().and_then(IdentityBinding::subject).cloned());
        held(self).zip(held(other)).is_some_and(|(own, other)| own == other)
    }

    /// Whether a session bound as `now` is the identity the run holds for `session`.
    pub(super) fn is_identity_of(&self, session: &SessionKey, now: Option<IdentityBinding>) -> bool {
        let held = self.bindings.lock();
        let own = held.first.iter().chain(held.more.iter()).find(|(held, _)| held == session);
        own.and_then(|(_, binding)| binding.as_ref()?.subject()) == now.as_ref().and_then(IdentityBinding::subject)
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

    /// `user` with the roster and `program` facts, built once while `user` (the same allocation) and both flags stay what
    /// this run read.
    fn stamped(&self, user: Value, roster: bool, program: bool) -> Value {
        let mut held = self.stamped.lock();
        if let Some((from, flag, by_program, stamped)) = &*held {
            if *flag == roster && *by_program == program && same_object(from, &user) {
                return stamped.clone();
            }
        }
        let stamped = with_program(with_roster(user.clone(), roster), program);
        *held = Some((user, roster, program, stamped.clone()));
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

    /// Close the open calls of `keys`, their asker having ended: a late answer is refused, and the host is owed the cancel.
    pub(super) fn close_keys(&self, keys: &[String]) {
        self.close(keys.iter().map(|key| (key.clone(), Arc::new(CallSlot::new(format!("deferred ask {key}"), None)))).collect());
    }
}

/// The keyed asks a parked dispatch holds its identity for: dropped, when the dispatch resumes or is dropped, they go.
pub(crate) struct AskHold {
    held: AskIdentities,
    /// Each ask's call, by its host key.
    asks: Vec<(String, Arc<CallSlot<()>>)>,
    /// Each ask's host key with the process that holds its deferred ask, looked up when held.
    holders: Vec<(String, super::process::ProcessId)>,
    /// The kernel, until the dispatch resumes: dropped unresumed, each holder is sent the end of its asks.
    kernel: Option<std::sync::Weak<RuntimeKernel>>,
    calls: AskCalls,
}

impl AskHold {
    /// The dispatch resumed: its keyed asks go on, their identities let go.
    pub(crate) fn resumed(mut self) {
        self.kernel = None;
    }
}

/// The identity one ask is held for, let go with this.
struct HeldIdentity {
    held: AskIdentities,
    key: String,
}

impl Drop for HeldIdentity {
    fn drop(&mut self) {
        self.held.write().remove(&self.key);
    }
}

impl Drop for AskHold {
    fn drop(&mut self) {
        let mut identities: Vec<HeldIdentity> = self.asks.iter().map(|(key, _)| HeldIdentity { held: Arc::clone(&self.held), key: key.clone() }).collect();
        let Some(kernel) = self.kernel.take().and_then(|kernel| kernel.upgrade()) else { return };
        let mut asks = std::mem::take(&mut self.asks);
        for (host_key, holder) in std::mem::take(&mut self.holders) {
            let Some(at) = asks.iter().position(|(key, _)| *key == host_key) else { continue };
            let (ask, identity, calls, target) = (asks.swap_remove(at), identities.swap_remove(at), Arc::clone(&self.calls), holder.clone());
            kernel.post_resume(holder, Box::new(move |turn| {
                // A late answer runs as the one who asked until the ask has ended.
                let _identity = identity;
                let Some(([_, trait_name, row], _)) = crate::resumable::host_call_parts(&ask.0) else { return };
                // A host key names the singleton frame as the empty row; the table keeps it under its reserved key.
                let row = if row.is_empty() { crate::process_result::RUNTIME_SINGLETON } else { row };
                if turn.kernel().records.end_deferred_ask(target.borrowed(), trait_name, row, &ask.0).is_some_and(|(removed, _)| removed) {
                    turn.kernel().session_lives.ask_ended(&ask.0);
                    calls.close(vec![ask]);
                }
            }));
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
    fn unbound(&self, viewer: Option<&str>) -> bool {
        RunIdentity::unbound(self, viewer)
    }
}

enum Refusal {
    Suspended,
    Failed { kind: &'static str, error: String },
}

fn refused(kind: &'static str, error: impl Into<String>) -> Refusal {
    Refusal::Failed { kind, error: error.into() }
}

/// What a program is told when a viewer's identity row cannot be read: the store's `error` goes to the log only.
fn unread_viewer_row(session: Option<&SessionKey>, subject: &str, entity: &str, error: &str) -> crate::entity_access::ReadFault {
    tracing::warn!(session = ?session.map(SessionKey::wire), subject = %subject, error = %error, "kernel: a viewer's identity row could not be read");
    crate::entity_access::ReadFault::unjudged(entity, crate::entity_access::Unjudged::Rows, &error)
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

impl RuntimeKernel {
    /// Holds in `run` the binding of the step's `viewer` (`None`: the program) from this step on (EXEC-FIELD-3).
    pub(super) fn hold_binding(&self, run: &RunIdentity, viewer: Option<&Arc<str>>) {
        let key = match viewer {
            Some(viewer) => table_key_shared(Arc::clone(viewer)),
            None => table_key(None),
        };
        if let Some(key) = key {
            run.fixed(&key, || self.records.identity(&key));
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// The subject this thread's session is signed in as; `None` when it is signed out or never signed in.
    pub fn session_identity(&self) -> Option<Arc<str>> {
        self.kernel().records
            .identity_with(&self.session_key()?, |binding| binding.subject().cloned())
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
            Some(IdentityBinding::Subject { user: Some(user), .. }) => self.readable_identity(user),
            Some(IdentityBinding::Subject { user: None, .. } | IdentityBinding::Unread(_)) => {
                // The mirrored identity is a viewer's: it never carries `program`.
                match self.arm_user_value(None, Some(StepOwner::Viewer)) {
                    // No roster row: nothing to wait for. The client mirrors no identity, so it reads the anonymous viewer.
                    Ok(user) if self.unread_viewer_fault(&user).is_some() => {
                        tracing::error!(session = ?self.session_key(), "kernel: the signed-in subject has no identity row");
                        Some(FrameIdentity::default())
                    }
                    Ok(user) => self.readable_identity(user),
                    Err(Fault::Suspended) => None,
                    Err(fault) => {
                        tracing::error!(session = ?self.session_key(), error = %fault.into_kernel(), "kernel: the identity row could not be read; the next frame carries it");
                        None
                    }
                }
            }
        }
    }

    /// The viewer's own row under the identity entity's `@read` (EXEC-FETCH-4a): refused, they keep their `id` and the
    /// kernel's `roster` fact and stay signed in. `None` when it cannot be judged.
    fn readable_identity(&self, user: Value) -> Option<FrameIdentity> {
        let program = self.kernel().program();
        let Some(decl) = RuntimeKernel::identity_def(&program) else {
            return Some(FrameIdentity { user: Some(user) });
        };
        if matches!(self.kernel().client_read_gate(&decl.name), crate::entity_access::ReadScope::Unscoped) {
            return Some(FrameIdentity { user: Some(user) });
        }
        let mut rows = vec![user.clone()];
        let viewer = crate::entity_access::Judge { user: &user, program: false, step: None };
        match self.kernel().retain_readable_by(&decl.name, &mut rows, viewer) {
            Ok(()) if !rows.is_empty() => Some(FrameIdentity { user: Some(user) }),
            Ok(()) => {
                let mut kept = ValueMap::default();
                for fact in ["id", "roster"] {
                    if let Some(value) = user.get(fact) {
                        kept.insert(fact.into(), value.clone());
                    }
                }
                Some(FrameIdentity { user: Some(Value::object(kept)) })
            }
            Err(fault) => {
                tracing::error!(session = ?self.session_key(), error = %fault, "kernel: the identity row could not be judged; it is not sent");
                None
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
            IdentityBinding::Unread(_) => None,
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
        self.kernel().records.mirror_identity(&session, binding);
    }

    /// Whether this client kernel has not yet been told its session's identity by a server frame; the browser shows
    /// `pending` until then. A server kernel owns its identity and is never pending.
    pub fn identity_pending(&self) -> bool {
        self.kernel().effect_executor.environment().is_client() && self.session_key().is_none_or(|session| self.kernel().records.identity_with(&session, |_| ()).is_none())
    }

    /// Whose step this thread runs ([`super::viewer_scope::RunContext::step_viewer`]).
    pub(super) fn step_viewer(&self) -> Option<Arc<str>> {
        self.thread_context().step_viewer().cloned()
    }

    /// The key of who the step runs as: its viewer's, else the program's.
    fn user_key(&self) -> Option<SessionKey> {
        match self.step_viewer() {
            Some(viewer) => table_key_shared(viewer),
            None => table_key(None),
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
        let holders = keys
            .iter()
            .filter_map(|host_key| {
                let ([_, trait_name, row], _) = crate::resumable::host_call_parts(host_key)?;
                let row = if row.is_empty() { crate::process_result::RUNTIME_SINGLETON } else { row };
                let holder = self.kernel().with_instance_record(trait_name, row, context.session(), |process| process.owned()).flatten()?;
                Some((host_key.clone(), holder))
            })
            .collect();
        let asks = keys.into_iter().map(|key| { let slot = Arc::new(CallSlot::new(format!("deferred ask {key}"), None)); (key, slot) }).collect();
        Some(AskHold { held: Arc::clone(&self.kernel().session_lives.ask_identities), asks, holders, kernel: self.kernel().self_ref.read().clone(), calls: Arc::clone(&self.kernel().session_lives.ask_calls) })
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
        let identity_writes = outer.as_ref().map_or_else(|| self.kernel().records.identity_writes(), |outer| outer.identity_writes);
        let host_viewer = core::sync::atomic::AtomicBool::new(outer.is_some_and(|outer| outer.host_viewer.load(core::sync::atomic::Ordering::Relaxed)));
        Arc::new(RunIdentity { bindings: orbital_core_base::sync::Mutex::new(fixed), views: orbital_core_base::sync::Mutex::new(views), host_viewer, stamped: Default::default(), identity_writes, row_asks: Default::default() })
    }

    /// Who a store driver's run steps as: no identity bound to the program session, so no row is ever read for it.
    pub(super) fn store_driver_identity(&self) -> Arc<RunIdentity> {
        let mut bindings = Fixed::default();
        if let Some(program) = table_key(None) {
            bindings.insert(program, None);
        }
        let identity_writes = self.kernel().records.identity_writes();
        Arc::new(RunIdentity { bindings: orbital_core_base::sync::Mutex::new(bindings), identity_writes, ..RunIdentity::default() })
    }

    /// The write count a row read now is held against: its run's, else the count before the read.
    fn read_since(&self) -> u32 {
        self.run_identity().map_or_else(|| self.kernel().records.identity_writes(), |run| run.identity_writes)
    }

    /// Who a hosted guest's run steps as when this turn dispatches into a guest `opener` opened: the identity this
    /// step's asker holds (the run's fixed binding, else the session's now), anonymous when it holds none.
    pub fn host_viewer(&self, opener: Option<&str>) -> HostViewer {
        let who = self.step_viewer();
        self.kernel().asking_viewer(who.as_deref(), self.run_identity().as_deref(), opener)
    }

    /// Whether this turn is a server's signed-out program session with no viewer asking (EXEC-FIELD-1).
    pub(in crate::kernel) fn unasked_program_session(&self) -> bool {
        !self.kernel().effect_executor.environment().is_client()
            && self.step_viewer().is_none()
            && !self.steps_for_host_viewer()
            && self.session_identity().is_none()
    }

    /// Who a dispatch or plain leg into the guest `opener` opened runs as; `None` when the guest's program acts.
    pub(in crate::kernel) fn guest_run_viewer(&self, opener: Option<&str>) -> Option<HostViewer> {
        (!self.unasked_program_session()).then(|| self.host_viewer(opener))
    }

    /// Who a mount this turn asks of the guest `opener` opened runs as; `None` when no one asked it, so the guest's
    /// program acts (EXEC-FIELD-3).
    pub(in crate::kernel) fn visitor(&self, opener: Option<&str>) -> Option<HostViewer> {
        let asked = self.step_viewer().is_some() || self.steps_for_host_viewer();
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
        self.step_user_value(None, None)
    }

    /// [`Self::session_user`] for a step of a trait that states `declared` as its owner: `program` is the kernel's fact,
    /// never the identity row's.
    pub(super) fn step_user_value(&self, trait_name: Option<&str>, declared: Option<StepOwner>) -> Result<Value, Fault> {
        let user = self.arm_user_value(trait_name, declared)?;
        match self.unread_viewer_fault(&user) {
            Some(fault) => Err(Fault::Kernel(fault)),
            None => Ok(user),
        }
    }

    /// The failure of a read that needs the row of `user`; `None` when the row is held.
    fn unread_viewer_fault(&self, user: &Value) -> Option<KernelError> {
        let error = user.get(UNREAD_VIEWER).and_then(Value::as_str)?;
        let program = self.program();
        let entity = RuntimeKernel::identity_def(&program).map(|decl| decl.name.as_str()).unwrap_or_default();
        let fault = unread_viewer_row(self.session_binding().0.as_ref(), user.get("id").and_then(Value::as_str).unwrap_or_default(), entity, error);
        Some(KernelError::Internal(fault.to_string()))
    }

    /// Whether `guard` passes in `ctx`. A guard that does not evaluate does not pass; one that read past the id of an
    /// unread viewer fails its step.
    pub(super) fn guard_passes(&self, guard: &SExpression, ctx: &BindingContext) -> Result<bool, KernelError> {
        if ctx.guard_waits_for_viewer(guard) {
            return Ok(false);
        }
        match Evaluator::new().evaluate_guard(guard, ctx) {
            Ok(passes) => Ok(passes),
            Err(OrbitalError::Eval(unread @ EvalError::UnreadViewer)) => Err(self.unread_viewer_fault(&ctx.user).unwrap_or_else(|| KernelError::Internal(unread.to_string()))),
            Err(_) => Ok(false),
        }
    }

    /// [`Self::step_user_value`] for the step of a dispatched event: a subject with no row steps as its id alone,
    /// marked [`UNREAD_VIEWER`], so an arm that reads nothing more of `@user` (sign-out) runs.
    pub(super) fn arm_user_value(&self, trait_name: Option<&str>, declared: Option<StepOwner>) -> Result<Value, Fault> {
        let roster = self.kernel().keeps_roster();
        let unstamped = self.session_user_unstamped()?;
        let program = self.step_authority(trait_name, declared, self.program_step());
        Ok(self.stamped_user(unstamped, roster, program))
    }

    /// The stamped user built once: the signed-out viewer's values are shared, and a bound user's is kept by the run
    /// that reads it.
    fn stamped_user(&self, user: Value, roster: bool, program: bool) -> Value {
        if same_object(&user, &self.kernel().sessions.anonymous) {
            let shared = if program { &*PROGRAM_ANONYMOUS } else { &self.kernel().sessions.anonymous_stamped };
            return shared[usize::from(roster)].clone();
        }
        match self.run_identity() {
            Some(run) => run.stamped(user, roster, program),
            None => with_program(with_roster(user, roster), program),
        }
    }

    /// The identity `@user` is read from here, with the session key it is held under.
    fn session_binding(&self) -> (Option<SessionKey>, Option<IdentityBinding>) {
        let key = self.user_key();
        // A running dispatch steps as who it started as (EXEC-FIELD-3), whatever the session's table says now.
        let binding = match self.run_identity() {
            Some(run) => key.as_ref().and_then(|key| run.fixed(key, || self.kernel().records.identity(key))),
            None => key.as_ref().and_then(|key| self.kernel().records.identity(key)),
        };
        (key, binding)
    }

    fn session_user_unstamped(&self) -> Result<Value, Fault> {
        let (key, binding) = self.session_binding();
        match binding {
            // A held credential with no identity frame yet is not the anonymous viewer: no role is known (EXEC-IDENTITY-4).
            // The run's own binding, not the session's now: a run started before the frame stays unconfirmed (EXEC-FIELD-3).
            None if self.kernel().effect_executor.environment().is_client()
                && self.kernel().keeps_roster()
                && *self.kernel().settings.host_credential.read() == Some(super::page_circuit::HostCredential::Held) =>
            {
                Ok(object_of([("id", Value::string(orbital_core_base::viewer::ANONYMOUS))]))
            }
            None | Some(IdentityBinding::Anonymous) => Ok(self.kernel().sessions.anonymous.clone()),
            Some(IdentityBinding::Subject { user: Some(user), .. }) => Ok(user),
            Some(IdentityBinding::Unread(row)) if row.missing => Ok(unread_user(&row.subject, &row.error)),
            Some(IdentityBinding::Unread(row)) => {
                let fault = unread_viewer_row(key.as_ref(), &row.subject, &row.entity, &row.error);
                Err(Fault::Kernel(KernelError::Internal(fault.to_string())))
            }
            Some(IdentityBinding::Subject { subject, .. }) => {
                let program = self.program();
                let Some(decl) = RuntimeKernel::identity_def(&program) else {
                    return Ok(subject_user(&subject, None));
                };
                let since = self.read_since();
                let io = self.step_io();
                let found = io.find(&decl.name, &subject);
                if io.suspended() {
                    return Err(Fault::Suspended);
                }
                let found = found
                    .map_err(|error| Fault::Kernel(KernelError::Internal(unread_viewer_row(key.as_ref(), &subject, &decl.name, &error).to_string())))?;
                let row = match roster_row(decl, found) {
                    Ok(row) => row,
                    Err(error) => return Ok(unread_user(&subject, &error)),
                };
                let user = subject_user(&subject, row.as_deref());
                if let Some(key) = key {
                    // A step that suspends replays reading what it read the first time: the row is held once it commits.
                    if io.in_step() {
                        if row.is_some() {
                            self.scratch().identity_reads.write().push((key, Arc::clone(&subject), user.clone()));
                        }
                    } else {
                        if let Some(run) = self.run_identity() {
                            run.hold_row(&key, &subject, &user);
                        }
                        if row.is_some() {
                            self.hold_identity_read(&key, &subject, &user, since);
                        }
                    }
                }
                Ok(user)
            }
        }
    }

    /// Whether the viewer this run's next step reads is bound to a subject whose row nothing holds (after a kernel
    /// write of the identity entity), so the run reads it before that step (EXEC-FIELD-3).
    pub(super) fn viewer_row_due(&self) -> bool {
        let (Some(run), Some(key)) = (self.run_identity(), self.user_key()) else { return false };
        run.row_missing(&key)
            .unwrap_or_else(|| matches!(self.session_binding().1, Some(IdentityBinding::Subject { user: None, .. })))
    }

    /// The run-start read of [`Self::viewer_row_due`], asked through `io` as any step's read is. What it answers, a row,
    /// none or a failure, is the run's to its end; a row is also held for the session's later runs unless the identity
    /// entity was written since the run started.
    pub(super) fn read_viewer_row(&self, io: &crate::resumable::IoPort) -> Result<(), Fault> {
        let (Some(key), Some(IdentityBinding::Subject { subject, .. })) = self.session_binding() else {
            return Ok(());
        };
        let program = self.program();
        let since = self.read_since();
        let row = match RuntimeKernel::identity_def(&program) {
            None => None,
            Some(decl) => {
                let found = io.find(&decl.name, &subject);
                if io.suspended() {
                    return Err(Fault::Suspended);
                }
                let read = match found {
                    Ok(row) => roster_row(decl, row).map_err(|error| (error, true)),
                    Err(error) => Err((error, false)),
                };
                match read {
                    Ok(row) => row,
                    Err((error, missing)) => {
                        tracing::error!(session = ?key.wire(), error = %error, "kernel: the identity row could not be read; a step of this run that reads it fails");
                        if let Some(run) = self.run_identity() {
                            run.hold_unread(&key, &subject, &decl.name, error, missing);
                        }
                        return Ok(());
                    }
                }
            }
        };
        let user = subject_user(&subject, row.as_deref());
        if let Some(run) = self.run_identity() {
            run.hold_row(&key, &subject, &user);
        }
        if row.is_some() {
            self.hold_identity_read(&key, &subject, &user, since);
        }
        Ok(())
    }

    /// The `@user` of the session this thread is in, for a host that reads on its behalf (row visibility, row
    /// references); a read that cannot be answered in place is an error, never an empty viewer.
    pub fn session_viewer(&self) -> Result<Value, KernelError> {
        self.session_user().map_err(Fault::into_kernel)
    }

    /// The viewer rows are judged for: [`Self::session_viewer`], except that a run whose start read failed is judged as
    /// its subject alone, carrying why ([`UNREAD_VIEWER`]), so only a rule that needs the viewer's row fails.
    pub(super) fn judging_viewer(&self) -> Result<Value, KernelError> {
        self.arm_user_value(None, None).map_err(Fault::into_kernel).or_else(|error| match self.session_binding().1 {
            Some(IdentityBinding::Unread(row)) => Ok(unread_user(&row.subject, &row.error)),
            _ => Err(error),
        })
    }

    /// The viewer the step's drawings are for: who asked for the step, never with the program's authority.
    pub(super) fn receiving_viewer(&self) -> Result<Value, Fault> {
        match self.judging_viewer() {
            Ok(user) => Ok(with_program(user, false)),
            Err(_) if self.step_io().suspended() => Err(Fault::Suspended),
            Err(error) => Err(Fault::Kernel(error)),
        }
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

    /// The session a sign-in or sign-out binds: the one it names, else the session the step runs in (EXEC-IDENTITY-3).
    /// Naming another session than its own takes the calling orbital's `proc` mailbox `post` grant.
    fn bound_session(&self, named: Option<&Value>) -> Result<SessionKey, Refusal> {
        let Some(named) = named else {
            return self.session_key().ok_or_else(|| refused("invalid", "the session this step runs in has a reserved id"));
        };
        let Value::String(named) = named else {
            return Err(refused("invalid", "the session an identity effect names is a non-empty string"));
        };
        let session = SessionKey::viewer(named).map_err(|reserved| refused("invalid", format!("the session an identity effect names is a viewer id: {reserved}")))?;
        let Some(orbital) = self.effect_site().orbital else {
            return Err(refused("denied", "no orbital is stepping, so no grant covers naming a session"));
        };
        self.kernel()
            .may_name_session(&orbital, Some(named), self.thread_session().as_deref(), Act::Act)
            .map_err(|error| refused("denied", error.message))?;
        Ok(session)
    }

    /// End the step: its identity change takes hold when `committed`, and is dropped otherwise.
    pub(super) fn settle_identity(&self, committed: bool) {
        let reads = std::mem::take(&mut *self.scratch().identity_reads.write());
        if committed {
            let run = self.run_identity();
            for (key, subject, user) in &reads {
                if let Some(run) = &run {
                    run.hold_row(key, subject, user);
                }
                self.hold_identity_read(key, subject, user, self.read_since());
            }
        }
        let change = self.scratch().identity_change.write().take();
        if let (true, Some((session, binding))) = (committed, change) {
            let Ok(session) = SessionKey::from_record(&session) else {
                return;
            };
            let run = self.run_identity();
            let since = match (&binding, &run) {
                (IdentityBinding::Subject { subject, user: Some(_) }, Some(run)) => run.row_read_since(subject),
                _ => self.read_since(),
            };
            if let Some(run) = run {
                run.commit(&session, binding.clone());
            }
            match binding {
                IdentityBinding::Subject { subject, user: Some(user) } => self.kernel().records.keep_identity_row(&session, &subject, std::borrow::Cow::Owned(user), since, true),
                binding => {
                    self.kernel().records.set_identity(&session, binding);
                }
            }
        }
    }

    /// A persistent identity's row, kept by its session for the runs that start after this one, when the identity entity
    /// was not written since `since`. A run that started with none held keeps its own copy and never takes the session's,
    /// so a replayed read asks as recorded.
    fn hold_identity_read(&self, key: &SessionKey, subject: &Arc<str>, user: &Value, since: u32) {
        self.kernel().records.keep_identity_row(key, subject, std::borrow::Cow::Borrowed(user), since, false);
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
        let program = self.program();
        let decl = RuntimeKernel::identity_def(&program)
            .ok_or_else(|| refused("no-identity", "the program declares no [identity] entity"))?;
        let user = if decl.persistence == Some(Persistence::Runtime) {
            let row = self.kernel().runtime_identity_row(decl, &subject, verified);
            Some(subject_user(&subject, Some(&row)))
        } else {
            let io = self.step_io();
            // A sign-in asks the store, never an earlier step's copy of the row.
            io.forget_reads(&decl.name);
            // A row its store answers now is held against the writes counted before the ask (EXEC-IDENTITY-1).
            if let Some(run) = self.run_identity().filter(|_| !io.rereads(&decl.name, &subject)) {
                run.note_row_ask(&subject, self.kernel().records.identity_writes());
            }
            let found = io.find(&decl.name, &subject);
            if io.suspended() {
                return Err(Refusal::Suspended);
            }
            match found {
                Ok(Some(row)) => Some(subject_user(&subject, Some(&row))),
                Ok(None) => {
                    return Err(refused("no-identity", format!("{} has no row for subject {subject}", decl.name)));
                }
                Err(error) => return Err(refused("store", unread_viewer_row(Some(&session), &subject, &decl.name, &error).to_string())),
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
            .identity_with(&session, |binding| binding.subject().cloned())
            .flatten();
        self.stage_identity(&session, IdentityBinding::Anonymous);
        Ok((previous.map_or_else(|| orbital_core_base::viewer::ANONYMOUS.to_string(), |subject| subject.to_string()), session))
    }
}

fn object_of<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

impl RuntimeKernel {
    /// The operation of the step that made the keyed ask `key`, while its dispatch is parked.
    pub(crate) fn asked_op(&self, key: &str) -> Option<super::viewer_scope::OpId> {
        self.session_lives.ask_identities.read().get(key).and_then(|held| held.op())
    }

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

/// A bound subject's row: a persistent `[identity]` roster that has none is a failed read, never the subject alone.
fn roster_row(decl: &EntityDefinition, row: Option<Arc<Value>>) -> Result<Option<Arc<Value>>, String> {
    if row.is_none() && decl.persistence != Some(Persistence::Runtime) {
        return Err(format!("{} has no row for the bound subject", decl.name));
    }
    Ok(row)
}

/// `@user` for `subject`: its row's fields, `id` the subject; the subject alone for a `[runtime]` identity with no row
/// or a program with no `[identity]` entity.
fn subject_user(subject: &str, row: Option<&Value>) -> Value {
    let mut user = match row {
        Some(Value::Object(fields)) => (**fields).clone(),
        _ => ValueMap::default(),
    };
    user.insert("id".into(), Value::string(subject));
    Value::object(user)
}

/// `@user` for a subject whose row could not be read: the id, and why ([`UNREAD_VIEWER`]).
fn unread_user(subject: &str, error: &str) -> Value {
    object_of([("id", Value::string(subject)), (UNREAD_VIEWER, Value::string(error))])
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

/// `user` with `program: true` when `program`, else without a `program` field; unchanged when it already is.
fn with_program(user: Value, program: bool) -> Value {
    let held = match &user {
        Value::Object(fields) => fields.get("program").map(|value| matches!(value, Value::Bool(true))),
        _ => None,
    };
    match (program, held) {
        (true, Some(true)) | (false, None) => user,
        (true, _) => crate::entity_access::user_with_program(&user),
        (false, _) => match &user {
            Value::Object(fields) => {
                let mut map = (**fields).clone();
                map.shift_remove("program");
                Value::object(map)
            }
            _ => user,
        },
    }
}

/// The program with no viewer, `roster` false and true: one value for every such step.
static PROGRAM_ANONYMOUS: std::sync::LazyLock<[Value; 2]> = std::sync::LazyLock::new(|| anonymous_stamped().map(|user| with_program(user, true)));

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
            ..crate::support::config()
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
        let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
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
            let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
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

    // EXEC-FIELD-3: a run whose session holds no identity row reads it once, before its first step, and steps and is
    // judged as that row until it ends.
    mod run_start_row {
        use super::*;
        use crate::effects::response::{EventRequest, EventResponse};
        use crate::embed::{EmbeddedServer, ServerProgress};

        fn server() -> EmbeddedServer {
            let writes_seen = json!(["persist", "update", "Person", { "id": "@user.id", "seenRole": "@user.role" }]);
            let demote = json!(["persist", "update", "Person", { "id": "@user.id", "role": "member" }]);
            let next = json!(["emit", "NEXT", {}]);
            let program = json!({ "name": "who", "typeContractVersion": 1, "orbitals": [
                { "name": "Home",
                  "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [
                      { "name": "Page", "linkedEntity": "View", "emits": [{ "event": "NEXT", "scope": "external" }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }], "transitions": [
                            { "from": "idle", "to": "idle", "event": "DEMOTE", "effects": [writes_seen, demote, next] },
                            { "from": "idle", "to": "asked", "event": "KEYED", "effects": [["call-service", "svc", "work", {}, { "key": "k1", "emit": { "success": "DONE" } }]] },
                            { "from": "asked", "to": "idle", "event": "DONE", "effects": [demote, next] },
                            { "from": "idle", "to": "idle", "event": "PARK", "effects": [["call-service", "svc", "work", {}], next] },
                            { "from": "idle", "to": "idle", "event": "QUIET", "effects": [["call-service", "svc", "work", {}]] },
                            { "from": "idle", "to": "idle", "event": "LOOK", "effects": [writes_seen] },
                            { "from": "asked", "to": "asked", "event": "ONLY_ASKED" }] } },
                      { "name": "Echo", "linkedEntity": "View",
                        "listens": [{ "event": "NEXT", "triggers": "NEXT", "source": { "kind": "orbital", "orbital": "Home", "trait": "Page" } }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                            { "from": "idle", "to": "idle", "event": "NEXT", "effects": [writes_seen] }] } }],
                  "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }, { "ref": "Echo" }] }] },
                { "name": "People",
                  "entity": { "name": "Person", "persistence": "persistent", "identity": true, "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                      "fields": [{ "name": "id", "type": "string" }, { "name": "role", "type": "string" }, { "name": "seenRole", "type": "string" }] },
                  "traits": [], "pages": [] }] });
            let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
            server.start("Home", EventRequest { client_id: Some("ana".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("an empty mount sets the session up");
            server
        }

        fn admin() -> serde_json::Value {
            json!({ "id": "u1", "role": "admin" })
        }

        fn bind_cold(server: &EmbeddedServer) {
            let kernel = server.kernel();
            let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
            kernel.records.set_identity(&session, super::super::IdentityBinding::Subject { subject: Arc::from("u1"), user: None });
        }

        /// What the host saw of one run: its identity-row asks and the roles the steps wrote down.
        #[derive(Default)]
        struct Seen {
            reads: usize,
            roles: Vec<serde_json::Value>,
        }

        /// `event` driven to its end against `row` (`Null`: no row); `parked` runs on the row at each service call.
        fn run(server: &EmbeddedServer, event: &str, row: &mut serde_json::Value, parked: impl Fn(&mut serde_json::Value)) -> (EventResponse, Seen) {
            let request = EventRequest { event: event.to_string(), target_trait: Some("Page".to_string()), client_id: Some("ana".to_string()), ..Default::default() };
            let mut progress = server.start("Home", request).unwrap_or_else(|refused| panic!("{event} refused: {refused:?}"));
            let mut seen = Seen::default();
            loop {
                match progress {
                    ServerProgress::Done(response) => return (response, seen),
                    ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
                    ServerProgress::Await { flight, requests } => {
                        let replies = requests
                            .into_iter()
                            .map(|pending| {
                                let answer = match &pending.request {
                                    IoRequest::ReadRow { .. } => {
                                        seen.reads += 1;
                                        IoAnswer::Row(Ok(from_json_value(row).unwrap()))
                                    }
                                    IoRequest::WriteRow { data, .. } => {
                                        let data = orbital_core_base::json_value::value_to_json(data);
                                        if let Some(role) = data.get("seenRole") {
                                            seen.roles.push(role.clone());
                                        }
                                        for (field, value) in data.as_object().expect("a row write is an object") {
                                            row[field.as_str()] = value.clone();
                                        }
                                        IoAnswer::Row(Ok(from_json_value(row).unwrap()))
                                    }
                                    IoRequest::CallService { .. } => {
                                        parked(row);
                                        IoAnswer::Service(Ok(Value::Null))
                                    }
                                    other => panic!("an unexpected ask: {other:?}"),
                                };
                                IoReply { id: pending.id, answer }
                            })
                            .collect();
                        progress = server.resume(flight, replies).unwrap_or_else(|refused| panic!("{event} refused: {refused:?}"));
                    }
                }
            }
        }

        fn judged_role(server: &EmbeddedServer, response: &EventResponse) -> Option<Value> {
            server.kernel().direct_viewer(&response.ran_as, Some("ana"), server.kernel()).expect("the judge's viewer").get("role").cloned()
        }

        #[test]
        fn a_run_that_demotes_itself_is_stepped_and_judged_as_the_row_it_started_with() {
            let server = server();
            bind_cold(&server);
            let mut row = admin();
            let (response, seen) = run(&server, "DEMOTE", &mut row, |_| {});
            assert_eq!(seen.roles, [json!("admin"), json!("admin")], "both steps run as the start row");
            assert_eq!(judged_role(&server, &response), Some(Value::string("admin")), "the judge reads the same row");
            assert_eq!(row["role"], json!("member"), "control: the demotion was written");
            let (_, next) = run(&server, "LOOK", &mut row, |_| {});
            assert_eq!(next.roles, [json!("member")], "control: the next run reads the written row");
        }

        #[test]
        fn a_demotion_by_a_keyed_completion_of_the_run_does_not_change_its_user() {
            let server = server();
            bind_cold(&server);
            let mut row = admin();
            let (_, seen) = run(&server, "KEYED", &mut row, |_| {});
            assert_eq!(row["role"], json!("member"), "control: the completion wrote the demotion");
            assert_eq!(seen.roles, [json!("admin")]);
        }

        #[test]
        fn control_a_plain_park_keeps_the_start_row() {
            let server = server();
            bind_cold(&server);
            let mut row = admin();
            let (_, seen) = run(&server, "PARK", &mut row, |row| row["role"] = json!("member"));
            assert_eq!(seen.roles, [json!("admin")]);
        }

        #[test]
        fn a_cold_run_that_steps_nothing_answers_on_a_host_that_answers_later() {
            let server = server();
            bind_cold(&server);
            let mut row = serde_json::Value::Null;
            let (_, seen) = run(&server, "ONLY_ASKED", &mut row, |_| {});
            assert_eq!(seen.reads, 1, "the absent row is read once, at run start");
        }

        #[test]
        fn control_a_warm_session_asks_for_no_identity_row() {
            let server = server();
            sign_in_as(server.kernel(), "ana", "u1");
            let (_, seen) = run(&server, "QUIET", &mut admin(), |_| {});
            assert_eq!(seen.reads, 0);
        }

        #[test]
        fn control_an_anonymous_session_asks_for_no_identity_row() {
            let server = server();
            let (_, seen) = run(&server, "QUIET", &mut admin(), |_| {});
            assert_eq!(seen.reads, 0);
        }

        /// `progress` driven to its end against `row`; the identity-row asks it made.
        fn finish_run(server: &EmbeddedServer, mut progress: ServerProgress, row: &mut serde_json::Value) -> (EventResponse, usize) {
            let mut reads = 0;
            loop {
                match progress {
                    ServerProgress::Done(response) => return (response, reads),
                    ServerProgress::Queued { ticket } => panic!("the run was queued (ticket {ticket})"),
                    ServerProgress::Await { flight, requests } => {
                        let replies = requests
                            .into_iter()
                            .map(|pending| {
                                let answer = match &pending.request {
                                    IoRequest::ReadRow { .. } => {
                                        reads += 1;
                                        IoAnswer::Row(Ok(from_json_value(row).unwrap()))
                                    }
                                    IoRequest::WriteRow { data, .. } => {
                                        let data = orbital_core_base::json_value::value_to_json(data);
                                        for (field, value) in data.as_object().expect("a row write is an object") {
                                            row[field.as_str()] = value.clone();
                                        }
                                        IoAnswer::Row(Ok(from_json_value(row).unwrap()))
                                    }
                                    IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                                    other => panic!("an unexpected ask: {other:?}"),
                                };
                                IoReply { id: pending.id, answer }
                            })
                            .collect();
                        progress = server.resume(flight, replies).unwrap_or_else(|refused| panic!("refused: {refused:?}"));
                    }
                }
            }
        }

        fn request(client: &str, event: &str) -> EventRequest {
            EventRequest { event: event.to_string(), target_trait: Some("Page".to_string()), client_id: Some(client.to_string()), ..Default::default() }
        }

        // EXEC-FIELD-3 / EXEC-IDENTITY-1: a row read before another run's identity write is that run's alone.
        #[test]
        fn a_row_read_in_flight_across_a_demotion_is_not_kept_by_the_session() {
            let server = server();
            bind_cold(&server);
            server.start("Home", EventRequest { client_id: Some("ben".to_string()), mount: Some(Vec::new()), ..Default::default() }).expect("ben's session is set up");
            server.kernel().host_turn(Some("ben")).bind_test_identity(from_json_value(&admin()).unwrap());
            let mut row = admin();

            let ServerProgress::Await { flight, requests } = server.start("Home", request("ana", "QUIET")).unwrap() else { panic!("QUIET asks for its viewer's row") };
            assert!(matches!(requests.as_slice(), [PendingRequest { request: IoRequest::ReadRow { .. }, .. }]), "{requests:?}");
            // The store answers ana's read now; the answer lands after ben's run has demoted the row.
            let before = row.clone();
            let demoted = server.start("Home", request("ben", "DEMOTE")).unwrap();
            finish_run(&server, demoted, &mut row);
            assert_eq!(row["role"], json!("member"), "control: the demotion was written");

            let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Row(Ok(from_json_value(&before).unwrap())) }).collect();
            let landed = server.resume(flight, replies).unwrap_or_else(|refused| panic!("refused: {refused:?}"));
            let (response, _) = finish_run(&server, landed, &mut row);
            assert_eq!(judged_role(&server, &response), Some(Value::string("admin")), "the run in flight keeps its start row");

            let (_, next) = run(&server, "LOOK", &mut row, |_| {});
            assert_eq!(next.reads, 1, "the next run reads the row again");
            assert_eq!(next.roles, [json!("member")], "and runs demoted");
        }

        #[test]
        fn control_a_row_read_with_no_write_in_between_is_kept_by_the_session() {
            let server = server();
            bind_cold(&server);
            let mut row = admin();
            let (_, first) = run(&server, "QUIET", &mut row, |_| {});
            assert_eq!(first.reads, 1);
            // Changed outside the kernel, so only the held row still says admin (EXEC-IDENTITY-1).
            row["role"] = json!("member");
            let (_, next) = run(&server, "QUIET", &mut row, |_| {});
            assert_eq!(next.reads, 0, "the held row answers");
            // LOOK's own persist reads the row it writes, so its asks are not counted here.
            let (_, looked) = run(&server, "LOOK", &mut row, |_| {});
            assert_eq!(looked.roles, [json!("admin")]);
        }
    }

    struct DownStore;

    impl EntitySource for DownStore {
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
        fn clear(&self) -> Result<(), String> { Ok(()) }
        fn count(&self) -> Result<usize, String> {
            Err("store down".to_string())
        }
        fn list(&self, _: &str) -> Result<Vec<Arc<Value>>, String> {
            Err("store down".to_string())
        }
    }

    /// `asking_page` with a persistent identity over `store`, `ana` bound to `u1` with no row held.
    fn cold_ana(store: Arc<dyn EntitySource>) -> Arc<RuntimeKernel> {
        let mut program = asking_program();
        program["orbitals"].as_array_mut().unwrap().push(json!({
            "name": "People",
            "entity": { "name": "Person", "persistence": "persistent", "identity": true, "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "role", "type": "string" }] },
            "traits": [], "pages": [] }));
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel.register_schema(from_json_value(&program).unwrap()).unwrap();
        let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
        kernel.records.set_identity(&session, super::IdentityBinding::Subject { subject: Arc::from("u1"), user: None });
        kernel
    }

    /// The run-start read of a run of `ana`'s, then that run's read of its viewer.
    fn start_read(kernel: &RuntimeKernel) -> (bool, bool, Result<Value, String>) {
        let turn = kernel.host_turn(Some("ana"));
        let viewer: Arc<str> = Arc::from("ana");
        let _run = turn.enter_run_identity(turn.starting_identity(Some(&viewer)));
        let read = turn.read_viewer_row(&kernel.io).is_ok();
        let due = turn.viewer_row_due();
        (read, due, turn.session_viewer().map_err(|error| error.to_string()))
    }

    #[test]
    fn a_failed_lazy_read_of_the_viewer_hides_the_stores_text() {
        let kernel = cold_ana(Arc::new(DownStore));
        let error = kernel.host_turn(Some("ana")).session_viewer().map_err(|error| error.to_string()).expect_err("an unreadable row is never read as empty");
        assert!(error.contains("the row read failed") && !error.contains("store down"), "{error}");
    }

    #[test]
    fn control_a_readable_lazy_read_of_the_viewer_is_its_row() {
        let store = Arc::new(InMemoryEntityCache::new());
        store.create("Person", &from_json_value(&json!({ "id": "u1", "role": "admin" })).unwrap()).unwrap();
        let kernel = cold_ana(store);
        let user = kernel.host_turn(Some("ana")).session_viewer().map_err(|error| error.to_string()).expect("the store answers");
        assert_eq!(user.get("role"), Some(&Value::string("admin")));
    }

    #[test]
    fn a_failed_run_start_read_is_held_for_the_run_and_fails_the_read_of_the_viewer() {
        let (read, due, viewer) = start_read(&cold_ana(Arc::new(DownStore)));
        assert!(read, "the run goes on");
        assert!(!due, "the run does not ask again");
        let error = viewer.expect_err("an unreadable row is never read as empty or anonymous");
        assert!(error.contains("the row read failed") && !error.contains("store down"), "{error}");
    }

    /// A store whose next row read fails once after it is armed.
    #[derive(Default)]
    struct FailsOnce {
        armed: std::sync::atomic::AtomicBool,
        inner: InMemoryEntityCache,
    }

    impl FailsOnce {
        fn trip(&self) -> Result<(), String> {
            if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err("store down".to_string());
            }
            Ok(())
        }
    }

    impl EntitySource for FailsOnce {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.trip()?;
            self.inner.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
            self.trip()?;
            self.inner.find(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.inner.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.inner.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.inner.delete(entity_type, id)
        }
        fn clear(&self) -> Result<(), String> {
            self.inner.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.inner.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.inner.list(entity_type)
        }
    }

    // EXEC-FIELD-3: a failed run-start read is the run's to its end and never the session's.
    #[test]
    fn a_run_whose_start_read_failed_keeps_failing_though_the_store_recovered_and_a_later_run_reads() {
        let store = Arc::new(FailsOnce::default());
        store.create("Person", &from_json_value(&json!({ "id": "u1", "role": "admin" })).unwrap()).unwrap();
        let kernel = cold_ana(store.clone());
        let turn = kernel.host_turn(Some("ana"));
        {
            let viewer: Arc<str> = Arc::from("ana");
            let _run = turn.enter_run_identity(turn.starting_identity(Some(&viewer)));
            store.armed.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(turn.read_viewer_row(&kernel.io).is_ok(), "the run goes on");
            let untaken = turn.dispatch("Page", None, "LOOK", Value::Null).expect("an event no arm takes from `idle` reads no viewer");
            assert!(untaken.iter().all(|(_, result)| !result.executed), "{untaken:?}");
            let error = turn.dispatch("Page", None, "GO", Value::Null).expect_err("the step binds @user").to_string();
            assert!(error.contains("the row read failed") && !error.contains("store down"), "{error}");
        }
        let later = turn.session_viewer().map_err(|error| error.to_string()).expect("a later read of the recovered store");
        assert_eq!(later.get("role"), Some(&Value::string("admin")));
    }

    #[test]
    fn c35_a_subject_with_no_row_fails_the_read_of_user() {
        let kernel = cold_ana(Arc::new(InMemoryEntityCache::new()));
        let error = kernel.host_turn(Some("ana")).session_viewer().map_err(|error| error.to_string()).expect_err("no stand-in for a missing row");
        assert!(error.contains("the row read failed"), "{error}");
        let (read, due, viewer) = start_read(&cold_ana(Arc::new(InMemoryEntityCache::new())));
        assert!(read && !due, "the run goes on and does not ask again");
        viewer.expect_err("the run-start read holds the failure");
    }

    /// `ana` bound to `u1` over `store`: `OUT` signs out, `LOOK_UNLESS` is guarded by a negated read of the role,
    /// `MAKE` creates a `Note` whose `@create` is that same negation, and `WHO` reads the id. `PING` is heard per
    /// `@user.id`, `ASK` under a `when` reading the role. The tick `beat` reads no `@user`; `judge` is guarded by the role.
    fn doors(store: Arc<dyn EntitySource>) -> Arc<RuntimeKernel> {
        let open = |name: &str, fields: serde_json::Value| json!({ "name": name, "persistence": "persistent", "read_policy": true,
            "create_policy": true, "update_policy": true, "delete_policy": true, "fields": fields });
        let mut person = open("Person", json!([{ "name": "id", "type": "string" }, { "name": "role", "type": "string" }]));
        person["identity"] = json!(true);
        let mut note = open("Note", json!([{ "name": "id", "type": "string" }]));
        note["create_policy"] = json!(["!=", "@user.role", "x"]);
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel
            .register_schema(from_json_value(&json!({ "name": "doors", "typeContractVersion": 1, "orbitals": [
                { "name": "Home",
                  "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
                  "traits": [{ "name": "Door", "linkedEntity": "View",
                      "emits": [{ "event": "PING", "scope": "external" }, { "event": "ASK", "scope": "external" }],
                      "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.seen", "beat"]] },
                          { "name": "judge", "interval": 1000, "guard": ["!=", "@user.role", "x"], "effects": [["set", "@entity.seen", "judged"]] }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "WHO", "effects": [["set", "@entity.seen", "@user.id"]] },
                      { "from": "idle", "to": "idle", "event": "SEND", "effects": [["emit", "PING", {}]] },
                      { "from": "idle", "to": "idle", "event": "CHECK", "effects": [["emit", "ASK", {}]] },
                      { "from": "idle", "to": "idle", "event": "OUT", "effects": [["identity/sign-out", { "emit": { "success": "OUT_OK", "failure": "OUT_FAIL" } }]] },
                      { "from": "idle", "to": "idle", "event": "LOOK_UNLESS", "guard": ["!=", "@user.role", "x"], "effects": [["set", "@entity.seen", "@user.id"]] },
                      { "from": "idle", "to": "idle", "event": "MAKE", "effects": [["persist", "create", "Note", { "id": "n1" }]] }] } },
                  { "name": "Keyed", "linkedEntity": "View",
                      "listens": [{ "event": "PING", "triggers": "HEARD", "key": "@user.id", "source": { "kind": "trait", "trait": "Door" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "HEARD", "effects": [["set", "@entity.seen", "heard"]] }] } },
                  { "name": "Guarded", "linkedEntity": "View",
                      "listens": [{ "event": "ASK", "triggers": "ASKED", "guard": ["!=", "@user.role", "x"], "source": { "kind": "trait", "trait": "Door" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "ASKED", "effects": [["set", "@entity.seen", "asked"]] }] } }],
                  "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Door" }, { "ref": "Keyed" }, { "ref": "Guarded" }] }] },
                { "name": "People", "entity": person, "traits": [], "pages": [] },
                { "name": "Notes", "entity": note, "traits": [], "pages": [] }] }))
            .unwrap())
            .unwrap();
        let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
        kernel.records.set_identity(&session, super::IdentityBinding::Subject { subject: Arc::from("u1"), user: None });
        kernel
    }

    fn through_the_door(kernel: &RuntimeKernel, event: &str) -> Option<String> {
        let turn = kernel.host_turn(Some("ana"));
        turn.dispatch("Door", None, event, Value::Null).ok().and_then(|outcomes| field(&outcomes, "Door", "seen"))
    }

    fn with_ana() -> Arc<InMemoryEntityCache> {
        let store = Arc::new(InMemoryEntityCache::new());
        store.create("Person", &from_json_value(&json!({ "id": "u1", "role": "admin" })).unwrap()).unwrap();
        store
    }

    #[test]
    fn c35_a_subject_whose_row_is_deleted_signs_out() {
        let store = with_ana();
        let kernel = doors(store.clone());
        store.delete("Person", "u1").unwrap();
        let turn = kernel.host_turn(Some("ana"));
        turn.dispatch("Door", None, "OUT", Value::Null).expect("sign-out reads no row");
        let user = kernel.host_turn(Some("ana")).session_viewer().map_err(|error| error.to_string()).expect("signed out");
        assert_eq!(user.get("id"), Some(&Value::string(orbital_core_base::viewer::ANONYMOUS)));
    }

    #[test]
    fn c35_negated_rules_refuse_a_subject_with_no_row() {
        let store = Arc::new(InMemoryEntityCache::new());
        let kernel = doors(store.clone());
        assert_eq!(through_the_door(&kernel, "LOOK_UNLESS"), None, "a negated guard does not pass on the fault");
        through_the_door(&kernel, "MAKE");
        assert!(store.list("Note").unwrap().is_empty(), "a negated @create does not pass on the fault");
    }

    #[test]
    fn control_c35_negated_rules_pass_with_the_row() {
        let store = with_ana();
        let kernel = doors(store.clone());
        assert_eq!(through_the_door(&kernel, "LOOK_UNLESS"), Some("u1".to_string()));
        through_the_door(&kernel, "MAKE");
        assert_eq!(store.list("Note").unwrap().len(), 1);
    }

    /// [`doors`] with `ana`'s row deleted after she was bound.
    fn doors_with_the_row_deleted() -> Arc<RuntimeKernel> {
        let store = with_ana();
        let kernel = doors(store.clone());
        store.delete("Person", "u1").unwrap();
        kernel
    }

    /// What `listener` set on `seen` when `ana` dispatched `event` at the door.
    fn heard(kernel: &RuntimeKernel, event: &str, listener: &str) -> Result<Option<String>, String> {
        let turn = kernel.host_turn(Some("ana"));
        turn.dispatch("Door", None, event, Value::Null).map(|outcomes| field(&outcomes, listener, "seen")).map_err(|error| error.to_string())
    }

    fn ticked(kernel: &RuntimeKernel, tick: &str) -> Result<Option<String>, String> {
        let turn = kernel.host_turn(Some("ana"));
        let ran = turn.process_tick("Door", None, tick).map_err(|error| error.to_string())?;
        Ok(ran.entity_data.to_value().get("seen").and_then(Value::as_str).map(str::to_string))
    }

    #[test]
    fn c35_a_deleted_row_viewer_reads_its_id() {
        assert_eq!(through_the_door(&doors_with_the_row_deleted(), "WHO"), Some("u1".to_string()));
    }

    #[test]
    fn control_c35_a_viewer_with_a_row_reads_its_id() {
        assert_eq!(through_the_door(&doors(with_ana()), "WHO"), Some("u1".to_string()));
    }

    #[test]
    fn c35_a_per_key_of_the_id_delivers_for_a_deleted_row() {
        assert_eq!(heard(&doors_with_the_row_deleted(), "SEND", "Keyed"), Ok(Some("heard".to_string())));
    }

    #[test]
    fn control_c35_a_per_key_of_the_id_delivers_with_the_row() {
        assert_eq!(heard(&doors(with_ana()), "SEND", "Keyed"), Ok(Some("heard".to_string())));
    }

    #[test]
    fn c35_a_listen_guard_reading_the_role_fails_loudly() {
        let error = heard(&doors_with_the_row_deleted(), "CHECK", "Guarded").expect_err("never a guard that did not pass");
        assert!(error.contains("the row read failed"), "{error}");
    }

    #[test]
    fn control_c35_a_listen_guard_reading_the_role_delivers_with_the_row() {
        assert_eq!(heard(&doors(with_ana()), "CHECK", "Guarded"), Ok(Some("asked".to_string())));
    }

    #[test]
    fn c35_a_tick_that_reads_no_user_runs_for_a_deleted_row() {
        assert_eq!(ticked(&doors_with_the_row_deleted(), "beat"), Ok(Some("beat".to_string())));
    }

    #[test]
    fn control_c35_a_tick_that_reads_no_user_runs_with_the_row() {
        assert_eq!(ticked(&doors(with_ana()), "beat"), Ok(Some("beat".to_string())));
    }

    #[test]
    fn c35_a_tick_guard_reading_the_role_fails_loudly() {
        let error = ticked(&doors_with_the_row_deleted(), "judge").expect_err("never a tick that was not due");
        assert!(error.contains("the row read failed"), "{error}");
    }

    #[test]
    fn control_c35_a_tick_guard_reading_the_role_runs_with_the_row() {
        assert_eq!(ticked(&doors(with_ana()), "judge"), Ok(Some("judged".to_string())));
    }

    #[test]
    fn control_c35_a_runtime_identity_row_is_built_from_claims() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel
            .register_schema(from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "People",
                "entity": { "name": "Person", "identity": true, "persistence": "runtime",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "role", "type": "string" }] },
                "traits": [] }] }))
            .unwrap())
            .unwrap();
        let claim = super::object_of([("name", Value::string("role")), ("value", Value::string("admin"))]);
        let verified = crate::kernel::mem_table::sealed(
            orbital_core_base::sealed::VERIFIED,
            [("subject", Value::string("u1")), ("claims", Value::array(vec![claim]))],
        );
        let effect = super::Effect::Custom { name: super::SIGN_IN.to_string(), args: vec![verified], key: None, emit: None };
        let turn = kernel.host_turn(Some("s1"));
        turn.exec_identity(&effect, &super::BindingContext::new(), &mut Vec::new());
        turn.settle_identity(true);
        let user = kernel.host_turn(Some("s1")).session_viewer().expect("a runtime identity needs no stored row");
        assert_eq!((user.get("id"), user.get("role")), (Some(&Value::string("u1")), Some(&Value::string("admin"))));
    }

    // EXEC-IDENTITY-1: a row noted before an identity write is kept neither as a held read nor by a sign-in.
    #[test]
    fn a_row_noted_before_an_identity_write_is_not_kept() {
        let kernel = cold_ana(Arc::new(InMemoryEntityCache::new()));
        let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
        let subject: Arc<str> = Arc::from("u1");
        let row = Value::string("row");
        let cold = super::IdentityBinding::Subject { subject: Arc::clone(&subject), user: None };
        for signs_in in [false, true] {
            kernel.records.set_identity(&session, cold.clone());
            let since = kernel.records.identity_writes();
            kernel.records.note_identity_write();
            kernel.records.keep_identity_row(&session, &subject, std::borrow::Cow::Borrowed(&row), since, signs_in);
            assert_eq!(kernel.records.identity(&session), Some(cold.clone()), "signs_in: {signs_in}");
        }
    }

    #[test]
    fn control_a_row_noted_with_no_identity_write_since_is_kept() {
        let kernel = cold_ana(Arc::new(InMemoryEntityCache::new()));
        let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
        let subject: Arc<str> = Arc::from("u1");
        let row = Value::string("row");
        for signs_in in [false, true] {
            kernel.records.set_identity(&session, super::IdentityBinding::Subject { subject: Arc::clone(&subject), user: None });
            let since = kernel.records.identity_writes();
            kernel.records.keep_identity_row(&session, &subject, std::borrow::Cow::Borrowed(&row), since, signs_in);
            let kept = super::IdentityBinding::Subject { subject: Arc::clone(&subject), user: Some(row.clone()) };
            assert_eq!(kernel.records.identity(&session), Some(kept), "signs_in: {signs_in}");
        }
    }

    // EXEC-IDENTITY-1: a lazy or run-start read fills only the session's own cold binding; the control that a cold
    // binding is filled is `control_a_row_noted_with_no_identity_write_since_is_kept`.
    #[test]
    fn a_read_that_signs_no_one_in_never_binds_rebinds_or_replaces_a_held_row() {
        let kernel = cold_ana(Arc::new(InMemoryEntityCache::new()));
        let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
        let read: Arc<str> = Arc::from("u1");
        let row = Value::string("read");
        let held = super::IdentityBinding::Subject { subject: Arc::clone(&read), user: Some(Value::string("held")) };
        let other = super::IdentityBinding::Subject { subject: Arc::from("u2"), user: None };
        for bound in [Some(held), Some(other), Some(super::IdentityBinding::Anonymous), None] {
            kernel.records.restore_identity(&session, bound.clone());
            let since = kernel.records.identity_writes();
            kernel.records.keep_identity_row(&session, &read, std::borrow::Cow::Borrowed(&row), since, false);
            assert_eq!(kernel.records.identity(&session), bound);
        }
    }

    #[test]
    fn control_a_readable_run_start_read_is_the_runs_viewer() {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        store.create("Person", &from_json_value(&json!({ "id": "u1", "role": "admin" })).unwrap()).unwrap();
        let (read, due, viewer) = start_read(&cold_ana(store));
        assert!(read && !due);
        assert_eq!(viewer.expect("a readable row").get("role"), Some(&Value::string("admin")));
    }

    /// `ana` bound to `u1`, holding `user`; `Person` is served by the `.lolo` store driver `Rows`, which keeps one `Call`
    /// for each row read it answers.
    fn driven_ana(user: Option<Value>) -> (Arc<RuntimeKernel>, Arc<dyn EntitySource>) {
        let open = |name: &str, persistence: &str, fields: serde_json::Value| {
            json!({ "name": name, "persistence": persistence, "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": fields })
        };
        let ids = json!([{ "name": "id", "type": "string" }]);
        let mut person = open("Person", "persistent", json!([{ "name": "id", "type": "string" }, { "name": "role", "type": "string" }]));
        person["identity"] = json!(true);
        person["store"] = json!("Rows");
        let program = json!({ "name": "driven", "typeContractVersion": 1, "orbitals": [
            { "name": "Home",
              "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] },
              "traits": [{ "name": "Page", "linkedEntity": "View",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["set", "@entity.seen", "@user.role"]] }] } }],
              "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }] }] },
            { "name": "People", "entity": person, "traits": [], "pages": [] },
            { "name": "Calls", "entity": open("Call", "persistent", ids.clone()), "traits": [], "pages": [] },
            { "name": "Rows",
              "entity": { "name": "Mirror", "persistence": "runtime", "fields": ids },
              "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                      "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                      "transitions": [{ "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [
                          ["persist", "create", "Call", {}],
                          ["emit", "ROW_FOUND", { "key": "@payload.key", "row": { "id": "u1", "role": "admin" } }]] }] } }],
              "pages": [] }] });
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
        kernel.register_schema(from_json_value(&program).unwrap()).unwrap();
        let session = kernel.host_turn(Some("ana")).session_key().expect("not reserved");
        kernel.records.set_identity(&session, super::IdentityBinding::Subject { subject: Arc::from("u1"), user });
        (kernel, store)
    }

    fn within_five_seconds<R: Send + 'static>(body: impl FnOnce() -> R + Send + 'static) -> R {
        let (done, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(body()));
        answer.recv_timeout(std::time::Duration::from_secs(5)).expect("the run ends")
    }

    /// `LOOK` stepped by the program session for `ana`: the role it read and the row reads the driver answered.
    fn program_step_for_ana(user: Option<Value>) -> (Option<String>, usize) {
        within_five_seconds(move || {
            let (kernel, store) = driven_ana(user);
            let turn = kernel.host_turn(None);
            let _asker = turn.enter_asker(Some(Arc::from("ana")));
            let outcomes = turn.dispatch("Page", None, "LOOK", Value::Null).expect("the step completes");
            (field(&outcomes, "Page", "seen"), store.list("Call").expect("the calls").len())
        })
    }

    // EXEC-STORE-4 + EXEC-FIELD-1: the driver's run is the program's own step, so nothing it reads asks it again.
    #[test]
    fn a_viewer_row_read_through_a_lolo_store_driver_is_asked_once_and_the_run_ends() {
        assert_eq!(program_step_for_ana(None), (Some("admin".to_string()), 1));
    }

    #[test]
    fn control_a_run_with_a_kept_row_asks_the_driver_nothing() {
        let row = from_json_value(&json!({ "id": "u1", "role": "admin" })).unwrap();
        assert_eq!(program_step_for_ana(Some(row)), (Some("admin".to_string()), 0));
    }

    #[test]
    fn a_store_drivers_own_run_has_no_viewer_row_due() {
        let kernel = cold_ana(Arc::new(InMemoryEntityCache::new()));
        let turn = kernel.host_turn(Some("ana"));
        let viewer: Arc<str> = Arc::from("ana");
        let _run = turn.enter_run_identity(turn.starting_identity(Some(&viewer)));
        let _program = turn.enter_program_session();
        let _asker = turn.enter_asker(Some(viewer));
        let _seam = turn.enter_store_seam();
        assert!(turn.viewer_row_due(), "control: a program step for a viewer reads that viewer");
        let driver = turn.starting_context().of_store_driver();
        let _driver = turn.enter_context(&driver);
        assert!(!turn.viewer_row_due());
        let user = turn.session_viewer().map_err(|error| error.to_string()).expect("no viewer to read");
        assert_eq!(user.get("id"), Some(&Value::string("anonymous")));
    }

    // EXEC-IDENTITY-1: the write count is noted per run, so the first run after a write reads once and its row is kept.
    #[test]
    fn after_a_runs_own_sign_in_the_next_runs_read_is_kept_by_the_session() {
        let reads = within_five_seconds(|| {
            let (kernel, store) = driven_ana(None);
            kernel.records.note_identity_write();
            for _ in 0..2 {
                kernel.host_turn(Some("ana")).dispatch("Page", None, "LOOK", Value::Null).expect("the step completes");
            }
            store.list("Call").expect("the calls").len()
        });
        assert_eq!(reads, 1);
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
                ..crate::support::config()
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
    use orbital_core_base::schema::SExpression;
    use orbital_core_eval::evaluator::BindingContext;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::kernel::{RuntimeKernel, Turn};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn a_client_holding_a_credential_reads_no_role_until_the_identity_frame() {
        use crate::kernel::page_circuit::HostCredential;
        let role = |credential| {
            let kernel = RuntimeKernel::new(RuntimeEnvironment::Client, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
            kernel
                .register_schema(from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                    "name": "People",
                    "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [], "pages": [] }] }))
                .unwrap())
                .unwrap();
            kernel.set_host_credential(credential);
            let turn = kernel.host_turn(Some("tab-a"));
            let user = turn.session_user().unwrap_or_else(|_| panic!("an unbound viewer reads"));
            let mut ctx = BindingContext::new();
            ctx.set_user(user.clone());
            let negated: SExpression = from_json_value(&json!(["!=", "@user.role", "anonymous"])).unwrap();
            let passes = matches!(turn.guard_passes(&negated, &ctx), Ok(true));
            assert!(!passes, "a negated role check never passes without a confirmed role");
            user.get("role").cloned()
        };
        assert_eq!(role(HostCredential::Held), None);
        assert_eq!(role(HostCredential::Absent), Some(Value::string("anonymous")), "control: a signed-out viewer is anonymous");
    }

    fn kernel() -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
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
        (run.unbound(Some(session)), turn.session_viewer().expect("a user"))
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

    /// `OUT` signs out the session its payload names; `OUT_HERE` names none. A refusal's kind lands in `kind`.
    fn signer(grants: serde_json::Value) -> Arc<RuntimeKernel> {
        let routes = || json!({ "emit": { "success": "OUT_OK", "failure": "OUT_FAIL" } });
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel
            .register_schema(from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "People",
                "osGrants": grants,
                "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string" }] },
                "traits": [{ "name": "Signer", "linkedEntity": "Person", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "OUT", "effects": [["identity/sign-out", "@payload.session", routes()]] },
                        { "from": "idle", "to": "idle", "event": "OUT_HERE", "effects": [["identity/sign-out", routes()]] },
                        { "from": "idle", "to": "idle", "event": "OUT_FAIL", "effects": [["set", "@entity.kind", "@payload.kind"]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Signer" }] }] }] }))
            .unwrap())
            .unwrap();
        for session in ["tab-1", "tab-2"] {
            kernel.host_turn(Some(session)).bind_test_identity(from_json_value(&json!({ "id": session })).unwrap());
        }
        kernel
    }

    fn post_grant() -> serde_json::Value {
        json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] })
    }

    /// The refusal kind `event` left in `from`'s row, null when nothing was refused.
    fn signed_out(kernel: &RuntimeKernel, from: Option<&str>, event: &str, named: &str) -> serde_json::Value {
        let turn = kernel.host_turn(from);
        turn.dispatch("Signer", None, event, from_json_value(&json!({ "session": named })).unwrap()).unwrap();
        serde_json::to_value(&turn.snapshot_trait("Signer", None).entity).unwrap()["kind"].clone()
    }

    #[test]
    fn q4_a_sign_out_naming_another_session_without_the_grant_is_refused() {
        let kernel = signer(json!({}));
        assert_eq!(signed_out(&kernel, None, "OUT", "tab-2"), json!("denied"));
        assert!(!stepping(&kernel, "tab-2").0, "tab-2 stays signed in");
    }

    #[test]
    fn q4_a_granted_session_step_signs_out_the_session_it_names() {
        let kernel = signer(post_grant());
        assert_eq!(signed_out(&kernel, Some("tab-1"), "OUT", "tab-2"), serde_json::Value::Null);
        assert!(stepping(&kernel, "tab-2").0, "tab-2 is signed out");
        assert!(!stepping(&kernel, "tab-1").0, "the asking session keeps its identity");
    }

    #[test]
    fn q4_a_session_naming_itself_needs_no_grant() {
        let kernel = signer(json!({}));
        assert_eq!(signed_out(&kernel, Some("tab-1"), "OUT", "tab-1"), serde_json::Value::Null);
        assert!(stepping(&kernel, "tab-1").0);
    }

    #[test]
    fn control_q4_the_granted_orbital_names_the_session() {
        let kernel = signer(post_grant());
        assert_eq!(signed_out(&kernel, None, "OUT", "tab-2"), serde_json::Value::Null);
        assert!(stepping(&kernel, "tab-2").0);
    }

    #[test]
    fn control_q3_another_openers_session_keeps_its_own_viewer() {
        let kernel = signer(json!({}));
        assert_eq!(signed_out(&kernel, Some("tab-1"), "OUT_HERE", ""), serde_json::Value::Null);
        assert!(stepping(&kernel, "tab-1").0, "the step's own session is the one changed");
        assert!(!stepping(&kernel, "tab-2").0);
    }

    /// `Probe`, listed on a page of `protocol`, writes what its `LOOK` guard reads of `@user.program`.
    fn program_probe(protocol: Option<&str>) -> Arc<RuntimeKernel> {
        owned_probe(protocol, None)
    }

    fn owned_probe(protocol: Option<&str>, step_owner: Option<&str>) -> Arc<RuntimeKernel> {
        let config = step_owner.map_or_else(|| json!({}), |owner| json!({ "stepOwner": { "type": "string", "default": owner } }));
        let is_program = json!(["=", "@user.program", true]);
        let mut page = json!({ "name": "P", "path": "/", "traits": [{ "ref": "Probe" }] });
        if let Some(protocol) = protocol {
            page["protocol"] = json!(protocol);
            page["path"] = json!("");
        }
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
        kernel
            .register_schema(from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "People",
                "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "who", "type": "string" }] },
                "traits": [{ "name": "Probe", "linkedEntity": "Person", "config": config, "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "LOOK", "guard": is_program, "effects": [["set", "@entity.who", "program"]] },
                        { "from": "idle", "to": "idle", "event": "LOOK", "guard": ["not", is_program], "effects": [["set", "@entity.who", "viewer"]] }] } }],
                "pages": [page] }] }))
            .unwrap())
            .unwrap();
        kernel
    }

    fn probed(turn: &Turn<'_>) -> serde_json::Value {
        turn.dispatch("Probe", None, "LOOK", Value::Null).unwrap();
        serde_json::to_value(&turn.snapshot_trait("Probe", None).entity).unwrap()["who"].clone()
    }

    #[test]
    fn r3_a_guard_reads_no_program_fact_on_a_host_dispatch_into_a_boot_trait() {
        let kernel = program_probe(Some("boot"));
        assert_eq!(probed(&kernel.program_turn()), json!("viewer"));
    }

    #[test]
    fn control_r3_a_guard_reads_user_program_on_a_boot_trait_stating_program() {
        let kernel = owned_probe(Some("boot"), Some("program"));
        assert_eq!(probed(&kernel.program_turn()), json!("program"));
    }

    #[test]
    fn r3_a_viewers_identity_column_named_program_grants_nothing_in_a_guard() {
        let kernel = program_probe(None);
        let turn = kernel.host_turn(Some("s1"));
        turn.bind_test_identity(from_json_value(&json!({ "id": "u1", "program": true })).unwrap());
        assert_eq!(probed(&turn), json!("viewer"));
    }

    #[test]
    fn control_r3_a_viewer_step_has_no_program_fact() {
        let kernel = program_probe(None);
        assert_eq!(probed(&kernel.host_turn(Some("s1"))), json!("viewer"));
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

    /// EXEC-QUEUE-14: two visitors of a hosted program step in its one program session, so only who each run is bound as
    /// tells their messages apart.
    #[test]
    fn a_message_of_one_hosted_visitor_does_not_step_as_another() {
        let (host, guest) = (kernel(), kernel());
        host.host_turn(Some("s1")).bind_test_identity(from_json_value(&json!({ "id": "u1" })).unwrap());
        host.host_turn(Some("s2")).bind_test_identity(from_json_value(&json!({ "id": "u2" })).unwrap());
        let sent_by = |session: &str| {
            let viewer = host.host_turn(Some(session)).host_viewer(Some(session));
            let turn = guest.program_turn();
            let _as_viewer = turn.enter_host_viewer(&viewer);
            turn.envelope()
        };
        let of_the_program = guest.program_turn().envelope();
        assert!(!sent_by("s1").steps_as(&sent_by("s2")));
        assert!(!sent_by("s1").steps_as(&of_the_program) && !of_the_program.steps_as(&sent_by("s1")));
        assert!(sent_by("s1").steps_as(&sent_by("s1")), "control: one visitor's second message continues their first");
        assert!(of_the_program.steps_as(&guest.program_turn().envelope()), "control: the program's own work is one");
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
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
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
        // With one dispatcher registered, another test's thread can cache a callsite as never (tracing#2874).
        let _second_dispatcher = tracing::Dispatch::new(Levels(Arc::default()));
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
        fn clear(&self) -> Result<(), String> { Ok(()) }
        fn count(&self) -> Result<usize, String> {
            Err("store down".to_string())
        }
        fn list(&self, _: &str) -> Result<Vec<Arc<Value>>, String> {
            Err("store down".to_string())
        }
    }

    fn mirrored(store: Arc<dyn EntitySource>) -> (Option<FrameIdentity>, Vec<tracing::Level>) {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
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

    /// A browser's kernel told by its server that the viewer is `u1`, after it folded `answer` of that server.
    fn mirrored_viewer_after(answer: impl FnOnce(&mut crate::effects::response::EventResponse)) -> Value {
        let environment = RuntimeEnvironment::Client;
        let kernel = RuntimeKernel::new(environment, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::config::KernelConfig { environment, ..crate::support::config() });
        kernel
            .register_schema(
                from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                    "name": "People",
                    "entity": { "name": "Person", "identity": true, "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                        "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
                    "traits": [{ "name": "Board", "linkedEntity": "Person",
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] } }] }] }))
                .unwrap(),
            )
            .unwrap();
        let turn = kernel.program_turn();
        turn.mirror_identity(&FrameIdentity { user: Some(from_json_value(&json!({ "id": "u1", "name": "Ana" })).unwrap()) });
        let mut response = crate::effects::response::EventResponse::from_process_results(&[], "Board", "INIT");
        answer(&mut response);
        turn.apply_server_response(&response, &std::collections::HashSet::new()).expect("the answer folds");
        kernel.program_turn().session_viewer().expect("the viewer reads")
    }

    // The server's rows are never this browser's own: the viewer is what the server's frame said, not a row to look up here.
    #[test]
    fn a_browser_keeps_the_viewer_its_server_named_when_an_answer_carries_rows_of_people() {
        let rows = |response: &mut crate::effects::response::EventResponse| {
            response.data = Some(HashMap::from([("Person".to_string(), vec![from_json_value(&json!({ "id": "u2", "name": "Ben" })).unwrap()])]));
        };
        assert_eq!(mirrored_viewer_after(rows).get("name"), Some(&Value::string("Ana")));
    }

    #[test]
    fn control_a_browser_reads_the_viewer_its_server_named() {
        assert_eq!(mirrored_viewer_after(|_| ()).get("name"), Some(&Value::string("Ana")));
    }

    #[test]
    fn an_identity_row_that_cannot_be_read_is_logged_as_an_error() {
        let (identity, seen) = mirrored(Arc::new(UnreadableStore));
        assert!(identity.is_none());
        assert!(seen.contains(&tracing::Level::ERROR), "{seen:?}");
    }

    #[test]
    fn a_subject_with_no_roster_row_is_told_to_the_client_as_no_identity() {
        let (identity, seen) = mirrored(Arc::new(InMemoryEntityCache::new()));
        assert!(identity.is_some_and(|identity| identity.user.is_none()), "the client stops waiting");
        assert!(seen.contains(&tracing::Level::ERROR), "{seen:?}");
    }

    /// The payload of the event a sign-in of `u1` over `store` routes to.
    fn signed_in_payload(store: Arc<dyn EntitySource>) -> (String, Value) {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config());
        kernel
            .register_schema(
                from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{
                    "name": "People",
                    "entity": { "name": "Person", "identity": true, "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [] }] }))
                .unwrap(),
            )
            .unwrap();
        let verified = crate::kernel::mem_table::sealed(VERIFIED, [("subject", Value::string("u1"))]);
        let emit = FetchEmit { success: Some("IN_OK".to_string()), failure: Some("IN_FAIL".to_string()), ..FetchEmit::default() };
        let effect = Effect::Custom { name: SIGN_IN.to_string(), args: vec![verified], key: None, emit: Some(emit) };
        let mut results = Vec::new();
        kernel.host_turn(Some("s1")).exec_identity(&effect, &BindingContext::new(), &mut results);
        results
            .into_iter()
            .find_map(|result| match result.effect {
                Effect::Emit { event, payload } => Some((event, payload)),
                _ => None,
            })
            .expect("the sign-in routes an event")
    }

    #[test]
    fn a_sign_in_over_an_unreadable_store_hides_the_stores_text() {
        let (event, payload) = signed_in_payload(Arc::new(UnreadableStore));
        assert_eq!(event, "IN_FAIL");
        assert_eq!(payload.get("kind"), Some(&Value::string("store")));
        let error = payload.get("error").and_then(Value::as_str).expect("the failure says why");
        assert!(error.contains("the row read failed") && !error.contains("store down"), "{error}");
    }

    #[test]
    fn control_a_sign_in_over_a_readable_store_succeeds() {
        let store = Arc::new(InMemoryEntityCache::new());
        store.create("Person", &from_json_value(&json!({ "id": "u1" })).unwrap()).unwrap();
        let (event, payload) = signed_in_payload(store);
        assert_eq!(event, "IN_OK");
        assert_eq!(payload.get("subject"), Some(&Value::string("u1")));
    }

    #[test]
    fn control_a_readable_identity_is_mirrored_and_logs_no_error() {
        let store = Arc::new(InMemoryEntityCache::new());
        store.create("Person", &from_json_value(&json!({ "id": "u1" })).unwrap()).unwrap();
        let (identity, seen) = mirrored(store);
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

#[cfg(test)]
mod session_beat_authority_tests {
    use crate::embed::{EmbeddedServer, ServerProgress};
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::process_result::RUNTIME_SINGLETON;
    use crate::resumable::{BlockingHost, IoReply};
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;
    use std::sync::Arc;

    /// Whether the beat a program step mails to the session `ana` creates a row only the program may create.
    fn written_by_a_mailed_beat(step_owner: Option<&str>) -> bool {
        let mut writer = json!({
            "name": "Writer", "linkedEntity": "Clock",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "INIT", "name": "INIT" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
            },
            "ticks": [{ "name": "beat", "interval": 10, "effects": [["persist", "create", "Beaten", { "id": "b1" }], ["persist", "create", "Note", { "id": "n1" }]] }]
        });
        if let Some(owner) = step_owner {
            writer["config"] = json!({ "stepOwner": { "type": "string", "default": owner, "values": ["viewer", "program", "row"] } });
        }
        let program = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [
                { "name": "Main",
                  "entity": { "name": "Clock", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [writer],
                  "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Writer" }] }] },
                { "name": "Store",
                  "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                      "create_policy": ["=", "@user.program", true], "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [] },
                { "name": "Trail",
                  "entity": { "name": "Beaten", "persistence": "persistent", "collection": "beaten",
                      "create_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [] }
            ]
        }))
        .unwrap();
        let cache = Arc::new(InMemoryEntityCache::new());
        let server = EmbeddedServer::with_source(program, cache.clone() as Arc<dyn EntitySource>, crate::config::HostScheduler::CallingThread).unwrap();
        server.mount_client("ana", "Main", vec!["Writer".to_string()]);
        {
            let turn = server.kernel().program_turn();
            let _program = turn.enter_program_step(true);
            let row = RUNTIME_SINGLETON.to_string();
            assert!(turn.send_tick_rows("Writer", "beat", Some(Arc::from("ana")), vec![(row.clone(), row)], false).is_empty());
        }
        let host = BlockingHost { source: cache.as_ref(), service: None, substrate: None };
        while let Some((_, mut progress)) = server.next() {
            while let Ok(ServerProgress::Await { flight, requests }) = progress {
                let replies = requests.iter().map(|pending| IoReply { id: pending.id, answer: host.answer(&pending.request) }).collect();
                progress = server.resume(flight, replies);
            }
            progress.unwrap();
        }
        assert!(cache.find("Beaten", "b1").unwrap().is_some(), "the mailed beat never stepped");
        cache.find("Note", "n1").unwrap().is_some()
    }

    #[test]
    fn a_session_beat_mailed_by_a_program_step_is_not_the_program() {
        assert!(!written_by_a_mailed_beat(None));
    }

    #[test]
    fn control_a_mailed_beat_of_a_trait_stating_program_is_the_program() {
        assert!(written_by_a_mailed_beat(Some("program")));
    }
}
