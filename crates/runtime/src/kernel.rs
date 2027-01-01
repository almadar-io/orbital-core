//! Runtime kernel — canonical runtime lifecycle for Orbital applications.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::dispatch_memory::{DispatchMemory, DispatchView};
use super::embed_index::EmbedIndex;
use super::entity_access::{
    apply_read_access, scope_fetched_rows, EntityAccessPolicies, EntityAccessTable,
};
use super::entity_source::{EntitySource, QueryAnswer};
use super::process_result::{
    DeliveryEntry, EffectRun, EffectRunStatus, EntitySummary, OrbitalDetail, OrbitalInfo,
    null_payload, store_row_id, ProcessEventResult, RuntimeStats, RUNTIME_SINGLETON,
};
use super::resumable::{CallRoutes, CallSite, CallVerdict, DeferredCall, IoPort};
use orbital_core_base::dispatch_mode::DispatchMode;

use super::row_query::{
    and_predicates, compile_predicate, default_row_order, query_unsupported_reason,
    resolve_row_set, NotExpressible, PredicateRole, QueryCapabilities, RowPage, RowWriteBatch,
    RowWriteOp, RowWriteOutcome, WriteCapabilities,
};
use super::server_leg::ServerLegCollector;
use super::shared_entity::SharedEntity;
use crate::config::KernelConfig;
use crate::effects::executor::page_ordered_rows;
use crate::effects::executor::ServiceCaller;
use crate::effects::executor::{EffectExecutor, FetchError, FetchHandler, FetchPage, PersistenceHandler};
use crate::effects::response::{delivery_record_value, DeliveryRecord, DispatchLog};
use crate::effects::response::{EventRequest, EventResponse, LegResidence, TraitFrom, TransitionRejectionCode};
use orbital_core_base::bus_event::BusEventSource;
use orbital_core_base::codec;
use orbital_core_base::effect_types::PersistOperation;
use orbital_core_base::effect_types::{
    Effect, EffectOutcome, EffectResult, FetchEmit, RuntimeEnvironment,
};
use orbital_core_base::error::{EvalError, OrbitalError};
use orbital_core_base::events::bus::{shared_bus, SharedEventBus};
use orbital_core_base::os::{OsError, OsErrorKind};
use orbital_core_base::os_grants::{OsGrantTable, OsGrants};
use orbital_core_base::row_set::{
    nearest_rows, RowOrder, RowPredicate, RowQuery, RowSetRef, RowTotalMode,
};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::types::{
    EntityDefinition, EntityRef, OrbitalSchema, Persistence, TraitDefinition, TraitReference,
};
use orbital_core_base::theme::{
    resolve_theme, resolve_theme_default, ResolvedTheme, ThemeMode, ThemePresets,
};
use orbital_core_base::value::{Shared, Value};
use orbital_core_base::value::ValueMap;
use orbital_core_eval::evaluator::context::{BindingContext, BindingContextBuilder, EntropySource, SealedOutputs};
use orbital_core_eval::evaluator::Evaluator;
use orbital_core_eval::state_machine::core::StateMachineCore;
use orbital_core_eval::state_machine::manager::StateMachineManager;
use orbital_core_eval::state_machine::types::{EventPayload, TraitState};
use orbital_core_base::sync::RwLock;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tracing::{debug, info};

/// The most bytes one `random-bytes` may ask for.
const RANDOM_BYTES_MAX: f64 = 1024.0;

