//! Runtime kernel — canonical runtime lifecycle for Orbital applications.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::dispatch_memory::{DispatchMemory, DispatchView};
use super::embed_index::EmbedIndex;
use super::entity_access::{
    apply_read_access, scope_fetched_rows, EntityAccessPolicies, EntityAccessTable,
};
use super::entity_source::{EntitySource, QueryAnswer};
use super::listener::{ListenerManager, TriggerCallback};
use super::process_result::{
    DeliveryEntry, EffectRun, EffectRunStatus, EntitySummary, OrbitalDetail, OrbitalInfo,
    null_payload, store_row_id, ProcessEventResult, RuntimeStats, RUNTIME_SINGLETON,
};
use super::render_store::RenderStore;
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
use crate::effects::executor::{EffectExecutor, FetchHandler, FetchPage, PersistenceHandler};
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
    nearest_rows, RowNearest, RowOrder, RowPredicate, RowQuery, RowSetRef, RowTotalMode,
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
use orbital_core_eval::state_machine::manager::StateMachineManager;
use orbital_core_eval::state_machine::types::{EventPayload, TraitState};
use orbital_core_eval::util::visit_key::DispatchVisits;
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

    /// A call carrying the turn of a dispatch parked holding the lane (EXEC-CONC-0): it would wait on itself
    /// forever, so it is refused until that dispatch is resumed or its continuation dropped.
    #[error("dispatch #{ticket} ({event}) is parked holding the dispatch lane under this turn; resume or drop it before starting another dispatch")]
    LaneHeldByParkedDispatch { ticket: u64, event: String },

    /// The program carries no type-contract stamp (`resolved` / `typeContractVersion`), so it was never resolved
    /// under the contract this kernel checks values by.
    #[error("program '{program}' carries no type-contract stamp; resolve it again from source")]
    UnresolvedProgram { program: String },

    /// A lazy orbital could not be loaded when a request or event reached it (EXEC-LOAD-2).
    #[error("lazy orbital `{orbital}` could not be loaded: {reason}")]
    LazyLoad { orbital: String, reason: String },

    /// The installed language data cannot answer a lookup a step needs (an operator table older than this orb).
    #[error("{code}: {0}", code = .0.code())]
    LanguageData(#[from] orbital_core_base::language_data::LanguageDataError),

    /// A viewer's dispatch nested in place would have had to call another owner (EXEC-CONC-10, owner 2026-11-30 Q2).
    #[error("{0}")]
    NestedCrossing(owners::NestedCrossing),

    /// The program failed its check at load under `LoadCheck::Enforce` (EXEC-LOAD-3): nothing of it was loaded.
    #[error("{0}")]
    LoadRefused(Box<load_check::LoadRefusal>),
}

pub mod agent_ports;
mod guests;
mod reply_wait;
pub mod guest_hosting;
pub use guests::{GuestSession, GuestTicks};
pub(crate) use identity_session::{RunIdentity, RunIdentityGuard};
pub(crate) use guests::run_session as run_guest_session;
mod guest_controls;
pub mod dispatch_run;
pub(crate) mod envelope;
pub mod inbound;
pub(crate) mod lane;
pub(crate) mod store_park;
pub(crate) mod call;
pub use lane::LaneTurn;
pub mod resolve_run;
pub(crate) use dispatch_run::Fault;

/// Circuit breaker for one dispatch's cross-trait worklist; twin of the JS `CROSS_TRAIT_CASCADE_CAP`.
pub const CROSS_TRAIT_CASCADE_CAP: usize = 2000;

/// The hard bound on one dispatch's deliveries in total, across every settle pass (EXEC-QUEUE-4, EXEC-CONC-2).
pub const CROSS_TRAIT_DISPATCH_CAP: usize = 1_000_000;

/// One queued delivery: the trait it reaches, the event it triggers there, and what `@event` reads.
struct CascadeItem {
    trait_name: String,
    event: String,
    /// Shared across one fan-out's targets (G-ORBITAL-CORE-051); a delivery copies it only when processed.
    payload: Arc<Value>,
    /// The digest of `payload` shared by one fan-out's targets, filled by the first delivery that visits.
    payload_digest: Option<Arc<std::sync::OnceLock<u128>>>,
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
    /// The reply or failure an effect's completion fired: a distinct delivery, never skipped as a repeat.
    completion: bool,
    /// A listener's `per` clause, evaluated against `source_payload` when the delivery is processed.
    listen_key: Option<ListenKey>,
    /// The row this delivery steps: the evaluated `per` key, or the row of the step that queued it.
    row: Option<String>,
}

impl CascadeItem {
    fn payload_digest(&self) -> u128 {
        match &self.payload_digest {
            Some(cell) => *cell.get_or_init(|| orbital_core_eval::util::visit_key::payload_digest(&self.payload)),
            None => orbital_core_eval::util::visit_key::payload_digest(&self.payload),
        }
    }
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
    composed_with: Value,
    /// Walking through a child that was not repainted: its children keep the payload they were last composed with.
    keep_composed: bool,
    /// The children this walk has repainted, shared by every job of one walk.
    visited: Arc<orbital_core_base::sync::Mutex<HashSet<String>>>,
}

/// In which session a dispatch runs and who that session is: each request thread's session, each session's bound
/// identity, and the sessions that have ended.
struct Sessions {
    /// The session a request's thread dispatches in (set by [`SessionGuard`]): a frame belongs to the session whose
    /// dispatch made it (EXEC-DIST-9). A thread with none is in the program session.
    session_by_thread: Arc<RwLock<HashMap<orbital_core_base::sync::ThreadKey, Arc<str>>>>,
    /// The session whose dispatch asked for the program-session step this thread is running; absent outside one.
    asker_by_thread: Arc<RwLock<HashMap<orbital_core_base::sync::ThreadKey, Arc<str>>>>,
    /// Threads stepping work that belongs to no viewer: a store driver's run (EXEC-STORE-4) and a tick in the program
    /// session (EXEC-IDENTITY-1). `@user` there is the anonymous viewer whichever session holds an identity (set by
    /// [`SeamGuard`](dispatch_scope::SeamGuard)).
    seam_threads: Arc<RwLock<HashSet<orbital_core_base::sync::ThreadKey>>>,
    scratch_sessions: Arc<std::sync::atomic::AtomicU64>,
    /// `@user` of a session with no bound identity.
    anonymous: Value,
    /// Each session that took part in the identity effects, and who it is now (EXEC-IDENTITY-1). The program session
    /// is the empty key. Freed with the session.
    identities: Arc<RwLock<HashMap<String, identity_session::IdentityBinding>>>,
    /// Each session's theme key bound by `theme/set` (G-CROSS-395); the program session is the empty key. Freed with
    /// the session.
    themes: Arc<RwLock<HashMap<String, Arc<str>>>>,
    /// Each session's locale bound by `locale/set` (G-CROSS-941); the program session is the empty key. Freed with
    /// the session.
    locales: Arc<RwLock<HashMap<String, Arc<str>>>>,
    /// Each session's page, opened by its last route mount (EXEC-DIST-15). Freed with the session.
    pages: Arc<RwLock<HashMap<String, dispatch_scope::SessionPage>>>,
    /// Sessions whose states and frames were freed (EXEC-DIST-9); a request but a mount to one is refused. Never pruned.
    ended_sessions: Arc<RwLock<HashMap<String, session_life::EndedSession>>>,
}

/// A trait never receives a routed event before its own lifecycle event
/// (INIT/LOAD/$MOUNT) has run on the current mount: a delivery reaching a
/// mounted-but-not-yet-initialized trait is held and re-enqueued right after
/// that trait's lifecycle step. JS twin: `evaluation/mount-lifecycle.ts`.
#[derive(Default)]
struct MountLifecycle {
    /// Each session's mount, shared with the owner kernels and dropped with the session.
    sessions: SessionMounts,
    /// A route mount's `$MOUNT` work is running: it precedes every seed's lifecycle step (EXEC-SEED-7), so nothing is held.
    announcing: bool,
}

