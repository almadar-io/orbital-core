//! Guest sessions (EXEC-CONC-7): `program/open` runs a program value as a guest kernel this kernel keeps, with its own
//! rows; `program/dispatch { guest }` and `program/inputs { guest }` reach it by its handle; `program/close` ends it.
//!
//! A guest is a server-role kernel over an in-memory entity source: its fetches and persists answer from its own rows.
//! Opened with `grants` (and any shared `arenas`), which the opener's kernel `spawn` grant and its own grants must cover,
//! its asks are answered by a host holding only those grants. The key decides the lane (EXEC-CONC-0a): the asking
//! dispatch parks on an unkeyed one until it lands (answered in the kernel for a guest without grants, through the
//! opener's host for one with them); a keyed dispatch answers as a completion event.
//! A guest with no host runs on its opener's scheduler, and only turns of the guest's own processes write its state.
use orbital_core_base::json_value::{from_json_str, from_json_value};
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::guest_hosting::GuestIntegrations;
use super::lazy::{LazyProgram, LazySource};
use super::process_drive::AskScope;
use super::viewer_dispatch::{DispatchName, DispatchStart, PostTo, ViewerDispatch, ViewerReply};
use super::RuntimeKernel;
use crate::config::KernelConfig;
use crate::effects::response::{EventResponse, MountSeed};
use crate::entity_source::InMemoryEntityCache;
use crate::process_result::ProcessEventResult;
use orbital_core_base::agent_ports::AgentPortFailure;
use orbital_core_base::client_effect::ClientEffect;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::value_to_json;
use orbital_core_base::os_grants::{covers, narrow, open_refusals, narrow_program_egress, narrow_program_grants, union, KernelKind, OsGrants};
use orbital_core_base::protocols::ProtocolSide;
use orbital_core_base::schema::types::{OrbitalSchema, ProgramTrace};
use orbital_core_base::sync::RwLock;
use orbital_core_base::value::{Value, ValueMap};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::{ClientFire, RUNTIME_SINGLETON, SessionPending, TraitSnapshot, agent_ports, awaiting_sidecar_refusal, deadlines, dispatch_scope, guest_hosting, owners, page_circuit, resumable, schedule, session_life, viewer_dispatch};

mod answer;
mod client;
mod dispatch;
mod grants_lazy;
mod inputs;
mod navigate;
mod open;
mod options;
mod session;
mod ticks;

pub(super) use answer::{painter_orbitals, paints_of};
use answer::{guest_answer, serialized, stamp_owners};
pub(super) use client::client_islands;
use client::{client_program_of, split_client_program};
pub(crate) use dispatch::serve_leg_later;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) use dispatch::run_session_later;
use grants_lazy::{check_open_env, gets_program_port, lazy_from, passed_grants};
#[cfg(test)]
use grants_lazy::withhold_grants;
use navigate::{mount_payload, mounted_as, open_in_guest, routed_mounts, routed_mounts_for, seed_rows};
use open::{parse_open_program, seed_guest_rows, view_page};
pub(super) use options::{guest_handle, guest_option, refuse_unaddressed_seed, session_option};
use options::{client_kernel_option, crumb_needs_route, crumb_option, draw_seed_option, entity_seed, env_option, events_request_options, lolo_leg_options, failure,flag_option, guest_address, guest_ask, guest_refusal, guest_row, invalid, leg_option, log_option, named_guest, parse_address, program_payload, refuse_awaiting_sidecar, route_option, route_refused, serve_option, withhold_option};
pub(super) use session::{end_guest_process, in_owner, owed};
use session::{guest_failed, in_guest, post_to_guest, serve_hosted_by_opener};
pub(super) use ticks::ran_row;
use ticks::{keep_guest_clock, open_guest_hops, GuestHopSlot};
pub use ticks::GuestHops;