/// Why a shell entry constructor (`EmbeddedServer::new`, `EmbeddedKernel::new`, `KernelBridge::new`,
/// `ClientKernel::new`, the forks) refused its program.
#[derive(Debug, thiserror::Error)]
pub enum EntryError {
    #[error("resolved schema declares no orbitals")]
    NoOrbitals,
    /// The kernel evaluates through the installed language; a host with no packages must install its bundle first.
    #[error("{}: {}", .0.code(), .0)]
    Language(#[source] orbital_core_base::language_data::LanguageDataError),
    #[error("register_schema: {0}")]
    Register(#[source] KernelError),
    #[error("fork_session: {0}")]
    ForkSession(#[source] KernelError),
    #[error("fork_program: {0}")]
    ForkProgram(#[source] KernelError),
    /// A trait the program's `dispatchKernel` lists could not be mounted when the program loaded.
    #[error("dispatchKernel mount: {0}")]
    Mount(String),
    /// The program arrived as a content hash this receiver does not hold (G-ORBITAL-CORE-083): the sender sends it whole.
    #[error("{0}")]
    Program(#[source] orbital_core_base::program_ref::ProgramRefError),
}

/// Errors returned by the runtime kernel.
#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    #[error("Trait not found: {0}")]
    TraitNotFound(String),

    #[error("Internal error: {0}")]
    Internal(String),

    /// The event's payload does not satisfy the payload its trait declares; the message is the API response's text.
    #[error("{0}")]
    PayloadInvalid(String),

    /// A delivery refused for its `per` key that no trait listens to hear: the refusal travels on its own error.
    #[error("{message}")]
    KeyRefused { message: String, refused: Box<orbital_core_base::envelope::DeliveryRefused> },

    /// The program carries no type-contract stamp (`resolved` / `typeContractVersion`), so it was never resolved
    /// under the contract this kernel checks values by.
    #[error("program '{program}' carries no type-contract stamp; resolve it again from source")]
    UnresolvedProgram { program: String },
    /// A config value reads an environment variable the program may not read or the host does not hold.
    #[error("{0}")]
    ConfigEnv(orbital_core_base::os_grants::ConfigEnvFinding),
    /// A program registers under its name once; a second program of that name would replace the first.
    #[error("a program named '{program}' is already registered")]
    DuplicateProgram { program: String },

    /// A lazy orbital could not be loaded when a request or event reached it (EXEC-LOAD-2).
    #[error("lazy orbital `{orbital}` could not be loaded: {reason}")]
    LazyLoad { orbital: String, reason: String },

    /// Several parts loaded together could not be: each failure, as its own part tells it.
    #[error("{}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))]
    LazyParts(Vec<KernelError>),

    /// The installed language data cannot answer a lookup a step needs (an operator table older than this orb).
    #[error("{code}: {0}", code = .0.code())]
    LanguageData(#[from] orbital_core_base::language_data::LanguageDataError),

    /// A viewer's dispatch nested in place would have had to call another owner (EXEC-CONC-14, owner 2026-11-30 Q2).
    #[error("{0}")]
    NestedCrossing(owners::NestedCrossing),

    /// The program failed its check at load under `LoadCheck::Enforce` (EXEC-LOAD-3): nothing of it was loaded.
    #[error("{0}")]
    LoadRefused(Box<load_check::LoadRefusal>),

    /// A bound trait reference whose binding does not apply to its body (EXEC-LOAD-4): nothing of the program was loaded.
    #[error("{0}")]
    LinkFailed(orbital_core_base::schema::instantiate::InstantiateError),

    /// A server's response the program cannot take: it names what the program does not declare or breaks a declared shape.
    #[error("server response refused: {0}")]
    InvalidResponse(String),

    #[error("tick '{tick}' not found on '{trait_name}'")]
    TickNotFound { trait_name: String, tick: String },

    #[error("no process holds {trait_name} at {entity_id}")]
    ProcessNotFound { trait_name: String, entity_id: String },

    /// A wait whose answer nothing runnable can land: its caller would wait on itself (EXEC-CONC-2).
    #[error("{0}")]
    SelfWait(String),

    /// A raw host start into a process that is already running a host-driven dispatch: a process runs one message at a
    /// time, and the host's own queue (the embedded server's) orders its messages before starting them.
    #[error("process {process} is busy with a host-driven dispatch: a message to it waits for that one to end")]
    ProcessBusy { process: String },

    /// A call or a message ended with a named end (EXEC-CALL-1): its class travels, never its text alone.
    #[error("{0}")]
    Down(call::Down),

    /// A message for a session that ended (EXEC-DIST-19): refused as a request to it is.
    #[error("session {session} ended")]
    SessionEnded { session: String },

    /// The entity's `@create` refused a row the request itself needs; the text is the policy refusal's.
    #[error("{0}")]
    Denied(String),
}

impl KernelError {
    /// The `(code, status)` every host answers this failure with.
    pub fn refusal(&self) -> orbital_core_base::failure::Refusal {
        use orbital_core_base::failure::Refusal;
        match self {
            KernelError::TraitNotFound(_) => Refusal::TRAIT_NOT_FOUND,
            KernelError::Internal(_) => Refusal::EVENT_PROCESSING_ERROR,
            KernelError::PayloadInvalid(_) | KernelError::KeyRefused { .. } => Refusal::PAYLOAD_INVALID,
            KernelError::UnresolvedProgram { .. } => Refusal::PROGRAM_UNRESOLVED,
            KernelError::LazyLoad { .. } | KernelError::LazyParts(_) => Refusal::LAZY_LOAD_FAILED,
            KernelError::LanguageData(_) => Refusal::LANGUAGE_DATA_UNAVAILABLE,
            KernelError::NestedCrossing(_) => Refusal::NESTED_CROSSING,
            KernelError::LoadRefused(_) | KernelError::LinkFailed(_) | KernelError::DuplicateProgram { .. } | KernelError::ConfigEnv(_) => Refusal::LOAD_REFUSED,
            KernelError::InvalidResponse(_) => Refusal::INVALID_RESPONSE,
            KernelError::TickNotFound { .. } => Refusal::TICK_NOT_FOUND,
            KernelError::ProcessNotFound { .. } => Refusal::PROCESS_NOT_FOUND,
            KernelError::SelfWait(_) => Refusal::DISPATCH_NO_REPLY,
            KernelError::ProcessBusy { .. } => Refusal::DISPATCH_REFUSED,
            KernelError::Down(down) => down.refusal(),
            KernelError::SessionEnded { .. } => Refusal::SESSION_ENDED,
            KernelError::Denied(_) => Refusal::DENIED,
        }
    }

    /// The class of failure this is, as a failure route's `kind` names it.
    pub fn failure(&self) -> orbital_core_base::failure::FailureKind {
        use orbital_core_base::failure::FailureKind;
        match self {
            KernelError::TraitNotFound(_) | KernelError::TickNotFound { .. } | KernelError::ProcessNotFound { .. } => FailureKind::NotFound,
            KernelError::PayloadInvalid(_) | KernelError::KeyRefused { .. } | KernelError::InvalidResponse(_) => FailureKind::Invalid,
            KernelError::LazyLoad { .. } | KernelError::LazyParts(_) | KernelError::ProcessBusy { .. } => FailureKind::Unavailable,
            KernelError::Down(down) => down.failure(),
            KernelError::SessionEnded { .. } => FailureKind::Ended,
            KernelError::Denied(_) => FailureKind::Denied,
            KernelError::Internal(_)
            | KernelError::UnresolvedProgram { .. }
            | KernelError::LanguageData(_)
            | KernelError::NestedCrossing(_)
            | KernelError::LoadRefused(_)
            | KernelError::LinkFailed(_)
            | KernelError::DuplicateProgram { .. }
            | KernelError::ConfigEnv(_)
            | KernelError::SelfWait(_) => FailureKind::Failed,
        }
    }
}

impl From<call::Down> for KernelError {
    fn from(down: call::Down) -> Self {
        KernelError::Down(down)
    }
}

pub mod agent_ports;
mod guests;
pub mod refusals;
mod rare;
mod program_settings;
pub(crate) mod program_snapshot;
use program_snapshot::TableView;
pub mod reply_wait;
pub mod guest_hosting;
pub use guests::{GuestHops, GuestSession, GuestTicks};
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) use guests::run_session_later as run_guest_session_later;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) use guests::SessionAsk as GuestSessionAsk;
pub(crate) use guests::serve_leg_later as serve_guest_leg_later;
mod guest_controls;
mod guest_snapshots;
pub mod dispatch_run;
pub(crate) mod envelope;
pub(crate) mod handle_slot;
pub(crate) mod hop;
pub mod inbound;
pub(crate) mod run_scratch;
pub(crate) mod keyed_parks;
pub(crate) mod store_park;
pub(crate) mod call;
pub mod resolve_run;
pub(crate) use dispatch_run::Fault;

/// Circuit breaker for one dispatch's cross-trait worklist. A host reads it from the generated kernel wire.
pub const CROSS_TRAIT_CASCADE_CAP: usize = 2000;

/// The hard bound on one dispatch's deliveries in total, across every settle pass (EXEC-QUEUE-4, EXEC-CONC-2).
pub const CROSS_TRAIT_DISPATCH_CAP: usize = 1_000_000;

/// One queued delivery: the trait it reaches, the event it triggers there, and what `@event` reads.
#[derive(Clone)]
struct CascadeItem {
    trait_name: String,
    event: String,
    /// Shared across one fan-out's targets (G-ORBITAL-CORE-051); a delivery copies it only when processed.
    payload: Arc<Value>,
    delivery: Arc<Value>,
    /// The emit's own payload, which a listens `when` reads as `@payload`.
    source_payload: Arc<Value>,
    /// Evaluated when the delivery is processed, so it sees the listener's log.
    listen_guard: Option<Arc<SExpression>>,
    /// Whether processing this item offers its event to the listeners of that event. A listener's
    /// delivery runs its `triggers` event privately: only the seed and `emit`s reach listeners.
    fans_out: bool,
    /// Set for a re-render of an embedded child under its composer's payload, not a delivery.
    repaint: Option<RepaintJob>,
    /// The reply or failure an effect's completion fired: it is never postponed (EXEC-QUEUE-12).
    completion: bool,
    /// A listener's `per` clause, evaluated against `source_payload` when the delivery is processed.
    listen_key: Option<ListenKey>,
    /// The row this delivery steps: the evaluated `per` key, or the row of the step that queued it.
    row: Option<String>,
    /// The viewer a program-session step worked for when it queued this delivery, carried from the keyed row its viewer's
    /// request opened (EXEC-DIST-9): a delivery to a per-session trait steps that viewer's instance.
    asker: Option<Arc<str>>,
    /// The row the asking viewer's own step ran in when the ask began (EXEC-DIST-9): it travels with the asker, so the
    /// delivery steps the instance that viewer ran in, not the singleton.
    asker_row: Option<Arc<str>>,
    /// The emitter's own arm for its emit: it steps the instance that emitted, in the session that step ran in.
    own: bool,
    /// The own arm of a row tick of a non-keyed trait: its state is the trait's one, its row the item's (EXEC-TICK-5).
    on_one_state: bool,
    /// A dispatch's seed sent to its owner, which judges and makes it there (EXEC-STEP-1a).
    seeded: Option<PostedSeed>,
    /// The listen's `with` failed: the delivery is refused when its step would run (EXEC-QUEUE-3).
    mapping_failed: Option<Arc<envelope::MappingFailed>>,
}

#[derive(Clone, Copy)]
struct PostedSeed {
    /// The request's own target, whose posted `when` is judged.
    first: bool,
    /// Its owner has judged it and made its row. A held one is judged again (EXEC-QUEUE-3).
    placed: bool,
}

impl PostedSeed {
    fn sent(first: bool) -> Self {
        Self { first, placed: false }
    }

    fn placed(self) -> Self {
        Self { placed: true, ..self }
    }

    fn held(self) -> Self {
        Self { placed: false, ..self }
    }
}

impl CascadeItem {
    /// The id the stepped instance's state is held under, when its row is `row`.
    fn state_id<'a>(&self, row: &'a str) -> &'a str {
        if self.on_one_state { crate::process_result::RUNTIME_SINGLETON } else { row }
    }
}

/// The most deliveries one instance keeps postponed; a later one drops the oldest.
const POSTPONED_BOUND: usize = 64;

/// How many deliveries were postponed and dropped; the postponed deliveries are in each process's record.
#[derive(Default)]
struct PostponedMail {
    postponed: std::sync::atomic::AtomicU64,
    dropped: std::sync::atomic::AtomicU64,
}

/// A `per` clause awaiting evaluation, with the trait whose emit the listener heard (who hears a refusal).
#[derive(Clone)]
struct ListenKey {
    expr: Arc<SExpression>,
    emitter: String,
}

/// An embedded child to re-render under the payload of the transition that composed it
/// ([`callsite_capture`](super::callsite_capture)); `CascadeItem::trait_name` is the child.
#[derive(Clone)]
struct RepaintJob {
    /// The composing transition's payload.
    composed_with: dispatch_scope::Composed,
    /// Walking through a child that was not repainted: its children keep the payload they were last composed with.
    keep_composed: bool,
    /// The children this walk has repainted, shared by every job of one walk.
    visited: Arc<orbital_core_base::sync::Mutex<HashSet<String>>>,
}

/// Which sessions are scratch ones, who an anonymous viewer is, and the sessions that have ended.
struct Sessions {
    scratch_sessions: Arc<std::sync::atomic::AtomicU64>,
    /// `@user` of a session with no bound identity.
    anonymous: Value,
    /// `anonymous` stamped with `roster` false and true, built once with the kernel.
    anonymous_stamped: [Value; 2],
    /// Sessions whose states and frames were freed (EXEC-DIST-19); a request but a mount to one is refused. Never pruned.
    ended_sessions: Arc<RwLock<HashMap<String, session_life::EndedSession>>>,
}

/// One session's mount, in its process record: the traits awaiting their lifecycle event and the deliveries held for them.
#[derive(Default)]
struct SessionMount {
    awaiting: HashSet<String>,
    held: HashMap<String, Vec<CascadeItem>>,
    /// The traits whose lifecycle step this kernel has run since they last entered the mount.
    ran: HashSet<String>,
    /// Each trait whose instances started again, with the number the next flight opened under then: an answer of an earlier
    /// flight was asked by an instance that has ended. Written by `start_from_initial` alone.
    began: std::collections::BTreeMap<String, u64>,
}

impl SessionMount {
    /// A server host follows the client's mount: `awaiting` is what the client
    /// still awaits when it posts. Held deliveries for a trait the client has
    /// since initialized are released (its INIT may never reach this host),
    /// except the request's own lifecycle target, held until its step runs.
    /// A leg's list never re-marks a trait this kernel has run (EXEC-SEED-2).
    fn sync(&mut self, awaiting: HashSet<String>, lifecycle_targets: &[&str]) -> Vec<CascadeItem> {
        let mut next = awaiting;
        for t in lifecycle_targets {
            if self.awaiting.contains(*t) {
                next.insert(t.to_string());
            }
        }
        next.retain(|t| !self.ran.contains(t));
        let mut released = Vec::new();
        for t in self.awaiting.iter().filter(|t| !next.contains(*t)) {
            released.extend(self.held.remove(t).unwrap_or_default());
        }
        self.awaiting = next;
        released
    }

    /// `trait_name` just ran `event`; when that is its lifecycle step, its held deliveries go out in arrival order.
    fn release_after(&mut self, trait_name: &str, event: &str) -> Vec<CascadeItem> {
        if !orbital_core_base::events::is_bus_excluded_event(event)
            || !self.awaiting.remove(trait_name)
        {
            return Vec::new();
        }
        self.held.remove(trait_name).unwrap_or_default()
    }
}

/// Split a leg payload's `_awaitingInit` sidecar off the payload proper, unread.
pub(crate) fn split_awaiting_sidecar(payload: Value) -> (Value, Option<Value>) {
    let Value::Object(mut map) = payload else {
        return (payload, None);
    };
    let sidecar = map.shift_remove("_awaitingInit");
    let payload = if map.is_empty() && sidecar.is_some() {
        Value::Null
    } else {
        Value::Object(map)
    };
    (payload, sidecar)
}

/// The client's mount a leg payload carries, split from it; a sidecar that is not a list of trait names is refused.
pub(crate) fn take_awaiting_sidecar(payload: Value) -> Result<(Value, Option<HashSet<String>>), KernelError> {
    let (payload, sidecar) = split_awaiting_sidecar(payload);
    let awaiting = sidecar
        .map(|sidecar| awaiting_names(&sidecar).ok_or_else(|| KernelError::PayloadInvalid(AWAITING_NOT_NAMES.to_string())))
        .transpose()?;
    Ok((payload, awaiting))
}

const AWAITING_NOT_NAMES: &str = "`_awaitingInit` is a list of trait names";

fn awaiting_names(sidecar: &Value) -> Option<HashSet<String>> {
    sidecar.as_list()?.iter().map(|name| name.as_str().map(str::to_string)).collect()
}

/// Why a payload's `_awaitingInit` is not a client's mount, for an entry that refuses before it does anything.
pub(crate) fn awaiting_sidecar_refusal(payload: &Value) -> Option<&'static str> {
    let Value::Object(map) = payload else { return None };
    awaiting_names(map.get("_awaitingInit")?).is_none().then_some(AWAITING_NOT_NAMES)
}

