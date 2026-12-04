//! The server-role embedding: a `Server`-environment [`RuntimeKernel`] whose every read, write,
//! service call and substrate operator is an `Await` the host answers. A JavaScript host cannot block
//! on a promise, so it starts a dispatch, answers the requests it is handed (in any order, all at
//! once) and resumes. The continuation never leaves this module; only requests and answers cross.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::kernel::scheduler::pick::{Queued, RunQueue as PickQueue};
use super::wire::{AskerWire, CallSiteWire, FiredTick, Settled, Wake, IoReplyWire, NextWire, PendingRequestWire, ResolveProgressWire, ServerProgressWire};
use crate::effects::response::RunTick;
use crate::effects::executor::{ServiceHandler, SubstrateHandler};
use crate::resumable::{completion_event, CallSite, DispatchContinuation, DispatchError, DispatchOutcomes, HostAnswered, IoReply, PendingRequest, Progress, ResolveContinuation, ResolveProgress};
use crate::row_query::RowPage;
use orbital_core_base::js_readable::to_js_readable_json;
use orbital_core_base::row_set::RowSetRef;
use crate::config::KernelConfig;
use crate::tick_clock::Calendar;
use crate::kernel::request::{Opened, RequestCaller, RequestFailure, RequestPlan, RequestRun};
use crate::kernel::{EntryError, KernelError, LiveStream, RequestSession, RuntimeKernel, SessionStream};
use crate::entity_source::EntitySource;
use crate::effects::response::{EventRequest, EventResponse};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::failure::Refusal;
use orbital_core_base::os::{OsError, OsOp};
#[cfg(feature = "std")]
use orbital_core_base::os_grants::{resolve_anchored_args, EnvSnapshot, FsMode, OsAnchors};
use orbital_core_base::os_grants::{OsGrants, OsRequirement};
use orbital_core_base::value::Value;
use orbital_core_base::sync::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Where a server dispatch stands.
#[derive(Debug)]
#[expect(clippy::large_enum_variant, reason = "public unboxed layout is the API; pinned by tests/public_layout_contract.rs")]
pub enum ServerProgress {
    Done(EventResponse),
    Await {
        flight: u64,
        requests: Vec<PendingRequest>,
    },
    /// A dispatch parked on a host ask holds the request's process, so the kernel queued the request in arrival order
    /// (EXEC-CONC-2); [`EmbeddedServer::next`] starts it, under this ticket, once the process is free.
    Queued {
        ticket: u64,
    },
}

impl From<&ServerProgress> for ServerProgressWire {
    fn from(progress: &ServerProgress) -> Self {
        match progress {
            ServerProgress::Done(response) => ServerProgressWire::Done {
                response: response.clone(),
            },
            ServerProgress::Await { flight, requests } => ServerProgressWire::Await {
                flight: *flight,
                requests: requests.iter().map(PendingRequestWire::from).collect(),
            },
            ServerProgress::Queued { ticket } => ServerProgressWire::Queued { ticket: *ticket },
        }
    }
}

/// Where a row-set resolve stands: the page, or the reads the host answers next.
#[derive(Debug)]
pub enum ServerResolve {
    Done(RowPage),
    Await {
        flight: u64,
        requests: Vec<PendingRequest>,
    },
}

impl From<&ServerResolve> for ResolveProgressWire {
    fn from(progress: &ServerResolve) -> Self {
        match progress {
            ServerResolve::Done(page) => ResolveProgressWire::Done {
                rows: page.rows.clone(),
                total: page.total,
            },
            ServerResolve::Await { flight, requests } => ResolveProgressWire::Await {
                flight: *flight,
                requests: requests.iter().map(PendingRequestWire::from).collect(),
            },
        }
    }
}

struct Flight {
    continuation: DispatchContinuation,
    /// The opened request the dispatch runs: its session is held active until the dispatch ends (EXEC-DIST-9).
    run: Box<RequestRun>,
    /// The trait a tick firing runs: its response is the tick's, which never reports a rejected seed.
    tick: Option<String>,
}

/// Work that arrived while a dispatch parked on a host ask held its process, waiting its turn: a new request, or the
/// answers of a dispatch parked without holding it (a keyed ask), whose resumption is a message to its process like any
/// other.
enum Waiting {
    Start { orbital: String, request: Box<EventRequest>, caller: RequestCaller, held: RequestSession },
    Resume { flight: u64, replies: Vec<IoReply>, process: Option<String> },
}

impl Waiting {
    /// The process the work is for: its session, `None` for the program's.
    fn process(&self) -> Option<&str> {
        match self {
            Waiting::Start { request, .. } => request.client_id.as_deref(),
            Waiting::Resume { process, .. } => process.as_deref(),
        }
    }

    /// The pick rank: the rest of a dispatch parked on a host answer runs before a request that has not started.
    fn rank(&self) -> u8 {
        match self {
            Waiting::Resume { .. } => 0,
            Waiting::Start { .. } => 1,
        }
    }
}

/// The work that cannot run yet, as processes ready to run, each under the ticket it answers with.
#[derive(Default)]
struct RunQueue {
    ready: PickQueue<(u64, Waiting)>,
}

impl RunQueue {
    fn push(&mut self, ticket: u64, work: Waiting) {
        let rank = work.rank();
        self.ready.push(Queued::new((ticket, work), rank));
    }

    /// Whether work for `process` waits: later work for it queues behind it.
    fn waits_for(&self, process: Option<&str>) -> bool {
        self.ready.iter().any(|(_, work)| work.process() == process)
    }

    /// The next to run by the one pick rule: the lowest rank, then the earliest arrival, among the work whose process is
    /// not `held`.
    fn take_next(&mut self, held: impl Fn(Option<&str>) -> bool) -> Option<(u64, Waiting)> {
        self.ready.take_where(|(_, work)| !held(work.process())).map(|entry| entry.item)
    }

    fn retain(&mut self, keep: impl Fn(&Waiting) -> bool) {
        self.ready.retain(|(_, work)| keep(work));
    }
}

/// A server-role kernel and the dispatches it has in flight.
pub struct EmbeddedServer {
    kernel: Arc<RuntimeKernel>,
    /// The coalesced relay of tick-stamped dispatches to the other clients.
    tick_relay: Mutex<super::tick_relay::TickRelay>,
    flights: Mutex<HashMap<u64, Flight>>,
    /// The parked dispatches dropped because their session ended, by flight, with that session: the host's late answer to
    /// one is refused as `SESSION_ENDED` (EXEC-CONC-9a).
    ended_flights: Mutex<HashMap<u64, String>>,
    /// The live streams the host reported open, by the id it closes them with: while one is open its session lives.
    streams: Mutex<HashMap<u64, SessionStream>>,
    /// The client live streams the host opened, by the id it reads and closes them with.
    live_streams: Mutex<HashMap<u64, LiveStream>>,
    /// The run queue: what waits for its process. The kernel, not the host, picks what runs next (a resume before a later start).
    queued: Mutex<RunQueue>,
    /// Row-set resolves waiting on the host; they share `next_flight`'s ids with the dispatches.
    resolves: Mutex<HashMap<u64, ResolveContinuation>>,
    next_flight: Mutex<u64>,
    dispatch_stream: Mutex<Vec<crate::effects::live_push::StreamItem>>,
    /// The `gpu/` asks, answers and completion payloads the server holds for a host that installed a GPU answerer in
    /// it ([`Self::hold_gpu`]): their bytes never cross the host boundary.
    held: Mutex<HeldGpu>,
}

/// A `gpu/` ask the server holds for the host's installed answerer, as the kernel asked it.
#[derive(Debug, Clone)]
pub struct HeldGpuAsk {
    pub op: OsOp,
    pub args: Vec<Value>,
    pub key: Option<String>,
    pub site: Option<CallSiteWire>,
    pub orbital: Option<String>,
}

/// A held ask's deferred completion: the route event the kernel fires and the ticket its payload is held under. The
/// host starts it as an ordinary request naming `heldPayload`.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldGpuCompletion {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orbital: Option<String>,
    pub trait_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    pub event: String,
    pub held_payload: u64,
}

/// The completion of the held ask `ask`: the route event `outcome` fires on its call site, its payload kept by `hold`
/// under the ticket it returns, so the payload never crosses to the host. `None` when the ask has no route for this
/// outcome (EXEC-QUEUE-10). The server and the client role hold their gpu asks through it.
pub(crate) fn held_completion(
    kernel: &RuntimeKernel,
    ask: &HeldGpuAsk,
    outcome: Result<Value, OsError>,
    hold: impl FnOnce(Value) -> u64,
) -> Option<HeldGpuCompletion> {
    let (wire, key) = (ask.site.clone()?, ask.key.as_deref()?);
    let entity_id = wire.entity_id.clone();
    let site = CallSite::from(wire);
    let (event, payload, _) = kernel.completion_route(&site, key, outcome)?;
    Some(HeldGpuCompletion {
        orbital: site.orbital.clone().or_else(|| ask.orbital.clone()),
        trait_name: site.trait_name,
        entity_id,
        event,
        held_payload: hold(payload),
    })
}

#[derive(Debug, Default)]
struct HeldGpu {
    on: bool,
    asks: HashMap<u64, HeldGpuAsk>,
    answers: HashMap<u64, Result<Value, OsError>>,
    payloads: HashMap<u64, Value>,
}

#[cfg(feature = "std")]
/// A host's anchors as it sends them: its home and start directories, its executable's directory and its boot
/// environment.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OsAnchorsWire {
    #[serde(default)]
    home: Option<std::path::PathBuf>,
    #[serde(default)]
    start: Option<std::path::PathBuf>,
    #[serde(default)]
    exe_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    exe: Option<std::path::PathBuf>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
}