/// One open guest: its kernel and rows, the grants a host answers its asks under (`None`: no host ports), and each shared
/// arena of the opener it was handed, as `(opener's arena id, the guest's handle)`.
#[derive(Clone)]
pub struct GuestSession {
    pub(crate) kernel: Arc<RuntimeKernel>,
    /// The rows of a guest the opener's kernel runs itself; a hosted guest's rows are its host's.
    pub(crate) source: Option<Arc<InMemoryEntityCache>>,
    /// The host a hosted guest runs under (EXEC-CONC-7): its dispatches and mounts go through it.
    pub(crate) host: Option<Arc<dyn super::guest_hosting::GuestHost>>,
    pub(crate) grants: Option<OsGrants>,
    /// The session that opened the guest (`None`: the program): the guest ends with it and only it may address the guest (EXEC-CONC-7).
    pub(crate) opener_session: Option<String>,
    /// The process the guest is linked to and ends with: the opener's session, else the keyed row, else the program.
    pub(crate) owner: super::dispatch_scope::ProcessId,
    /// The opener's viewer runs the guest's `[client]` traits and mounts its pages; the guest answers its server legs.
    pub(crate) split: bool,
    /// The client id of a split guest's last wire leg: who its host-run items are judged for.
    viewer_client: Arc<orbital_core_base::sync::Mutex<Option<Arc<str>>>>,
    /// Opened with `client: false`: its viewers follow the guest's own stream, so no tick pass of the opener reads it.
    own_stream_only: bool,
    /// The guest's lazy programs: a split guest's viewer asks for one with `program/lazy`.
    lazy: Arc<GuestLazy>,
    arenas: Vec<(i64, Value)>,
    route: Arc<RwLock<GuestRoute>>,
    /// When a viewer's stream last ticked the guest ([`guest_ticks_now_ms`]); its host ticks it while none has lately.
    viewer_ticked_ms: Arc<std::sync::atomic::AtomicU64>,
    /// What the guest kernel's due ticks moved while a viewer watched, taken by that viewer's next pass.
    outbox: Arc<orbital_core_base::sync::Mutex<super::resumable::DispatchOutcomes>>,
    /// What the guest's tick passes painted or failed with, taken one per viewer's poll.
    painted: Arc<orbital_core_base::sync::Mutex<VecDeque<Result<Value, String>>>>,
    /// Set while a tick pass waits in the guest's mailbox, unstarted.
    pass_queued: Arc<std::sync::atomic::AtomicBool>,
    /// The tags (`program/open { log }`, e.g. app and release) every JSON log line of the guest's work carries.
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    /// The snapshots `kernel/submit` sealed of this guest; they end with it.
    pub(crate) snapshots: Arc<super::guest_snapshots::Snapshots>,
    /// A client-role guest (`program/open { role: "client" }`): its dispatches answer the legs it plans.
    pub(crate) client: Option<ClientGuest>,
    /// Who a dispatch steps as and its answer is judged for, hosted or not: set on the per-dispatch copy of the session,
    /// never on the stored one (G-CROSS-939).
    host_viewer: Option<super::HostViewer>,
    program: bool,
    /// The opener's operation, set on the per-dispatch copy like `host_viewer`.
    op: Option<super::OpId>,
    /// The open plain `.lolo` legs, shared by every copy of the session.
    pub(crate) plain_legs: PlainLegs,
    /// Opened with `trace`: the hop queue made at open, which its opener reads; `None` without `trace`.
    hops: Option<GuestHopSlot>,
}

/// Who began each open plain leg, and who its steps run as: both fixed at its begin (EXEC-FIELD-3).
#[derive(Clone, Default)]
pub(crate) struct PlainLegs(Arc<orbital_core_base::sync::Mutex<std::collections::HashMap<String, PlainLeg>>>);

#[derive(Clone)]
struct PlainLeg {
    asker: Option<Arc<str>>,
    /// `None`: the guest's program acts.
    viewer: Option<super::HostViewer>,
}

impl PlainLegs {
    pub(in crate::kernel) fn open(&self, leg: &str, asker: Option<Arc<str>>, viewer: Option<super::HostViewer>) {
        self.0.lock().insert(leg.to_string(), PlainLeg { asker, viewer });
    }