/// Put a client's mount back on a payload (the inverse of [`take_awaiting_sidecar`]).
fn with_awaiting_sidecar(payload: Value, awaiting: &HashSet<String>) -> Value {
    let mut map = match payload {
        Value::Object(map) => map,
        _ => ValueMap::default().into(),
    };
    let mut list: Vec<&String> = awaiting.iter().collect();
    list.sort();
    map.insert(
        "_awaitingInit".into(),
        Value::Array(list.into_iter().map(|t| Value::string(t.clone())).collect()),
    );
    Value::Object(map)
}

/// What one listener's `when` guard is judged on.
struct ListenGuard<'a> {
    guard: &'a SExpression,
    trait_name: &'a str,
    row: &'a str,
    source_payload: &'a Value,
    from: &'a str,
    now: f64,
    user: &'a Value,
    view: &'a DispatchView,
}

impl crate::kernel::Turn<'_> {
    /// Whether a listener's `when` guard passes: it reads the context every guard reads (EXEC-STEP-1a), with `source_payload`
    /// as `@payload`, `from` as `@state`, the dispatch stamp `now`, the viewer `user` and the listener's own frame of `row` as
    /// `@entity` (EXEC-STEP-1). A trait the program does not register has no guard to pass.
    fn listen_guard_passes(&self, at: ListenGuard<'_>) -> Result<bool, KernelError> {
        let ListenGuard { guard, trait_name, row, source_payload, from, now, user, view } = at;
        let Some(trait_def) = self.program().trait_definitions.get(trait_name).cloned() else {
            return Ok(false);
        };
        let mut ctx = self.step_context(self.step_facts(&trait_def, Some(row), from, source_payload.clone(), user, now));
        ctx.from_state = Some(std::sync::Arc::from(from));
        view.apply(&mut ctx);
        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
        let entity = self.kernel().with_store_ask_id(self.read_trait_entity(trait_name, entity_type, row), row);
        if !entity.is_null() {
            ctx.set_entity_shared(entity);
        }
        self.guard_passes(guard, &ctx)
    }
}

/// What a viewer's presentation holds beside the program's theme presets (`ProgramSnapshot`).
struct Presentation {
    /// The kernel's tracked light/dark toggle, independent of what a
    /// declared theme's key suffix says — `@currentTheme` resolution honors
    /// this over the declared suffix when EXPLICITLY set via
    /// `set_theme_mode`. `None` (never set) lets `resolve_theme` fall back
    /// to the declared theme key's own suffix instead of silently forcing
    /// Light (§157/C7 `theme-declaration`: a `-dark` key must not be
    /// overridden by an ambient default no one asked for).
    theme_mode: Arc<RwLock<Option<ThemeMode>>>,
}

/// The registered programs as the kernel looks them up: each program's schema, where each trait lives and its
/// definition, and each entity's definition, defaults, access policies and embedded rows.
struct Registry {
    /// The registered program, one immutable value replaced whole by a registration (P-058 W15); shared by design
    /// with every kernel of the program.
    program: program_snapshot::ProgramSlot,
    /// Held while a registration builds the next snapshot, so two registrations never build on the same one.
    registering: Arc<orbital_core_base::sync::Mutex<()>>,
    /// What this kernel's checks at load found and the last one's time (EXEC-LOAD-3); a fork keeps its own.
    load_tally: load_check::LoadTally,
}

impl Registry {
    fn over(program: program_snapshot::ProgramSlot, registering: Arc<orbital_core_base::sync::Mutex<()>>) -> Self {
        Self { program, registering, load_tally: Default::default() }
    }
}

/// What a host places beside the program's declared grants (`ProgramSnapshot`): the anchors, the credentials of the
/// program a host names this kernel the console of, and the denials given.
struct Grants {
    /// Where the host places the anchored grants: every check of a resolved grant reads these.
    #[cfg(feature = "std")]
    os_anchors: Arc<RwLock<orbital_core_base::os_grants::OsAnchors>>,
    /// Whether a host placed anchors to run with: only then does registration resolve `env` config values.
    #[cfg(feature = "std")]
    anchors_placed: Arc<core::sync::atomic::AtomicBool>,
    /// The credentials of the program a host names this kernel the console of ([`Self::set_managed_program`]).
    managed_credentials: Arc<RwLock<Vec<orbital_core_base::secrets::ProgramCredential>>>,
    /// The `denied` answers this kernel's programs were given, deferred ones excepted (those are the host's).
    denials: Arc<orbital_core_base::os::OsDenials>,
}

#[cfg(feature = "std")]
impl RuntimeKernel {
    /// Place the program's anchored grants under the host's anchors; owner kernels share them, a guest kernel holds its own.
    /// Adds `specs` to this kernel's own islands, all of them run by `runner` from now on; a spec already installed is kept.
    /// Runs begun after this answer from them, and a publication never replaces them.
    pub fn install_islands(&self, specs: &[orbital_core_base::ir::step::island::IslandSpec], runner: Box<dyn orbital_core_eval::evaluator::islands::IslandRunner>) -> Result<(), String> {
        let mut own = self.own_islands.write();
        let installed = match own.as_ref() {
            Some(held) => held.with_runner(specs, runner)?,
            None => orbital_core_eval::evaluator::islands::RunIslands::own(specs, runner)?,
        };
        *own = Some(installed);
        Ok(())
    }

    /// Adds `specs` to this kernel's own islands, its runner kept; nothing happens when it has none.
    pub fn install_more_islands(&self, specs: &[orbital_core_base::ir::step::island::IslandSpec]) -> Result<(), String> {
        let mut own = self.own_islands.write();
        let Some(held) = own.as_ref() else { return Ok(()) };
        let more = held.with_more(specs)?;
        *own = Some(more);
        Ok(())
    }

    /// Clears this kernel's own islands; a publication still reaches its runs.
    pub fn uninstall_islands(&self) {
        self.own_islands.write().take();
    }

    pub fn set_os_anchors(&self, anchors: orbital_core_base::os_grants::OsAnchors) {
        *self.grants.os_anchors.write() = anchors;
        self.grants.anchors_placed.store(true, core::sync::atomic::Ordering::Release);
    }

    /// The anchors the host placed, empty until it does.
    pub fn os_anchors(&self) -> orbital_core_base::os_grants::OsAnchors {
        self.grants.os_anchors.read().clone()
    }

    /// Whether a host placed the anchors this kernel runs with ([`Self::set_os_anchors`]).
    pub fn anchors_placed(&self) -> bool {
        self.grants.anchors_placed.load(core::sync::atomic::Ordering::Acquire)
    }
}