/// The row source and config of a server-role kernel whose host answers every ask.
fn host_answered() -> (Arc<dyn EntitySource>, KernelConfig) {
    let host = Arc::new(HostAnswered);
    let config = KernelConfig {
        environment: RuntimeEnvironment::Server,
        service_handler: Some(host.clone() as Arc<dyn ServiceHandler>),
        substrate_handler: Some(host.clone() as Arc<dyn SubstrateHandler>),
        runtime_rows_in_kernel: true,
        step_budget: crate::config::SERVED_STEP_BUDGET,
        ..KernelConfig::default()
    };
    (host as Arc<dyn EntitySource>, config)
}

impl EmbeddedServer {
    /// Register an already-resolved schema in a fresh server-role kernel.
    pub fn new(schema: OrbitalSchema) -> Result<Self, EntryError> {
        Self::with_lazy_source(schema, None)
    }

    /// [`Self::new`] for a program whose `uses lazy` orbitals the kernel loads through `lazy` on the first dispatch that
    /// reaches them (EXEC-LOAD-2). Without a source a lazy page is the client's to open.
    pub fn with_lazy_source(
        schema: OrbitalSchema,
        lazy: Option<Arc<dyn crate::kernel::lazy::LazySource>>,
    ) -> Result<Self, EntryError> {
        Self::built(schema, lazy, KernelConfig::default().load_check)
    }

    /// [`Self::new`] whose registration runs the check at load in `load_check` mode (EXEC-LOAD-3).
    pub fn with_load_check(schema: OrbitalSchema, load_check: crate::config::LoadCheck) -> Result<Self, EntryError> {
        Self::built(schema, None, load_check)
    }