    /// Who the plain leg `leg` runs as, `None` when no plain leg has that name; refused to anyone but who began it.
    pub(in crate::kernel) fn admit(&self, leg: &str, asker: Option<&str>) -> Result<Option<Option<super::HostViewer>>, String> {
        match self.0.lock().get(leg) {
            None => Ok(None),
            Some(open) if open.asker.as_deref() == asker => Ok(Some(open.viewer.clone())),
            Some(_) => Err(format!("leg {leg} belongs to the asker that began it (EXEC-CONC-7)")),
        }
    }

    pub(in crate::kernel) fn close(&self, leg: &str) {
        self.0.lock().remove(leg);
    }
}

/// What one open guest is built from; the rest of a session starts empty.
struct GuestSessionParts {
    kernel: Arc<RuntimeKernel>,
    source: Option<Arc<InMemoryEntityCache>>,
    host: Option<Arc<dyn super::guest_hosting::GuestHost>>,
    grants: Option<OsGrants>,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    split: bool,
    own_stream_only: bool,
    lazy: Arc<GuestLazy>,
    arenas: Vec<(i64, Value)>,
    route: GuestRoute,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    client: Option<ClientGuest>,
}

impl GuestSession {
    fn new(parts: GuestSessionParts) -> Self {
        let GuestSessionParts { kernel, source, host, grants, opener_session, owner, split, own_stream_only, lazy, arenas, route, log_tags, client } = parts;
        Self {
            kernel,
            source,
            host,
            grants,
            opener_session,
            owner,
            split,
            viewer_client: Arc::default(),
            own_stream_only,
            lazy,
            arenas,
            route: Arc::new(RwLock::new(route)),
            viewer_ticked_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            outbox: Arc::default(),
            painted: Arc::default(),
            pass_queued: Arc::default(),
            log_tags,
            snapshots: Arc::default(),
            client,
            host_viewer: None,
            program: false,
            op: None,
            plain_legs: PlainLegs::default(),
            hops: None,
        }
    }
}

/// The kernel a browser host embeds (`EmbeddedKernel::new`), opened as a guest, and the topology of the host it posts to.
#[derive(Clone)]
pub(crate) struct ClientGuest {
    pub(crate) embedded: Arc<crate::embed::EmbeddedKernel>,
    /// The host holds the circuit state (`HostTopology::HoldsCircuitState`); otherwise each leg carries it.
    pub(crate) holds: bool,
}

/// How long after a viewer's last tick the host still leaves the ticking to the viewer.
const VIEWER_TICKS_FOR_MS: u64 = 250;

/// What a guest kernel's due ticks moved, for the viewer's next pass to paint ([`RuntimeKernel::guest_tick_pass`]).
pub(crate) type DueSink = Arc<dyn Fn(&super::resumable::DispatchOutcomes) + Send + Sync>;

type OpenedProgram = (
    OrbitalSchema,
    Option<std::collections::HashMap<String, OrbitalSchema>>,
    Option<(String, bool)>,
);

/// What a guest has mounted and which of those traits the routed page embeds, so a later route mounts only what is new.
#[derive(Default)]
struct GuestRoute {
    embedded: std::collections::HashSet<String>,
    mounted: std::collections::HashSet<String>,
}

/// How a guest's programs are made ready before it runs them: a mocked guest's stores unbound, and the grants it holds.
#[derive(Clone)]
struct GuestPrepare {
    mock: bool,
    apply_grants: bool,
    keep_declared: bool,
    live: bool,
    opener_held: Option<OsGrants>,
    opener_egress: Option<Vec<String>>,
    granted: Option<OsGrants>,
    withhold: Vec<GuestWithhold>,
}

/// A grant kind an opener withholds from its guest whatever the guest declares (`program/open { withhold }`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuestWithhold {
    /// `net … [listen]`: a hosted guest is served through its opener's endpoint and binds no port of its own.
    Listen,
    /// `sys: [self-signal]`: a guest shares its host's process and may not end it.
    SelfSignal,
}