/// Every session's mount by its session (`None` is the program session): one session's mount never moves what another
/// session's traits receive.
type SessionMounts = Arc<RwLock<HashMap<Option<Arc<str>>, SessionMount>>>;

/// One session's mount: the traits awaiting their lifecycle event and the deliveries held for them.
#[derive(Default)]
struct SessionMount {
    awaiting: HashSet<String>,
    held: HashMap<String, Vec<CascadeItem>>,
}

impl MountLifecycle {
    fn holds(&self, session: &Option<Arc<str>>, item: &CascadeItem) -> bool {
        !self.announcing
            && !orbital_core_base::events::is_bus_excluded_event(&item.event)
            && self.sessions.read().get(session).is_some_and(|mount| mount.awaiting.contains(&item.trait_name))
    }

    /// Hold `item` in `session`'s mount; answers it back when its trait no longer awaits its lifecycle event.
    fn hold(&self, session: &Option<Arc<str>>, item: CascadeItem) -> Option<CascadeItem> {
        if !self.holds(session, &item) {
            return Some(item);
        }
        let mut sessions = self.sessions.write();
        match sessions.get_mut(session) {
            Some(mount) if mount.awaiting.contains(&item.trait_name) => {
                mount.held.entry(item.trait_name.clone()).or_default().push(item);
                None
            }
            _ => Some(item),
        }
    }

    fn sync(&self, session: Option<Arc<str>>, awaiting: HashSet<String>, lifecycle_targets: &[&str]) -> Vec<CascadeItem> {
        self.sessions.write().entry(session).or_default().sync(awaiting, lifecycle_targets)
    }

    fn release_after(&self, session: &Option<Arc<str>>, trait_name: &str, event: &str) -> Vec<CascadeItem> {
        if !orbital_core_base::events::is_bus_excluded_event(event)
            || !self.sessions.read().get(session).is_some_and(|mount| mount.awaiting.contains(trait_name))
        {
            return Vec::new();
        }
        self.sessions.write().get_mut(session).map(|mount| mount.release_after(trait_name, event)).unwrap_or_default()
    }

    fn awaits(&self, session: &Option<Arc<str>>, trait_name: &str) -> bool {
        self.sessions.read().get(session).is_some_and(|mount| mount.awaiting.contains(trait_name))
    }

    fn holds_row(&self, session: &Option<Arc<str>>, trait_name: &str, row: &str) -> bool {
        self.sessions
            .read()
            .get(session)
            .and_then(|mount| mount.held.get(trait_name))
            .is_some_and(|held| held.iter().any(|i| i.row.as_deref() == Some(row)))
    }

    /// The held deliveries and the awaiting traits, summed over every session.
    fn counts(&self) -> (usize, usize) {
        self.sessions.read().values().fold((0, 0), |(held, awaiting), mount| {
            (held + mount.held.values().map(Vec::len).sum::<usize>(), awaiting + mount.awaiting.len())
        })
    }
}