/// Shared runtime kernel.
///
/// Owns schema registration, trait resolution, event processing, effect execution,
/// and listener wiring. `orbital-client` and `orbital-server` wrap this kernel and
/// inject environment-specific entity sources and handlers.
pub struct RuntimeKernel {
    grants: Grants,
    registry: Registry,
    presentation: Presentation,
    config: KernelConfig,
    machine: StateMachineCore,
    effect_executor: Arc<EffectExecutor>,
    /// The rows deletes removed, by the key each notice carries.
    deleted_rows: Arc<deleted_rows::DeletedRows>,
    event_bus: SharedEventBus,
    /// What a host set for the whole program, one value for every kernel of it.
    settings: Arc<program_settings::ProgramSettings>,
    /// The replay steps recorded for each in-flight dispatch, by dispatch id, while the observer asks for steps.
    trace_steps: orbital_core_base::sync::Mutex<std::collections::BTreeMap<u64, Vec<crate::dispatch_trace::TraceStep>>>,
    /// What the program keeps per expression list: each leaf effect parsed once, plans, declared callback kinds.
    program_memo: Arc<orbital_core_eval::evaluator::literal_list::ProgramMemo>,
    /// `program_memo` as each scheduler slot reads it, made at the slot's first step ([`Self::step_memo`]).
    memo_fronts: Box<[std::sync::OnceLock<Arc<orbital_core_eval::evaluator::literal_list::ProgramMemo>>]>,
    /// The context of the program-session turn a blocking drive answers its host's asks under, built once.
    pub(crate) answer_context: Arc<viewer_scope::RunContext>,
    /// The islands this kernel's runs consult: the published set's runners, or `own_islands` when its host installed its own.
    own_islands: rare::Rare<Option<orbital_core_eval::evaluator::islands::RunIslands>>,
    /// The `program/dispatch { reply }` calls into this kernel waiting for a reply emit.
    reply_waiters: Arc<rare::Rare<Vec<Arc<reply_wait::ReplyWaiter>>>>,
    entity_source: Arc<dyn EntitySource>,
    /// The door every read, write, service call and substrate operator goes through; `entity_source` is it.
    io: Arc<IoPort>,
    sessions: Sessions,
    /// Each client session's live streams and running requests, and what freeing one drops (EXEC-DIST-9).
    session_lives: Arc<session_life::SessionLives>,
    /// The open live streams that name no client.
    live_anonymous: Arc<live::AnonymousWindows>,
    /// Which traits each client has mounted: the mount-scoped ticks a server-role kernel runs (EXEC-TICK-4).
    mount_ledger: Arc<RwLock<mount_ledger::MountLedger>>,
    /// How client view records are made; each session's is in its process's record (K5).
    view_records: Arc<view_record::ViewRecords>,
    /// The server sessions' records as this client holds them (K5).
    inbound_views: Arc<view_record::InboundViews>,
    /// The program's declared locales (the first is the default) and merged message catalogs.
    i18n: Arc<RwLock<KernelI18n>>,
    /// The program's placement, the envelope ids accepted per sender and the dispatch origin in flight (EXEC-QUEUE-9).
    deliveries: Arc<RwLock<envelope::Deliveries>>,
    /// The program's lazy orbitals not loaded yet and the source that loads them (EXEC-LOAD-2).
    lazy: Arc<lazy::LazyOrbitals>,
    /// What each session owns as one record: its trait frames and carried rows, its bound theme and locale, what its renders saw at the last repaint check,
    /// its keyed rows dropped and not yet reported, the payloads its traits were composed with, who it is signed in as
    /// (EXEC-IDENTITY-1) and the page it opened (EXEC-DIST-15).
    records: Arc<dispatch_scope::ProcessRecords>,
    /// A store-bound entity's index and schema ensures, sent to its driver by the next resumable dispatch before its
    /// first step (EXEC-STORE-6).
    pub(crate) store_seeds:
        Arc<orbital_core_base::sync::Mutex<std::collections::VecDeque<crate::resumable::StoreAsk>>>,
    /// The registered ensures that already failed and have a retry in flight: a run does not ask one again until that
    /// retry lands, so a store that does not answer holds one worker per entity, not one per request (G-ORBITAL-CORE-366).
    pub(crate) ensure_retries: Arc<orbital_core_base::sync::Mutex<std::collections::HashSet<String>>>,
    /// The order the kernel recorded its deferred asks in.
    deferred_seq: Arc<std::sync::atomic::AtomicU64>,
    /// How many flights this kernel's embedding has opened; stays 0 in a kernel that posts none.
    pub(crate) flights_opened: Arc<std::sync::atomic::AtomicU64>,
    /// The deliveries from other traits that reached an instance with no transition for their event, kept until its next
    /// state change (EXEC-QUEUE-12).
    postponed: PostponedMail,
    /// Numbers each dispatch of this kernel (EXEC-QUEUE-9).
    dispatch_seq: std::sync::atomic::AtomicU64,
    /// Keyed rows (trait, row) of this session whose last pending ask ended since the last step ended.
    /// The guest programs this kernel opened (`program/open`, EXEC-CONC-7), by handle.
    guests: Arc<guests::GuestTable>,
    /// The last guest handle number this kernel issued.
    guest_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Each mounted trait's last `render-ui`, kept in its process's record to repaint it when the entity it reads changes.
    renders: Arc<dispatch_scope::Renders>,
    /// The fetch/persist handler over the entity source: where a row-set reference is resolved and the
    /// kernel's own writes are noted for EXEC-RENDER-3.
    rows: Arc<EntitySourceHandler>,
    /// The committed `mem/*` arenas, blocks and borrows (EXEC-METAL-1); a step works on a staged copy (`RunScratch::mem_change`).
    mem: Arc<RwLock<mem_table::MemTable>>,
    /// The `gpu/*` handles and per-device byte budgets the kernel holds; a step works on a staged copy.
    gpu: Arc<gpu_call::GpuState>,
    /// What every step's pure `kernel/*` reads share (EXEC-METAL-5/6); a turn pairs it with its own scratch.
    introspect: Arc<kernel_introspect::KernelState>,
    /// The completions no process could take, counted (the open keys are in the processes' records).
    pub(crate) keyed_parks: Arc<keyed_parks::KeyedParks>,
    /// The armed rows of the deadline ticks (EXEC-TICK-9).
    deadlines: Arc<deadlines::Deadlines>,
    /// The run identities wire items and answers name by reference (EXEC-FIELD-3).
    run_refs: deleted_rows::Kept<identity_session::RunIdentity>,
    /// The scheduler kernels that run program-wide rows (EXEC-CONC-10), made the first time a row needs one; shared by
    /// the program's kernel and its schedulers.
    owners: Arc<owners::OwnerPool>,
    /// The controlled schedule this kernel stops for, and its label there (tests of interleaving, `kernel/schedule.rs`).
    #[cfg(feature = "std")]
    schedule: RwLock<Option<(Arc<schedule::Schedule>, String)>>,
    /// Steps this kernel ran, by trait and event: how many and their wall nanoseconds, for `program/inputs { turns }`.
    step_costs: Box<[orbital_core_base::sync::Mutex<StepCostShard>]>,
    /// The peak windows open for this kernel's dispatches.
    dispatch_peaks: Arc<std::sync::atomic::AtomicUsize>,
    /// The dispatches that crashed on this kernel (owner 2026-12-01).
    dispatches_crashed: std::sync::atomic::AtomicUsize,
    /// The most evaluation steps one unit took, over the program's kernels, for `program/inputs { turns }`.
    unit_steps_peak: Arc<std::sync::atomic::AtomicU64>,
    /// The traits registered while an island compiler was installed that have not stepped yet, by name; the count is
    /// what a step reads first.
    first_runs: orbital_core_base::sync::Mutex<HashMap<String, Arc<orbital_core_eval::evaluator::islands::TraitFirstRun>>>,
    first_runs_left: std::sync::atomic::AtomicUsize,
    /// The refusals the program's kernels made at a declared boundary, by kind (`kernel/refusals.rs`).
    refusals: Arc<refusals::Refusals>,
    /// The trait and event of the unit that took `unit_steps_peak` steps, with that count.
    heaviest_unit: Arc<orbital_core_base::sync::Mutex<(u64, String, String)>>,
    /// Runs the schedulers' dispatches with the host's answers, once a host offers to ([`Self::serve_owners`]).
    owner_runner: Arc<RwLock<Option<std::sync::Weak<dyn owners::OwnerRunner>>>>,
    here_runner: Arc<handle_slot::HandleSlot<here_runner::HereRunner>>,
    /// The host scopes open on each thread, innermost last ([`Self::open_host_scope`]); shared by every kernel of a program.
    /// This kernel as its schedulers' program, set when a host offers to run them.
    self_ref: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    #[cfg(feature = "wire-drivers")]
    tls: Arc<tls_sockets::TlsSockets>,
}

impl std::fmt::Debug for RuntimeKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeKernel")
            .field("config", &self.config)
            .field("effect_executor", &self.effect_executor)
            .field("event_bus", &self.event_bus)
            .field("schemas", &self.program().schemas)
            .field("trait_definitions", &self.program().trait_definitions)
            .finish()
    }
}

/// One `dispatch_with_server_leg` call's outcome for a client-role kernel: the
/// merged client-facing response, the server legs to post (empty when the seed
/// trait's dispatch mode never produces one, or nothing server-only fired), every
/// delivery the cascade executed, the seed `(trait, event)` that started it, the
/// seed trait's resolved [`DispatchMode`].
///
/// A leg is addressed to the trait whose own delivery needs the server: the seed
/// itself when its own effects do, otherwise each listener that does (a listener
/// reached through another leg's server-side cascade rides that leg).
#[derive(Debug, Clone)]
pub struct ClientDispatch {
    pub response: EventResponse,
    pub server_legs: Vec<EventRequest>,
    pub outcomes: Vec<(String, ProcessEventResult)>,
    pub seed: (String, String),
    pub mode: DispatchMode,
    /// The traits awaiting this dispatch's server legs (empty when nothing is posted).
    pub awaiting: Vec<AwaitingTrait>,
    /// The plain leg a stateful host is posted when no effect was delegated.
    pub stateful_leg: Option<StatefulLeg>,
}

/// A step's transition committed while its effects await host I/O: `from` is the state the step is replayed from.
#[derive(Debug, Clone)]
pub(crate) struct ProvisionalCommit {
    pub(crate) trait_name: String,
    pub(crate) entity_id: String,
    pub(crate) from: TraitState,
    pub(crate) to: String,
    /// The `@entity` the step read: its replay reads it again, whatever another dispatch wrote meanwhile (G-CROSS-1146).
    pub(crate) entity_before: SharedEntity,
    /// The process whose record holds the instance: the one the step committed in.
    pub(super) process: Option<ProcessId>,
    /// The step's number, taken as it committed: its replay reports the same one.
    pub(super) step: u64,
}

/// The leg of a server-backed dispatch that delegated nothing: the host holds the circuit state,
/// so the event itself is posted for it to advance its copy (`postServerLeg`'s stateful branch).
#[derive(Debug, Clone)]
pub struct StatefulLeg {
    pub leg: EventRequest,
    /// The traits awaiting the host's answer.
    pub awaiting: Vec<AwaitingTrait>,
}

/// A trait awaiting a server round trip, keyed by the transition its local run took
/// (`@almadar/core` `AwaitingTrait`); `renders` are what the step's declared chain will draw.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AwaitingTrait {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub event: String,
    pub from: String,
    /// Required on the wire: a kernel that answers no `renders` is a stale build.
    pub renders: Vec<AwaitedDrawing>,
}

/// What `trait` will draw into `slot`: the pattern a `render-ui` of the step would carry (a bare `@trait.X` as its text),
/// without what only the answer holds.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AwaitedDrawing {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub slot: String,
    pub drawing: Value,
}

/// A trait's `render-ui` repainted because the `@entity` it reads changed: only the slots whose
/// content differs, resolved against the entity as it is now. Pure binding resolution, no
/// transition, guard, emit or other effect runs ([`RuntimeKernel::rerender_stale`]).
#[derive(Debug, Clone)]
pub struct Rerender {
    pub trait_name: String,
    pub state: String,
    pub entity: Value,
    pub effects: Vec<Effect>,
    /// The slots of `effects` repainted because the rows a reference in them points at changed
    /// (EXEC-RENDER-3); their content may be unchanged.
    pub rows_changed: Vec<String>,
    /// The slots whose repaint failed to resolve; each keeps its last paint.
    pub faults: Vec<crate::render_store::RepaintFault>,
}

/// One scheduled tick's outcome for a client-role kernel ([`RuntimeKernel::dispatch_tick`]):
/// the tick's own effects, the count of its own server-bound effects that were discarded (a tick
/// has no event to replay them under, as on web), and one [`TickEmit`] per `emit` it ran.
#[derive(Debug, Clone)]
pub struct TickDispatch {
    pub outcome: ProcessEventResult,
    pub discarded_server_effects: usize,
    /// The `runTick` leg for the tick's own data effects on browser-stored entities: the data
    /// authority runs the tick once (a tick has no event for an event leg to replay under).
    pub browser_leg: Option<EventRequest>,
    pub emits: Vec<TickEmit>,
    /// Traits repainted for the entity the tick and its cascade left behind.
    pub rerenders: Vec<Rerender>,
}