/// Where a guest reads its lazy programs: none, the programs its opened value carried (`lazyPrograms`), the installed
/// behavior its value names (`lazySource`), which the host resolves one file at a time, or the files beside the program
/// it was opened from by `path`, which the host reads one at a time.
enum LazyFrom {
    None,
    Carried(std::collections::HashMap<String, OrbitalSchema>),
    Behavior(Arc<dyn super::guest_hosting::GuestHosting>, String, bool),
    Beside(Arc<dyn super::guest_hosting::GuestHosting>, String),
}

/// A guest's lazy programs: each read once, when the guest or its viewer first needs it, and prepared as its own program is.
struct GuestLazy {
    from: LazyFrom,
    prepare: GuestPrepare,
    read: orbital_core_base::sync::Mutex<std::collections::HashMap<String, OrbitalSchema>>,
}

impl GuestLazy {
    fn new(from: LazyFrom, prepare: GuestPrepare) -> Self {
        Self { from, prepare, read: orbital_core_base::sync::Mutex::new(Default::default()) }
    }
}

/// The guest kernel's own lazy loads (EXEC-LOAD-2), read through its [`GuestLazy`].
struct GuestLazySource(Arc<GuestLazy>);

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) struct SessionAsk<'a> {
    pub(crate) targets: &'a [String],
    pub(crate) event: &'a str,
    pub(crate) payload: &'a Value,
    pub(crate) row: Option<&'a str>,
    pub(crate) leg: Option<&'a Value>,
    pub(crate) reply: Option<&'a crate::resumable::GuestReply>,
}

/// [`run_session_later`] for a hosted guest: one target's dispatch, the next from its answer.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct HostedDispatch {
    session: GuestSession,
    host: Arc<dyn super::guest_hosting::GuestHost>,
    targets: VecDeque<String>,
    row: Option<String>,
    event: String,
    payload: Value,
    seed_trait: String,
    outcomes: Vec<(String, ProcessEventResult)>,
}

struct Owed(Option<super::guest_hosting::GuestLegDone>);

/// A client-role guest's answer, its legs and what it awaits, before the fields every such answer carries.
#[cfg(feature = "std")]
type ClientParts = (Value, Vec<Value>, Vec<Value>);

/// What one `Trait.EVENT` dispatch into a client-role guest is answered from.
#[cfg(feature = "std")]
struct ClientStep {
    route: Arc<RwLock<GuestRoute>>,
    orbital: String,
    trait_name: String,
    event: String,
    /// The row the seed trait held before it ran.
    seed_row: Value,
}

/// The traits a guest dispatch goes to: those its address names, or, for a bare event, every trait whose current state
/// handles it.
enum GuestTargets {
    Named(Vec<String>),
    Handling,
}

/// Field values merged over a guest trait's `@entity` before its step (`program/dispatch`'s `entity`).
type EntitySeed = serde_json::Map<String, serde_json::Value>;

/// What one dispatch into a guest delivers, and to whom.
struct GuestDelivery<'a> {
    targets: GuestTargets,
    event: &'a str,
    payload: Value,
    row: Option<String>,
    leg: Option<Value>,
    seed: Option<EntitySeed>,
}

/// The host answer a guest dispatch runs under, and the scope that answers its asks.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct HostScope {
    answering: crate::kernel::Answering,
    scope: Arc<dyn AskScope>,
}