impl SessionMount {
    /// A server host follows the client's mount: `awaiting` is what the client
    /// still awaits when it posts. Held deliveries for a trait the client has
    /// since initialized are released (its INIT may never reach this host),
    /// except the request's own lifecycle target, held until its step runs.
    fn sync(&mut self, awaiting: HashSet<String>, lifecycle_targets: &[&str]) -> Vec<CascadeItem> {
        let mut next = awaiting;
        for t in lifecycle_targets {
            if self.awaiting.contains(*t) {
                next.insert(t.to_string());
            }
        }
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

/// Split a leg payload's `_awaitingInit` sidecar (the client's mount) from the payload proper.
fn take_awaiting_sidecar(payload: Value) -> (Value, Option<HashSet<String>>) {
    let Value::Object(mut map) = payload else {
        return (payload, None);
    };
    let awaiting = map.shift_remove("_awaitingInit").map(|v| {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    });
    let payload = if map.is_empty() && awaiting.is_some() {
        Value::Null
    } else {
        Value::Object(map)
    };
    (payload, awaiting)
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

fn listen_guard_passes(
    guard: &SExpression,
    source_payload: &Value,
    from: &str,
    config: Value,
    view: &DispatchView,
) -> bool {
    let mut ctx = BindingContextBuilder::new()
        .payload(source_payload.clone())
        .state(Value::string(from.to_string()))
        .build();
    ctx.from_state = Some(std::sync::Arc::from(from));
    ctx.set_config(config);
    view.apply(&mut ctx);
    matches!(Evaluator::new().evaluate_guard(guard, &ctx), Ok(true))
}

/// What the in-flight dispatch and its running step hold: the one `now` stamp, the viewer locale, and the
/// trait, follow-on flag and frame its call sites are stamped with.
struct StepScope {
    /// The in-flight dispatch's one `now` stamp; set by the outermost entry, reused by nested steps.
    dispatch_now: Arc<RwLock<Option<f64>>>,
    /// The in-flight dispatch's viewer locale (`EventRequest.locale`), held by a [`LocaleGuard`].
    dispatch_locale: Arc<RwLock<Option<String>>>,
    /// The trait whose effects are running and whether its step is a follow-on of the dispatch:
    /// what a `call-service` is stamped with.
    step_site: Arc<RwLock<Option<(String, bool)>>>,
    /// The frame the step in `step_site` runs on, for the call sites it creates.
    step_frame: Arc<RwLock<Option<String>>>,
    /// The `let` scope each `render-ui` of the running step ran under, by its position in the step's results.
    render_scopes: Arc<RwLock<Vec<(usize, orbital_core_eval::evaluator::context::LocalScope)>>>,
    /// The identity change the running step made (session key, binding): applied when the step commits and dropped
    /// when it suspends or fails, so a replayed step starts from the identity the first attempt started from.
    identity_change: RwLock<Option<(String, identity_session::IdentityBinding)>>,
    /// The theme change the running step made (session key, bound key or `None` for cleared), settled with the step
    /// like `identity_change`.
    theme_change: RwLock<Option<(String, Option<Arc<str>>)>>,
    /// The locale the running step bound (session key, locale), settled with the step like `theme_change`.
    locale_change: RwLock<Option<(String, Arc<str>)>>,
    /// The step's working copy of the `mem/*` table, cloned from the committed one on its first `mem/*` effect and
    /// swapped in when the step commits (EXEC-METAL-4); shared with the reads the step's expressions make.
    mem_change: Arc<RwLock<Option<mem_table::MemTable>>>,
    /// The `kernel/queue-front|back` directives the running step staged (event, to the front): applied to the worklist
    /// after the step, dropped when it does not commit.
    queue_directives: RwLock<Vec<(String, bool)>>,
    /// What an isolated step asked of the worklist, kept for `kernel/step`'s answer: its caller holds the worklist.
    isolated_directives: RwLock<Vec<(String, bool)>>,
    /// Deliveries a viewer's dispatch made to a trait of an orbital whose every page is a protocol endpoint: taken into
    /// the run after each unit and stepped in the program session once the viewer's own work is done (EXEC-DIST-9).
    program_inbox: RwLock<VecDeque<CascadeItem>>,
    /// Deliveries a program-session step made for a viewer (its asker) to a trait that has one instance per session: taken
    /// into the run after each unit and stepped in the asker's session (EXEC-DIST-9, owner ruling 2026-11-25).
    asker_inbox: RwLock<VecDeque<CascadeItem>>,
    /// The origin of the dispatch whose unit this kernel is running, `None` between units: the running kernel's own,
    /// never another owner's.
    held_origin: RwLock<Option<envelope::Origin>>,
}

/// What the registered programs present with: their theme presets, the viewer's light/dark mode, and the root nav
/// entries `@pages` resolves to.
struct Presentation {
    /// The theme presets the registered programs carry (`themeDefinitions`,
    /// written by `orb` when it compiles a program) — the kernel has no
    /// filesystem access at runtime. Additive across registrations.
    theme_presets: Arc<RwLock<ThemePresets>>,
    /// The kernel's tracked light/dark toggle, independent of what a
    /// declared theme's key suffix says — `@currentTheme` resolution honors
    /// this over the declared suffix when EXPLICITLY set via
    /// `set_theme_mode`. `None` (never set) lets `resolve_theme` fall back
    /// to the declared theme key's own suffix instead of silently forcing
    /// Light (§157/C7 `theme-declaration`: a `-dark` key must not be
    /// overridden by an ambient default no one asked for).
    theme_mode: Arc<RwLock<Option<ThemeMode>>>,
    /// `@pages`: the app's root nav entries over every registered program; the empty list while none
    /// declares a labeled root page (LOLO "Nav entries").
    nav_pages: Arc<RwLock<Value>>,
}

/// The registered programs as the kernel looks them up: each program's schema, where each trait lives and its
/// definition, and each entity's definition, defaults, access policies and embedded rows.
struct Registry {
    /// Shared with every fork (EXEC-DIST-5): a registration replaces the entry, never mutates it.
    schemas: Arc<RwLock<Arc<HashMap<String, Arc<OrbitalSchema>>>>>,
    /// `program/self`'s value per registered program, held with the schema it was made from: a registration that
    /// replaces the schema makes the entry stale, and the next read rebuilds it.
    program_values: Arc<RwLock<HashMap<String, (Arc<OrbitalSchema>, Value)>>>,
    /// Trait name to the schema and orbital index that declare it, rebuilt on every registration.
    trait_homes: Arc<RwLock<Arc<HashMap<String, (String, usize)>>>>,
    /// The traits of orbitals whose every page is a protocol endpoint (EXEC-ENDPOINT-5): the server's, so a client
    /// session's view record never holds their frames. Rebuilt with `trait_homes`.
    endpoint_traits: Arc<RwLock<Arc<HashSet<String>>>>,
    /// The traits mounted on a `boot` endpoint and on no other page: mounted for the program's life with one instance,
    /// in the program session, whichever session's dispatch delivers to them (EXEC-DIST-9). Rebuilt with `trait_homes`.
    boot_traits: Arc<RwLock<Arc<HashSet<String>>>>,
    /// The traits mounted on a server endpoint (`boot`, `http`, `stdio`: a protocol whose side is not the client's) and on
    /// no client page: their keyed rows are owners a scheduler runs (EXEC-CONC-10). Rebuilt with `trait_homes`.
    server_endpoint_traits: Arc<RwLock<Arc<HashSet<String>>>>,
    trait_definitions: Arc<RwLock<Arc<HashMap<String, Arc<TraitDefinition>>>>>,
    /// Each trait's embedded children (`@trait.X` in its config or state machine), read once when it registers;
    /// a definition never changes after registration, so a dispatch never re-walks it.
    embedded_trait_refs: Arc<RwLock<Arc<HashMap<String, Arc<Vec<String>>>>>>,
    /// Every registered inline `EntityDefinition`, keyed by entity name —
    /// populated additively alongside `entity_policies` in `register_schema`
    /// (same loop, same inline-only/additive-across-registrations contract).
    /// Policy and residence readers resolve a trait's linked entity here;
    /// `DispatchMode` never does (it is the trait's declared `dispatch`).
    entity_definitions: Arc<RwLock<Arc<HashMap<String, Arc<EntityDefinition>>>>>,
    /// Each entity type's declared field defaults as one object (`Null` when none), built when the
    /// schema registers; `read_trait_entity` layers a row and a frame over it.
    entity_defaults: Arc<RwLock<Arc<HashMap<String, SharedEntity>>>>,
    /// Schema-derived `@read`/`@create`/`@update`/`@delete` directives, keyed
    /// by entity name — populated at `register_schema`, shared with the
    /// `EffectExecutor` (write side) and `EntitySourceHandler` (read side) so
    /// every entity mutation/fetch is checked no matter which trait issues it.
    entity_policies: Arc<RwLock<Arc<EntityAccessTable>>>,
    /// Inverse of every registered trait's `trait_embed_ids` (§158), rebuilt
    /// from the full accumulated `trait_definitions` at the end of each
    /// `register_schema` call so it stays additive across registrations like
    /// the rest of the kernel's schema-derived tables. `dispatch` reads it to
    /// bubble a seed event up an embedded trait's host chain.
    embed_index: Arc<RwLock<Arc<EmbedIndex>>>,
    /// Each entity's declared row shape, built on its first row check and dropped on every registration.
    row_shapes: Arc<RwLock<HashMap<String, Option<Arc<orbital_core_base::ir::types::DeclaredShape>>>>>,
    /// Per emitting trait and event, the payload fields its contract declares as a sealed type (`Verified`) with that
    /// type's name, built when the trait registers: such a field reaches a host as `{ sealed: <type> }` and no more.
    sealed_emit_fields: Arc<RwLock<Arc<HashMap<String, HashMap<String, Vec<(String, String)>>>>>>,
    /// What the browser can use of the program (EXEC-DIST-8): the fields it reads of each frame and the events pattern
    /// props name, built on first use and dropped when a trait registers.
    browser_reads: Arc<RwLock<Option<Arc<browser_reads::BrowserFacts>>>>,
    /// Each trait's `@config` root with its forwards resolved, built on first use and dropped when a trait registers.
    config_defaults: Arc<RwLock<HashMap<String, Value>>>,
    /// The listens of the orbitals a client program leaves out (`_metadata.serverListens`): a client step whose emit
    /// one of them hears owes the host a leg (EXEC-DIST-2). Empty on a server kernel, which registers those orbitals.
    server_listens: Arc<RwLock<Arc<Vec<orbital_core_base::schema::types::ServerListen>>>>,
    /// What this kernel's checks at load found and the last one's time (EXEC-LOAD-3); a fork keeps its own.
    load_tally: load_check::LoadTally,
}

/// What the program may reach outside the kernel: its egress origins, its os grants, and the credentials of
/// the program a host names this kernel the console of.
struct Grants {
    /// The `egress` origins the registered programs declare: the only hosts the `http` effect may reach.
    egress: Arc<RwLock<Vec<String>>>,
    /// The `os/` grants the registered programs declare, held per orbital.
    os_grants: Arc<RwLock<Arc<OsGrantTable>>>,
    /// Where the host places the anchored grants: every check of a resolved grant reads these.
    #[cfg(feature = "std")]
    os_anchors: Arc<RwLock<orbital_core_base::os_grants::OsAnchors>>,
    /// The credentials of the program a host names this kernel the console of ([`Self::set_managed_program`]).
    managed_credentials: Arc<RwLock<Vec<orbital_core_base::secrets::ProgramCredential>>>,
    /// The `denied` answers this kernel's programs were given, deferred ones excepted (those are the host's).
    denials: Arc<orbital_core_base::os::OsDenials>,
}

#[cfg(feature = "std")]
impl RuntimeKernel {
    /// Place the program's anchored grants under the host's anchors; owner kernels share them, a guest kernel holds its own.
    pub fn set_os_anchors(&self, anchors: orbital_core_base::os_grants::OsAnchors) {
        *self.grants.os_anchors.write() = anchors;
    }

    /// The anchors the host placed, empty until it does.
    pub fn os_anchors(&self) -> orbital_core_base::os_grants::OsAnchors {
        self.grants.os_anchors.read().clone()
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
    step: StepScope,
    config: KernelConfig,
    state_manager: Arc<RwLock<StateMachineManager>>,
    effect_executor: Arc<EffectExecutor>,
    event_bus: SharedEventBus,
    listener_manager: Arc<ListenerManager>,
    dispatch_observer: RwLock<Option<Arc<crate::dispatch_trace::DispatchObserver>>>,
    /// The `program/dispatch { reply }` calls into this kernel waiting for a reply emit.
    reply_waiters: Arc<orbital_core_base::sync::Mutex<Vec<Arc<reply_wait::ReplyWaiter>>>>,
    entity_source: Arc<dyn EntitySource>,
    /// The door every read, write, service call and substrate operator goes through; `entity_source` is it.
    io: Arc<IoPort>,
    sessions: Sessions,
    /// Each client session's live streams and running requests, and what freeing one drops (EXEC-DIST-9).
    session_lives: Arc<session_life::SessionLives>,
    /// Which traits each client has mounted: the mount-scoped ticks a server-role kernel runs (EXEC-TICK-4).
    mount_ledger: Arc<RwLock<mount_ledger::MountLedger>>,
    /// Each session's client view record: the frames last sent and a version (K5).
    view_records: Arc<view_record::ViewRecords>,
    /// The server sessions' records as this client holds them (K5).
    inbound_views: Arc<view_record::InboundViews>,
    /// The host runs an emit's listeners whenever it marks the emit `dispatched`, so a fold runs only the client-only ones.
    host_fans_out: std::sync::atomic::AtomicBool,
    /// Record each step's `@entity` after its effects ([`DeliveryEntry::entity_after`]); off unless a verifier asks.
    record_entity_after: std::sync::atomic::AtomicBool,
    /// Carry each executed hop's effects on the answer's `transitions`; off unless a verifier or debugger asks (P-049).
    hop_effects: std::sync::atomic::AtomicBool,
    /// The host's clock and allocation reading, used only inside a cost scope (EXEC-COST-1).
    cost_meter: RwLock<Option<Arc<dyn orbital_core_base::cost::CostMeter>>>,
    /// The tags every JSON log line of this kernel's event steps carries (a guest's app and release, `program/open { log }`).
    log_tags: RwLock<Option<serde_json::Map<String, serde_json::Value>>>,
    /// Whether this host holds the circuit state itself ([`RuntimeKernel::set_stateful`]).
    stateful: std::sync::atomic::AtomicBool,
    /// No browser runs this kernel's `[client]` traits, so it runs them itself ([`RuntimeKernel::set_runs_client_traits`]).
    runs_client_traits: std::sync::atomic::AtomicBool,
    /// The trait a guest's opener named as its seed writer (`program/open { seed }`): its `persist create` is not held
    /// to the entity's `@create` policy (EXEC-CONC-7).
    seed_writer: orbital_core_base::sync::Mutex<Option<String>>,
    /// The program's declared locales (the first is the default) and merged message catalogs.
    i18n: Arc<RwLock<KernelI18n>>,
    /// The program's placement, the envelope ids accepted per sender and the dispatch origin in flight (EXEC-QUEUE-9).
    deliveries: Arc<RwLock<envelope::Deliveries>>,
    /// Referrer trait -> the embedded children to re-render under its payload (`callsite_capture`).
    capture_children: Arc<RwLock<HashMap<String, Vec<String>>>>,
    /// The program's lazy orbitals not loaded yet and the source that loads them (EXEC-LOAD-2).
    lazy: Arc<lazy::LazyOrbitals>,
    /// Trait -> the payload its composer last composed it with: what its own `@callsitePayload` reads.
    composed_callsite: Arc<RwLock<ValueMap>>,
    /// Trait frames (`(set @entity.X)` writes), keyed `(frame key, entity id)`: a `[shared]`
    /// entity's frame is `$shared::<Entity>` for every trait bound to it, any other trait's is
    /// its own name (Runtime Spec Clause 2.3). `@entity` is the row with the frame over it.
    frames: Arc<RwLock<frame_table::FrameTable>>,
    /// What each rendered instance's `@entity` was read from at the last repaint check: its frame versions, its store
    /// row (a write by the kernel or by anything else holding the store replaces it) and the frame epoch.
    repaint_seen: Arc<RwLock<HashMap<String, HashMap<String, repaint::Seen>>>>,
    /// The state a step committed as it suspended on I/O (G-CROSS-259), for the resumable run to carry.
    pub(crate) suspended_commit: Arc<RwLock<Option<ProvisionalCommit>>>,
    /// A store-bound entity's declared `instances`, written through its driver by the next resumable dispatch
    /// before its first step (EXEC-STORE-4): one create batch per entity.
    pub(crate) store_seeds:
        Arc<orbital_core_base::sync::Mutex<std::collections::VecDeque<crate::resumable::StoreAsk>>>,
    /// The store asks in flight as calls by reference, and the reads an identical read shares (EXEC-STORE-4, -7).
    pub(crate) store_calls: crate::kernel::store_park::StoreCalls,
    /// Frame slot -> the id of the row a carried row named: that trait reads that row under its frame,
    /// not the dispatch's address (G-CROSS-256).
    carried_rows: Arc<RwLock<HashMap<(String, String), String>>>,
    /// The current mount's lifecycle (see [`MountLifecycle`]).
    mount: Arc<RwLock<MountLifecycle>>,
    /// Keyed asks a row's step deferred and the host has not completed, per (trait, session-folded row).
    deferred_asks: Arc<RwLock<HashMap<(String, String), Vec<keyed_rows::DeferredAsk>>>>,
    /// The order the kernel recorded its deferred asks in.
    deferred_seq: Arc<std::sync::atomic::AtomicU64>,
    /// The keys of the store asks a driver is answering now: each is the frame its driver steps in (EXEC-STORE-4), and
    /// a step there reads the key as `@entity.id`. Never persisted; a key leaves once its answer is read.
    store_ask_frames: Arc<RwLock<std::collections::HashSet<String>>>,
    /// The answered store asks whose frame still holds a trait waiting on deferred I/O: it goes once that settles.
    retired_store_asks: Arc<RwLock<std::collections::HashSet<String>>>,
    /// The trait that runs this kernel's client dispatches and the traits mounted at load (`dispatchKernel`); `None`
    /// runs each client dispatch's cascade natively.
    dispatch_kernel: RwLock<Option<orbital_core_base::schema::DispatchKernel>>,
    /// The outcomes of the steps a `.lolo` kernel took with `kernel/step "self"` in the client dispatch it runs now.
    client_run: RwLock<Option<Vec<(String, ProcessEventResult)>>>,
    /// Keyed rows (trait, row) of this session whose last pending ask ended since the last step ended.
    settled_rows: RwLock<Vec<(String, String)>>,
    /// Keyed rows dropped and not yet reported to their session's client: (session, frame key).
    removed_rows: Arc<RwLock<Vec<(Option<String>, String)>>>,
    /// The guest programs this kernel opened (`program/open`, EXEC-CONC-7), by handle.
    guests: Arc<RwLock<HashMap<String, guests::GuestSession>>>,
    /// The last guest handle number this kernel issued.
    guest_seq: Arc<std::sync::atomic::AtomicU64>,
    /// The host each guest this kernel opens runs under, when the kernel's own host offers one (EXEC-CONC-7).
    guest_hosting: RwLock<Option<Arc<dyn guest_hosting::GuestHosting>>>,
    /// What the host runs once a guest's open or close has freed memory, to give the freed pages back (EXEC-CONC-7).
    memory_settler: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Each mounted trait's last `render-ui`, kept to repaint it when the entity it reads changes.
    renders: Arc<RwLock<RenderStore>>,
    /// The fetch/persist handler over the entity source: where a row-set reference is resolved and the
    /// kernel's own writes are noted for EXEC-RENDER-3.
    rows: Arc<EntitySourceHandler>,
    prob_entropy: EntropySource,
    sealed_outputs: SealedOutputs,
    /// The committed `mem/*` arenas, blocks and borrows (EXEC-METAL-1); a step works on a staged copy (`StepScope::mem_change`).
    mem: Arc<RwLock<mem_table::MemTable>>,
    /// The `gpu/*` handles and per-device byte budgets the kernel holds; a step works on a staged copy.
    gpu: Arc<gpu_call::GpuState>,
    /// What a pure `mem/*` read sees: the committed table plus the running step's staged one.
    mem_view: Arc<mem_table::StepMem>,
    /// What a step's pure `kernel/*` reads see (EXEC-METAL-5/6).
    introspect: Arc<kernel_introspect::StepKernel>,
    /// The one dispatch lane (EXEC-CONC-1): a dispatch holds it from entry to commit.
    lane: Arc<lane::DispatchLane>,
    /// Keys of the keyed calls whose asking dispatch is parked without the lane (EXEC-CONC-0/1).
    pub(crate) keyed_parks: Arc<lane::KeyedParks>,
    /// The armed rows of the deadline ticks (EXEC-TICK-9).
    deadlines: Arc<deadlines::Deadlines>,
    /// The scheduler kernels that run program-wide rows (EXEC-CONC-10), made the first time a row needs one; shared by
    /// the program's kernel and its schedulers.
    owners: Arc<std::sync::OnceLock<Arc<owners::OwnerPool>>>,
    /// Which scheduler this kernel is; `None` for the program's own kernel.
    owner_index: Option<usize>,
    /// The controlled schedule this kernel stops for, and its label there (tests of interleaving, `kernel/schedule.rs`).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    schedule: RwLock<Option<(Arc<schedule::Schedule>, String)>>,
    /// Steps this kernel ran, by trait and event: how many and their wall nanoseconds, for `program/inputs { turns }`.
    step_costs: orbital_core_base::sync::Mutex<std::collections::HashMap<(String, String), (u64, u64)>>,
    /// The most evaluation steps one unit took, over the program's kernels, for `program/inputs { turns }`.
    unit_steps_peak: Arc<std::sync::atomic::AtomicU64>,
    /// The trait and event of the unit that took `unit_steps_peak` steps, with that count.
    heaviest_unit: Arc<orbital_core_base::sync::Mutex<(u64, String, String)>>,
    /// This kernel among the kernels of the process: what an owner's per-step staging is held under.
    id: u64,
    /// Runs the schedulers' dispatches with the host's answers, once a host offers to ([`Self::serve_owners`]).
    owner_runner: Arc<RwLock<Option<std::sync::Weak<dyn owners::OwnerRunner>>>>,
    /// The host scopes open on each thread, innermost last ([`Self::open_host_scope`]); shared by every kernel of a program.
    host_scopes: Arc<owners::HostScopes>,
    /// This kernel as its schedulers' program, set when a host offers to run them.
    self_ref: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>>,
    #[cfg(feature = "wire-drivers")]
    tls: Arc<tls_sockets::TlsSockets>,
}

impl std::fmt::Debug for RuntimeKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeKernel")
            .field("config", &self.config)
            .field("state_manager", &self.state_manager)
            .field("effect_executor", &self.effect_executor)
            .field("event_bus", &self.event_bus)
            .field("listener_manager", &self.listener_manager)
            .field("schemas", &self.registry.schemas)
            .field("trait_definitions", &self.registry.trait_definitions)
            .field("host_fans_out", &self.host_fans_out)
            .finish()
    }
}

/// One `dispatch_with_server_leg` call's outcome for a client-role kernel: the
/// merged client-facing response, the server legs to post (empty when the seed
/// trait's dispatch mode never produces one, or nothing server-only fired), every
/// delivery the cascade executed, the seed `(trait, event)` that started it, the
/// seed trait's resolved [`DispatchMode`], and — for `RuntimeOptimistic` — the
/// pre-dispatch snapshot a caller rolls back to on a disagreeing/erroring server
/// response.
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
    pub snapshot: Option<TraitSnapshot>,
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
    /// The session the step committed in: its state key.
    pub(crate) session: Option<Arc<str>>,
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
/// (`@almadar/core` `AwaitingTrait`): with `event`, `from` selects that transition's `awaitRender`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct AwaitingTrait {
    #[serde(rename = "trait")]
    pub trait_name: String,
    pub event: String,
    pub from: String,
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
    snapshot: Option<TraitSnapshot>,
    seed_row: &'a Value,
    outcomes: &'a [(String, ProcessEventResult)],
    response: EventResponse,
}

/// A trait instance's state + entity frame at a point in time. Captured by
/// [`RuntimeKernel::snapshot_trait`] before a `RuntimeOptimistic` dispatch
/// commits locally, handed back to [`RuntimeKernel::restore_trait`] to roll
/// back. `Serialize`/`Deserialize` so it can cross the `orbital-ffi` C ABI
/// boundary as JSON (`orbital_kernel_dispatch`'s `snapshot` field,
/// `orbital_kernel_restore`'s input).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraitSnapshot {
    pub state: String,
    pub entity: Value,
}