/// One `emit` a tick ran: the event and payload, and the [`ClientDispatch`] of its listener
/// cascade (with the leg to post when that cascade reached a server-bound trait).
#[derive(Debug, Clone)]
pub struct TickEmit {
    pub event: String,
    pub payload: Value,
    pub dispatch: ClientDispatch,
}

/// What a processed step queues next: the same-trait cascade items, the listener deliveries, and the
/// positions of the `emit` results those consumed.
#[derive(Default)]
pub(super) struct StepFollowups {
    own: Vec<CascadeItem>,
    fanned: Vec<CascadeItem>,
    consumed_emits: Vec<usize>,
}

/// What [`RuntimeKernel::finish_client_dispatch`] needs to build a dispatch's server leg.
struct LegSeed<'a> {
    trait_name: &'a str,
    event: &'a str,
    payload: Value,
    /// The entity id as the caller gave it.
    entity_id: Option<&'a str>,
    client_id: Option<&'a str>,
    tick: Option<&'a str>,
    mode: DispatchMode,
    seed_row: &'a Value,
    outcomes: &'a [(String, ProcessEventResult)],
    response: EventResponse,
    /// The host pushed the event here: no listener the host owns is told of it by this client.
    pub(super) pushed: bool,
}

/// A trait instance's state + entity frame at a point in time: read by [`RuntimeKernel::snapshot_trait`], handed back to
/// [`RuntimeKernel::restore_trait`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraitSnapshot {
    pub state: String,
    pub entity: Value,
}