    fn built(
        schema: OrbitalSchema,
        lazy: Option<Arc<dyn crate::kernel::lazy::LazySource>>,
        load_check: crate::config::LoadCheck,
    ) -> Result<Self, EntryError> {
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        orbital_core_eval::language_loader::preflight().map_err(EntryError::Language)?;
        let (host, config) = host_answered();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, host, KernelConfig { load_check, ..config }).shared();
        kernel.answer_calls_by_host();
        if let Some(lazy) = lazy {
            kernel.set_lazy_source(lazy);
        }
        kernel
            .register_schema(schema)
            .map_err(EntryError::Register)?;
        Ok(Self {
            kernel,
            tick_relay: Mutex::new(Default::default()),
            flights: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            live_streams: Mutex::new(HashMap::new()),
            queued: Mutex::new(RunQueue::default()),
            resolves: Mutex::new(HashMap::new()),
            ended_flights: Mutex::new(HashMap::new()),
            next_flight: Mutex::new(0),
            dispatch_stream: Mutex::new(Vec::new()),
            held: Mutex::new(HeldGpu::default()),
        })
    }

    /// A server holding this one's registered program and none of its session ([`RuntimeKernel::fork_session`]):
    /// its mounted ticks and locales carry over, nothing a dispatch left does.
    pub fn fork_session(&self) -> Result<Self, EntryError> {
        let (host, config) = host_answered();
        let kernel = self.kernel.fork_session(host, config).map_err(EntryError::ForkSession)?.shared();
        kernel.answer_calls_by_host();
        Ok(Self {
            kernel,
            tick_relay: Mutex::new(Default::default()),
            flights: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            live_streams: Mutex::new(HashMap::new()),
            queued: Mutex::new(RunQueue::default()),
            resolves: Mutex::new(HashMap::new()),
            ended_flights: Mutex::new(HashMap::new()),
            next_flight: Mutex::new(0),
            dispatch_stream: Mutex::new(Vec::new()),
            held: Mutex::new(HeldGpu::default()),
        })
    }

    /// A fresh control program using this app's entity policies; app routes, sessions and grants are not inherited.
    pub fn fork_program(&self, schema: OrbitalSchema) -> Result<Self, EntryError> {
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        let (host, config) = host_answered();
        let kernel = self
            .kernel
            .program_context(host, config, schema)
            .map_err(EntryError::ForkProgram)?.shared();
        kernel.answer_calls_by_host();
        Ok(Self {
            kernel,
            tick_relay: Mutex::new(Default::default()),
            flights: Mutex::new(HashMap::new()),
            streams: Mutex::new(HashMap::new()),
            live_streams: Mutex::new(HashMap::new()),
            queued: Mutex::new(RunQueue::default()),
            resolves: Mutex::new(HashMap::new()),
            ended_flights: Mutex::new(HashMap::new()),
            next_flight: Mutex::new(0),
            dispatch_stream: Mutex::new(Vec::new()),
            held: Mutex::new(HeldGpu::default()),
        })
    }

    pub fn kernel(&self) -> &RuntimeKernel {
        &self.kernel
    }

    /// Name the program whose declared credentials this server's credential effects manage
    /// ([`RuntimeKernel::set_managed_program`]).
    pub fn set_managed_program(&self, program: &serde_json::Value) {
        self.kernel.set_managed_program(program);
    }

    /// Declare what the host's row store honours for `entity_type`, as JSON: `query` is a
    /// `QueryCapabilities`, `write` a `WriteCapabilities`; either may be `null` to declare nothing.
    pub fn set_capabilities_json(
        &self,
        entity_type: &str,
        query_json: &str,
        write_json: &str,
    ) -> Result<(), String> {
        let query: Option<crate::row_query::QueryCapabilities> =
            orbital_core_base::json_value::parse_deep_json(query_json, "query_json")?;
        let write: Option<crate::row_query::WriteCapabilities> =
            orbital_core_base::json_value::parse_deep_json(write_json, "write_json")?;
        if let Some(q) = query {
            self.kernel.set_query_capabilities(entity_type, q);
        }
        if let Some(w) = write {
            self.kernel.set_write_capabilities(entity_type, w);
        }
        Ok(())
    }

    /// Put `rows` into the kernel's own store for `entity_type`, each under its `id`: how a host or a test
    /// gives a `[runtime]` entity rows, which are never a host ask.
    pub fn seed_rows(&self, entity_type: &str, rows: &[Value]) -> Result<(), String> {
        let rows = self.kernel.new_rows(entity_type, rows);
        if let Some(misfit) = self.kernel.rows_misfit(entity_type, &rows) {
            return Err(format!("seed_rows: {misfit}"));
        }
        for row in &rows {
            let id = row
                .get_path("id")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("seed_rows: a {entity_type} row has no string id"))?;
            self.kernel.entity_source().write(entity_type, id, row)?;
        }
        Ok(())
    }

    /// One pass of the tick clock at monotonic `now_ms`: the `(orbital, trait, tick)` triples due now that this server
    /// runs, the `[background]` ticks and those of a trait some client has mounted ([`Self::mount_client`]). The host
    /// starts each as a `runTick` request to the orbital named. Same selection as the native host's tick pass for
    /// `[background]` ticks.
    pub fn tick_pass(&self, now_ms: u64) -> BTreeMap<String, Vec<FiredTick>> {
        let due = self.kernel.due_ticks_at(now_ms, || Calendar::at(self.kernel.clock_now() as i64));
        let mut by_orbital: BTreeMap<String, Vec<FiredTick>> = BTreeMap::new();
        for (trait_name, tick) in due {
            let Some(orbital) = self.kernel.tick_orbital(&trait_name, &tick) else { continue };
            let orbital = orbital.as_str();
            let entry = FiredTick { trait_name, tick };
            match by_orbital.get_mut(orbital) {
                Some(ticks) => ticks.push(entry),
                None => {
                    by_orbital.insert(orbital.to_string(), vec![entry]);
                }
            }
        }
        by_orbital
    }

    /// The one fact a host's clock needs (P-058 step 11 W7, W10): how many milliseconds after monotonic `now_ms` the
    /// next [`Self::wake`] can hand it anything, the declared ticks, the armed deadlines and the relay window alike;
    /// `None` while nothing is due ever. A host sleeps until then, and asks again after each request it posts.
    pub fn next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.kernel.next_wake_in_ms(now_ms).into_iter().chain(self.tick_relay.lock().due_in_ms(now_ms)).min()
    }

    /// One wake of the program's clock at monotonic `now_ms`: the ticks due ([`Self::tick_pass`]), the relayed items
    /// whose window has closed, and the next wake.
    pub fn wake(&self, now_ms: u64) -> Wake {
        let ticks = self.tick_pass(now_ms);
        let relayed = self.tick_relay.lock().flush_due(now_ms);
        Wake { ticks, relayed, next_wake_in_ms: self.next_wake_in_ms(now_ms) }
    }

    /// Whether the program declares any tick: a host runs its timer only then.
    pub fn declares_ticks(&self) -> bool {
        self.kernel.declares_ticks()
    }

    /// Stop the tick clock; declared ticks and their phase are kept.
    pub fn tick_pause(&self) {
        self.kernel.tick_pause();
    }

    /// Restart the tick clock; the paused span is never counted.
    pub fn tick_resume(&self) {
        self.kernel.tick_resume();
    }

    /// Whether the tick clock is stopped.
    pub fn tick_paused(&self) -> bool {
        self.kernel.tick_paused()
    }

    /// This host holds the circuit state ([`RuntimeKernel::set_stateful`]).
    pub fn set_stateful(&self, stateful: bool) {
        self.kernel.set_stateful(stateful);
    }

    /// `client` has mounted `traits` of `orbital`: their mount-scoped ticks fire while any client holds them. A request
    /// derives this itself ([`Self::start`]); a host calls it for a mount it makes outside a request.
    pub fn mount_client(&self, client: &str, orbital: &str, traits: Vec<String>) {
        self.kernel.mount_client(client, orbital, traits);
    }

    /// `client` has unmounted `traits` of `orbital`.
    pub fn unmount_client(&self, client: &str, orbital: &str, traits: Vec<String>) {
        self.kernel.unmount_client(client, orbital, traits);
    }

    /// `client` is gone: everything it had mounted is released. A session the kernel frees (EXEC-DIST-9) releases its
    /// client the same way.
    pub fn release_client(&self, client: &str) {
        self.kernel.release_client(client);
    }

    /// Queue the tick-stamped dispatch `request` of `orbital`, at monotonic `now_ms`, for the coalesced peer relay:
    /// newest per (origin client, orbital, event) wins, and the window's items come out of the [`Self::wake`] at its
    /// close. `false` for a request with no tick.
    pub fn relay_tick(&self, orbital: &str, request: &EventRequest, now_ms: u64) -> bool {
        self.tick_relay.lock().queue(orbital, request, now_ms)
    }

    /// The window's cadence in ms; the default is 50 (≈20 Hz).
    pub fn set_tick_relay_interval(&self, interval_ms: u64) {
        self.tick_relay.lock().set_interval(interval_ms);
    }

    /// The kernel's mounts for a host start on `side` (EXEC-ENDPOINT-3).
    pub fn boot_mounts(&self, side: orbital_core_base::protocols::ProtocolSide) -> Vec<crate::effects::response::MountSeed> {
        let turn = self.kernel.host_turn(None);
        turn.boot_mounts(side)
    }

    /// The answer to one [`crate::kernel::contract_query::ContractQuery`] about the registered program, as JSON.
    pub fn contract_query(&self, query: crate::kernel::contract_query::ContractQuery) -> Result<serde_json::Value, String> {
        self.kernel.contract_query(query)
    }

    /// The kernel's mounts for a client opening `route_path` (EXEC-ENDPOINT-3).
    pub fn page_circuit(&self, page: Option<&str>, route: Option<&str>) -> Result<crate::kernel::page_circuit::PageCircuit, String> {
        let turn = self.kernel.host_turn(None);
        turn.page_circuit(page, route)
    }

    pub fn route_mounts(&self, route_path: &str) -> Vec<crate::effects::response::MountSeed> {
        let turn = self.kernel.host_turn(None);
        turn.route_mounts(route_path)
    }

    /// Add traits to the current mount without dropping those already mounted.
    pub fn mount(&self, traits: Vec<String>) {
        let turn = self.kernel.host_turn(None);
        turn.mount_traits(traits);
    }

    /// A new mount replacing the previous one.
    pub fn remount(&self, traits: Vec<String>) {
        let turn = self.kernel.host_turn(None);
        turn.remount_traits(traits);
    }

    /// The state a trait instance holds: its current one, or its initial one while nothing has touched it (a trait that has
    /// not mounted yet is at its initial state, as the whole-orbital `states` of a response says); `""` for a trait the
    /// program does not declare.
    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        let turn = self.kernel.host_turn(None);
        turn
            .held_states(&[trait_name.to_string()], entity_id)
            .remove(trait_name)
            .unwrap_or_default()
    }

    /// How many dispatches are waiting on the host.
    pub fn in_flight(&self) -> usize {
        self.flights.lock().len() + self.resolves.lock().len()
    }

    /// Forget a dispatch the host gave up on.
    pub fn abandon(&self, flight: u64) -> bool {
        self.queued.lock().retain(|work| !matches!(work, Waiting::Resume { flight: waiting, .. } if *waiting == flight));
        let ended = self.ended_flights.lock().remove(&flight).is_some();
        self.flights.lock().remove(&flight).is_some() || self.resolves.lock().remove(&flight).is_some() || ended
    }

    /// Drop every parked dispatch whose session ended while it waited, with the process hold it kept (EXEC-DIST-9,
    /// EXEC-CONC-9a): the work queued behind it runs, and the host's later answer to it is refused.
    fn drop_ended_flights(&self) {
        let dropped: Vec<(u64, Flight)> = {
            let mut flights = self.flights.lock();
            let ended: Vec<u64> = flights
                .iter()
                .filter(|(_, flight)| flight.run.session().is_some_and(|session| self.kernel.session_ended(session)))
                .map(|(id, _)| *id)
                .collect();
            ended.into_iter().filter_map(|id| flights.remove(&id).map(|flight| (id, flight))).collect()
        };
        if dropped.is_empty() {
            return;
        }
        let mut ended = self.ended_flights.lock();
        for (id, flight) in &dropped {
            ended.insert(*id, flight.run.session().unwrap_or_default().to_string());
        }
        drop(ended);
        let sessions: Vec<String> = dropped.iter().filter_map(|(_, flight)| flight.run.session().map(str::to_string)).collect();
        drop(dropped);
        for session in sessions {
            self.kernel.run_session_end(&session);
        }
    }

    /// The refusal for an answer to `flight`, which no dispatch waits as: `SESSION_ENDED` when its session's end dropped it.
    fn missing_flight(&self, flight: u64) -> ServerRefusal {
        match self.ended_flights.lock().remove(&flight) {
            Some(session) => ServerRefusal::of(
                orbital_core_base::failure::SessionRefusal::Ended.refusal(),
                format!("session {session} ended while its dispatch (flight {flight}) was parked: mount again with the frames the client holds"),
            ),
            None => ServerRefusal::of(Refusal::RESUME_REFUSED, format!("no dispatch is waiting as flight {flight}")),
        }
    }

    fn refused(failure: RequestFailure) -> ServerRefusal {
        ServerRefusal::from(failure)
    }

    /// `reference` resolved for the session `client_id` names (the program session with none) against the
    /// host-answered store (EXEC-RENDER-3): the ids that still match its query and the `@read` of that session's
    /// identity (EXEC-IDENTITY-1), a missing or hidden row omitted and `total` re-counted. Each read is a request the
    /// host answers, as in a dispatch; resume the flight with [`Self::resume_resolve`].
    pub fn resolve_rows(
        &self,
        reference: &RowSetRef,
        client_id: Option<&str>,
    ) -> Result<ServerResolve, ServerRefusal> {
        let turn = self.kernel.host_turn(None);
        let _admitted = turn.admit_or_refuse(client_id, false, false).map_err(Self::refused)?;
        let progress = turn
            .start_resolve_rows(reference, client_id)
            .map_err(dispatch_error)?;
        Ok(self.settle_resolve(progress))
    }

    /// Go on with a resolve `flight`, given an answer to each request it is waiting on.
    pub fn resume_resolve(
        &self,
        flight: u64,
        replies: Vec<IoReply>,
    ) -> Result<ServerResolve, ServerRefusal> {
        let turn = self.kernel.host_turn(None);
        let continuation = self
            .resolves
            .lock()
            .remove(&flight)
            .ok_or_else(|| ServerRefusal::of(Refusal::RESUME_REFUSED, format!("no resolve is waiting as flight {flight}")))?;
        let progress = turn
            .resume_resolve_rows(continuation, replies)
            .map_err(dispatch_error)?;
        Ok(self.settle_resolve(progress))
    }

    /// Run `wake` once resolve `flight`, which awaited no host request, has the reply it is parked on: at once when it has. The kernel's wake: the
    /// host resumes the flight when told. `false` when no resolve waits as `flight`.
    pub fn when_resolve_ready(&self, flight: u64, wake: Box<dyn FnOnce() + Send>) -> bool {
        let resolves = self.resolves.lock();
        let Some(continuation) = resolves.get(&flight) else { return false };
        if continuation.reply_ready() {
            drop(resolves);
            wake();
        } else {
            continuation.when_reply_ready(wake);
        }
        true
    }

    /// [`Self::resolve_rows`] over JSON: the reference in, a `ResolveProgressWire` out.
    pub fn resolve_rows_json(&self, ref_json: &str, client_id: Option<&str>) -> Result<String, ServerRefusal> {
        let reference: RowSetRef =
            orbital_core_base::json_value::parse_deep_json(ref_json, "ref_json").map_err(ServerRefusal::invalid)?;
        let progress = self.resolve_rows(&reference, client_id)?;
        to_js_readable_json(&ResolveProgressWire::from(&progress)).map_err(ServerRefusal::from)
    }

    /// [`Self::resume_resolve`] over JSON: the answers (`IoReplyWire[]`) in, a `ResolveProgressWire` out.
    pub fn resume_resolve_json(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        let replies: Vec<IoReplyWire> =
            orbital_core_base::json_value::parse_deep_json(replies_json, "replies_json").map_err(ServerRefusal::invalid)?;
        let progress =
            self.resume_resolve(flight, replies.into_iter().map(IoReply::from).collect())?;
        to_js_readable_json(&ResolveProgressWire::from(&progress)).map_err(ServerRefusal::from)
    }

    fn settle_resolve(&self, progress: ResolveProgress) -> ServerResolve {
        match progress {
            ResolveProgress::Done(page) => ServerResolve::Done(page),
            ResolveProgress::Await {
                continuation,
                requests,
            } => {
                let flight = self.next_id();
                self.resolves.lock().insert(flight, continuation);
                ServerResolve::Await { flight, requests }
            }
        }
    }

    /// Start `request` against `orbital`. A delegated leg (`traits` / `entityByTrait`) first seeds the client's
    /// states and rows. A mount batch seeds each lifecycle event; otherwise the target is `targetTrait`, else
    /// every declared trait of `traits`, else every trait of the orbital whose held state handles the event.
    ///
    /// While a dispatch parked on a host ask holds the request's process, or earlier requests still wait for it, the
    /// request is queued behind them and answered `Queued`; the host starts nothing itself (EXEC-CONC-2). A request for
    /// another process starts at once.
    pub fn start(&self, orbital: &str, request: EventRequest) -> Result<ServerProgress, ServerRefusal> {
        self.start_as(orbital, request, RequestCaller::default())
    }

    /// [`Self::start`] for a client's request: the kernel admits only an event the client side can produce or a declared
    /// external input (G-CROSS-959).
    pub fn start_client(&self, orbital: &str, request: EventRequest) -> Result<ServerProgress, ServerRefusal> {
        self.start_as(orbital, request, RequestCaller { client: true, ..RequestCaller::default() })
    }

    /// [`Self::start`] for a caller the request does not describe: `input` admits only a declared external input of the
    /// request's trait, `wire` is a browser's request (EXEC-DIST). The kernel's `open_request` refuses what it refuses.
    pub fn start_as(&self, orbital: &str, mut request: EventRequest, caller: RequestCaller) -> Result<ServerProgress, ServerRefusal> {
        let turn = self.kernel.host_turn(None);
        if let Some(ticket) = request.held_payload.take() {
            let payload = self.held.lock().payloads.remove(&ticket);
            request.payload = Some(payload.ok_or_else(|| ServerRefusal::of(Refusal::INVALID_REQUEST, format!("no completion payload is held as {ticket}")))?);
        }
        self.drop_ended_flights();
        let process = request.client_id.clone();
        if let Some(asker) = request.asked_under {
            if self.flights.lock().get(&asker).is_some_and(|f| f.continuation.holds_process() && f.run.session() == process.as_deref()) {
                return Err(ServerRefusal::of(Refusal::DISPATCH_NO_REPLY, format!("a dispatch made while answering dispatch #{asker}'s host asks runs in the process that dispatch holds until this answer: it would wait on itself (EXEC-CONC-2)")));
            }
        }
        let mut queued = self.queued.lock();
        if self.process_held(process.as_deref()) || queued.waits_for(process.as_deref()) {
            let held = turn.admit_or_refuse(request.client_id.as_deref(), RuntimeKernel::request_mounts(&request), caller.wire).map_err(Self::refused)?;
            let ticket = self.next_id();
            queued.push(ticket, Waiting::Start { orbital: orbital.to_string(), request: Box::new(request), caller, held });
            return Ok(ServerProgress::Queued { ticket });
        }
        drop(queued);
        self.start_now(orbital, request, caller)
    }

    /// The requests a host start on `side` runs (EXEC-ENDPOINT-3): the kernel's boot mounts, one mount batch per owning
    /// orbital in the order the kernel lists them, on the frame `entity_id`. The host sends them and chooses nothing.
    pub fn boot_requests(&self, side: orbital_core_base::protocols::ProtocolSide, entity_id: Option<&str>) -> Vec<(String, EventRequest)> {
        let turn = self.kernel.host_turn(None);
        let mut batches: Vec<(String, Vec<crate::effects::response::MountSeed>)> = Vec::new();
        for seed in turn.boot_mounts(side) {
            let Some(orbital) = self.kernel.orbital_of_trait(&seed.r#trait) else {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %seed.r#trait, "a boot mount names a trait no orbital declares");
                continue;
            };
            match batches.iter_mut().find(|(owner, _)| *owner == orbital) {
                Some((_, seeds)) => seeds.push(seed),
                None => batches.push((orbital, vec![seed])),
            }
        }
        batches
            .into_iter()
            .map(|(orbital, mount)| {
                let event = mount.first().map_or("INIT", |seed| seed.event.as_str()).to_string();
                let request = EventRequest { event, mount: Some(mount), entity_id: entity_id.map(str::to_string), payload: Some(Value::object(orbital_core_base::value::ValueMap::new())), ..Default::default() };
                (orbital, request)
            })
            .collect()
    }

    /// The request a deferred keyed ask's outcome starts (EXEC-QUEUE-10): the event its call site routes, at the trait and
    /// frame that made the call, for the tab and locale the asking dispatch served (the asker the kernel stamped on the
    /// ask). `None` when the site declares no route for the outcome or its trait has no orbital.
    pub fn completion_request(&self, completion: CompletionWire) -> Option<(String, EventRequest)> {
        let (site, fired) = completion.fired()?;
        self.fired_request(site, fired.0, fired.1)
    }

    fn fired_request(&self, site: CallSiteWire, event: String, payload: Value) -> Option<(String, EventRequest)> {
        let orbital = site.orbital.clone().or_else(|| self.kernel.orbital_of_trait(&site.trait_name))?;
        let asker = site.asker.unwrap_or_default();
        let request = EventRequest {
            event,
            payload: Some(payload),
            entity_id: site.entity_id,
            target_trait: Some(site.trait_name),
            client_id: asker.client_id,
            locale: asker.locale,
            ..Default::default()
        };
        Some((orbital, request))
    }

    /// [`Self::completion_request`] over JSON: a `CompletionWire` in, `{ orbital, request }` or `null` out.
    pub fn completion_request_json(&self, completion_json: &str) -> Result<String, String> {
        let completion: CompletionWire = orbital_core_base::json_value::parse_deep_json(completion_json, "completion_json")?;
        let made = self.completion_request(completion).map(|(orbital, request)| CompletionRequestWire { orbital, request });
        to_js_readable_json(&made)
    }

    /// The next queued work (a resume before a later start, else the oldest) whose process no dispatch holds now, with the
    /// ticket it was queued under; `None` while every process that has work waiting is held or nothing waits. The host
    /// calls it after each dispatch ends until it is `None`.
    pub fn next(&self) -> Option<(u64, Result<ServerProgress, ServerRefusal>)> {
        self.drop_ended_flights();
        let (ticket, work) = self.queued.lock().take_next(|process| self.process_held(process))?;
        Some((ticket, match work {
            Waiting::Start { orbital, request, caller, held } => {
                let started = self.start_now(&orbital, *request, caller);
                drop(held);
                started
            }
            Waiting::Resume { flight, replies, .. } => self.resume_now(flight, replies),
        }))
    }

    /// A live stream of `client`'s session opened (EXEC-DIST-9): the session is not freed while one is open. Answers the
    /// id the host closes it with.
    pub fn open_session_stream(&self, client: &str) -> u64 {
        let id = self.next_id();
        self.streams.lock().insert(id, self.kernel.open_session_stream(client));
        id
    }

    /// The stream `id` dropped; once a session's streams have all dropped and it is quiet, the kernel frees it.
    pub fn close_session_stream(&self, id: u64) -> bool {
        let stream = self.streams.lock().remove(&id);
        stream.is_some()
    }

    /// A live stream of `client` opened, resumed after the frame `since` names (EXEC-DIST-9). Answers the id the host
    /// reads it and closes it with.
    pub fn open_live_stream(&self, client: &str, since: Option<&str>) -> Result<u64, String> {
        let stream = self.kernel.open_live_stream(client, since).ok_or_else(|| format!("{client}: not a session id"))?;
        let id = self.next_id();
        self.live_streams.lock().insert(id, stream);
        Ok(id)
    }

    /// The next frame live stream `id` sends, as JSON with its `id`; `null` when it has none now or is closed.
    pub fn live_stream_next(&self, id: u64) -> Result<String, String> {
        let frame = self.live_streams.lock().get_mut(&id).and_then(|stream| stream.next(&self.kernel));
        match frame {
            Some(frame) => to_js_readable_json(&frame.value()),
            None => Ok("null".to_string()),
        }
    }

    /// The live stream `id` closed; the client's frames stay with its session for the next stream it opens.
    pub fn close_live_stream(&self, id: u64) -> bool {
        let stream = self.live_streams.lock().remove(&id);
        stream.is_some()
    }

    /// Publish `item` to the clients' live windows (EXEC-DIST-9); answers the open live streams that have a frame to
    /// read, as a JSON array of ids.
    pub fn live_publish(&self, item_json: &str) -> Result<String, String> {
        let item: crate::effects::LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        let clients = self.kernel.live_publish(&item);
        let ready: Vec<u64> = self.live_streams.lock().iter().filter(|(_, stream)| clients.iter().any(|client| client == stream.client())).map(|(id, _)| *id).collect();
        serde_json::to_string(&ready).map_err(|e| e.to_string())
    }

    /// Whether `flight` is a dispatch parked on host asks: it holds its process, so a request for that process queues
    /// behind it and its own answers resume it at once (EXEC-CONC-0).
    pub fn holds_process(&self, flight: u64) -> bool {
        self.flights.lock().get(&flight).is_some_and(|f| f.continuation.holds_process())
    }

    /// Whether a dispatch parked on a host ask holds `process`: a client's session, `None` for the program's.
    fn process_held(&self, process: Option<&str>) -> bool {
        self.flights.lock().values().any(|f| f.continuation.holds_process() && f.run.session() == process)
    }

    fn next_id(&self) -> u64 {
        let mut next = self.next_flight.lock();
        let id = *next;
        *next += 1;
        id
    }

    /// Open `request` through the kernel's one request lifecycle and run its plan; the answer is the kernel's, from
    /// [`RuntimeKernel::finish_request`]. A tick firing (`runTick`) is the one request the plan has no case for.
    fn start_now(&self, orbital: &str, request: EventRequest, caller: RequestCaller) -> Result<ServerProgress, ServerRefusal> {
        let turn = self.kernel.host_turn(None);
        self.dispatch_stream.lock().clear();
        let run = match turn.open_request(orbital, &request, caller).map_err(Self::refused)? {
            Opened::Answered(answer) => return Ok(ServerProgress::Done(answer)),
            Opened::Run(run) => run,
        };
        let turn_a = self.kernel.host_turn(run.session());
        let _locale = self.kernel.enter_locale(request.locale.as_deref()).map_err(|e| e.to_string())?;
        if let Some(tick) = request.run_tick.as_ref() {
            return self.start_tick(tick, run);
        }
        let entity_id = Some(run.entity_id.as_str());
        let event = request.event.as_str();
        let payload = run.payload.clone();
        let progress = match &run.plan {
            RequestPlan::Input { trait_name } => turn_a.start_dispatch(trait_name, entity_id, event, payload, None, None),
            RequestPlan::Targeted { trait_name, delivery, log } => {
                turn_a.start_dispatch(trait_name, entity_id, event, payload, delivery.as_ref(), log.as_ref())
            }
            RequestPlan::Mount { seeds, .. } if seeds.is_empty() && request.route.is_some() => {
                turn_a.start_dispatch_route_mount_crumbed(request.route.as_deref(), request.crumb.as_deref(), &[], entity_id, payload)
            }
            RequestPlan::Mount { unseeded, .. } if unseeded.is_empty() => Ok(Progress::Done(Vec::new())),
            RequestPlan::Mount { unseeded, .. } => {
                turn_a.start_dispatch_route_mount_crumbed(request.route.as_deref(), request.crumb.as_deref(), unseeded, entity_id, payload)
            }
            RequestPlan::Discover { handlers, .. } if handlers.is_empty() => Ok(Progress::Done(Vec::new())),
            RequestPlan::Discover { handlers, .. } => {
                turn_a.start_dispatch_each(handlers, entity_id, event, payload, request.delivery.as_ref(), request.dispatch_log.as_ref())
            }
        }
        .map_err(dispatch_error)?;
        self.settle(progress, run, None)
    }

    fn start_tick(&self, tick: &RunTick, run: Box<RequestRun>) -> Result<ServerProgress, ServerRefusal> {
        let turn = self.kernel.host_turn(None);
        let event = run.request.event.as_str();
        if self.kernel.tick_of(&tick.trait_name, &tick.tick).is_none() {
            return Ok(ServerProgress::Done(EventResponse::from_discovery(&[], &[], event, HashMap::new())));
        }
        if !self.kernel.tick_runs(&tick.trait_name, &tick.tick) {
            return Ok(ServerProgress::Done(EventResponse::success("")));
        }
        let progress = turn
            .start_dispatch_tick(&tick.trait_name, run.request.entity_id.as_deref(), &tick.tick)
            .map_err(dispatch_error)?;
        self.settle(progress, run, Some(tick.trait_name.clone()))
    }

    /// Go on with `flight`, given an answer to each request it is waiting on. A refused set of
    /// answers ends the dispatch: the host asked for something it cannot supply.
    ///
    /// A dispatch parked without holding its process resumes only in its turn: while another dispatch parked on a host ask
    /// holds the process, or earlier work for it waits, its answers are queued and the kernel resumes it from
    /// [`Self::next`] (EXEC-CONC-1).
    pub fn resume(&self, flight: u64, replies: Vec<IoReply>) -> Result<ServerProgress, ServerRefusal> {
        self.drop_ended_flights();
        let mut queued = self.queued.lock();
        let parked = self.flights.lock().get(&flight).map(|f| (f.run.session().map(str::to_string), f.continuation.holds_process()));
        if let Some((process, false)) = parked {
            if self.process_held(process.as_deref()) || queued.waits_for(process.as_deref()) {
                let ticket = self.next_id();
                queued.push(ticket, Waiting::Resume { flight, replies, process });
                return Ok(ServerProgress::Queued { ticket });
            }
        }
        drop(queued);
        self.resume_now(flight, replies)
    }

    fn resume_now(&self, flight: u64, replies: Vec<IoReply>) -> Result<ServerProgress, ServerRefusal> {
        let Flight { mut continuation, run, tick } = self
            .flights
            .lock()
            .remove(&flight)
            .ok_or_else(|| self.missing_flight(flight))?;
        let _in_session = run.session().map(|session| self.kernel.enter_session(session));
        let replies = self.kernel.answer_callee(&mut continuation, replies).unwrap_or_default();
        let progress = self
            .kernel
            .resume(continuation, replies)
            .map_err(dispatch_error)?;
        self.settle(progress, run, tick)
    }

    /// [`Self::resume`] with the wire's answers.
    pub fn resume_wire(
        &self,
        flight: u64,
        replies: Vec<IoReplyWire>,
    ) -> Result<ServerProgress, ServerRefusal> {
        let replies = replies
            .into_iter()
            .map(|reply| match reply.answer {
                super::wire::IoAnswerWire::GpuHeld { ticket } => {
                    let held = self.held.lock().answers.remove(&ticket);
                    let result = held.unwrap_or_else(|| {
                        Err(OsError::new(
                            orbital_core_base::os::OsErrorKind::Invalid,
                            format!("no gpu answer is held as {ticket}"),
                        ))
                    });
                    IoReplyWire { id: reply.id, answer: super::wire::IoAnswerWire::Os { result: result.into() } }
                }
                _ => reply,
            })
            .map(IoReply::from)
            .collect();
        self.resume(flight, replies)
    }

    /// Finish a TLS operation the kernel parked on a deferred raw ask (EXEC-HTTP-7): `outcome_json` is the host's
    /// `Settled<_, OsError>` for the raw ask under `key`. Answers `null` when `key` parks nothing, `{ "ask": { op,
    /// args } }` when the host must answer one more raw ask (call again with its outcome), or `{ "done": Settled }`
    /// with the program's outcome.
    pub fn tls_complete_json(&self, key: &str, outcome_json: &str) -> Result<String, String> {
        let outcome: Result<Value, OsError> = orbital_core_base::json_value::parse_deep_json::<Settled<Value, OsError>>(outcome_json, "outcome_json")?
            .into();
        #[cfg(feature = "wire-drivers")]
        let step = self.kernel.tls_complete(key, outcome).map(|completion| match completion {
            crate::kernel::TlsCompletion::Ask { op, args } => serde_json::json!({ "ask": { "op": op, "args": args } }),
            crate::kernel::TlsCompletion::Done(done) => serde_json::json!({ "done": Settled::from(done) }),
        });
        #[cfg(not(feature = "wire-drivers"))]
        let step: Option<serde_json::Value> = {
            let _ = (key, outcome);
            None
        };
        to_js_readable_json(&step)
    }

    /// The program's `os/` grants the kernel holds.
    /// The program's grants with every anchored entry resolved under the host's anchors.
    #[cfg(feature = "std")]
    pub fn os_grants(&self) -> OsGrants {
        self.kernel.os_grants().resolve_anchors(&self.kernel.os_anchors()).0
    }

    /// The program's grants as declared: a bare-metal host has no filesystem anchors to place.
    #[cfg(not(feature = "std"))]
    pub fn os_grants(&self) -> OsGrants {
        self.kernel.os_grants()
    }

    #[cfg(feature = "std")]
    /// Place the program's anchored grants and arguments under the host's anchors (`OsAnchorsWire` JSON); answers the
    /// entries that grant nothing under them, as `[{ path, message }]`.
    pub fn set_os_anchors_json(&self, anchors_json: &str) -> Result<String, String> {
        let wire: OsAnchorsWire = orbital_core_base::json_value::parse_deep_json(anchors_json, "anchors_json")?;
        let anchors = OsAnchors { home: wire.home, start: wire.start, exe_dir: wire.exe_dir, exe: wire.exe, env: EnvSnapshot::from_pairs(wire.env), tools: Default::default() };
        let (_, problems) = self.kernel.os_grants().resolve_anchors(&anchors);
        self.kernel.set_os_anchors(anchors);
        let problems: Vec<serde_json::Value> =
            problems.into_iter().map(|p| serde_json::json!({ "path": p.path, "message": p.message })).collect();
        to_js_readable_json(&problems)
    }

    #[cfg(feature = "std")]
    /// The `op` call's arguments with every anchored path, `cwd` and `env` host or port replaced by what it names under
    /// the host's anchors, as `Settled<args, OsError>` JSON.
    pub fn os_resolve_args_json(&self, op: &str, args_json: &str) -> Result<String, String> {
        let op = OsOp::from_name(op).ok_or_else(|| format!("{op} is not an os operation"))?;
        let args: Vec<Value> = orbital_core_base::json_value::parse_deep_json(args_json, "args_json")?;
        let resolved: Settled<Vec<Value>, OsError> = resolve_anchored_args(op, &args, &self.kernel.os_anchors()).into();
        to_js_readable_json(&resolved)
    }

    /// Whether `url`'s origin is one the registered programs declare in `egress`: the kernel's rule for a host that sends
    /// a request the program did not itself write (a token exchange).
    pub fn egress_allows(&self, url: &str) -> bool {
        orbital_core_base::http_wire::origin_allowed(url, &self.kernel.egress())
    }

    /// Whether the grants of `orbital` (its own plus the app level; the app level alone when none is named) cover
    /// `requirement_json` (an `OsRequirement`): the one check every host makes.
    pub fn os_allows_json(&self, requirement_json: &str, orbital: Option<&str>) -> Result<bool, String> {
        let need: OsRequirement = orbital_core_base::json_value::parse_deep_json(requirement_json, "requirement_json")?;
        Ok(self.os_grants_for(orbital).allows(&need))
    }

    /// The grants that answer an ask from `orbital`, with every anchored entry resolved under the host's anchors.
    #[cfg(feature = "std")]
    pub fn os_grants_for(&self, orbital: Option<&str>) -> OsGrants {
        self.kernel.os_grant_table().resolve_anchors(&self.kernel.os_anchors()).0.for_orbital(orbital).clone()
    }

    /// The grants that answer an ask from `orbital`, as declared: a bare-metal host has no filesystem anchors to place.
    #[cfg(not(feature = "std"))]
    pub fn os_grants_for(&self, orbital: Option<&str>) -> OsGrants {
        self.kernel.os_grant_table().for_orbital(orbital).clone()
    }

    /// Whether a live item reaches the client `client_id`: addressed to it, and its entity's `@read` admits the
    /// identity bound to that client's session.
    pub fn live_item_delivered(&self, item_json: &str, client_id: Option<&str>) -> Result<bool, String> {
        let item: crate::effects::LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        let turn = self.kernel.host_turn(client_id);
        let viewer = turn.session_viewer().map_err(|e| e.to_string())?;
        Ok(item.delivered_to(client_id, |item| self.kernel.live_item_visible_to(item, &viewer)))
    }

    /// The last settled dispatch's ordered event and effect items; read before another dispatch starts. The response
    /// crosses once, in the dispatch's own answer: the stream carries no `complete`.
    pub fn dispatch_stream_json(&self) -> Result<String, String> {
        to_js_readable_json(&*self.dispatch_stream.lock())
    }

    /// [`Self::start`] over JSON: the request in, a `ServerProgressWire` out.
    pub fn start_json(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.start_json_as(orbital, request_json, RequestCaller::default())
    }

    /// [`Self::start_as`] over JSON.
    pub fn start_json_as(&self, orbital: &str, request_json: &str, caller: RequestCaller) -> Result<String, ServerRefusal> {
        let request: EventRequest =
            orbital_core_base::json_value::parse_deep_json(request_json, "request_json").map_err(ServerRefusal::invalid)?;
        let progress = self.start_as(orbital, request, caller)?;
        to_js_readable_json(&self.started_wire(&progress)).map_err(ServerRefusal::from)
    }

    /// [`Self::start_client`] over JSON: a client's request (an events route), a `ServerProgressWire` as JSON.
    pub fn start_client_json(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.start_json_as(orbital, request_json, RequestCaller { client: true, ..RequestCaller::default() })
    }

    /// [`Self::next`] over JSON: `null` while nothing can start, else a `NextWire` naming the ticket.
    pub fn next_json(&self) -> Result<String, ServerRefusal> {
        let next = self.next().map(|(ticket, started)| match started {
            Ok(progress) => NextWire::Started { ticket, progress: self.started_wire(&progress) },
            Err(error) => NextWire::Failed { ticket, code: error.code.to_string(), status: error.status, error: error.into() },
        });
        to_js_readable_json(&next).map_err(ServerRefusal::from)
    }

    /// The wire form of a dispatch that just started.
    fn started_wire(&self, progress: &ServerProgress) -> ServerProgressWire {
        self.held_wire(ServerProgressWire::from(progress))
    }

    /// Hold every `gpu/` ask of `wire` when the host installed a GPU answerer: the host gets a ticket in its place.
    fn held_wire(&self, mut wire: ServerProgressWire) -> ServerProgressWire {
        let ServerProgressWire::Await { requests, flight } = &mut wire else {
            return wire;
        };
        self.stamp_askers(*flight, requests);
        if !self.held.lock().on {
            return wire;
        }
        for pending in requests.iter_mut() {
            let op = match &pending.request {
                super::wire::IoRequestWire::Os { op, .. } => *op,
                _ => continue,
            };
            if orbital_core_base::os::family_of(op) != orbital_core_base::os::OsFamily::Gpu {
                continue;
            }
            let ticket = self.next_id();
            let held = core::mem::replace(
                &mut pending.request,
                super::wire::IoRequestWire::Gpu { ticket, op, key: None },
            );
            if let super::wire::IoRequestWire::Os { op, args, key, site, orbital, .. } = held {
                pending.request = super::wire::IoRequestWire::Gpu { ticket, op, key: key.clone() };
                self.held.lock().asks.insert(ticket, HeldGpuAsk { op, args, key, site, orbital });
            }
        }
        wire
    }

    /// Stamp on each call site of flight `flight`'s asks the tab and locale its dispatch serves, so a deferred
    /// outcome returns to them without the host keeping who asked.
    fn stamp_askers(&self, flight: u64, requests: &mut [PendingRequestWire]) {
        let asker = match self.flights.lock().get(&flight) {
            Some(held) => AskerWire { client_id: held.run.request.client_id.clone(), locale: held.run.request.locale.clone() },
            None => return,
        };
        for pending in requests.iter_mut() {
            if let Some(site) = pending.request.site_mut() {
                site.asker = Some(asker.clone());
            }
        }
    }

    /// The host installed a GPU answerer in this server (orbital-wasm's `installGpu`): from now on every `gpu/` ask is
    /// held here, and the host answers it by ticket.
    pub fn hold_gpu(&self) {
        self.held.lock().on = true;
    }

    /// The held ask `ticket`, taken once.
    pub fn take_gpu_ask(&self, ticket: u64) -> Option<HeldGpuAsk> {
        self.held.lock().asks.remove(&ticket)
    }

    /// Hold the answerer's answer to a held ask; the host replies with `GpuHeld { ticket }`.
    pub fn hold_gpu_answer(&self, answer: Result<Value, OsError>) -> u64 {
        let ticket = self.next_id();
        self.held.lock().answers.insert(ticket, answer);
        ticket
    }

    /// Drop a held completion payload no request will start (its call was cancelled); whether one was held.
    pub fn drop_held_payload(&self, ticket: u64) -> bool {
        self.held.lock().payloads.remove(&ticket).is_some()
    }

    /// A held deferring ask finished: the route event its outcome fires, its payload held for the request the host
    /// starts. `None` when the ask has no route for this outcome (EXEC-QUEUE-10).
    pub fn gpu_completion(&self, ask: &HeldGpuAsk, outcome: Result<Value, OsError>) -> Option<HeldGpuCompletion> {
        held_completion(&self.kernel, ask, outcome, |payload| {
            let held_payload = self.next_id();
            self.held.lock().payloads.insert(held_payload, payload);
            held_payload
        })
    }

    /// [`Self::gpu_completion`] as the request it starts: the held payload named on it, for the asker stamped on the ask.
    pub fn gpu_completion_request(&self, ask: &HeldGpuAsk, outcome: Result<Value, OsError>) -> Option<CompletionRequestWire> {
        let done = self.gpu_completion(ask, outcome)?;
        let mut site = ask.site.clone()?;
        site.orbital = done.orbital.clone();
        let made = self.fired_request(site, done.event, Value::Null).map(|(orbital, mut request)| {
            request.payload = None;
            request.held_payload = Some(done.held_payload);
            CompletionRequestWire { orbital, request }
        });
        if made.is_none() {
            self.drop_held_payload(done.held_payload);
        }
        made
    }

    /// [`Self::resume`] over JSON: the answers (`IoReplyWire[]`) in, a `ServerProgressWire` out.
    pub fn resume_json(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        let replies: Vec<IoReplyWire> =
            orbital_core_base::json_value::parse_deep_json(replies_json, "replies_json").map_err(ServerRefusal::invalid)?;
        let progress = self.resume_wire(flight, replies)?;
        to_js_readable_json(&self.held_wire(ServerProgressWire::from(&progress))).map_err(ServerRefusal::from)
    }

    /// A tick firing's answer: the plan has no case for it, so its response is the tick's own (it never reports a
    /// rejected seed) under the same seal, echo, hops and stamp as a request's.
    fn finish_tick(&self, run: &RequestRun, trait_name: &str, outcomes: &DispatchOutcomes) -> EventResponse {
        let turn = self.kernel.host_turn(None);
        let entity_id = run.request.entity_id.as_deref();
        let mut response = EventResponse::from_process_results(outcomes, "", &run.request.event);
        turn.seal_outcomes(&mut response, outcomes, entity_id, false);
        turn.echo_held_states(&mut response, trait_name, entity_id);
        response.stamp_hops(outcomes);
        self.kernel.stamp_emitted_sources(&mut response);
        response
    }

    fn settle(&self, progress: Progress<DispatchOutcomes>, run: Box<RequestRun>, tick: Option<String>) -> Result<ServerProgress, ServerRefusal> {
        let turn = self.kernel.host_turn(None);
        match progress {
            Progress::Done(outcomes) => {
                let response = match &tick {
                    Some(trait_name) => self.finish_tick(&run, trait_name, &outcomes),
                    None => turn.finish_request(&run, &outcomes),
                };
                let mut stream = crate::effects::live_push::StreamItem::of_outcomes(&outcomes);
                self.kernel.redact_stream_items(&mut stream);
                *self.dispatch_stream.lock() = stream;
                Ok(ServerProgress::Done(response))
            }
            Progress::Await {
                continuation,
                requests,
            } => {
                let flight = self.next_id();
                self.flights.lock().insert(
                    flight,
                    Flight { continuation, run, tick },
                );
                Ok(ServerProgress::Await { flight, requests })
            }
        }
    }
}