/// One unkeyed dispatch into a guest with no host, run turn by turn on the guest's process: each step posts one dispatch
/// and goes on when it lands.
struct GuestRun {
    program: bool,
    session: GuestSession,
    viewer: Option<Arc<str>>,
    /// A run in a named guest session: that session's identity when its first step is posted, after any end it waits
    /// for; its answer is judged for it. A run naming none steps and is judged as the session's `host_viewer`.
    named_identity: Option<Arc<super::identity_session::RunIdentity>>,
    targets: GuestTargets,
    /// The targets still to be dispatched to.
    pending: VecDeque<String>,
    seed_trait: String,
    row: Option<String>,
    /// The `@entity` seed of the one step this run owes.
    seed: Option<EntitySeed>,
    event: String,
    payload: Value,
    locale: Option<String>,
    cost: bool,
    ask: GuestAsk,
    request: Option<crate::effects::response::EventRequest>,
    /// The asking step's stamp.
    now: Option<f64>,
    outcomes: Vec<(String, ProcessEventResult)>,
    admitted: Option<crate::kernel::RequestSession>,
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    host: Option<HostScope>,
}

/// One due firing of a guest's tick pass: the session it runs in, how it starts and the rows it reports.
struct Firing {
    trait_name: String,
    tick: String,
    session: Option<Arc<str>>,
    start: DispatchStart,
    rows: Vec<Value>,
}

/// One tick pass of a guest with no host, run turn by turn on the guest's process: each due tick is taken as it runs, so
/// an earlier tick's step can still change what a later one finds.
struct TickPass {
    session: GuestSession,
    viewer: Option<Arc<str>>,
    now_ms: u64,
    deadline_now: f64,
    now: Option<f64>,
    /// The ticks still to be taken; `None` until the pass has named them.
    names: Option<VecDeque<super::deadlines::DueName>>,
    due: VecDeque<super::deadlines::DueTick>,
    ran: Vec<Value>,
    outcomes: Vec<(String, ProcessEventResult)>,
    stepped_in: Vec<Option<Arc<str>>>,
    starts: Vec<usize>,
}

/// What a `program/dispatch` into a guest with no host asks of its session beyond a dispatch in it (EXEC-DIST-9): a
/// client's `request` (with its `route` and `mount`), run as a host runs one, or the session's `end`.
enum GuestAsk {
    Dispatch,
    Request(RequestPage),
    End,
}

/// The page a client request names.
#[derive(Clone)]
struct RequestPage {
    route: Option<String>,
    crumb: Option<String>,
    mount: Option<Vec<MountSeed>>,
}

/// A local guest's environment (EXEC-CONC-7): it runs with no host and no OS, so `os/getenv` reads the `env` it was opened
/// with (a name it was not given is unset) and `os/environ` lists those names; every other `os/` ask stays unanswered.
struct LocalGuestEnv(std::collections::BTreeMap<String, String>);

/// What ran in a guest: its outcomes, and the seed trait and event they answer.
struct Stepped<'a> {
    outcomes: &'a [(String, ProcessEventResult)],
    seed_trait: &'a str,
    event: &'a str,
    ran_as: RanAs<'a>,
}

/// Who a guest's step ran as: whom its answer's rows are judged for.
enum RanAs<'a> {
    /// The guest session `session` (`None`: the program session): the identity the run `held` from its start, else
    /// entered with the host's viewer when `entered`.
    Session { entered: Option<&'a super::HostViewer>, held: Option<&'a Arc<super::identity_session::RunIdentity>>, session: Option<&'a str> },
    /// Each outcome in its own guest session, in outcome order.
    Each(&'a [Option<Arc<str>>]),
}

impl RanAs<'_> {
    const PROGRAM: Self = Self::Session { entered: None, held: None, session: None };
}

/// What a guest answer says beyond its step; the default says nothing more.
#[derive(Default)]
struct AnswerContext<'a> {
    guest: Option<&'a str>,
    page: Option<(&'a [String], Option<&'a str>)>,
    access: Option<&'a super::page_circuit::PageAccessVerdict>,
    rerenders: &'a [super::Rerender],
}

/// The one unstarted tick pass of a guest: dropped as the pass starts, or with a message that never runs.
struct PassQueued(Arc<std::sync::atomic::AtomicBool>);

/// What one tick pass of a guest found (`program/live { kind: "guest" }`).
pub enum GuestTicks {
    /// The pass painted something: the answer, shaped as a `program/dispatch` answer.
    Painted(Value),
    /// Nothing was due, or what ran painted nothing.
    Idle,
    /// The guest is closed.
    Closed,
}