static NEXT_KERNEL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl RuntimeKernel {
    /// A new kernel for `environment` over `entity_source`, behind the `Arc` every host holds and served from the start
    /// (P-058 W19b): every kernel has its processes' mailboxes and a scheduler, so nothing it runs runs where it was
    /// asked. Which threads run its turns is `config.scheduler`.
    pub fn new(
        environment: RuntimeEnvironment,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
    ) -> Arc<Self> {
        Self::assemble(environment, entity_source, config).served()
    }

    /// This kernel behind the `Arc` every host holds, knowing that `Arc` and served from the start on the scheduler its
    /// config states: a host's entry is a message to its own Program mailbox, with nothing for the host or the entry to
    /// install (EXEC-CONC-2).
    fn served(self) -> Arc<Self> {
        let kernel = Arc::new_cyclic(|own| {
            *self.self_ref.write() = Some(own.clone());
            let mut kernel = self;
            kernel.owners = owners::OwnerPool::new(own.clone(), Arc::clone(&kernel.settings.trace_switch));
            kernel
        });
        kernel.introspect.set_owner(Arc::downgrade(&kernel));
        match kernel.config().scheduler {
            crate::config::HostScheduler::CallingThread => kernel.serve_here(),
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            crate::config::HostScheduler::Threads => kernel.serve_on_schedulers(),
        }
        kernel
    }

    /// Build the program's one kernel (P-058 W16: there are no owner copies; a process is who steps).
    fn assemble(
        environment: RuntimeEnvironment,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
    ) -> Self {
        let event_bus = shared_bus();
        let program: program_snapshot::ProgramSlot = Arc::default();
        let io = Arc::new(
            IoPort::new(entity_source, config.service_handler.clone(), config.substrate_handler.clone())
                .with_clock(config.clock.clone())
                .with_runtime_rows(config.runtime_rows_in_kernel)
                .with_scoped_keys(),
        );
        let entity_source: Arc<dyn EntitySource> = io.clone();
        let deadlines: Arc<deadlines::Deadlines> = Arc::default();
        let guests: Arc<guests::GuestTable> = Arc::default();
        let records = Arc::new(dispatch_scope::ProcessRecords::noting(deadlines::StateEntries::of(&program, &deadlines), Arc::clone(&guests)));
        let entity_handler = Arc::new(EntitySourceHandler {
            source: entity_source.clone(),
            io: io.clone(),
            program: Arc::clone(&program),
            written: Arc::default(),
            records: Arc::clone(&records),
            unchecked: Arc::default(),
        });
        let settings: Arc<program_settings::ProgramSettings> = Arc::default();
        let mode_table = Arc::clone(&program);
        let deleted_rows: Arc<deleted_rows::DeletedRows> = Arc::default();
        let mut executor = EffectExecutor::new(environment)
            .with_deleted_rows(Arc::clone(&deleted_rows))
            .with_trait_modes(Arc::new(move |name: &str| {
                mode_table
                    .read()
                    .trait_definitions
                    .get(name)
                    .map(|def| def.dispatch_mode(None, &orbital_core_base::runs_on::Residence::none()))
            }))
            .with_fetch_handler(entity_handler.clone())
            .with_persistence(entity_handler.clone())
            .with_policy_view(TableView::of(&program, |p| &p.entity_policies))
            .with_operator_sites(TableView::of(&program, |p| &p.operator_sites))
            .with_host_contracts({
                let declared = Arc::clone(&program);
                Arc::new(move |args: &[Value]| {
                    let snapshot = declared.read();
                    let expects: Vec<_> = snapshot
                        .schemas
                        .values()
                        .flat_map(|schema| schema.orbitals.iter())
                        .filter(|orbital| orbital.is_spec())
                        .flat_map(|orbital| orbital.expects.iter().flatten().cloned())
                        .collect();
                    crate::host_contract::HostContracts::from_expects(&expects, Default::default())
                        .and_then(|contracts| contracts.check_ask_reply_text(args).map_err(|refusal| refusal.message()))
                })
            })
            .with_program_streams(Arc::clone(&settings.asks_viewer), Arc::clone(&settings.host_streams));
        // Threaded BEFORE the `Arc` wrap (`EffectExecutor::with_delegate` is a
        // consuming builder) — every client-role kernel is configured with the
        // ONE `ServerLegCollector` via `KernelConfig.delegate`.
        if let Some(delegate) = config.delegate.clone() {
            executor = executor.with_delegate(delegate);
        }
        if io.has_service() {
            executor = executor.with_service_handler(io.clone());
        } else {
            executor = executor.with_call_canceller(io.clone());
        }
        if io.has_substrate() {
            executor = executor.with_substrate_handler(io.clone());
        }
        let effect_executor = Arc::new(executor);

        let ended_sessions: Arc<RwLock<HashMap<String, session_life::EndedSession>>> = Arc::default();
        let mem: Arc<RwLock<mem_table::MemTable>> = Arc::default();
        let view_records: Arc<view_record::ViewRecords> = Arc::default();
        let mount_ledger: Arc<RwLock<mount_ledger::MountLedger>> = Arc::default();
        let introspect = Arc::new(kernel_introspect::KernelState::new(Arc::clone(&io), Arc::clone(&program), Arc::downgrade(&guests)));
        let renders = Arc::new(dispatch_scope::Renders::new(Arc::clone(&records)));
        let self_ref: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>> = Arc::default();
        #[cfg(feature = "wire-drivers")]
        let tls: Arc<tls_sockets::TlsSockets> = Arc::default();
        let session_lives = Arc::new(session_life::SessionLives::new(
            Arc::clone(&guests),
            Arc::clone(&mount_ledger),
            dispatch_scope::InstanceTables {
                records: Arc::clone(&records),
                #[cfg(feature = "wire-drivers")]
                sockets: Arc::clone(&tls),
            },
            Arc::clone(&ended_sessions),
            Arc::clone(&self_ref),
        ));
        let program_memo = orbital_core_eval::evaluator::literal_list::ProgramMemo::keeping(config.kept_results.clone());
        Self {
            config,
            machine: StateMachineCore::new(),
            effect_executor,
            deleted_rows,
            event_bus,
            registry: Registry::over(program, Arc::default()),
            owners: owners::OwnerPool::new(std::sync::Weak::new(), Arc::clone(&settings.trace_switch)),
            settings,
            reply_waiters: Arc::default(),
            trace_steps: orbital_core_base::sync::Mutex::default(),
            program_memo,
            memo_fronts: scheduler::memo_fronts(),
            answer_context: Arc::new(viewer_scope::RunContext::answering_host()),
            own_islands: rare::Rare::default(),
            entity_source,
            io,
            rows: entity_handler,
            mem,
            gpu: Arc::default(),
            introspect,
            sessions: Sessions {
                scratch_sessions: Arc::default(),
                anonymous: identity_session::anonymous_user(),
                anonymous_stamped: identity_session::anonymous_stamped(),
                ended_sessions,
            },
            session_lives,
            live_anonymous: Arc::default(),
            mount_ledger,
            view_records,
            inbound_views: Arc::default(),
            keyed_parks: Arc::default(),
            deadlines,
            run_refs: Default::default(),
            #[cfg(feature = "std")]
            schedule: RwLock::new(None),
            step_costs: (0..STEP_COST_SHARDS).map(|_| orbital_core_base::sync::Mutex::default()).collect(),
            dispatch_peaks: Arc::default(),
            dispatches_crashed: std::sync::atomic::AtomicUsize::new(0),
            unit_steps_peak: Arc::default(),
            first_runs: Default::default(),
            first_runs_left: std::sync::atomic::AtomicUsize::new(0),
            refusals: Arc::default(),
            heaviest_unit: Arc::default(),
            owner_runner: Arc::default(),
            here_runner: Arc::default(),
            self_ref,
            #[cfg(feature = "wire-drivers")]
            tls,
            i18n: Arc::default(),
            grants: Grants {
                #[cfg(feature = "std")]
                os_anchors: Arc::default(),
                #[cfg(feature = "std")]
                anchors_placed: Arc::default(),
                managed_credentials: Arc::default(),
                denials: Arc::default(),
            },
            deliveries: Arc::default(),
            lazy: Arc::default(),
            store_seeds: Arc::default(),
            ensure_retries: Arc::default(),
            presentation: Presentation {
                theme_mode: Arc::default(),
            },
            deferred_seq: Arc::default(),
            flights_opened: Arc::default(),
            postponed: PostponedMail::default(),
            dispatch_seq: Default::default(),
            records,
            guests,
            guest_seq: Arc::default(),
            renders,
        }
    }

    /// Tell the render store which entity types the kernel has written since it last heard, so the slots
    /// holding a row-set reference to them are repainted (EXEC-RENDER-3). Called before a render is recorded
    /// and before a repaint, so a slot painted after a write is not marked by it.
    fn flush_row_writes(&self) {
        let written = std::mem::take(&mut *self.rows.written.lock());
        if !written.is_empty() {
            self.renders.mark_rows_changed(&written);
        }
    }

    /// Set the current user.
    /// The client's host says whether it holds a credential: a client kernel decides an `access: authenticated`
    /// page's verdict from it until the server's identity frame lands (EXEC-ENDPOINT-3). Answers whether it changed.
    pub fn set_host_credential(&self, credential: page_circuit::HostCredential) -> bool {
        self.settings.host_credential.write().replace(credential) != Some(credential)
    }

    /// What [`Self::set_host_credential`] last said; `None` until the host says.
    pub fn host_credential(&self) -> Option<page_circuit::HostCredential> {
        *self.settings.host_credential.read()
    }

    pub fn set_dispatch_observer(
        &self,
        observer: Option<Arc<crate::dispatch_trace::DispatchObserver>>,
    ) {
        self.settings.trace_switch.want(false);
        self.settings.dispatch_observer.set(observer.clone());
        if let Some(observer) = observer {
            (observer.connect)(Arc::clone(&self.settings.trace_switch));
        }
    }

    /// Record every step's `@entity` after its effects next to the one it read at its start (propositions are judged
    /// on the pair). Off by default: it reads the row once more per step, and has no effect on what a step does.
    pub fn set_record_entity_after(&self, record: bool) {
        self.settings.record_entity_after
            .store(record, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn records_entity_after(&self) -> bool {
        self.settings.record_entity_after.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Carry each executed hop's effects on an answer's `transitions`. Off by default: the client fold and a guest's
    /// moves read only which trait ran which event from which state, and a boot's effects can run to tens of MB (P-049).
    pub fn set_hop_effects(&self, carry: bool) {
        self.settings.hop_effects.store(carry, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn hop_effects(&self) -> bool {
        self.settings.hop_effects.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The host's cost meter (EXEC-COST-1); without one, a cost scope measures nothing.
    pub fn set_cost_meter(&self, meter: Option<Arc<dyn orbital_core_base::cost::CostMeter>>) {
        #[cfg(target_arch = "wasm32")]
        if let Some(meter) = &meter {
            hop::install_clock(meter);
        }
        self.settings.cost_meter.set(meter);
    }

    /// Tag the JSON log lines this kernel's event steps write, on whatever thread runs them.
    pub fn set_log_tags(&self, tags: Option<serde_json::Map<String, serde_json::Value>>) {
        *self.settings.log_tags.write() = tags;
    }

    /// The draws this kernel's steps make come from the stream `seed` names (`program/open { drawSeed }`, EXEC-CONC-7).
    pub fn seed_draws(&self, seed: &str) {
        use sha2::Digest;
        self.io.seed_draws(sha2::Sha256::digest(seed.as_bytes()).into());
    }

    pub fn cost_meter(&self) -> Option<Arc<dyn orbital_core_base::cost::CostMeter>> {
        self.settings.cost_meter.get()
    }

    /// The bytes each of this kernel's tables holds (EXEC-COST-2).
    pub fn held_bytes(&self) -> Result<HeldTables, serde_json::Error> {
        let mut tables = self.held_into(&mut orbital_core_base::held::HeldBytes::default())?;
        tables.host = self.io.substrate_held();
        Ok(tables)
    }

    fn held_into(&self, held: &mut orbital_core_base::held::HeldBytes) -> Result<HeldTables, serde_json::Error> {
        let start = held.bytes();
        self.io.held(held);
        let rows = held.since(start);
        let start = held.bytes();
        self.records.each(|_, record| {
            for ((trait_name, entity), frame) in record.frames.iter() {
                held.raw((trait_name.capacity() + entity.capacity()) as u64);
                held.entity(frame);
            }
        });
        let frames = held.since(start);
        let start = held.bytes();
        for schema in self.program().schemas.values() {
            held.program(schema)?;
        }
        let program = held.since(start);
        let start = held.bytes();
        for guest in self.guests.read().values() {
            guest.kernel.held_into(held)?;
            guest.held_lazy(held)?;
            guest.snapshots.held(held)?;
            if let Some(source) = &guest.source {
                source.held(held);
            }
        }
        let guests = held.since(start);
        let arenas = self.mem.read().held_bytes();
        Ok(HeldTables { rows, frames, program, guests, arenas, host: 0 })
    }

    /// Get runtime statistics.
    pub fn stats(&self) -> RuntimeStats {
        let registered = self.program();
        RuntimeStats {
            registered_schemas: registered.schemas.len(),
            registered_traits: registered.trait_definitions.len(),
            active_instances: self.records.state_count(),
            cached_entities: self.entity_source.count(),
        }
    }

    /// Access the event bus.
    pub fn event_bus(&self) -> &SharedEventBus {
        &self.event_bus
    }

    /// The traits a client kernel mounts when it loads its program (`dispatchKernel.mount`).
    pub fn dispatch_kernel_mounts(&self) -> Vec<String> {
        self.program().dispatch_kernel.as_ref().map(|kernel| kernel.mount.clone()).unwrap_or_default()
    }

    /// Answer the `os/` asks this kernel makes with no journal in flight (a client role's) through `direct`
    /// ([`super::resumable::DirectOs`]); `None` leaves them unanswered.
    pub fn set_direct_os(&self, direct: Option<Arc<dyn super::resumable::DirectOs>>) {
        self.io.set_direct_os(direct);
    }

    /// Declare what the host's query push-down honours for `entity_type`. A host that declares nothing is
    /// never sent a query: the kernel lists the table and runs the query itself. An entity a store driver binds
    /// keeps what its driver declares: its rows never reach the host's store (EXEC-STORE-4).
    pub fn set_query_capabilities(&self, entity_type: &str, capabilities: QueryCapabilities) {
        if !self.io.store_bound(entity_type) {
            self.io.set_query_capabilities(entity_type, capabilities);
        }
    }

    /// What a fetch of `entity_type` may push down: the binding store driver's declaration, else the host's.
    pub fn query_capabilities(&self, entity_type: &str) -> Option<QueryCapabilities> {
        self.io.query_capabilities_of(entity_type)
    }

    /// Declare what the host's conditional writes honour for `entity_type`. A host that declares nothing is
    /// never sent `WriteRows`: the kernel reads the row, tests the policy and writes it itself. An entity a store
    /// driver binds keeps what its driver declares.
    pub fn set_write_capabilities(&self, entity_type: &str, capabilities: WriteCapabilities) {
        if !self.io.store_bound(entity_type) {
            self.io.set_write_capabilities(entity_type, capabilities);
        }
    }

    /// Access the entity source.
    pub fn entity_source(&self) -> &Arc<dyn EntitySource> {
        &self.entity_source
    }

    /// Access the effect executor.
    pub fn effect_executor(&self) -> &Arc<EffectExecutor> {
        &self.effect_executor
    }

    /// Access the config.
    pub fn config(&self) -> &KernelConfig {
        &self.config
    }
}

impl crate::kernel::Turn<'_> {
    /// `reference` resolved against the rows as they are now for the viewer of this thread's session: the ids that still match the
    /// reference's query and the viewer's `@read`, in the reference's order, a missing or hidden row omitted and
    /// `total` re-counted (Q6). The one resolver every renderer and the embedded API reach, so `@read` is applied
    /// here and nowhere else. A store that answers through the host (the server role) is reached in a dispatch.
    pub fn resolve_rows(&self, reference: &RowSetRef) -> Result<RowPage, String> {
        // It reads only the store and the session's identity, no owner's state: a plain store read on the caller's thread,
        // holding no owner's turn (P-058 L8).
        let viewer = self.arm_user_value(None, None).map_err(|fault| fault.into_kernel().to_string())?;
        let mut ctx = BindingContext::new();
        self.meter(&mut ctx);
        ctx.set_user(viewer);
        self.kernel().rows.resolve_rows(reference, &ctx)
    }
}

/// Build the completion `emit` for a `fetch` effect: on success, fire `emit.success`
/// carrying the fetched rows as `{ "data": [...] }` (so a `@payload.data`-bound table
/// renders); on failure, fire `emit.failure`. This is what advances a data-loading
/// trait from its `loading` state to its `loaded` state. Returns `None` when the fetch
/// was delegated/no-op (the real fetch — and its emit — happens in the other environment).
/// The `render-ui` effects among `results`, as `(slot, unresolved content, let scope)` in run order.
fn render_sources(results: &[EffectResult], scopes: &[(usize, orbital_core_eval::evaluator::context::LocalScope)]) -> Vec<RenderSource> {
    results
        .iter()
        .enumerate()
        .filter_map(|(index, er)| match &er.effect {
            Effect::RenderUi { slot, content } => Some((slot.clone(), content.clone(), scope_at(scopes, index).cloned())),
            _ => None,
        })
        .collect()
}

/// The `let` scope the result at `index` ran under, when it ran inside one.
fn scope_at(scopes: &[(usize, orbital_core_eval::evaluator::context::LocalScope)], index: usize) -> Option<&orbital_core_eval::evaluator::context::LocalScope> {
    scopes.iter().find(|(at, _)| *at == index).map(|(_, scope)| scope)
}

/// A `render-ui` as it ran: its slot, its unresolved content and the `let` scope it ran under.
type RenderSource = (String, Value, Option<orbital_core_eval::evaluator::context::LocalScope>);

/// `ctx` with `scope`'s `let` bindings in scope, for resolving an effect that ran under them.
fn scoped<'c>(ctx: &'c BindingContext, scope: Option<&orbital_core_eval::evaluator::context::LocalScope>) -> std::borrow::Cow<'c, BindingContext> {
    match scope {
        Some(scope) => std::borrow::Cow::Owned(ctx.with_local_scope(scope)),
        None => std::borrow::Cow::Borrowed(ctx),
    }
}

/// The unresolved `render-ui` effects of the transition that enters `state_name`.
fn state_render_sources(trait_def: &TraitDefinition, state_name: &str) -> Result<Vec<(String, Value)>, KernelError> {
    let Some(entering) = trait_def
        .state_machine
        .transitions
        .iter()
        .find(|t| t.to == state_name)
    else {
        return Ok(Vec::new());
    };
    let mut sources = Vec::new();
    for expr in entering.effects.iter().flatten() {
        if let Some(Effect::RenderUi { slot, content }) = orbital_core_base::effect_types::parse_effect(expr)? {
            sources.push((slot, content));
        }
    }
    Ok(sources)
}

/// The dispatch memory a leg carries for `trait_name`: none when the trait never reads it (EXEC-QUEUE-5), so a
/// delivery the host already sent is not posted back (G-CROSS-643).
fn dispatch_log_of(kernel: &RuntimeKernel, trait_name: &str, entry: &DeliveryEntry) -> Option<DispatchLog> {
    let reads = kernel
        .program()
        .trait_definitions
        .get(trait_name)
        .is_some_and(|def| def.reads_dispatch_memory());
    if !reads {
        return None;
    }
    (!entry.view.prev_events.is_empty() || !entry.view.prev_states.is_empty()).then(|| {
        DispatchLog {
            prev_events: entry
                .view
                .prev_events
                .iter()
                .filter_map(|d| DeliveryRecord::from_value(d))
                .collect(),
            prev_states: entry.view.prev_states.to_vec(),
        }
    })
}

/// A data effect on a browser-stored entity: a browser-run tick sends it as its `runTick` leg.
fn browser_data_effect(effect: &Effect, residence: &orbital_core_base::runs_on::Residence) -> bool {
    !orbital_core_base::runs_on::LegTouch::of_effect(effect, residence).server_work
}

/// Merge the Set-effect `set` fields into the `base` entity (read-modify-write).
/// Set fields override; untouched base fields are preserved. Used to PERSIST the
/// post-Set entity so a later re-render still sees every field (a partial replace-
/// write of only the Set-touched fields drops the rest and breaks
/// `@entity.<untouched-field>` on the next frame). Empty/Null `set` ⇒ `base`;
/// a non-object `set` with no base ⇒ `set` (first write).
/// The transition's `(set @entity.…)` writes so far, and `@entity` with them applied, kept in step
/// on every write so a later read in the same transition sees them without rebuilding the map
/// (JS twin: `EffectExecutor`'s bindings mirror).
struct PendingSets {
    sets: ValueMap,
    view: SharedEntity,
}

impl PendingSets {
    fn new(ctx: &BindingContext) -> Self {
        Self {
            sets: ValueMap::default(),
            view: ctx.entity.clone(),
        }
    }

    /// `ctx` with the earlier writes visible in `@entity`.
    fn apply<'a>(&self, ctx: &'a BindingContext) -> std::borrow::Cow<'a, BindingContext> {
        if self.sets.is_empty() {
            return std::borrow::Cow::Borrowed(ctx);
        }
        let mut c = ctx.clone();
        c.entity = self.view.clone();
        std::borrow::Cow::Owned(c)
    }

    fn insert(&mut self, field: Shared<String>, value: Value) {
        self.sets.insert(field.clone(), value.clone());
        if !self.view.set_field(field, value) {
            self.view = SharedEntity::from_value(Value::object(self.sets.clone()));
        }
    }
}

/// The declared field defaults of `def` as one object, `Null` when no field declares one.
/// A field's declared default as the value the field holds: a `bytes` field's default is written as base64 text and
/// held as bytes, so a row that writes its bytes back to the default reads as quiet (EXEC-STEP-1b).
pub(crate) fn field_default(field: &orbital_core_base::schema::types::FieldDefinition) -> Option<Value> {
    if crate::entity_access::defaults_to_now(field) {
        return None;
    }
    Some(typed_default(field, sexpr_to_value(field.default.as_ref()?)))
}

/// A declared default read by its field's type at every depth: a `bytes` field's text is its base64, in a record or a list too.
fn typed_default(field: &orbital_core_base::schema::types::FieldDefinition, declared: Value) -> Value {
    match (&field.field_type, declared) {
        (orbital_core_base::schema::types::FieldType::Bytes, Value::String(text)) => {
            match orbital_core_base::codec::base64_decode(&text) {
                Ok(bytes) => Value::bytes(bytes),
                Err(_) => Value::String(text),
            }
        }
        (_, Value::Object(map)) if field.properties.is_some() => {
            let mut out: orbital_core_base::value::ValueMap = (*map).clone();
            for (name, def) in field.properties.as_deref().into_iter().flatten() {
                if let Some(slot) = out.get_mut(name.as_str()) {
                    *slot = typed_default(def, std::mem::take(slot));
                }
            }
            Value::object(out)
        }
        (_, Value::Array(items)) if field.items.is_some() => match field.items.as_deref() {
            Some(item) => Value::array(items.view().iter().map(|value| typed_default(item, value.into_owned())).collect::<Vec<_>>()),
            None => Value::Array(items),
        },
        (_, value) => value,
    }
}

fn declared_defaults(def: &EntityDefinition) -> Value {
    let defaults: ValueMap = def
        .fields
        .iter()
        .filter_map(|f| Some((f.name.clone()?.into(), field_default(f)?)))
        .collect();
    if defaults.is_empty() {
        Value::Null
    } else {
        Value::object(defaults)
    }
}

#[cfg(test)]
fn merge_entity(base: &Value, set: &Value) -> Value {
    SharedEntity::from_value_ref(base)
        .merged(&SharedEntity::from_value_ref(set))
        .to_value()
}

/// `@pages`: the root pages of a program's orbitals that declare a nav `@label`, deduped by path, in
/// orbital order, as `{ href, label, icon?, roles? }`. A page reference (resolved before it reaches a
/// stage) and a `:param` page are not entries. Twin of `appNavItems` in `@almadar/runtime`
/// `render-sigils.ts`; empty when there is none.
fn app_nav_items(schema: &OrbitalSchema) -> Vec<Value> {
    orbital_core_base::schema::types::nav_entries(schema.orbitals.iter().flat_map(|orbital| orbital.pages.iter().flatten()))
        .into_iter()
        .map(|entry| {
            let mut item = ValueMap::from_iter([
                ("href".into(), Value::string(entry.href)),
                ("label".into(), Value::string(entry.label)),
            ]);
            if let Some(icon) = entry.icon {
                item.insert("icon".into(), Value::string(icon));
            }
            if let Some(roles) = entry.roles {
                item.insert("roles".into(), Value::Array(roles.into_iter().map(Value::string).collect()));
            }
            Value::object(item)
        })
        .collect()
}

/// The app-wide `@pages` after registering another program: earlier entries first, a later entry whose
/// path is already listed dropped. The empty list while no program declares one.
fn merge_nav_items(current: &Value, added: Vec<Value>) -> Value {
    let mut items = current.as_list().map(|list| list.to_vec()).unwrap_or_default();
    let href = |item: &Value| {
        item.get_path("href").as_deref()
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let mut listed: std::collections::HashSet<String> = items.iter().filter_map(href).collect();
    items.extend(
        added
            .into_iter()
            .filter(|item| href(item).is_some_and(|h| listed.insert(h))),
    );
    Value::array(items)
}

use super::callsite_capture;
use super::relations;
use super::resumable;
use super::row_query;

mod source_handler;
mod registration;
#[cfg(feature = "wire-drivers")]
mod conn_actor;
#[cfg(feature = "wire-drivers")]
mod tls_sockets;
#[cfg(feature = "wire-drivers")]
pub use tls_sockets::TlsCompletion;
#[cfg(feature = "wire-drivers")]
pub(crate) use tls_sockets::SocketLeg;
pub mod lazy;
#[cfg(feature = "std")]
pub mod mount_barrier;
mod dispatch;
mod ticks;
mod dispatch_own;
pub use ticks::TickRow;
mod awaited;
mod client_leg;
pub mod request;
mod request_order;
#[cfg(test)]
mod request_tests;
mod frames;
pub(crate) mod frame_table;
mod cascade;
mod framed_answer;
mod keyed_rows;
mod step_effects;
mod host_effects;
pub(crate) mod drawing;
mod repaint;
mod viewer_scope;
mod row_gate;
pub(crate) mod deleted_rows;
mod live;
pub use live::{live_boot_id, AnonymousLiveStream, HostRan, LiveFrame, LiveFrames, LiveStream, RunViewer, SENT_KEPT};
mod session_life;
mod session_grant;
mod identity_session;
mod theme_session;
mod locale_session;
mod mem_table;
mod audio_decode;
mod ffi_call;
mod gpu_call;
mod completion_route;
pub use completion_route::DeliveredCompletion;
mod kernel_introspect;
mod kernel_index_tables;
pub use mem_table::SharedArena;
mod mount_ledger;
mod mounted_tree;
mod view_record;
mod browser_reads;
mod deadlines;
#[cfg(feature = "std")]
pub use deadlines::HostWake;
pub mod owners;
mod here_runner;
pub mod process_drive;
pub use process_drive::{Answering, AskId};
pub(crate) mod process;
pub mod viewer_dispatch;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub mod trait_compiler;
pub(crate) mod scheduler;
#[cfg(feature = "std")]
pub mod schedule;
pub use view_record::{client_fold, FrameWrite, FramesApplied, FramesResync, FRAMES_PROTOCOL_LOG, PROGRAM_SESSION};
pub(crate) use view_record::ByResidence;
pub use client_leg::MountPlan;
pub(crate) use client_leg::{ClientFire, FoldDeliveries};
pub(crate) use session_life::{NextRequest, NumberedRequest};
pub use session_life::{RequestSession, SessionActive, SessionEnded, SessionPending, SessionStream};
mod program_queries;
pub mod page_circuit;
pub mod contract_query;
mod dispatch_scope;
mod armed_table;
mod values;
mod config_forward;
mod effect_bindings;
mod completion;
pub(crate) mod row_intake;
pub mod load_check;
use source_handler::*;
use dispatch_scope::*;
use values::*;
#[cfg(test)]
use config_forward::*;
use effect_bindings::*;
use completion::*;
pub(crate) use completion::reads_root;
pub use dispatch_scope::LocaleGuard;
pub use identity_session::HostViewer;
pub use identity_session::SessionViewerWire;
pub(crate) use identity_session::ReplayIdentity;
pub use viewer_scope::{OpId, SessionEntry, Turn, TurnFrame};
pub use hop::{
    DeclaredBy, DeclaredKind, HopBatch, HopDropped, HopFeed, HopKind, HopOutcome, HopProcess, HopProcessKind, HopReason,
    HopSubscription, TraceHop,
};
pub(crate) use viewer_scope::addresses;
pub use values::already_delivered_from;
pub(crate) use values::sexpr_to_value;

#[cfg(test)]
mod navigate_options_tests;

#[cfg(test)]
mod call_key_tests;

#[cfg(test)]
mod merge_entity_tests;

#[cfg(test)]
mod config_forward_tests;

/// `EmbedIndex::build` in isolation — no kernel/dispatch involved, just the
/// `trait_embed_ids` (child id) -> ancestor-chain (names) inversion.
#[cfg(test)]
mod embed_index_tests;

/// §158 reproduction + regression: the kernel-side twin of the JS runtime's
/// `TraitScopeProvider` embed-emit bubble (R-EMBEDDED-EMIT-BUBBLE), verified
/// through real `RuntimeKernel::dispatch` calls (not just `EmbedIndex` in
/// isolation).
#[cfg(test)]
mod embed_bubble_dispatch_tests;

/// §B3 client role: `dispatch_with_server_leg` / `snapshot_trait` /
/// `restore_trait` / `apply_server_response` / `already_delivered_from`.
#[cfg(test)]
mod client_dispatch_tests;

#[cfg(test)]
mod theme_mode_tests;

#[cfg(test)]
mod mount_lifecycle_tests;

#[cfg(test)]
mod host_entity_tests;

#[cfg(test)]
mod fetch_payload_tests;

#[cfg(test)]
mod set_eval_failure_tests;

#[cfg(test)]
mod cost_tests;

#[cfg(test)]
mod step_budget_tests;

/// One unit's step budget on this thread (EXEC-EVAL-13): its peak is kept when it ends, and one that failed on its
/// budget is logged at error level.
pub(crate) struct UnitStepScope<'a> {
    kernel: &'a RuntimeKernel,
    steps: orbital_core_eval::evaluator::steps::UnitSteps,
    trait_name: &'a str,
    event: &'a str,
    entity_id: &'a str,
}

impl<'k> crate::kernel::Turn<'k> {
    /// Start the unit of `trait_name` handling `event` on `entity_id` with the kernel's step budget, on this run's meter.
    pub(crate) fn enter_unit_steps<'a>(&self, trait_name: &'a str, event: &'a str, entity_id: &'a str) -> UnitStepScope<'a>
    where
        'k: 'a,
    {
        let kernel = self.kernel();
        UnitStepScope {
            kernel,
            steps: self.steps().enter(kernel.config.step_budget, trait_name, event),
            trait_name,
            event,
            entity_id,
        }
    }
}