/// A request the server refused or failed, with the `(code, status)` every host answers it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRefusal {
    pub code: &'static str,
    pub status: u16,
    pub message: String,
}

impl ServerRefusal {
    pub fn of(refusal: Refusal, message: impl Into<String>) -> Self {
        Self { code: refusal.code, status: refusal.status, message: message.into() }
    }

    fn invalid(message: String) -> Self {
        Self::of(Refusal::INVALID_REQUEST, message)
    }
}

impl std::fmt::Display for ServerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.code, self.status, self.message)
    }
}

impl std::error::Error for ServerRefusal {}

impl From<RequestFailure> for ServerRefusal {
    fn from(failure: RequestFailure) -> Self {
        Self { code: failure.code, status: failure.status, message: failure.message }
    }
}

impl From<String> for ServerRefusal {
    fn from(message: String) -> Self {
        Self::of(Refusal::EVENT_PROCESSING_ERROR, message)
    }
}

impl From<&str> for ServerRefusal {
    fn from(message: &str) -> Self {
        Self::of(Refusal::EVENT_PROCESSING_ERROR, message)
    }
}

impl From<ServerRefusal> for String {
    fn from(refusal: ServerRefusal) -> Self {
        refusal.to_string()
    }
}

fn dispatch_error(error: DispatchError) -> ServerRefusal {
    let refusal = error.refusal();
    let message = match error {
        DispatchError::Kernel(KernelError::TraitNotFound(name)) => {
            format!("Trait not found: {name}")
        }
        DispatchError::Kernel(other) => other.to_string(),
        DispatchError::Resume(resume) => resume.to_string(),
        DispatchError::Down(down) => down.to_string(),
    };
    ServerRefusal::of(refusal, message)
}