/// The page a guest route resolves to: the path it resolved to (none when no page matched), its mounts and every trait
/// another trait on it embeds (`@trait.X`), listed on the page or not: those paint into the embedding trait, never a slot.
struct RoutedPage {
    route: Option<String>,
    mounts: Vec<MountSeed>,
    embedded: std::collections::HashSet<String>,
    access: super::page_circuit::PageAccessVerdict,
}

/// Who runs a guest's route mount (EXEC-SEED-7: its `$MOUNT` listeners run first): the guest's host, or, with none, the
/// guest's own kernel through its mailbox.
#[derive(Clone)]
enum Mounter {
    Host(Arc<dyn super::guest_hosting::GuestHost>),
    Kernel(Arc<RuntimeKernel>),
}

/// What opening or navigating a guest answers once its mount has run.
type AnswerMounted = Box<dyn FnOnce(crate::resumable::DispatchOutcomes) -> Result<Value, AgentPortFailure> + Send>;

/// A guest open or navigation: answered, or the guest's mount still to run and what it answers after
/// (G-ORBITAL-CORE-366).
enum Opened {
    Answer(Value),
    Mounting {
        mounter: Mounter,
        route: Option<String>,
        crumb: Option<String>,
        /// The program's own seeds, mounted first and alone when `viewer` asked for the rest.
        program_seeds: Vec<MountSeed>,
        seeds: Vec<MountSeed>,
        /// Who `seeds` and the route's `$MOUNT` step as; `None`: the program.
        viewer: Option<super::HostViewer>,
        payload: Value,
        op: &'static str,
        then: AnswerMounted,
    },
}

/// One `program/navigate`: what it was asked, for the work that prepares the page and mounts it.
struct Navigation {
    session: GuestSession,
    handle: String,
    route: String,
    rows: Option<Value>,
    remount: bool,
    mount: bool,
    crumb: Option<String>,
    now: Option<f64>,
    /// Who asked, read where it was asked.
    asked: Option<super::HostViewer>,
}

/// The part of an open that reads and writes the guest.
type OpenBody = Box<dyn FnOnce() -> Result<Opened, AgentPortFailure> + Send>;

/// What `program/open` asked of a client-role guest.
struct ClientOpen {
    holds: bool,
    route: Option<String>,
    client_id: String,
}

/// What `program/open` asked of a server guest, read once from its options: every option's refusal is here.
struct GuestSpec {
    budget: Option<u64>,
    serve: bool,
    path: Option<String>,
    give_program: bool,
    program_if_declared: bool,
    split: bool,
    client: bool,
    mount: bool,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    draw_seed: Option<String>,
    lolo: bool,
    client_kernel: Option<(orbital_core_base::schema::DispatchKernel, Option<Value>)>,
    local: bool,
    grants: Option<Value>,
    arenas: Option<Value>,
    keep_declared: bool,
    withhold: Vec<GuestWithhold>,
    integrations: GuestIntegrations,
    cwd: Option<String>,
    env: Vec<(String, Option<String>)>,
    rows: Option<Value>,
    route: Option<String>,
    /// `trace: { capacity, everyMs }`: the most hops held for the guest's opener, and a split client's batch interval.
    trace: Option<ProgramTrace>,
}

/// Which kind of guest `program/open` asked for.
enum GuestOpen {
    Client,
    Server(Box<GuestSpec>),
}

type HandedArenas = Vec<(i64, Arc<super::mem_table::SharedArena>)>;