static NEXT_KERNEL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl RuntimeKernel {
    /// Create a new kernel for the given environment with the supplied entity source.
    pub fn new(
        environment: RuntimeEnvironment,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
    ) -> Self {
        Self::assemble(environment, entity_source, config, None, None)
    }

    /// An owner kernel of this one (EXEC-CONC-10): its own lane, step scope, journal and effect executor, over this
    /// kernel's program and instance tables. Each owner's state is touched only by the kernel that owns it, so two
    /// owner kernels run their dispatches in parallel without sharing one.
    pub fn owner_kernel(&self) -> Self {
        Self::assemble(self.effect_executor.environment(), Arc::clone(&self.entity_source), self.config.clone(), Some(self), Some(usize::MAX))
    }

    /// Build a kernel; with `parent`, an owner kernel of it that shares its tables (see [`Self::owner_kernel`]).
    fn assemble(
        environment: RuntimeEnvironment,
        entity_source: Arc<dyn EntitySource>,
        config: KernelConfig,
        parent: Option<&Self>,
        owner_index: Option<usize>,
    ) -> Self {
        fn share<T: ?Sized>(parent: Option<&RuntimeKernel>, pick: impl Fn(&RuntimeKernel) -> &Arc<T>, fresh: impl FnOnce() -> Arc<T>) -> Arc<T> {
            parent.map(|p| Arc::clone(pick(p))).unwrap_or_else(fresh)
        }
        let event_bus = parent.map(|p| p.event_bus.clone()).unwrap_or_else(shared_bus);
        let state_manager = share(parent, |p| &p.state_manager, || Arc::new(RwLock::new(StateMachineManager::new())));
        let entity_policies: Arc<RwLock<Arc<EntityAccessTable>>> = share(parent, |p| &p.registry.entity_policies, Arc::default);
        let session_by_thread: Arc<RwLock<HashMap<orbital_core_base::sync::ThreadKey, Arc<str>>>> = share(parent, |p| &p.sessions.session_by_thread, Arc::default);
        let step_site: Arc<RwLock<Option<(String, bool)>>> = Arc::new(RwLock::new(None));
        let step_frame: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
        let call_scope = crate::resumable::CallScope {
            sessions: session_by_thread.clone(),
            step_site: step_site.clone(),
            step_frame: step_frame.clone(),
        };
        let io = Arc::new(match parent {
            Some(parent) => parent.io.owner_port(call_scope),
            None => IoPort::new(
                entity_source,
                config.service_handler.clone(),
                config.substrate_handler.clone(),
            )
            .with_clock(config.clock.clone())
            .with_runtime_rows(config.runtime_rows_in_kernel)
            .with_call_scope(call_scope),
        });
        let entity_source: Arc<dyn EntitySource> = io.clone();
        let prob_entropy = entropy_from(Arc::clone(&io));
        let sealed_outputs = sealed_from(Arc::clone(&io));
        let entity_definitions: Arc<RwLock<Arc<HashMap<String, Arc<EntityDefinition>>>>> = share(parent, |p| &p.registry.entity_definitions, Arc::default);
        let identities: Arc<RwLock<HashMap<String, identity_session::IdentityBinding>>> = share(parent, |p| &p.sessions.identities, Arc::default);
        let schemas: Arc<row_intake::Schemas> = share(parent, |p| &p.registry.schemas, Arc::default);
        let row_shapes: Arc<row_intake::RowShapes> = share(parent, |p| &p.registry.row_shapes, Arc::default);
        let entity_handler = Arc::new(EntitySourceHandler {
            source: entity_source.clone(),
            io: io.clone(),
            entity_policies: entity_policies.clone(),
            entity_definitions: entity_definitions.clone(),
            written: share(parent, |p| &p.rows.written, Arc::default),
            identities: Arc::clone(&identities),
            row_shapes: Arc::clone(&row_shapes),
            schemas: Arc::clone(&schemas),
            unchecked: share(parent, |p| &p.rows.unchecked, Arc::default),
        });
        let trait_definitions: Arc<RwLock<Arc<HashMap<String, Arc<TraitDefinition>>>>> = share(parent, |p| &p.registry.trait_definitions, Arc::default);
        let mode_table = Arc::clone(&trait_definitions);
        let mut executor = EffectExecutor::new(environment)
            .with_trait_modes(Arc::new(move |name: &str| {
                mode_table
                    .read()
                    .get(name)
                    .map(|def| def.dispatch_mode(None, &orbital_core_base::runs_on::Residence::none()))
            }))
            .with_fetch_handler(entity_handler.clone())
            .with_persistence(entity_handler.clone())
            .with_entity_policies(entity_policies.clone());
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

        let listener_manager = share(parent, |p| &p.listener_manager, || Arc::new(ListenerManager::new(event_bus.clone())));

        let frames: Arc<RwLock<frame_table::FrameTable>> = share(parent, |p| &p.frames, Arc::default);
        let carried_rows: Arc<RwLock<HashMap<(String, String), String>>> = share(parent, |p| &p.carried_rows, Arc::default);
        let ended_sessions: Arc<RwLock<HashMap<String, session_life::EndedSession>>> = share(parent, |p| &p.sessions.ended_sessions, Arc::default);
        let themes: Arc<RwLock<HashMap<String, Arc<str>>>> = share(parent, |p| &p.sessions.themes, Arc::default);
        let locales: Arc<RwLock<HashMap<String, Arc<str>>>> = share(parent, |p| &p.sessions.locales, Arc::default);
        let pages: Arc<RwLock<HashMap<String, dispatch_scope::SessionPage>>> = share(parent, |p| &p.sessions.pages, Arc::default);
        let mem: Arc<RwLock<mem_table::MemTable>> = share(parent, |p| &p.mem, Arc::default);
        let mem_change: Arc<RwLock<Option<mem_table::MemTable>>> = Arc::default();
        let mem_view = Arc::new(mem_table::StepMem::new(Arc::clone(&mem), Arc::clone(&mem_change)));
        let os_grants: Arc<RwLock<Arc<OsGrantTable>>> = share(parent, |p| &p.grants.os_grants, Arc::default);
        let view_records: Arc<view_record::ViewRecords> = share(parent, |p| &p.view_records, Arc::default);
        let mount_ledger: Arc<RwLock<mount_ledger::MountLedger>> = share(parent, |p| &p.mount_ledger, Arc::default);
        let guests: Arc<RwLock<HashMap<String, guests::GuestSession>>> = share(parent, |p| &p.guests, Arc::default);
        let introspect = Arc::new(kernel_introspect::StepKernel::new(Arc::clone(&io), Arc::clone(&os_grants), Arc::downgrade(&guests)));
        let renders: Arc<RwLock<RenderStore>> = share(parent, |p| &p.renders, Arc::default);
        let composed_callsite: Arc<RwLock<ValueMap>> = share(parent, |p| &p.composed_callsite, Arc::default);
        let deadlines: Arc<deadlines::Deadlines> = share(parent, |p| &p.deadlines, Arc::default);
        let self_ref: Arc<RwLock<Option<std::sync::Weak<RuntimeKernel>>>> = share(parent, |p| &p.self_ref, Arc::default);
        let repaint_seen: Arc<RwLock<HashMap<String, HashMap<String, repaint::Seen>>>> = share(parent, |p| &p.repaint_seen, Arc::default);
        let deferred_asks: Arc<RwLock<HashMap<(String, String), Vec<keyed_rows::DeferredAsk>>>> = share(parent, |p| &p.deferred_asks, Arc::default);
        let removed_rows: Arc<RwLock<Vec<(Option<String>, String)>>> = share(parent, |p| &p.removed_rows, Arc::default);
        let session_mounts: SessionMounts = parent.map(|p| Arc::clone(&p.mount.read().sessions)).unwrap_or_default();
        #[cfg(feature = "wire-drivers")]
        let tls: Arc<tls_sockets::TlsSockets> = share(parent, |p| &p.tls, Arc::default);
        let session_lives =parent.map(|p| Arc::clone(&p.session_lives)).unwrap_or_else(|| Arc::new(session_life::SessionLives::new(
            Arc::clone(&guests),
            Arc::clone(&mount_ledger),
            Arc::clone(&view_records),
            dispatch_scope::SessionTables {
                frames: Arc::clone(&frames),
                carried: Arc::clone(&carried_rows),
                states: Arc::clone(&state_manager),
                renders: Arc::clone(&renders),
                composed: Arc::clone(&composed_callsite),
                deadlines: Arc::clone(&deadlines),
                repaint_seen: Arc::clone(&repaint_seen),
                deferred_asks: Arc::clone(&deferred_asks),
                removed_rows: Arc::clone(&removed_rows),
                identities: Arc::clone(&identities),
                themes: Arc::clone(&themes),
                locales: Arc::clone(&locales),
                pages: Arc::clone(&pages),
                mounts: Arc::clone(&session_mounts),
                #[cfg(feature = "wire-drivers")]
                sockets: Arc::clone(&tls),
            },
            Arc::clone(&ended_sessions),
            Arc::clone(&self_ref),
        )));
        let store_calls = parent.map(|p| p.store_calls.clone()).unwrap_or_else(|| crate::kernel::store_park::StoreCalls::clocked(config.clock.clone()));
        let kernel = Self {
            config,
            state_manager,
            effect_executor,
            event_bus,
            listener_manager,
            registry: Registry {
                schemas,
                program_values: share(parent, |p| &p.registry.program_values, Arc::default),
                trait_homes: share(parent, |p| &p.registry.trait_homes, Arc::default),
                endpoint_traits: share(parent, |p| &p.registry.endpoint_traits, Arc::default),
                boot_traits: share(parent, |p| &p.registry.boot_traits, Arc::default),
                server_endpoint_traits: share(parent, |p| &p.registry.server_endpoint_traits, Arc::default),
                trait_definitions,
                embedded_trait_refs: share(parent, |p| &p.registry.embedded_trait_refs, Arc::default),
                entity_definitions,
                entity_defaults: share(parent, |p| &p.registry.entity_defaults, Arc::default),
                entity_policies,
                embed_index: share(parent, |p| &p.registry.embed_index, Arc::default),
                row_shapes,
                sealed_emit_fields: share(parent, |p| &p.registry.sealed_emit_fields, Arc::default),
                browser_reads: share(parent, |p| &p.registry.browser_reads, Arc::default),
                config_defaults: share(parent, |p| &p.registry.config_defaults, Arc::default),
                server_listens: share(parent, |p| &p.registry.server_listens, Arc::default),
                load_tally: Default::default(),
            },
            dispatch_observer: RwLock::new(parent.and_then(|p| p.dispatch_observer.read().clone())),
            reply_waiters: share(parent, |p| &p.reply_waiters, Arc::default),
            entity_source,
            io,
            rows: entity_handler,
            prob_entropy,
            sealed_outputs,
            mem,
            mem_view,
            gpu: share(parent, |p| &p.gpu, Arc::default),
            introspect,
            sessions: Sessions {
                session_by_thread,
                asker_by_thread: share(parent, |p| &p.sessions.asker_by_thread, Arc::default),
                seam_threads: share(parent, |p| &p.sessions.seam_threads, Arc::default),
                scratch_sessions: share(parent, |p| &p.sessions.scratch_sessions, Arc::default),
                anonymous: identity_session::anonymous_user(),
                identities,
                themes,
                locales,
                pages,
                ended_sessions,
            },
            session_lives,
            mount_ledger,
            view_records,
            inbound_views: share(parent, |p| &p.inbound_views, Arc::default),
            lane: Arc::default(),
            keyed_parks: share(parent, |p| &p.keyed_parks, Arc::default),
            deadlines,
            owners: share(parent, |p| &p.owners, Arc::default),
            owner_index,
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            schedule: RwLock::new(None),
            step_costs: Default::default(),
            unit_steps_peak: share(parent, |p| &p.unit_steps_peak, Arc::default),
            heaviest_unit: share(parent, |p| &p.heaviest_unit, Arc::default),
            id: NEXT_KERNEL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            owner_runner: share(parent, |p| &p.owner_runner, Arc::default),
            host_scopes: share(parent, |p| &p.host_scopes, Arc::default),
            self_ref,
            #[cfg(feature = "wire-drivers")]
            tls,
            host_fans_out: std::sync::atomic::AtomicBool::new(parent.is_some_and(|p| p.host_fans_out.load(std::sync::atomic::Ordering::SeqCst))),
            record_entity_after: std::sync::atomic::AtomicBool::new(parent.is_some_and(|p| p.record_entity_after.load(std::sync::atomic::Ordering::SeqCst))),
            hop_effects: std::sync::atomic::AtomicBool::new(parent.is_some_and(|p| p.hop_effects.load(std::sync::atomic::Ordering::SeqCst))),
            cost_meter: RwLock::new(parent.and_then(|p| p.cost_meter.read().clone())),
            log_tags: RwLock::new(parent.and_then(|p| p.log_tags.read().clone())),
            stateful: std::sync::atomic::AtomicBool::new(parent.is_some_and(|p| p.stateful.load(std::sync::atomic::Ordering::SeqCst))),
            runs_client_traits: std::sync::atomic::AtomicBool::new(parent.is_some_and(|p| p.runs_client_traits.load(std::sync::atomic::Ordering::SeqCst))),
            seed_writer: orbital_core_base::sync::Mutex::new(parent.and_then(|p| p.seed_writer.lock().clone())),
            i18n: share(parent, |p| &p.i18n, Arc::default),
            step: StepScope {
                dispatch_now: Arc::new(RwLock::new(None)),
                dispatch_locale: Arc::new(RwLock::new(None)),
                step_site,
                step_frame,
                render_scopes: Arc::new(RwLock::new(Vec::new())),
                identity_change: RwLock::new(None),
                theme_change: RwLock::new(None),
                locale_change: RwLock::new(None),
                mem_change,
                queue_directives: RwLock::new(Vec::new()),
                isolated_directives: RwLock::new(Vec::new()),
                program_inbox: RwLock::new(VecDeque::new()),
                asker_inbox: RwLock::new(VecDeque::new()),
                held_origin: RwLock::new(None),
            },
            grants: Grants {
                egress: share(parent, |p| &p.grants.egress, Arc::default),
                os_grants,
                #[cfg(feature = "std")]
                os_anchors: share(parent, |p| &p.grants.os_anchors, Arc::default),
                managed_credentials: share(parent, |p| &p.grants.managed_credentials, Arc::default),
                denials: share(parent, |p| &p.grants.denials, Arc::default),
            },
            deliveries: share(parent, |p| &p.deliveries, Arc::default),
            capture_children: share(parent, |p| &p.capture_children, Arc::default),
            lazy: share(parent, |p| &p.lazy, Arc::default),
            composed_callsite,
            frames,
            carried_rows,
            suspended_commit: Arc::new(RwLock::new(None)),
            store_seeds: share(parent, |p| &p.store_seeds, Arc::default),
            store_calls,
            presentation: Presentation {
                theme_presets: share(parent, |p| &p.presentation.theme_presets, || Arc::new(RwLock::new(ThemePresets::new()))),
                theme_mode: share(parent, |p| &p.presentation.theme_mode, Arc::default),
                nav_pages: share(parent, |p| &p.presentation.nav_pages, || Arc::new(RwLock::new(Value::array(Vec::new())))),
            },
            mount: Arc::new(RwLock::new(MountLifecycle { sessions: session_mounts, announcing: false })),
            deferred_asks,
            deferred_seq: share(parent, |p| &p.deferred_seq, Arc::default),
            store_ask_frames: share(parent, |p| &p.store_ask_frames, Arc::default),
            retired_store_asks: share(parent, |p| &p.retired_store_asks, Arc::default),
            repaint_seen,
            dispatch_kernel: RwLock::new(parent.and_then(|p| p.dispatch_kernel.read().clone())),
            client_run: RwLock::new(None),
            settled_rows: RwLock::new(Vec::new()),
            removed_rows,
            guests,
            guest_seq: share(parent, |p| &p.guest_seq, Arc::default),
            guest_hosting: RwLock::new(parent.and_then(|p| p.guest_hosting.read().clone())),
            memory_settler: RwLock::new(parent.and_then(|p| p.memory_settler.read().clone())),
            renders,
        }
        ;
        if let Some(parent) = parent {
            kernel.copy_kernel_grants(parent);
        }
        kernel
    }

    /// Tell the render store which entity types the kernel has written since it last heard, so the slots
    /// holding a row-set reference to them are repainted (EXEC-RENDER-3). Called before a render is recorded
    /// and before a repaint, so a slot painted after a write is not marked by it.
    fn flush_row_writes(&self) {
        let written = std::mem::take(&mut *self.rows.written.lock());
        if !written.is_empty() {
            self.renders.write().mark_rows_changed(&written);
        }
    }

    /// `reference` resolved against the rows as they are now for the viewer of this thread's session: the ids that still match the
    /// reference's query and the viewer's `@read`, in the reference's order, a missing or hidden row omitted and
    /// `total` re-counted (Q6). The one resolver every renderer and the embedded API reach, so `@read` is applied
    /// here and nowhere else. A store that answers through the host (the server role) is reached in a dispatch.
    pub fn resolve_rows(&self, reference: &RowSetRef) -> Result<RowPage, String> {
        // It reads only the store and the session's identity, no owner's state: a served program's resolve is a plain
        // store read on the caller's thread, holding no owner's lane (P-058 L8).
        let _lane = if self.serves_owners() { None } else { Some(self.lane.enter(None).map_err(|e| e.to_string())?) };
        let viewer = self.session_viewer().map_err(|e| e.to_string())?;
        let mut ctx = BindingContext::new();
        ctx.set_user(viewer);
        self.rows.resolve_rows(reference, &ctx)
    }

    /// Set the current user.
    /// Declare that the host runs the listeners of every emit it marks `dispatched` (a worklist host:
    /// the JS runtime, `orbital-server`). Default `false`: a generated server delivers no listener, so
    /// the fold runs them all.
    pub fn set_host_fans_out(&self, fans_out: bool) {
        self.host_fans_out
            .store(fans_out, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn set_dispatch_observer(
        &self,
        observer: Option<Arc<crate::dispatch_trace::DispatchObserver>>,
    ) {
        *self.dispatch_observer.write() = observer;
    }

    /// Record every step's `@entity` after its effects next to the one it read at its start (propositions are judged
    /// on the pair). Off by default: it reads the row once more per step, and has no effect on what a step does.
    pub fn set_record_entity_after(&self, record: bool) {
        self.record_entity_after
            .store(record, std::sync::atomic::Ordering::Relaxed);
    }

    /// Carry each executed hop's effects on an answer's `transitions`. Off by default: the client fold and a guest's
    /// moves read only which trait ran which event from which state, and a boot's effects can run to tens of MB (P-049).
    pub fn set_hop_effects(&self, carry: bool) {
        self.hop_effects.store(carry, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn hop_effects(&self) -> bool {
        self.hop_effects.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The host's cost meter (EXEC-COST-1); without one, a cost scope measures nothing.
    pub fn set_cost_meter(&self, meter: Option<Arc<dyn orbital_core_base::cost::CostMeter>>) {
        *self.cost_meter.write() = meter;
    }

    /// Tag the JSON log lines this kernel's event steps write, on whatever thread runs them.
    pub fn set_log_tags(&self, tags: Option<serde_json::Map<String, serde_json::Value>>) {
        *self.log_tags.write() = tags;
    }

    /// The draws this kernel's steps make come from the stream `seed` names (`program/open { drawSeed }`, EXEC-CONC-7).
    pub fn seed_draws(&self, seed: &str) {
        use sha2::Digest;
        self.io.seed_draws(sha2::Sha256::digest(seed.as_bytes()).into());
    }

    pub fn cost_meter(&self) -> Option<Arc<dyn orbital_core_base::cost::CostMeter>> {
        self.cost_meter.read().clone()
    }

    /// Measure every step and authored effect this thread runs until the guard drops (EXEC-COST-1).
    pub fn cost_scope() -> CostScope {
        CostScope::enter()
    }

    /// Run `f` with every step and authored effect it runs on this thread measured (EXEC-COST-1).
    pub fn with_cost<R>(&self, f: impl FnOnce() -> R) -> R {
        let _scope = CostScope::enter();
        f()
    }

    /// A reading for a step or effect starting now, when a cost scope is open and the host gave a meter.
    pub(crate) fn cost_begin(&self) -> Option<orbital_core_base::cost::CostStart> {
        if COST_SCOPE.with(std::cell::Cell::get) == 0 {
            return None;
        }
        self.cost_meter.read().clone().map(orbital_core_base::cost::CostStart::begin)
    }

    /// The bytes each of this kernel's tables holds (EXEC-COST-2).
    pub fn held_bytes(&self) -> HeldTables {
        self.held_into(&mut orbital_core_base::held::HeldBytes::default())
    }

    fn held_into(&self, held: &mut orbital_core_base::held::HeldBytes) -> HeldTables {
        let start = held.bytes();
        self.io.held(held);
        let rows = held.since(start);
        let start = held.bytes();
        for ((trait_name, entity), frame) in self.frames.read().iter() {
            held.raw((trait_name.capacity() + entity.capacity()) as u64);
            held.entity(frame);
        }
        let frames = held.since(start);
        let start = held.bytes();
        for guest in self.guests.read().values() {
            guest.kernel.held_into(held);
            if let Some(source) = &guest.source {
                source.held(held);
            }
        }
        let guests = held.since(start);
        let arenas = self.mem.read().held_bytes();
        HeldTables { rows, frames, guests, arenas }
    }

    /// Get runtime statistics.
    pub fn stats(&self) -> RuntimeStats {
        let manager_stats = self.state_manager.read().stats();
        RuntimeStats {
            registered_schemas: self.registry.schemas.read().len(),
            registered_traits: manager_stats.registered_traits,
            active_instances: manager_stats.active_instances,
            cached_entities: self.entity_source.count(),
        }
    }

    /// Access the event bus.
    pub fn event_bus(&self) -> &SharedEventBus {
        &self.event_bus
    }

    /// Answer the `os/` asks this kernel makes with no journal in flight (a client role's) through `direct`
    /// ([`super::resumable::DirectOs`]); `None` leaves them unanswered.
    /// Share this kernel with its own step reader, so a `.lolo` kernel running in it can step it (`kernel/step "self"`).
    pub fn attach_self(self: &Arc<Self>) {
        self.introspect.set_owner(Arc::downgrade(self));
    }

    /// The traits a client kernel mounts when it loads its program (`dispatchKernel.mount`).
    pub fn dispatch_kernel_mounts(&self) -> Vec<String> {
        self.dispatch_kernel.read().as_ref().map(|kernel| kernel.mount.clone()).unwrap_or_default()
    }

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
    /// Block until no dispatch parked without the lane is waiting on the keyed call `key`: a completion for `key`
    /// runs only after the dispatch that asked it has ended (EXEC-CONC-1).
    pub fn wait_for_parked_key(&self, key: &str) {
        self.keyed_parks.wait_settled(key);
    }

    pub fn config(&self) -> &KernelConfig {
        &self.config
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
        .registry
        .trait_definitions
        .read()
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
    let declared = sexpr_to_value(field.default.as_ref()?);
    Some(match (&field.field_type, declared) {
        (orbital_core_base::schema::types::FieldType::Bytes, Value::String(text)) => {
            match orbital_core_base::codec::base64_decode(&text) {
                Ok(bytes) => Value::bytes(bytes),
                Err(_) => Value::String(text),
            }
        }
        (_, value) => value,
    })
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
    let mut items = current.as_array().cloned().unwrap_or_default();
    let href = |item: &Value| {
        item.get_path("href")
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
use super::entity_access;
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
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub mod mount_barrier;
mod dispatch;
mod ticks;
pub use ticks::TickRow;
mod client_leg;
mod frames;
pub(crate) mod frame_table;
mod cascade;
mod framed_answer;
mod keyed_rows;
mod step_effects;
mod host_effects;
mod repaint;
mod viewer_scope;
mod session_life;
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
pub use mem_table::SharedArena;
mod mount_ledger;
mod mounted_tree;
mod view_record;
mod browser_reads;
mod deadlines;
pub mod owners;
pub mod viewer_dispatch;
pub(crate) mod scheduler;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub mod schedule;
pub use view_record::{client_fold, FoldFlight, FrameWrite, FramesApplied, FramesResync, FRAMES_PROTOCOL_LOG, PROGRAM_SESSION};
pub use client_leg::MountPlan;
pub(crate) use client_leg::chain_needs_server;
pub use session_life::{RequestSession, SessionActive, SessionEnded, SessionPending, SessionStream};
mod program_queries;
pub mod page_circuit;
pub mod contract_query;
mod dispatch_scope;
mod values;
mod config_forward;
mod effect_bindings;
mod completion;
mod row_intake;
pub mod load_check;
use source_handler::*;
use dispatch_scope::*;
use values::*;
use config_forward::*;
use effect_bindings::*;
use completion::*;
pub use dispatch_scope::{AskerGuard, LocaleGuard, SessionGuard};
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

impl RuntimeKernel {
    /// Start the unit of `trait_name` handling `event` on `entity_id` with the kernel's step budget.
    pub(crate) fn enter_unit_steps<'a>(&'a self, trait_name: &'a str, event: &'a str, entity_id: &'a str) -> UnitStepScope<'a> {
        UnitStepScope {
            kernel: self,
            steps: orbital_core_eval::evaluator::steps::enter(self.config.step_budget, trait_name, event),
            trait_name,
            event,
            entity_id,
        }
    }

    /// The most steps one unit of the program took.
    pub(crate) fn unit_steps_peak(&self) -> u64 {
        self.unit_steps_peak.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The steps, trait and event of the heaviest unit the program ran.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn heaviest_unit(&self) -> (u64, String, String) {
        self.heaviest_unit.lock().clone()
    }
}

impl Drop for UnitStepScope<'_> {
    fn drop(&mut self) {
        let used = self.steps.used();
        if used > self.kernel.unit_steps_peak.fetch_max(used, std::sync::atomic::Ordering::Relaxed) {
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

orbital_core_base::kernel_local! {
    static COST_SCOPE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// What [`RuntimeKernel::held_bytes`] answers: the bytes of each table, every shared allocation counted once across
/// all of them (a guest's tables count toward `guests`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeldTables {
    pub rows: u64,
    pub frames: u64,
    pub guests: u64,
    pub arenas: u64,
}

/// An open cost scope on this thread; scopes nest and the last one out closes it.
pub struct CostScope;

impl CostScope {
    pub(crate) fn enter() -> Self {
        COST_SCOPE.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for CostScope {
    fn drop(&mut self) {
        COST_SCOPE.with(|depth| depth.set(depth.get() - 1));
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