/// The `os/` operations that may defer their completion (`OsOp::defers_completion`), as a JSON array of names.
pub fn os_deferring_ops_json() -> Result<String, String> {
    let names: Vec<&str> = OsOp::ALL.iter().filter(|op| op.defers_completion()).map(|op| op.name()).collect();
    to_js_readable_json(&names)
}

/// The `os/` operations whose keyed call is a stream (`OsOp::is_stream`): answered once in place, then each message
/// delivered to its call site's `onMessage` route (EXEC-QUEUE-12), as a JSON array of names.
pub fn os_stream_ops_json() -> Result<String, String> {
    let names: Vec<&str> = OsOp::ALL.iter().filter(|op| op.is_stream()).map(|op| op.name()).collect();
    to_js_readable_json(&names)
}

/// The event a deferred keyed `os/` call's outcome fires on its call site (`completion_event`), as `{ event, payload }`
/// JSON, or `null` when the site declares no route for the outcome. `outcome_json` is a `Settled<_, OsError>`.
pub fn os_completion_event_json(site_json: &str, key: &str, outcome_json: &str) -> Result<String, String> {
    let site: CallSite = orbital_core_base::json_value::parse_deep_json::<CallSiteWire>(site_json, "site_json")?
        .into();
    let outcome: Result<Value, OsError> = orbital_core_base::json_value::parse_deep_json::<Settled<Value, OsError>>(outcome_json, "outcome_json")?
        .into();
    let fired = completion_event(&site, key, outcome).map(|(event, payload)| EventFired { event, payload });
    to_js_readable_json(&fired)
}