impl RuntimeKernel {

    /// Hands `trait_name` to the island compiler on its first step; one atomic read once every trait has stepped, or
    /// when no compiler was installed at registration.
    pub(crate) fn trait_first_step(&self, trait_name: &str) {
        if self.first_runs_left.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        let mut held = self.first_runs.lock();
        let run = held.remove(trait_name);
        self.first_runs_left.store(held.len(), std::sync::atomic::Ordering::Relaxed);
        drop(held);
        if let Some(run) = run {
            run.fire();
        }
    }

    /// The most steps one unit of the program took.
    pub(crate) fn unit_steps_peak(&self) -> u64 {
        self.unit_steps_peak.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The steps, trait and event of the heaviest unit the program ran.
    #[cfg(test)]
    pub(crate) fn heaviest_unit(&self) -> (u64, String, String) {
        self.heaviest_unit.lock().clone()
    }
}

impl Drop for UnitStepScope<'_> {
    fn drop(&mut self) {
        let used = self.steps.used();
        if used > self.kernel.unit_steps_peak.load(std::sync::atomic::Ordering::Relaxed)
            && used > self.kernel.unit_steps_peak.fetch_max(used, std::sync::atomic::Ordering::Relaxed)
        {
            let mut heaviest = self.kernel.heaviest_unit.lock();
            if used > heaviest.0 {
                heaviest.0 = used;
                heaviest.1.clear();
                heaviest.1.push_str(self.trait_name);
                heaviest.2.clear();
                heaviest.2.push_str(self.event);
                tracing::info!(
                    target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                    trait_name = %self.trait_name,
                    event = %self.event,
                    steps = used,
                    "kernel: heaviest unit so far"
                );
            }
        }
        if self.steps.exceeded() {
            tracing::error!(
                target: orbital_core_base::logging::ns::RUNTIME_KERNEL,
                trait_name = %self.trait_name,
                event = %self.event,
                entity_id = %self.entity_id,
                steps = used,
                budget = self.steps.budget(),
                "kernel: unit exceeded its step budget and failed"
            );
        }
    }
}