/// What `program/open` took from its options and its opener, to make the guest's kernel once the program is read.
struct GuestBuild {
    hosting: Option<Arc<dyn super::guest_hosting::GuestHosting>>,
    integrations: GuestIntegrations,
    cwd: Option<String>,
    env: Vec<(String, Option<String>)>,
    give_program: bool,
    program_if_declared: bool,
    split: bool,
    give_client: bool,
    lolo: bool,
    keep_declared: bool,
    withhold: Vec<GuestWithhold>,
    granted: Option<OsGrants>,
    opener_held: Option<OsGrants>,
    opener_egress: Vec<String>,
    guest_seq: Arc<std::sync::atomic::AtomicU64>,
    opener: Arc<RuntimeKernel>,
    step_budget: u64,
    opener_clock: Option<crate::config::DispatchClock>,
    serve: bool,
    cost_meter: Option<Arc<dyn orbital_core_base::cost::CostMeter>>,
    local: bool,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    draw_seed: Option<String>,
    client_kernel: Option<(orbital_core_base::schema::DispatchKernel, Option<Value>)>,
    rows: Option<Value>,
    handed: HandedArenas,
    route: Option<String>,
    mount: bool,
    asker_now: Option<f64>,
    asked: Option<super::HostViewer>,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    guests: Arc<RwLock<std::collections::HashMap<String, GuestSession>>>,
    lives: Arc<super::session_life::SessionLives>,
    settler: Option<Arc<dyn Fn() + Send + Sync>>,
    trace: Option<ProgramTrace>,
}

/// A guest's kernel, with the rows it holds when the opener's kernel runs it.
type GuestKernelRows = (Arc<RuntimeKernel>, Option<Arc<InMemoryEntityCache>>);

/// A registered guest still to be seeded, mounted and listed: the part of its open that runs as its own message.
struct GuestBoot {
    handle: String,
    guest: Arc<RuntimeKernel>,
    source: Option<Arc<InMemoryEntityCache>>,
    host: Option<Arc<dyn super::guest_hosting::GuestHost>>,
    lazy: Arc<GuestLazy>,
    client: Option<Value>,
    client_islands: Option<Value>,
    granted: Option<OsGrants>,
    split: bool,
    own_stream_only: bool,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    rows: Option<Value>,
    handed: HandedArenas,
    route: Option<String>,
    mount: bool,
    asker_now: Option<f64>,
    asked: Option<super::HostViewer>,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    guests: Arc<RwLock<std::collections::HashMap<String, GuestSession>>>,
    lives: Arc<super::session_life::SessionLives>,
    settler: Option<Arc<dyn Fn() + Send + Sync>>,
    hops: Option<GuestHopSlot>,
}

/// A guest whose mount has been planned: listed and answered once it has run.
struct OpenedGuest {
    stamp: Option<super::dispatch_scope::DispatchStamp>,
    handle: String,
    guest: Arc<RuntimeKernel>,
    source: Option<Arc<InMemoryEntityCache>>,
    host: Option<Arc<dyn super::guest_hosting::GuestHost>>,
    lazy: Arc<GuestLazy>,
    client: Option<Value>,
    client_islands: Option<Value>,
    granted: Option<OsGrants>,
    split: bool,
    own_stream_only: bool,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    mount: bool,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    guests: Arc<RwLock<std::collections::HashMap<String, GuestSession>>>,
    lives: Arc<super::session_life::SessionLives>,
    settler: Option<Arc<dyn Fn() + Send + Sync>>,
    arenas: Vec<(i64, Value)>,
    seeds: Vec<MountSeed>,
    page: Vec<String>,
    resolved: Option<String>,
    embedded: std::collections::HashSet<String>,
    access: super::page_circuit::PageAccessVerdict,
    viewer: Option<super::HostViewer>,
    hops: Option<GuestHopSlot>,
}

#[cfg(test)]
mod withhold_tests;

#[cfg(test)]
mod mock_store_tests;

#[cfg(test)]
mod seed_rows_tests;

#[cfg(test)]
mod lazy_source_tests;

#[cfg(test)]
mod hosted_guest_serving_tests;

#[cfg(test)]
mod coalesced_pass_tests;

#[cfg(test)]
mod awaiting_sidecar_tests;

#[cfg(test)]
mod step_seed_tests;

#[cfg(test)]
mod remount_initial_state_tests;