/// The event a deferred keyed `call-service` outcome fires on its call site (`call_completion_event`), as `{ event, payload }`
/// JSON, or `null` when the site declares no route for it. `outcome_json` is `{ ok }`, `{ error }` (the message) or
/// `{ cancelled: true }`; `key` is the host key the call was asked with, absent for a keyless call.
pub fn call_completion_event_json(site_json: &str, key: Option<&str>, outcome_json: &str) -> Result<String, String> {
    let site: CallSite = orbital_core_base::json_value::parse_deep_json::<CallSiteWire>(site_json, "site_json")?.into();
    let outcome = match orbital_core_base::json_value::parse_deep_json::<CallOutcomeWire>(outcome_json, "outcome_json")? {
        CallOutcomeWire::Cancelled { cancelled: true } => crate::resumable::CallOutcome::Cancelled,
        CallOutcomeWire::Cancelled { cancelled: false } => return Err("outcome_json: `cancelled` is only ever true".into()),
        CallOutcomeWire::Failed { error } => crate::resumable::CallOutcome::Failed(error),
        CallOutcomeWire::Answered { ok } => crate::resumable::CallOutcome::Answered(ok),
    };
    let fired = crate::resumable::call_completion_event(&site, key, outcome).map(|(event, payload)| EventFired { event, payload });
    to_js_readable_json(&fired)
}