#[cfg(test)]
mod trace_steps_tests;

const STEP_COST_SHARDS: usize = 64;

/// One shard of step costs: place, then trait, then event, to (count, wall nanoseconds).
type StepCostShard = std::collections::HashMap<Option<usize>, std::collections::HashMap<String, std::collections::HashMap<String, (u64, u64)>>>;

/// What [`RuntimeKernel::held_bytes`] answers: the bytes of each table, every shared allocation counted once across
/// all of them (a guest's tables count toward `guests`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeldTables {
    pub rows: u64,
    pub frames: u64,
    pub program: u64,
    pub guests: u64,
    pub arenas: u64,
    /// What the substrate host keeps outside the kernel (its reopen cache of resolved programs); the same for every kernel of the process.
    pub host: u64,
}

/// An open cost scope on a run's scratch; scopes nest and the last one out closes it.
pub struct CostScope(Arc<run_scratch::RunScratch>);

impl Drop for CostScope {
    fn drop(&mut self) {
        self.0.cost.close();
    }
}

impl crate::kernel::Turn<'_> {
    /// Measure every step and authored effect of the run this turn steps in, and of the runs it starts, until the guard drops
    /// (EXEC-COST-1).
    pub fn cost_scope(&self) -> CostScope {
        let scratch = self.scratch();
        scratch.cost.open();
        CostScope(scratch)
    }

    /// This turn with every step and authored effect of the runs it starts measured (EXEC-COST-1).
    pub fn measured(self) -> Self {
        self.measure();
        self
    }

    /// Measure every step and authored effect of the runs this turn starts (EXEC-COST-1).
    pub fn measure(&self) {
        self.scratch().cost.open();
    }

    /// A reading for a step or effect starting now, when its run is measured and the host gave a meter.
    pub(crate) fn cost_begin(&self) -> Option<orbital_core_base::cost::CostStart> {
        if !self.scratch().cost.is_open() {
            return None;
        }
        self.kernel().settings.cost_meter.get().map(orbital_core_base::cost::CostStart::begin)
    }

    /// Where the notice list of this turn's run stands as a measured step starts.
    pub(crate) fn cost_notice_mark(&self, started: &Option<orbital_core_base::cost::CostStart>) -> usize {
        if started.is_none() {
            return 0;
        }
        self.scratch().cost.mark()
    }

    /// The notices a measured step recorded since `mark`, removed from the list.
    pub(crate) fn cost_notices_since(&self, mark: usize) -> Vec<String> {
        self.scratch().cost.since(mark)
    }
}

#[cfg(test)]
mod suspend_log_tests;

#[cfg(test)]
mod set_object_literal_tests;

#[cfg(test)]
mod circuit_step_tests;

#[cfg(test)]
mod os_grants_tests;

/// A stateless host forks the registered program for every request (EXEC-DIST-5), so a fork shares the program
/// rather than copying it: eight concurrent forks of project-friday each deep-copied it, ~90 MB of wasm heap a fork,
/// and the first such burst took minutes (G-UI-107).
#[cfg(test)]
mod fork_shares_program_tests;

#[cfg(test)]
mod program_context_metadata_tests;

#[cfg(test)]
mod endpoint_mount_tests;

#[cfg(test)]
mod failure_names_tests {
    use super::page_circuit::HostCredential;
    use super::take_awaiting_sidecar;
    use orbital_core_base::json_value::from_json_value;
    use super::{KernelConfig, KernelError, RuntimeKernel};
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::failure::FailureKind;
    use std::sync::Arc;

    fn client() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Client, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER))
    }

    #[test]
    fn a_set_host_credential_is_read_back() {
        let kernel = client();
        kernel.set_host_credential(HostCredential::Held);
        assert_eq!(kernel.host_credential(), Some(HostCredential::Held));
    }

    #[test]
    fn control_no_credential_reads_none() {
        assert_eq!(client().host_credential(), None);
    }

    #[test]
    fn the_awaiting_sidecar_read_refuses_a_non_list() {
        for sidecar in [serde_json::json!("A"), serde_json::json!(["A", 1])] {
            let payload = from_json_value(&serde_json::json!({ "_awaitingInit": sidecar })).unwrap();
            assert!(matches!(take_awaiting_sidecar(payload), Err(KernelError::PayloadInvalid(_))));
        }
    }

    #[test]
    fn control_the_awaiting_sidecar_read_takes_a_list_of_names() {
        let payload = from_json_value(&serde_json::json!({ "_awaitingInit": ["A"] })).unwrap();
        let (rest, awaiting) = take_awaiting_sidecar(payload).unwrap();
        assert!(rest.is_null());
        assert_eq!(awaiting, Some(std::collections::HashSet::from(["A".to_string()])));
    }

    #[test]
    fn failures_once_named_by_text_map_through_the_one_table() {
        let cases = [
            (KernelError::InvalidResponse("x".into()), "INVALID_RESPONSE", 502, FailureKind::Invalid),
            (KernelError::TickNotFound { trait_name: "T".into(), tick: "t".into() }, "TICK_NOT_FOUND", 404, FailureKind::NotFound),
            (KernelError::ProcessNotFound { trait_name: "T".into(), entity_id: "r".into() }, "PROCESS_NOT_FOUND", 404, FailureKind::NotFound),
            (KernelError::SelfWait("w".into()), "DISPATCH_NO_REPLY", 500, FailureKind::Failed),
            (KernelError::ProcessBusy { process: "Program".into() }, "DISPATCH_REFUSED", 503, FailureKind::Unavailable),
        ];
        for (error, code, status, kind) in cases {
            assert_eq!((error.refusal().code, error.refusal().status, error.failure()), (code, status, kind), "{error}");
        }
    }
}

#[cfg(test)]
mod page_delivery_tests;