/// How a follow-on `call-service` settled: `{ ok }`, `{ error }` (the message) or `{ cancelled: true }`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
pub enum CallOutcomeWire {
    Cancelled { cancelled: bool },
    Failed { error: String },
    Answered { ok: Value },
}

pub fn substrate_completion_event_json(site_json: &str, key: &str, op: &str, args_json: &str, outcome_json: &str) -> Result<String, String> {
    let site: CallSite = orbital_core_base::json_value::parse_deep_json::<CallSiteWire>(site_json, "site_json")?.into();
    let args: Vec<Value> = orbital_core_base::json_value::parse_deep_json(args_json, "args_json")?;
    let outcome: Result<Value, super::wire::SubstrateFailureWire> = orbital_core_base::json_value::parse_deep_json::<Settled<Value, super::wire::SubstrateFailureWire>>(outcome_json, "outcome_json")?.into();
    let outcome = outcome.map_err(|failure| crate::effects::executor::SubstrateFailure { message: failure.message, errors: failure.errors });
    let fired = crate::resumable::substrate_answer_event(&site, key, op, &args, outcome).map(|(event, payload)| EventFired { event, payload });
    to_js_readable_json(&fired)
}

/// A deferred keyed ask's outcome as its host reports it, for the kernel to build the request it starts.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum CompletionWire {
    /// An `os/` call settled.
    Os { site: CallSiteWire, key: String, outcome: Settled<Value, OsError> },
    /// One message of a keyed stream (`os/` or substrate): its call site's `onMessage` route.
    Message { site: CallSiteWire, key: String, value: Value },
    /// A substrate or `program/*` op settled.
    Substrate { site: CallSiteWire, key: String, op: String, args: Vec<Value>, outcome: Settled<Value, super::wire::SubstrateFailureWire> },
    /// A follow-on `call-service` settled; `key` absent for a keyless call.
    Call {
        site: CallSiteWire,
        #[serde(default)]
        key: Option<String>,
        outcome: CallOutcomeWire,
    },
}

impl CompletionWire {
    /// The call site and the event and payload the outcome fires on its routes.
    fn fired(self) -> Option<(CallSiteWire, (String, Value))> {
        match self {
            CompletionWire::Os { site, key, outcome } => {
                let fired = completion_event(&CallSite::from(site.clone()), &key, outcome.into())?;
                Some((site, fired))
            }
            CompletionWire::Message { site, key, value } => {
                let mut routed = CallSite::from(site.clone());
                routed.emit.success = routed.emit.on_message.clone();
                let fired = completion_event(&routed, &key, Ok(value))?;
                Some((site, fired))
            }
            CompletionWire::Substrate { site, key, op, args, outcome } => {
                let outcome: Result<Value, super::wire::SubstrateFailureWire> = outcome.into();
                let outcome = outcome.map_err(|failure| crate::effects::executor::SubstrateFailure { message: failure.message, errors: failure.errors });
                let fired = crate::resumable::substrate_answer_event(&CallSite::from(site.clone()), &key, &op, &args, outcome)?;
                Some((site, fired))
            }
            CompletionWire::Call { site, key, outcome } => {
                let outcome = match outcome {
                    CallOutcomeWire::Cancelled { cancelled: true } => crate::resumable::CallOutcome::Cancelled,
                    CallOutcomeWire::Cancelled { cancelled: false } => return None,
                    CallOutcomeWire::Failed { error } => crate::resumable::CallOutcome::Failed(error),
                    CallOutcomeWire::Answered { ok } => crate::resumable::CallOutcome::Answered(ok),
                };
                let fired = crate::resumable::call_completion_event(&CallSite::from(site.clone()), key.as_deref(), outcome)?;
                Some((site, fired))
            }
        }
    }
}

/// The request a completion starts, at the orbital it runs on.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CompletionRequestWire {
    pub orbital: String,
    pub request: EventRequest,
}

#[derive(serde::Serialize)]
struct EventFired {
    event: String,
    payload: Value,
}

#[cfg(feature = "std")]
/// Whether the one glob `glob` matches `path` lexically, as `os/glob` filters its results.
pub fn os_glob_matches(glob: &str, path: &str) -> bool {
    OsGrants::read_matcher(glob).fs_allows(std::path::Path::new(path), FsMode::Read)
}

/// Whether the Chrome match pattern `pattern` matches `url`: the one rule `browser/tab-list` filters by, and a browser
/// host attaches a `browser/tab-watch` to the tabs it names with.
pub fn tab_url_matches(pattern: &str, url: &str) -> bool {
    orbital_core_base::tab_call::matches_pattern(pattern, url)
}

#[cfg(test)]
mod program_context_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::{json, Value as Json};

    fn program(
        name: &str,
        orbital: &str,
        entity: &str,
        trait_name: &str,
        effect: Json,
    ) -> OrbitalSchema {
        from_json_value(&json!({
            "name":name, "typeContractVersion": 1, "orbitals":[{"name":orbital,"entity":{"name":entity,"persistence":"runtime","fields":[{"name":"id","type":"string"}]},
            "traits":[{"name":trait_name,"linkedEntity":entity,"stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"done"}],"transitions":[{"from":"idle","to":"done","event":"GO","effects":[effect]}]}}]}]
        })).unwrap()
    }

    fn app() -> EmbeddedServer {
        let mut schema = program(
            "App",
            "AppOrbital",
            "Note",
            "AppTrait",
            json!(["emit", "APP_DONE", {}]),
        );
        let orbital_core_base::schema::types::EntityRef::Inline(entity) =
            &mut schema.orbitals[0].entity
        else {
            panic!("inline entity")
        };
        entity.collection = Some("notes".to_string());
        let policy = from_json_value(&json!([
            "=",
            ["object/get", "@entity", "ownerId"],
            "@user.id"
        ]))
        .unwrap();
        entity.read_policy = Some(policy);
        entity.create_policy = entity.read_policy.clone();
        schema.os_grants = Some(from_json_value(&json!({"exec":["parent-only"]})).unwrap());
        schema.egress = Some(vec!["https://parent.example".to_string()]);
        EmbeddedServer::new(schema).unwrap()
    }

    fn request(trait_name: &str) -> EventRequest {
        EventRequest {
            event: "GO".to_string(),
            target_trait: Some(trait_name.to_string()),
            ..Default::default()
        }
    }

    fn start_with_payload_nested(depth: usize) -> Result<String, String> {
        let nested = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        let request = format!(r#"{{"event":"GO","targetTrait":"AppTrait","payload":{{"deep":{nested}}}}}"#);
        app().start_json("AppOrbital", &request).map_err(|refusal| refusal.message)
    }

    #[test]
    fn g_orbital_core_128_start_json_parses_a_payload_nested_past_128_levels() {
        let shallow = start_with_payload_nested(10);
        assert!(!shallow.as_ref().err().is_some_and(|e| e.starts_with("parse request_json")), "control: {shallow:?}");
        let deep = start_with_payload_nested(200);
        assert!(!deep.as_ref().err().is_some_and(|e| e.starts_with("parse request_json")), "{deep:?}");
    }

    #[test]
    fn g_orbital_core_128_start_json_refuses_past_the_depth_bound_with_a_typed_parse_error() {
        let err = start_with_payload_nested(8193).unwrap_err();
        assert_eq!(err, "parse request_json: nesting exceeds 8192 levels");
    }

    #[test]
    fn control_checks_app_policies_without_inheriting_routes_or_grants() {
        let parent = app();
        for action in ["create", "read"] {
            for (viewer, allowed) in [
                (json!({"id":"owner"}), true),
                (json!({"id":"other"}), false),
                (Json::Null, false),
            ] {
                let effect = json!(["access-check",{"entity":"Note","action":action,"row":{"ownerId":"owner"},"identity":viewer},{"emit":{"success":"CHECKED","failure":"FAILED"}}]);
                let mut control = program(
                    "Control",
                    "ControlOrbital",
                    "ControlRow",
                    "ControlTrait",
                    effect,
                );
                control.os_grants =
                    Some(from_json_value(&json!({"exec":["child-only"]})).unwrap());
                let child = parent.fork_program(control).unwrap();
                let ServerProgress::Done(response) = child
                    .start("ControlOrbital", request("ControlTrait"))
                    .unwrap()
                else {
                    panic!("access-check must not ask host")
                };
                let checked = response
                    .emitted_events
                    .iter()
                    .find(|e| e.event == "CHECKED")
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(&checked.payload).unwrap(),
                    json!({"allowed":allowed})
                );
                assert!(child.kernel.os_grants().exec_allows("child-only"));
                assert!(!child.kernel.os_grants().exec_allows("parent-only"));
                assert!(child.kernel.egress().is_empty());
                assert!(child.kernel.get_orbital("AppOrbital").is_none());
                assert!(child.kernel.get_initial_state("AppTrait").is_none());
            }
        }
        assert!(parent.kernel.os_grants().exec_allows("parent-only"));
        assert!(!parent.kernel.os_grants().exec_allows("child-only"));
        assert!(parent.kernel.get_orbital("ControlOrbital").is_none());
        assert_eq!(parent.get_state("AppTrait", None), "idle");
        assert_eq!(parent.in_flight(), 0);
        assert!(parent.dispatch_stream.lock().is_empty());
    }

    #[test]
    fn collisions_are_refused_without_mutating_parent() {
        let parent = app();
        let plain = || {
            program(
                "Control",
                "ControlOrbital",
                "ControlRow",
                "ControlTrait",
                json!(["emit", "DONE", {}]),
            )
        };
        let mut cases = Vec::new();
        let mut schema = plain();
        schema.name = "App".to_string();
        cases.push((schema, "schema"));
        let mut schema = plain();
        schema.orbitals[0].name = "AppOrbital".to_string();
        cases.push((schema, "orbital"));
        let mut schema = plain();
        let orbital_core_base::schema::types::TraitReference::Inline(def) =
            &mut schema.orbitals[0].traits[0]
        else {
            panic!("inline trait")
        };
        std::sync::Arc::make_mut(def).name = "AppTrait".to_string();
        cases.push((schema, "trait"));
        let mut schema = plain();
        let orbital_core_base::schema::types::EntityRef::Inline(def) =
            &mut schema.orbitals[0].entity
        else {
            panic!("inline entity")
        };
        def.name = "Note".to_string();
        cases.push((schema, "entity"));
        let mut schema = plain();
        let orbital_core_base::schema::types::EntityRef::Inline(def) =
            &mut schema.orbitals[0].entity
        else {
            panic!("inline entity")
        };
        def.collection = Some("notes".to_string());
        cases.push((schema, "collection"));
        for (schema, kind) in cases {
            let error = match parent.fork_program(schema) {
                Ok(_) => panic!("collision accepted"),
                Err(error) => error,
            };
            assert!(
                matches!(&error, EntryError::ForkProgram(KernelError::Internal(m)) if m.contains(&format!("{kind} collision"))),
                "{error}"
            );
            assert!(parent.kernel.get_orbital("ControlOrbital").is_none());
            assert_eq!(parent.get_state("AppTrait", None), "idle");
        }
        assert!(parent.fork_program(plain()).is_ok());
    }

    #[test]
    fn plain_fork_keeps_existing_program_and_resets_session() {
        let parent = app();
        let ServerProgress::Done(_) = parent.start("AppOrbital", request("AppTrait")).unwrap()
        else {
            panic!("emit is local")
        };
        assert_eq!(parent.get_state("AppTrait", None), "done");
        let child = parent.fork_session().unwrap();
        assert_eq!(child.get_state("AppTrait", None), "idle");
        assert!(child.kernel.get_orbital("AppOrbital").is_some());
        assert!(child.kernel.os_grants().exec_allows("parent-only"));
        assert_eq!(parent.get_state("AppTrait", None), "done");
    }
}

#[cfg(test)]
mod os_anchor_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_stream_ops_are_the_kernel_s_streams_and_no_single_answer_op() {
        let streams: Vec<String> = orbital_core_base::json_value::from_json_str(&os_stream_ops_json().unwrap()).unwrap();
        assert!(streams.contains(&"os/tcp-listen".to_string()), "{streams:?}");
        assert!(!streams.contains(&"os/read-file".to_string()), "control: a single answer is no stream");
        assert!(streams.iter().all(|name| OsOp::from_name(name).is_some_and(OsOp::is_stream)));
    }

    fn listener() -> EmbeddedServer {
        let mut schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name":"L", "typeContractVersion": 1, "orbitals":[{"name":"L","entity":{"name":"S","persistence":"runtime","fields":[{"name":"id","type":"string"}]},
            "traits":[{"name":"T","linkedEntity":"S","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[]}}]}]
        }))
        .unwrap();
        schema.os_grants = Some(
            orbital_core_base::json_value::from_json_value(&json!({
                "net": [{ "target": "127.0.0.1:3000", "kinds": ["listen"] }],
                "anchored": {
                    "net": [{ "host": { "literal": "127.0.0.1" }, "port": { "anchor": { "env": "PORT" } }, "kinds": ["listen"] }],
                    "fs": [{ "anchor": "cwd", "glob": "dist/**", "modes": ["read"] }]
                }
            }))
            .unwrap(),
        );
        EmbeddedServer::new(schema).unwrap()
    }

    fn listen_on(port: u16) -> String {
        json!({ "need": "net", "host": "127.0.0.1", "port": port, "kinds": ["listen"] }).to_string()
    }

    fn read(path: &str) -> String {
        json!({ "need": "fs", "path": path, "mode": "read" }).to_string()
    }

    #[test]
    fn a_host_s_anchors_resolve_the_anchored_grants_and_arguments() {
        let server = listener();
        let problems = server
            .set_os_anchors_json(&json!({ "start": "/srv/app", "env": { "PORT": "8080" } }).to_string())
            .unwrap();
        assert_eq!(problems, "[]");
        assert!(server.os_allows_json(&listen_on(8080), None).unwrap(), "the env PORT grant resolves");
        assert!(server.os_allows_json(&read("/srv/app/dist/index.html"), None).unwrap(), "the cwd grant resolves under start");
        assert!(server.os_allows_json(&listen_on(3000), None).unwrap(), "control: the literal grant stays");
        assert!(!server.os_allows_json(&listen_on(8081), None).unwrap(), "control: another port");
        let args = server
            .os_resolve_args_json("os/tcp-listen", &json!(["127.0.0.1", { "anchor": { "env": "PORT" } }]).to_string())
            .unwrap();
        assert_eq!(orbital_core_base::json_value::from_json_str::<serde_json::Value>(&args).unwrap(), json!({ "ok": ["127.0.0.1", 8080.0] }));
    }

    #[test]
    fn control_without_anchors_an_anchored_grant_grants_nothing() {
        let server = listener();
        assert!(!server.os_allows_json(&listen_on(8080), None).unwrap());
        assert!(server.os_allows_json(&listen_on(3000), None).unwrap());
    }

    #[test]
    fn a_host_s_anchors_are_held_by_the_kernel_and_shared_with_its_owner_kernels() {
        let server = listener();
        let owner = server.kernel().owner_kernel();
        server.set_os_anchors_json(&json!({ "start": "/srv/app", "env": { "PORT": "8080" } }).to_string()).unwrap();
        assert_eq!(server.kernel().os_anchors().start, Some(std::path::PathBuf::from("/srv/app")));
        assert_eq!(owner.os_anchors().start, Some(std::path::PathBuf::from("/srv/app")), "an owner kernel reads the same anchors");
        assert!(owner.os_anchors().env.get("PORT").is_some());
    }

    #[test]
    fn edge_an_unset_env_anchor_is_reported_and_its_argument_is_absent() {
        let server = listener();
        let problems = server.set_os_anchors_json(&json!({ "start": "/srv/app", "env": {} }).to_string()).unwrap();
        assert!(problems.contains("PORT is unset"), "{problems}");
        let args = server
            .os_resolve_args_json("os/tcp-listen", &json!(["127.0.0.1", { "anchor": { "env": "PORT" } }]).to_string())
            .unwrap();
        let answer: serde_json::Value = orbital_core_base::json_value::from_json_str(&args).unwrap();
        assert_eq!(answer["error"]["kind"], "not-found", "{answer}");
        assert!(server.os_resolve_args_json("os/nope", "[]").is_err(), "an unknown op is refused");
    }
}
