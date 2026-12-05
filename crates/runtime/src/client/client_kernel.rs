//! Client-role kernel: one in-process `RuntimeKernel` (Client env) + the ONE
//! `ServerLegCollector` (`KernelConfig.delegate`) + an optional `ServerBridge` that
//! posts the resulting server leg and folds the response back.
//!
//! This is the ONE dispatch path every client-role orbital-client caller drives
//! through (Program B, wave B4, `groovy-inventing-cloud.md`) — `ClientCore`'s
//! `drive_blocking`/`settle` when constructed with [`ClientKernel::new`]
//! (`ClientCore::with_client_kernel`), and the desktop/tui frame loops that build
//! on `ClientCore`. `KernelBridge` (`bridge.rs`, Server env) stays the separate
//! in-process FULL-dispatch path for headless verification and the wasm preview —
//! see the module doc there for why it is not routed through this kernel.
//!
//! Mode semantics (the ONE rule, `crate::DispatchMode::compute`, the trait's declared `dispatch`):
//! - `HybridClientOnly` (`[client]` trait): the seed's own effects never post (`orbital-core`
//!   drops a bug-case leg and logs an error). A leg that remains belongs to a downstream
//!   listener that needs the server, and is posted and folded like `PersistedAwaited`.
//! - `RuntimeOptimistic` (`[optimistic]` trait): the local commit already
//!   happened inside `dispatch_with_server_leg`. The leg (if any server-only
//!   effect fired anyway, e.g. a `call-service` sync call) is posted; on a
//!   `success:false` or transport error the flight's predictions drop (frames and states).
//! - `PersistedAwaited` (everything else): the leg is posted and its response is
//!   folded (`apply_server_response`) BEFORE this call returns — but the response
//!   handed back to the caller is still the local one (`dispatch.response`); the
//!   fold's job is to land server-assigned data (ids, `entityByTrait`) into the
//!   entity source for the NEXT render, not to replace what this call presents.
//!
//! `dispatch` posts synchronously (`ServerBridge` is a sync trait — `send_request`
//! blocks the calling thread). `ClientCore::drive_blocking`/`GameApp` call it
//! straight from the UI thread (already synchronous, matching the pre-existing
//! design); `DesktopApp`'s separate *threaded* send path (`rendering/desktop.rs`)
//! still owns the backgrounding — it now calls `dispatch` from its worker thread
//! instead of `ServerBridge::send_event_with_options`, so posting still never
//! blocks the egui frame loop.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::client::bridge::{seed_into, seed_trait_into, ByTopology, HostTopology, PlannedDispatch, PlannedLeg, ServerBridge};
use crate::client::http::BridgeError;
use crate::effects::response::EventResponse;
use crate::embed::wire::{MountLegWire, RoutedLeg};
use crate::embed::EmbeddedKernel;
use crate::kernel::{ClientDispatch, TraitSnapshot};
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::sync::{Condvar, Mutex};
use orbital_core_base::value::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// The kernel's server jobs in the order their work began (the web's flight order): a job runs once every job that
/// began before it is done. A begun dispatch holds its place until it is settled or dropped.
#[derive(Default)]
struct Order {
    state: Mutex<OrderState>,
    ready: Condvar,
}

#[derive(Default)]
struct OrderState {
    slots: std::collections::BTreeMap<u64, Slot>,
    /// Layers of flights dropped unsettled: the client ends them in the embedded kernel ([`ClientKernel::reap`]).
    dropped: Vec<u64>,
}

enum Slot {
    /// Begun, not yet settled.
    Open,
    Ready(jobs::Job),
    Running,
    Done(Result<Vec<EventResponse>, BridgeError>),
}

/// A begun dispatch's place in the order.
struct Flight {
    order: Arc<Order>,
    number: u64,
    claimed: AtomicBool,
    /// The number is an open layer of the embedded kernel, ended when the flight is dropped unsettled.
    layered: bool,
}

impl std::fmt::Debug for Flight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flight").field("number", &self.number).finish()
    }
}

impl Order {
    fn open(self: &Arc<Self>, number: u64, layered: bool) -> Arc<Flight> {
        self.state.lock().slots.insert(number, Slot::Open);
        Arc::new(Flight { order: Arc::clone(self), number, claimed: AtomicBool::new(false), layered })
    }

    /// Put `job` in `flight`'s place, ready to run once every earlier job is done.
    fn fill(&self, flight: &Flight, job: jobs::Job) -> Result<(), BridgeError> {
        if flight.claimed.swap(true, Ordering::AcqRel) {
            return Err(BridgeError::InvalidRequest("a server flight was already settled".into()));
        }
        self.state.lock().slots.insert(flight.number, Slot::Ready(job));
        self.ready.notify_all();
        Ok(())
    }

    /// The front job, when it is ready to run; its place is held as running until [`Self::finish`].
    fn take_front(&self) -> Option<(u64, jobs::Job)> {
        let mut state = self.state.lock();
        let number = state
            .slots
            .iter()
            .find(|(_, slot)| !matches!(slot, Slot::Done(_)))
            .filter(|(_, slot)| matches!(slot, Slot::Ready(_)))
            .map(|(number, _)| *number)?;
        match state.slots.insert(number, Slot::Running) {
            Some(Slot::Ready(job)) => Some((number, job)),
            _ => None,
        }
    }

    /// A job that was taken is done: the next one may run.
    fn finish(&self, number: u64) {
        self.state.lock().slots.remove(&number);
        self.ready.notify_all();
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        if self.claimed.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.order.state.lock();
        if matches!(state.slots.get(&self.number), Some(Slot::Open)) {
            state.slots.remove(&self.number);
            if self.layered {
                state.dropped.push(self.number);
            }
        }
        self.order.ready.notify_all();
    }
}

pub(crate) fn next_client_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "std")]
    {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).expect("client session id needs OS randomness");
        format!("client-{:032x}-{sequence}", u128::from_be_bytes(random))
    }
    #[cfg(not(feature = "std"))]
    {
        format!("client-{sequence}")
    }
}

/// In-process client-role kernel: Client env, the one `ServerLegCollector`
/// delegate, and an optional transport for the server leg.
pub struct ClientKernel {
    embedded: EmbeddedKernel,
    bridge: Option<Arc<dyn ServerBridge>>,
    /// The entities whose rows live in the server's database (not client-resident): a row-set reference
    /// to one is resolved by the server that holds the rows, never against this client's cache.
    server_hosted: std::collections::HashSet<String>,
    begin_order: Mutex<()>,
    flights: Arc<Order>,
    /// The program the host is told when this client first needs its topology (`ServerBridge::register`).
    program: Option<OrbitalSchema>,
    /// What the host declared in answer to it; read once, before the first leg is planned.
    topology: Mutex<Option<HostTopology>>,
    /// The host answers this kernel's posts through a [`ClientPort`] instead of a bridge.
    ported: bool,
    /// The host declared there is no host (a preview, an offline page): planned legs are dropped.
    no_host: std::sync::atomic::AtomicBool,
}

/// A dispatch whose local cascade ran ([`ClientKernel::begin`]) and whose server legs, if any,
/// are still to be posted ([`ClientKernel::settle`]).
#[derive(Debug, Clone)]
pub struct BegunDispatch {
    trait_name: String,
    event: String,
    /// The local response, ready to paint.
    pub local: EventResponse,
    dispatch: ClientDispatch,
    /// What this dispatch posts to the bridge's host.
    planned: DispatchPlan,
    flight: Option<Arc<Flight>>,
}

/// What a dispatch posts to a host of each topology, and the topology its host had declared when it began.
#[derive(Debug, Clone)]
pub(crate) struct DispatchPlan {
    by: ByTopology<PlannedDispatch>,
    known: Option<HostTopology>,
}

impl DispatchPlan {
    /// The traits awaiting the legs: before the host declared its topology, those a host of either awaits (a stateless
    /// host awaits a subset of what a stateful one does).
    fn awaiting(&self) -> &[crate::kernel::AwaitingTrait] {
        &self.by.get(self.known.unwrap_or(HostTopology::CarriesCircuitState)).awaiting
    }

    /// What a host of `topology` awaits beyond [`Self::awaiting`], once it declared it.
    fn awaiting_beyond(&self, topology: HostTopology) -> Vec<crate::kernel::AwaitingTrait> {
        if self.known.is_some() {
            return Vec::new();
        }
        let reported = self.awaiting();
        self.by.get(topology).awaiting.iter().filter(|trait_| !reported.contains(trait_)).cloned().collect()
    }

    /// Whether anything is posted: to the declared host, or to a host of either topology before it declared one.
    fn posts(&self) -> bool {
        match self.known {
            Some(topology) => !self.by.get(topology).legs.is_empty(),
            None => !self.by.carries.legs.is_empty() || !self.by.holds.legs.is_empty(),
        }
    }

    fn set_layer(&mut self, layer: Option<u64>) {
        self.by.carries.layer = layer;
        self.by.holds.layer = layer;
    }
}

impl BegunDispatch {
    pub fn event(&self) -> &str {
        &self.event
    }

    /// How this dispatch posts: its trait's dispatch mode.
    pub fn mode(&self) -> DispatchMode {
        self.dispatch.mode
    }

    pub fn trait_name(&self) -> &str {
        &self.trait_name
    }

    /// The traits awaiting this dispatch's server legs (empty when nothing will be posted).
    pub fn awaiting(&self) -> &[crate::kernel::AwaitingTrait] {
        self.planned.awaiting()
    }

    /// What a host of `topology` awaits beyond [`Self::awaiting`], once it declared it after this began.
    pub fn awaiting_beyond(&self, topology: HostTopology) -> Vec<crate::kernel::AwaitingTrait> {
        self.planned.awaiting_beyond(topology)
    }

    /// Whether [`ClientKernel::settle`] has anything to post.
    pub fn has_legs(&self) -> bool {
        self.planned.posts()
    }
}

/// A mount batch whose seeds' local cascades ran ([`ClientKernel::begin_mount`]); the one
/// `mount` leg per owning orbital is still to be posted ([`ClientKernel::settle_mount`]).
#[derive(Debug, Clone)]
pub struct BegunMount {
    /// The browser's own `$MOUNT` for `route`, to the `[client]` route traits that listen; it ran before the seeds and
    /// its legs are posted before the mount's (EXEC-SEED-7).
    announced: Option<BegunDispatch>,
    seeds: Vec<(crate::effects::response::MountSeed, BegunDispatch)>,
    /// The mount legs the kernel planned for a host of each topology, one per owning orbital (EXEC-SEED-2, EXEC-DIST-10).
    groups: ByTopology<Vec<MountLegWire>>,
    /// The topology the host had declared when the mount began.
    known: Option<HostTopology>,
    /// The hops the host's replay of the mount cannot reach, posted after it.
    hops: Vec<RoutedLeg>,
    flight: Option<Arc<Flight>>,
    /// The route this mount opens: the first posted leg names it, so the server announces its `$MOUNT` once (EXEC-SEED-7).
    route: Option<String>,
    /// The crumb of the navigate that opened `route`, carried on the first posted leg beside it.
    crumb: Option<String>,
    /// The lifecycle payload every seed ran with, carried again by a mount that revives the session.
    payload: Value,
}

/// A mount that could not begin; `seed` names the seed whose own lifecycle event failed here, when one did.
#[derive(Debug)]
pub(crate) struct MountBeginFailed {
    pub(crate) seed: Option<crate::effects::response::MountSeed>,
    pub(crate) error: BridgeError,
}

/// A frame's local tick and emit results, before any server leg is posted.
#[derive(Debug, Clone)]
pub struct BegunFrame {
    local: Vec<EventResponse>,
    /// Each due tick's own effects on browser-stored data, as one `runTick` leg per tick, in tick order.
    browser_legs: Vec<RoutedLeg>,
    dispatches: Vec<(String, ClientDispatch, DispatchPlan)>,
    flight: Option<Arc<Flight>>,
}

impl BegunFrame {
    pub fn local(&self) -> &[EventResponse] {
        &self.local
    }

    pub fn awaiting(&self) -> Vec<crate::kernel::AwaitingTrait> {
        self.dispatches
            .iter()
            .flat_map(|(_, _, planned)| planned.awaiting().iter().cloned())
            .collect()
    }

    /// What a host of `topology` awaits beyond [`Self::awaiting`], once it declared it after this began.
    pub fn awaiting_beyond(&self, topology: HostTopology) -> Vec<crate::kernel::AwaitingTrait> {
        self.dispatches.iter().flat_map(|(_, _, planned)| planned.awaiting_beyond(topology)).collect()
    }

    pub fn has_legs(&self) -> bool {
        self.flight.is_some()
    }
}

impl BegunMount {
    /// The route's own `$MOUNT` dispatch, when it ran, then each seed's, in order.
    pub fn begun(&self) -> impl Iterator<Item = &BegunDispatch> {
        self.announced.iter().chain(self.seeds.iter().map(|(_, begun)| begun))
    }

    /// Each seed's trait and local response, in seed order, ready to paint.
    pub fn locals(&self) -> impl Iterator<Item = (&str, &EventResponse)> {
        self.announced
            .iter()
            .map(|begun| (begun.trait_name.as_str(), &begun.local))
            .chain(self.seeds.iter().map(|(seed, begun)| (seed.r#trait.as_str(), &begun.local)))
    }

    /// The traits awaiting the mount legs.
    pub fn awaiting(&self) -> impl Iterator<Item = &crate::kernel::AwaitingTrait> {
        self.announced.iter().chain(self.seeds.iter().map(|(_, begun)| begun)).flat_map(|begun| begun.awaiting())
    }

    /// What a host of `topology` awaits beyond [`Self::awaiting`], once it declared it after this began.
    pub fn awaiting_beyond(&self, topology: HostTopology) -> Vec<crate::kernel::AwaitingTrait> {
        self.begun().flat_map(|begun| begun.awaiting_beyond(topology)).collect()
    }

    /// Whether [`ClientKernel::settle_mount`] has anything to post.
    pub fn has_legs(&self) -> bool {
        let groups = match self.known {
            Some(topology) => !self.groups.get(topology).is_empty(),
            None => !self.groups.carries.is_empty() || !self.groups.holds.is_empty(),
        };
        self.announced.as_ref().is_some_and(BegunDispatch::has_legs) || groups || !self.hops.is_empty()
    }
}

impl ClientKernel {
    /// Register `schema` in a fresh Client-env kernel, delegate wired to the one
    /// `ServerLegCollector`. `bridge = None` runs fully offline — a produced leg
    /// is dropped (warned), and every dispatch resolves from the local outcome
    /// alone (the same shape headless/verify runs need).
    pub fn new(
        schema: OrbitalSchema,
        bridge: Option<Arc<dyn ServerBridge>>,
    ) -> Result<Self, crate::kernel::EntryError> {
        Self::named(schema, bridge, next_client_id(), None)
    }

    fn named(schema: OrbitalSchema, bridge: Option<Arc<dyn ServerBridge>>, client_id: String, lazy: Option<Arc<dyn crate::LazySource>>) -> Result<Self, crate::kernel::EntryError> {
        let mut server_hosted = std::collections::HashSet::new();
        for orbital in &schema.orbitals {
            let entities =
                std::iter::once(&orbital.entity).chain(orbital.auxiliary_entities.iter().flatten());
            for entity in entities {
                if let orbital_core_base::schema::types::EntityRef::Inline(def) = entity {
                    if !def.is_client_resident() {
                        server_hosted.insert(def.name.clone());
                    }
                }
            }
        }
        let program = bridge.is_some().then(|| schema.clone());
        let embedded = EmbeddedKernel::with_lazy_source(schema, client_id, lazy)?;
        Ok(Self {
            embedded,
            bridge,
            server_hosted,
            begin_order: Mutex::new(()),
            flights: Arc::new(Order::default()),
            program,
            topology: Mutex::new(None),
            ported: false,
            no_host: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// A client kernel whose host answers its posts through a [`ClientPort`]: it is told the program, and every leg
    /// waits for the host's register answer.
    fn ported(schema: OrbitalSchema, client_id: String, lazy: Option<Arc<dyn crate::LazySource>>) -> Result<Self, crate::kernel::EntryError> {
        let lazy = lazy.unwrap_or_else(|| Arc::new(crate::HostReadLazy));
        let mut kernel = Self::named(schema.clone(), None, client_id, Some(lazy))?;
        kernel.program = Some(schema);
        kernel.ported = true;
        Ok(kernel)
    }

    /// The embedded kernel this client runs, for the reads a host makes directly (state, snapshot, rows, theme).
    pub fn embedded(&self) -> &EmbeddedKernel {
        &self.embedded
    }

    /// Whether a planned leg has a host to go to: a bridge, or a host behind the port.
    fn online(&self) -> bool {
        (self.bridge.is_some() || self.ported) && !self.no_host.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Keep what the host declared in answer to the program.
    fn registered(&self, topology: HostTopology) {
        *self.topology.lock() = Some(topology);
    }

    /// The host declared there is no host: nothing is posted from now on.
    fn registered_hostless(&self) {
        self.no_host.store(true, std::sync::atomic::Ordering::Release);
        self.registered(HostTopology::default());
    }

    /// Load a lazy page's program into this kernel (EXEC-LOAD-2), as the web's `registerLazy`.
    pub fn register_lazy(&self, schema: OrbitalSchema) -> Result<(), crate::kernel::EntryError> {
        self.embedded.register_lazy(schema)
    }

    /// Seed entity rows so a subsequent INIT `fetch`/`list` on `entity_type` returns
    /// them (mirrors `KernelBridge::seed`, sharing the same [`seed_into`] body).
    /// A row-set reference resolved by the kernel's one resolver ([`crate::runtime::RuntimeKernel::resolve_rows`]).
    pub fn resolve_rows(
        &self,
        reference: &orbital_core_base::row_set::RowSetRef,
    ) -> Result<crate::row_query::RowPage, String> {
        self.resolve_rows_through(reference, self.bridge.as_deref())
    }

    /// [`Self::resolve_rows`] for a ported kernel, whose host holds the bridge: a server-held entity's rows are resolved by
    /// `bridge`, the rest against this client's cache.
    pub fn resolve_rows_through(
        &self,
        reference: &orbital_core_base::row_set::RowSetRef,
        bridge: Option<&dyn ServerBridge>,
    ) -> Result<crate::row_query::RowPage, String> {
        match bridge {
            Some(bridge) if self.server_hosted.contains(&reference.entity_type) => {
                bridge.resolve_rows(reference).map_err(|e| e.to_string())
            }
            None if self.server_hosted.contains(&reference.entity_type) => {
                Err(format!("{}'s rows are held by a server, and this client has none", reference.entity_type))
            }
            _ => self.embedded.resolve_rows(reference),
        }
    }

    /// The rows of `entity_type` this client's kernel holds; `None` for an entity a server holds, whose rows only reach
    /// the client in a response.
    pub fn held_rows(&self, entity_type: &str) -> Option<Vec<Value>> {
        if self.server_hosted.contains(entity_type) {
            return None;
        }
        match crate::entity_source::EntitySource::list(self.embedded.entities().as_ref(), entity_type) {
            Ok(rows) => Some(rows.into_iter().map(|row| (*row).clone()).collect()),
            Err(error) => {
                tracing::warn!(target: "almadar::client", entity = %entity_type, %error, "the client kernel's rows were not read");
                None
            }
        }
    }

    pub fn seed(&self, entity_type: &str, rows: Vec<Value>) -> Result<(), String> {
        seed_into(
            self.embedded.kernel(),
            self.embedded.entities().as_ref(),
            entity_type,
            &rows,
        )
    }

    /// Hold `trait_name` in `from` with `entity` written over its row on this client's kernel (the shared
    /// [`seed_trait_into`] body of `KernelBridge::seed_trait`).
    pub fn seed_trait(
        &self,
        trait_name: &str,
        from: &str,
        entity: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), String> {
        seed_trait_into(self.embedded.kernel(), trait_name, from, entity)
    }

    /// Set the client's tracked light/dark toggle for every subsequent
    /// `@currentTheme` resolution (§157/C7 `theme-declaration`: `KernelBridge`
    /// already exposes `RuntimeKernel::set_theme_mode` directly — this is the
    /// same passthrough for the `ClientKernel` role, which native shells drive
    /// through `OrbitalKernelBridge`). Never call this to force a default; leave
    /// the toggle unset to let a declared theme key's own `-light`/`-dark`
    /// suffix win.
    pub fn set_theme_mode(&self, mode: orbital_core_base::theme::ThemeMode) {
        self.embedded.kernel().set_theme_mode(mode);
    }


    /// Hold the bearer the host obtained for its viewer on the bridge, for every later leg, ticket and stream reconnect.
    pub fn set_bearer(&self, bearer: Option<String>) {
        if let Some(bridge) = &self.bridge {
            bridge.set_bearer(bearer);
        }
    }

    /// Deliver another client's persist to the listeners declared here (Orbital_Core §6, the web's `deliverToListeners`):
    /// the kernel's one peer fold, then the legs it owes the host are posted, as a host dispatch's fold posts its own.
    pub fn fold_peer_emit(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Result<EventResponse, BridgeError> {
        let job = self.peer_emit_job(emitted)?;
        self.run_alone(job).map(last)
    }

    /// A peer emit folded here, and the job that posts the legs its fold owes the host.
    fn peer_emit_job(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<jobs::Job, BridgeError> {
        let _turn = self.embedded.kernel().program_turn();
        if !self.online() {
            return Err(BridgeError::InvalidRequest("a peer's emit needs the bridge it came through".into()));
        }
        let applied = self.embedded.apply_peer_emit(emitted.clone()).map_err(BridgeError::Server)?;
        let mut settled = EventResponse { success: true, ..Default::default() };
        settled.append_fold(applied.response);
        let owed = applied.server_legs.into_iter().map(PlannedLeg::follow_on).collect();
        let units = vec![Self::owed_unit(owed, "peer emit"), jobs::Unit::Rerender];
        Ok(jobs::Job::new(Some(settled), units))
    }

    /// The unit that posts the legs a pushed answer's fold owes the host; their answers fold as they come.
    fn owed_unit(owed: Vec<PlannedLeg>, origin: &str) -> jobs::Unit {
        jobs::Unit::Post {
            legs: owed,
            refusal: legs::Refusal::Fold,
            layer: None,
            base: jobs::Base::Carry,
            origin: (origin.to_string(), String::new()),
        }
    }

    /// Show a dispatch the host ran on its own (the web's `foldHostDispatch`): nothing runs and nothing is posted for it, so
    /// its effects happen once, on the host. A failed one applies nothing. One the program here does not run (no trait it
    /// names is declared here) still hands its emits to the listeners that are, as the host's answer. The answer goes
    /// through the one server-response fold, and the legs that fold owes the host are posted, so the returned response
    /// carries the host's paints and emits beside the fold's own. A fold that finds the host numbered frames past the
    /// version held fetches them from `pushed`'s orbital (EXEC-DIST-7).
    pub fn fold_host_dispatch(
        &self,
        pushed: &crate::client::http::PushedDispatch,
    ) -> Result<EventResponse, BridgeError> {
        let job = self.host_dispatch_job(pushed)?;
        self.run_alone(job).map(last)
    }

    /// A host dispatch folded here, and the job that posts the legs its fold owes the host, fetches missing frames, and
    /// reports the held states of the traits it names.
    fn host_dispatch_job(&self, pushed: &crate::client::http::PushedDispatch) -> Result<jobs::Job, BridgeError> {
        let _turn = self.embedded.kernel().program_turn();
        let response = &pushed.response;
        if !response.success {
            return Ok(jobs::Job::new(Some(EventResponse { client_effects_by_trait: Some(Vec::new()), ..response.clone() }), Vec::new()));
        }
        let in_view = pushed.request.target_trait.as_deref().is_some_and(|t| self.declares_trait(t))
            || response.states.keys().any(|t| self.declares_trait(t))
            || response.frames.as_ref().is_some_and(|delta| self.embedded.kernel().delta_writes_declared_frame(delta))
            || response
                .client_effects_by_trait
                .iter()
                .flatten()
                .any(|e| self.declares_trait(&e.trait_name));
        let answer = if in_view {
            response.clone()
        } else {
            EventResponse { success: true, emitted_events: response.emitted_events.clone(), ..Default::default() }
        };
        if !self.online() {
            return Err(BridgeError::InvalidRequest("a host dispatch needs the bridge it came through".into()));
        }
        let none = std::collections::HashSet::new();
        let folded = self.fold(&answer, &none, None)?;
        let mut settled = EventResponse { success: true, ..Default::default() };
        settled.append_fold(folded.addition);
        let (owed, resync) = (folded.owed, folded.resync);
        let owed = owed.into_iter().map(PlannedLeg::follow_on).collect();
        let mut units = vec![Self::owed_unit(owed, "host dispatch")];
        if let Some(resync) = resync {
            units.push(jobs::Unit::Resync { orbital: pushed.orbital_name.clone(), client_id: Some(resync.session), since: resync.since });
        }
        units.push(jobs::Unit::Rerender);
        units.push(jobs::Unit::HeldStates(answer.states.keys().filter(|t| self.declares_trait(t)).cloned().collect()));
        Ok(jobs::Job::new(Some(settled), units).surfaced(folded.surfaced))
    }

    /// The page's locale `i18n/t` paints in when a dispatch names none (see `RuntimeKernel::set_viewer_locale`).
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), crate::kernel::KernelError> {
        self.embedded.kernel().set_viewer_locale(locale)
    }

    /// The viewer's locale follows the route, as the web's `LocaleRoot` does: the declared locale the path names, else
    /// the session's own when declared, else the first declared; a program that declares none keeps the kernel's default.
    pub fn follow_route_locale(&self, path: &str) {
        let locales = self.embedded.kernel().program().locales.clone();
        if locales.is_empty() {
            return;
        }
        if let Some(locale) = orbital_core_base::messages::viewer_locale_of_path(&locales, path, self.effective_locale().as_deref()) {
            if let Err(error) = self.set_viewer_locale(Some(locale.to_string())) {
                tracing::warn!(target: "almadar::client", path = %path, "route locale refused: {error}");
            }
        }
    }

    /// The locale the kernel resolves `@locale` to now (`RuntimeKernel::effective_locale`).
    pub fn effective_locale(&self) -> Option<String> {
        self.embedded.kernel().program_turn().effective_locale()
    }

    pub fn resolved_theme(&self) -> orbital_core_base::theme::ResolvedTheme {
        self.embedded.kernel().program_turn().resolved_theme()
    }

    /// The resolved theme's `canvasTheme` (orbital-core `canvas_theme`): what the Rust-drawn scenes
    /// paint with, as the mobile hosts read it from the kernel snapshot.
    pub fn canvas_theme(&self) -> serde_json::Value {
        let theme = self.embedded.kernel().program_turn().resolved_theme();
        serde_json::to_value(crate::canvas_theme::canvas_theme(&theme.tokens)).unwrap_or_default()
    }

    /// The theme's busy delay for awaiting skeletons, or `None` when the theme leaves them off
    /// (`motion.awaitingSkeleton`, default off as on the web).
    pub fn awaiting_motion(&self) -> Option<std::time::Duration> {
        let theme = self.embedded.kernel().program_turn().resolved_theme();
        let motion = theme.tokens.motion.as_ref();
        if !motion.and_then(|m| m.awaiting_skeleton).unwrap_or(false) {
            return None;
        }
        let ms = motion
            .and_then(|m| m.busy_delay_ms())
            .unwrap_or(orbital_core_base::schema::types::BASE_BUSY_DELAY_MS);
        Some(std::time::Duration::from_millis(ms))
    }

    /// Whether a transport is attached — `false` runs fully offline (every
    /// server leg is dropped with a warn log; see [`Self::dispatch`]). UI
    /// "Connected"/"Offline" indicators read this instead of reaching into a
    /// `server_bridge` field that a `ClientKernel`-backed core no longer has.
    pub fn is_online(&self) -> bool {
        self.bridge.is_some()
    }

    /// Run one scheduled tick through `RuntimeKernel::dispatch_tick` (the seam `orbital-ffi`'s
    /// frame uses): the tick's own effects, then each `emit` it ran fanned through its
    /// listeners with the same post/fold as [`Self::dispatch`], one leg at a time to the
    /// orbital owning the leg's target trait. The tick's own server effects are discarded
    /// (a tick has no event to replay them under). The returned response merges the tick's
    /// outcome with every fan-out outcome; its `emitted_events` are cleared because the
    /// cascade already delivered them, so the caller's pending-event queue must not replay them.
    pub fn tick(
        &self,
        trait_name: &str,
        tick_name: &str,
        entity_id: Option<&str>,
    ) -> Result<EventResponse, BridgeError> {
        let turn = self.embedded.kernel().program_turn();
        let _ordered = self.begin_order.lock();
        let orbital = &self.owning_orbital(trait_name)?;
        let ticked = turn
            .dispatch_tick(
                orbital,
                trait_name,
                entity_id,
                tick_name,
                Some(self.embedded.client_id()),
            )
            .map_err(|e| BridgeError::Server(e.to_string()))?;
        if ticked.discarded_server_effects > 0 {
            tracing::debug!(
                target: orbital_core_base::logging::ns::BRIDGE,
                trait_name = %trait_name, tick = %tick_name,
                discarded = ticked.discarded_server_effects,
                "tick's own server effects discarded",
            );
        }
        let mut outcomes = vec![(trait_name.to_string(), ticked.outcome)];
        for emit in &ticked.emits {
            outcomes.extend(emit.dispatch.outcomes.iter().cloned());
        }
        let planned = ticked
            .emits
            .iter()
            .map(|emit| self.plan(&emit.dispatch))
            .collect::<Result<Vec<_>, BridgeError>>()?;
        let flight = planned.iter().any(DispatchPlan::posts).then(|| self.open_unlayered());
        drop(_ordered);
        let mut settled = turn.response_for(&outcomes, "", "");
        settled.fold_rerenders(&ticked.rerenders);
        settled.emitted_events.clear();
        let units = ticked
            .emits
            .iter()
            .zip(&planned)
            .flat_map(|(emit, planned)| {
                [
                    Self::post_unit(trait_name, &emit.event, &emit.dispatch, planned, jobs::Base::Carry),
                    jobs::Unit::StopUnlessSuccess,
                ]
            })
            .collect();
        self.run_in_order(flight.as_ref(), jobs::Job::new(Some(settled), units)).map(last)
    }

    /// One host frame of the kernel's tick clock (`EmbeddedKernel::frame`, the loop every host runs): every due tick
    /// runs once, with the kernel's frame sealing and `[visible]` mounts, and each emit cascade it began is posted
    /// and folded like a dispatch's. The responses to paint, in order: the frame's own, then each cascade's. Empty when
    /// nothing was due.
    pub fn frame(&self, now_ms: u64) -> Result<Vec<EventResponse>, BridgeError> {
        let Some(begun) = self.begin_frame(now_ms)? else {
            return Ok(Vec::new());
        };
        self.settle_frame_with_bases(&begun, true)
    }

    /// Run the local half of one frame; its responses are ready to paint immediately.
    pub fn begin_frame(&self, now_ms: u64) -> Result<Option<BegunFrame>, BridgeError> {
        let _ordered = self.begin_order.lock();
        let Some(parts) = self
            .embedded
            .frame_client(now_ms)
            .map_err(BridgeError::Server)?
        else {
            return Ok(None);
        };
        let planned = parts
            .dispatches
            .iter()
            .map(|(_, (_, dispatch))| self.plan(dispatch))
            .collect::<Result<Vec<_>, BridgeError>>()?;
        let flight = (!parts.browser_legs.is_empty() || planned.iter().any(DispatchPlan::posts)).then(|| self.open_unlayered());
        for error in &parts.errors {
            tracing::error!(target: orbital_core_base::logging::ns::BRIDGE, %error, "frame tick failed");
        }
        if parts.fired.is_empty() {
            return Err(BridgeError::Server(parts.errors.join("; ")));
        }
        let browser_legs = parts.browser_legs;
        let mut frame = parts.response;
        frame.emitted_events.clear();
        let mut local = vec![frame];
        let mut dispatches = Vec::new();
        for ((trait_name, (_, dispatch)), planned) in parts.dispatches.into_iter().zip(planned) {
            local.push(self.local_of(&dispatch));
            dispatches.push((trait_name, dispatch, planned));
        }
        Ok(Some(BegunFrame {
            local,
            browser_legs,
            dispatches,
            flight,
        }))
    }

    /// Post and fold the frame's server work; a worker may call this after the UI paints `local`.
    pub fn settle_frame(&self, begun: &BegunFrame) -> Result<Vec<EventResponse>, BridgeError> {
        self.settle_frame_with_bases(begun, false)
    }

    fn settle_frame_with_bases(
        &self,
        begun: &BegunFrame,
        include_local: bool,
    ) -> Result<Vec<EventResponse>, BridgeError> {
        self.run_in_order(begun.flight.as_ref(), Self::frame_job(begun, include_local))
    }

    /// The job that settles a frame's dispatches, each into a response of its own; with `include_local` each starts
    /// from its local response, after the frame's own.
    fn frame_job(begun: &BegunFrame, include_local: bool) -> jobs::Job {
        let first = include_local.then(|| begun.local[0].clone());
        let ticks_own = begun.browser_legs.iter().map(|routed| jobs::Unit::Post {
            origin: (routed.leg.target_trait.clone().unwrap_or_default(), routed.leg.event.clone()),
            legs: vec![PlannedLeg::follow_on(routed.clone())],
            refusal: jobs::refusal_for(DispatchMode::HybridClientOnly, None),
            layer: None,
            base: jobs::Base::Fresh(EventResponse { success: true, ..Default::default() }),
        });
        let cascades = begun.dispatches.iter().enumerate().map(|(index, (trait_name, dispatch, planned))| {
            let base = if include_local {
                begun.local[index + 1].clone()
            } else {
                EventResponse { success: true, ..Default::default() }
            };
            Self::post_unit(trait_name, &dispatch.seed.1, dispatch, planned, jobs::Base::Fresh(base))
        });
        jobs::Job::new(first, ticks_own.chain(cascades).collect())
    }

    /// The seeds that mount `page`: its own traits, then every trait they embed through `@trait.X` (EXEC-EVAL-9).
    pub fn page_mounts(&self, page: &str) -> Result<Vec<crate::effects::response::MountSeed>, BridgeError> {
        self.embedded
            .page_circuit(Some(page), None)
            .map(|circuit| circuit.mounts)
            .map_err(BridgeError::Server)
    }

    /// The kernel's circuit for `route`: the page it resolves to (EXEC-ENDPOINT-3), the one ranking.
    pub fn page_circuit(&self, route: &str) -> Result<crate::kernel::page_circuit::PageCircuit, BridgeError> {
        self.embedded.page_circuit(None, Some(route)).map_err(BridgeError::Server)
    }

    /// Whether this client's program declares `trait_name`; the traits of orbitals the client projection leaves out
    /// (EXEC-ENDPOINT-5) are the server's.
    pub fn declares_trait(&self, trait_name: &str) -> bool {
        self.embedded.trait_owners().declares(trait_name)
    }

    /// How many `(trait, tick)` pairs the schema declares.
    pub fn tick_count(&self) -> usize {
        self.embedded.tick_count()
    }

    fn owning_orbital(&self, trait_name: &str) -> Result<String, BridgeError> {
        self.embedded
            .owning_orbital(trait_name)
            .map_err(BridgeError::Server)
    }

    /// Capture a trait instance's state + entity frame for manual optimistic
    /// rollback (`dispatch` already does this internally for `RuntimeOptimistic`;
    /// exposed for a caller that needs to snapshot outside a dispatch, e.g. before
    /// a batch of local-only edits).
    pub fn snapshot_trait(&self, trait_name: &str, entity_id: Option<&str>) -> TraitSnapshot {
        let turn = self.embedded.kernel().program_turn();
        turn.snapshot_trait(trait_name, entity_id)
    }

    /// Roll a trait instance back to a prior [`TraitSnapshot`]. Bound traits still painting the
    /// rolled-back value repaint on the next response ([`crate::runtime::RuntimeKernel::rerender_stale`]);
    /// a failed server leg carries that repaint in the response it returns.
    pub fn restore_trait(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        snapshot: TraitSnapshot,
    ) {
        let turn = self.embedded.kernel().program_turn();
        turn
            .restore_trait(trait_name, entity_id, snapshot)
    }

    /// Dispatch one event through the seed trait's declared [`DispatchMode`] — the
    /// three-mode circuit documented on this module.
    /// Declare the page's mount before its lifecycle events fire: a routed
    /// delivery reaches none of `traits` before that trait's own INIT.
    pub fn remount<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.embedded
            .remount(traits.into_iter().map(Into::into).collect());
    }

    /// Add `traits` to the current mount without dropping those already mounted (`EmbeddedKernel::mount`).
    pub fn mount<I, S>(&self, traits: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.embedded
            .mount(traits.into_iter().map(Into::into).collect());
    }

    /// The host's report of whether `trait_name`'s rendered output is on screen: a `[visible]` tick of an
    /// off-screen trait does not fire (EXEC-TICK-4).
    pub fn set_trait_on_screen(&self, trait_name: &str, on_screen: bool) {
        self.embedded.set_trait_on_screen(trait_name, on_screen);
    }

    pub fn dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
    ) -> Result<crate::effects::response::EventResponse, BridgeError> {
        let begun = self.begin(trait_name, entity_id, event, payload)?;
        let base = begun.local.clone();
        self.settle_with_base(&begun, base)
    }

    fn settle_with_base(
        &self,
        begun: &BegunDispatch,
        base: EventResponse,
    ) -> Result<EventResponse, BridgeError> {
        self.run_in_order(begun.flight.as_ref(), Self::dispatch_job(begun, base)).map(last)
    }

    /// The job that settles `begun`, folding into `base`.
    fn dispatch_job(begun: &BegunDispatch, base: EventResponse) -> jobs::Job {
        let unit = Self::post_unit(&begun.trait_name, &begun.event, &begun.dispatch, &begun.planned, jobs::Base::Carry);
        jobs::Job::new(Some(base), vec![unit])
    }

    /// The local half of [`Self::dispatch`]: the cascade runs in-process and its response is
    /// ready to paint; nothing is posted. Hand the result to [`Self::settle`] (off the UI thread)
    /// for the server legs.
    pub fn begin(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
    ) -> Result<BegunDispatch, BridgeError> {
        let turn = self.embedded.kernel().program_turn();
        let _ordered = self.begin_order.lock();
        self.reap();
        self.embedded.kernel().begin_prediction();
        let begun = self.begin_untracked(trait_name, entity_id, event, payload);
        if let Ok(begun) = &begun {
            turn.note_moves(&begun.dispatch.outcomes);
        }
        let layer = begun.as_ref().ok().filter(|begun| begun.has_legs()).map(|_| self.embedded.open_flight());
        let optimistic = begun.as_ref().is_ok_and(|begun| matches!(begun.dispatch.mode, DispatchMode::RuntimeOptimistic));
        turn.end_prediction(layer, optimistic);
        let mut begun = begun?;
        begun.planned.set_layer(layer);
        begun.flight = layer.map(|layer| self.flights.open(layer, true));
        Ok(begun)
    }

    /// A flight whose number comes from the embedded kernel's counter and holds no open layer: a frame or a mount.
    fn open_unlayered(&self) -> Arc<Flight> {
        let number = self.embedded.open_flight();
        self.embedded.end_flight(number);
        self.flights.open(number, false)
    }

    /// End, in the embedded kernel, the layers of flights dropped unsettled.
    fn reap(&self) {
        let dropped = std::mem::take(&mut self.flights.state.lock().dropped);
        for layer in dropped {
            self.embedded.end_flight(layer);
        }
    }

    fn begin_untracked(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
    ) -> Result<BegunDispatch, BridgeError> {
        let turn = self.embedded.kernel().program_turn();
        let orbital = &self.owning_orbital(trait_name)?;
        let dispatch = turn
            .dispatch_with_server_leg(
                orbital,
                trait_name,
                entity_id,
                event,
                payload,
                Some(self.embedded.client_id()),
            )
            .map_err(|e| BridgeError::Server(e.to_string()))?;
        // The cascade inside `dispatch_with_server_leg` already delivered every emit to its
        // listeners; the caller's pending-event queue must not replay them to the emitter.
        let local = self.local_of(&dispatch);
        let planned = self.plan(&dispatch)?;
        Ok(BegunDispatch {
            trait_name: trait_name.to_string(),
            event: event.to_string(),
            local,
            dispatch,
            planned,
            flight: None,
        })
    }

    /// The topology the bridge's host declared in answer to this client's program, asked once; an offline kernel posts
    /// nothing, so any answer serves it.
    fn topology(&self) -> Result<HostTopology, BridgeError> {
        let mut declared = self.topology.lock();
        if let Some(topology) = *declared {
            return Ok(topology);
        }
        if self.ported {
            return Err(BridgeError::InvalidRequest("the host has not answered this client's register yet".into()));
        }
        let (Some(bridge), Some(program)) = (&self.bridge, &self.program) else {
            return Ok(HostTopology::default());
        };
        let topology = bridge.register(program)?;
        *declared = Some(topology);
        Ok(topology)
    }

    /// The topology the host has declared: a port's host may not have answered its register yet; a bridge is asked now.
    fn known_topology(&self) -> Result<Option<HostTopology>, BridgeError> {
        if self.ported {
            return Ok(*self.topology.lock());
        }
        self.topology().map(Some)
    }

    /// What `dispatch` posts to the bridge's host: the kernel's planned legs for a host of each topology.
    fn plan(&self, dispatch: &ClientDispatch) -> Result<DispatchPlan, BridgeError> {
        let orbital = self.owning_orbital(&dispatch.seed.0)?;
        let wire = self.embedded.unflown_wire(&orbital, dispatch.clone()).map_err(BridgeError::Server)?;
        Ok(DispatchPlan { by: ByTopology::of_dispatch(&wire), known: self.known_topology()? })
    }

    /// The server half: post `begun`'s legs and fold them. The response carries only what the
    /// server added (its effect results, repaints, or the rejection), never the local response
    /// again, which the caller already painted.
    pub fn settle(&self, begun: &BegunDispatch) -> Result<EventResponse, BridgeError> {
        let added = EventResponse {
            success: true,
            ..Default::default()
        };
        self.settle_with_base(begun, added)
    }

    /// The local half of a mount: every seed's lifecycle event runs in-process, in order, and
    /// each local response is ready to paint before anything is posted (JS twin:
    /// `createClientKernel.dispatchMount`).
    pub fn begin_mount(
        &self,
        seeds: &[crate::effects::response::MountSeed],
        payload: Value,
    ) -> Result<BegunMount, BridgeError> {
        self.begin_route_mount(None, seeds, payload)
    }

    /// [`Self::begin_mount`] for a mount that opens `route` (JS twin: `dispatchMount`'s `route`).
    pub fn begin_route_mount(
        &self,
        route: Option<&str>,
        seeds: &[crate::effects::response::MountSeed],
        payload: Value,
    ) -> Result<BegunMount, BridgeError> {
        self.begin_route_mount_crumbed(route, None, seeds, payload)
    }

    /// [`Self::begin_route_mount`] for a route a `(navigate path payload { crumb })` opened.
    pub fn begin_route_mount_crumbed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[crate::effects::response::MountSeed],
        payload: Value,
    ) -> Result<BegunMount, BridgeError> {
        self.begin_route_mount_seeded(route, crumb, seeds, payload).map_err(|failed| failed.error)
    }

    /// [`Self::begin_route_mount_crumbed`], naming the seed whose own lifecycle event failed here when one did.
    pub(crate) fn begin_route_mount_seeded(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[crate::effects::response::MountSeed],
        payload: Value,
    ) -> Result<BegunMount, MountBeginFailed> {
        let unseeded = |error| MountBeginFailed { seed: None, error };
        let _ordered = self.begin_order.lock();
        let announced = match route {
            Some(route) => self.begin_announce(route, crumb).map_err(unseeded)?,
            None => None,
        };
        let seeds = seeds
            .iter()
            .map(|seed| {
                let begun = self
                    .begin_untracked(&seed.r#trait, None, seed.event.as_str(), payload.clone())
                    .map_err(|error| MountBeginFailed { seed: Some(seed.clone()), error })?;
                Ok((seed.clone(), begun))
            })
            .collect::<Result<Vec<_>, MountBeginFailed>>()?;
        // The one mount planner the web posts from, so the hosts cannot differ (EXEC-SEED-2, EXEC-DIST-10).
        let dispatched: Vec<(crate::effects::response::MountSeed, ClientDispatch)> =
            seeds.iter().map(|(seed, b)| (seed.clone(), b.dispatch.clone())).collect();
        let plan = self.embedded.plan_dispatched_mount(&dispatched, route, crumb).map_err(|e| unseeded(BridgeError::Server(e)))?;
        let flown: Vec<(String, String, bool)> = seeds
            .iter()
            .map(|(_, b)| (b.trait_name.clone(), b.event.clone(), !b.dispatch.server_legs.is_empty() || b.dispatch.stateful_leg.is_some()))
            .collect();
        let groups = ByTopology { carries: plan.legs, holds: plan.stateful_legs }.map(|groups| in_flight_order(groups, &flown));
        let known = self.known_topology().map_err(unseeded)?;
        let mut begun = BegunMount {
            announced,
            seeds,
            groups,
            known,
            hops: plan.hops,
            flight: None,
            route: route.map(str::to_string),
            crumb: crumb.map(str::to_string),
            payload,
        };
        if begun.has_legs() {
            begun.flight = Some(self.open_unlayered());
        }
        Ok(begun)
    }

    /// A live message of this client's own running call (a bus frame targeted at its origin): the trait it came from,
    /// when this client declares it, runs it as its own event first.
    pub(crate) fn origin_caller(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Option<String> {
        emitted.source.as_ref().and_then(|source| source.r#trait.clone()).filter(|caller| self.declares_trait(caller))
    }

    /// A live message of this client's own running call, as the job that folds it (the web's progress lane): `caller`
    /// runs the message as its own event outside the order of the flights still open, one of which is that call, and
    /// marks nothing awaiting; then every other listener hears it, the caller's own arm under the emitted name not again.
    pub(crate) fn origin_emit_job(&self, caller: &str, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<jobs::Job, BridgeError> {
        if !self.online() {
            return Err(BridgeError::InvalidRequest("a live message needs the bridge it came through".into()));
        }
        self.own_emit_job(Some(caller), emitted, "live message")
    }

    /// An emit raised on this page outside any trait (the web's bus ingress): the trait it names as its source, when
    /// declared here, runs it as its own event first; then every other listener hears it.
    pub(crate) fn page_emit_job(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<jobs::Job, BridgeError> {
        self.own_emit_job(self.origin_caller(emitted).as_deref(), emitted, "emit")
    }

    fn own_emit_job(&self, caller: Option<&str>, emitted: &orbital_core_base::bus_event::EmittedEvent, origin: &str) -> Result<jobs::Job, BridgeError> {
        let payload = emitted.payload.clone().unwrap_or(Value::Null);
        let entity_id = payload.get("entityId").and_then(Value::as_str).map(str::to_string);
        let progress = match caller {
            Some(caller) => {
                let turn = self.embedded.kernel().program_turn();
                let _ordered = self.begin_order.lock();
                let begun = self.begin_untracked(caller, entity_id.as_deref(), &emitted.event, payload)?;
                turn.note_moves(&begun.dispatch.outcomes);
                Some(begun)
            }
            None => None,
        };
        let applied = {
            let _turn = self.embedded.kernel().program_turn();
            self.embedded.apply_origin_emit(emitted.clone()).map_err(BridgeError::Server)?
        };
        let mut settled = EventResponse { success: true, ..Default::default() };
        let mut units = Vec::new();
        if let Some(progress) = &progress {
            settled.append_fold(progress.local.clone());
            units.push(Self::post_unit(&progress.trait_name, &progress.event, &progress.dispatch, &progress.planned, jobs::Base::Carry));
        }
        settled.append_fold(applied.response);
        let owed = applied.server_legs.into_iter().map(PlannedLeg::follow_on).collect();
        units.push(Self::owed_unit(owed, origin));
        units.push(jobs::Unit::Rerender);
        Ok(jobs::Job::new(Some(settled), units))
    }

    /// [`Self::origin_emit_job`] run to its end on a blocking bridge.
    pub fn fold_origin_emit(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<EventResponse, BridgeError> {
        let job = match self.origin_caller(emitted) {
            Some(caller) => self.origin_emit_job(&caller, emitted)?,
            None => self.peer_emit_job(emitted)?,
        };
        self.run_alone(job).map(last)
    }

    /// What `dispatch` painted here, without the emits its cascade already delivered, with the hops it ran.
    fn local_of(&self, dispatch: &ClientDispatch) -> EventResponse {
        let mut local = dispatch.response.clone();
        local.emitted_events.clear();
        let hops = self.embedded.kernel().hops_of(&dispatch.outcomes, self.embedded.kernel().hop_effects());
        local.transitions = (!hops.is_empty()).then_some(hops);
        local
    }

    fn begin_announce(&self, route: &str, crumb: Option<&str>) -> Result<Option<BegunDispatch>, BridgeError> {
        let turn = self.embedded.kernel().program_turn();
        let Some(dispatch) = turn
            .announce_with_server_leg(route, crumb, Some(self.embedded.client_id()))
            .map_err(|e| BridgeError::Server(e.to_string()))?
        else {
            return Ok(None);
        };
        let local = self.local_of(&dispatch);
        let planned = self.plan(&dispatch)?;
        Ok(Some(BegunDispatch {
            trait_name: dispatch.seed.0.clone(),
            event: dispatch.seed.1.clone(),
            local,
            dispatch,
            planned,
            flight: None,
        }))
    }

    /// The server half of a mount: the seeds with server work are posted as ONE `mount` leg per
    /// owning orbital (the server replays them in order) and each leg is folded once. A failed
    /// leg rolls back every optimistic seed it carried. JS twin: `postMountLeg`.
    pub fn settle_mount(&self, begun: &BegunMount) -> Result<EventResponse, BridgeError> {
        self.run_in_order(begun.flight.as_ref(), Self::mount_job(begun)).map(last)
    }

    /// The job that settles a mount: the route's announce, the record that can revive the session, the one mount leg
    /// per owning orbital, then the hops the host's replay cannot reach.
    fn mount_job(begun: &BegunMount) -> jobs::Job {
        let mut units = Vec::new();
        if let Some(announced) = begun.announced.as_ref().filter(|a| a.has_legs()) {
            units.push(Self::post_unit(&announced.trait_name, &announced.event, &announced.dispatch, &announced.planned, jobs::Base::Carry));
        }
        units.push(jobs::Unit::Record(jobs::Recorded {
            seeds: begun.seeds.iter().map(|(seed, _)| seed.clone()).collect(),
            payload: begun.payload.clone(),
            route: begun.route.clone(),
            crumb: begun.crumb.clone(),
        }));
        let mount = ("$MOUNT".to_string(), begun.route.clone().unwrap_or_default());
        let group_unit = |group: &MountLegWire| {
            let snapshots = group
                .seeds
                .iter()
                .filter_map(|seed| {
                    let (_, b) = begun.seeds.iter().find(|(s, _)| s.r#trait == seed.trait_name)?;
                    Some((seed.trait_name.clone(), b.dispatch.snapshot.clone()?))
                })
                .collect();
            let leg = PlannedLeg {
                orbital: group.orbital.clone(),
                leg: group.leg.clone(),
                keeps_state: true,
                already_delivered: group.already_delivered.clone(),
            };
            jobs::Unit::Post {
                legs: vec![leg],
                refusal: legs::Refusal::RollBackAndFold(legs::Undo::Restore(snapshots)),
                layer: None,
                base: jobs::Base::Carry,
                origin: mount.clone(),
            }
        };
        units.push(jobs::Unit::ByTopology(begun.groups.as_ref().map(|groups| groups.iter().map(&group_unit).collect())));
        // The hops the host's replay of the mount cannot reach leave after it, each folded as a dispatch's leg (EXEC-DIST-10).
        for hop in &begun.hops {
            units.push(jobs::Unit::Post {
                legs: vec![PlannedLeg::follow_on(hop.clone())],
                refusal: legs::Refusal::Fold,
                layer: None,
                base: jobs::Base::Carry,
                origin: mount.clone(),
            });
        }
        jobs::Job::new(Some(EventResponse { success: true, ..Default::default() }), units)
    }

    /// Run `job` in `flight`'s place in the order (none: a push, which waits for no flight). The front job is run by
    /// whichever caller finds it ready; the others wait for theirs to be done.
    fn run_in_order(&self, flight: Option<&Arc<Flight>>, job: jobs::Job) -> Result<Vec<EventResponse>, BridgeError> {
        self.reap();
        let Some(flight) = flight else {
            return self.run_alone(job);
        };
        if flight.claimed.swap(true, Ordering::AcqRel) {
            return Err(BridgeError::InvalidRequest("a server flight was already settled".into()));
        }
        let order = &flight.order;
        let mut state = order.state.lock();
        state.slots.insert(flight.number, Slot::Ready(job));
        loop {
            if matches!(state.slots.get(&flight.number), Some(Slot::Done(_))) {
                let done = state.slots.remove(&flight.number);
                order.ready.notify_all();
                if let Some(Slot::Done(done)) = done {
                    return done;
                }
                continue;
            }
            let front = state
                .slots
                .iter()
                .find(|(_, slot)| !matches!(slot, Slot::Done(_)))
                .map(|(number, slot)| (*number, matches!(slot, Slot::Ready(_))));
            match front {
                Some((number, true)) => {
                    let Some(Slot::Ready(job)) = state.slots.insert(number, Slot::Running) else { continue };
                    drop(state);
                    let done = self.run_alone(job);
                    state = order.state.lock();
                    state.slots.insert(number, Slot::Done(done));
                    order.ready.notify_all();
                }
                _ => order.ready.wait(&mut state),
            }
        }
    }

    /// Run `job` to its end, answering each post through the bridge in place.
    fn run_alone(&self, mut job: jobs::Job) -> Result<Vec<EventResponse>, BridgeError> {
        let mut advance = job.advance(self);
        loop {
            match advance {
                jobs::Advance::Done(done) => return done,
                jobs::Advance::Post { orbital, leg } => {
                    let Some(bridge) = &self.bridge else {
                        return Err(BridgeError::InvalidRequest("an offline client kernel posts nothing".into()));
                    };
                    advance = job.answered(self, bridge.send_request(&orbital, &leg));
                }
            }
        }
    }

    /// The unit that posts `planned`, `dispatch`'s legs, per the dispatch's [`DispatchMode`]: a `[client]` seed's leg
    /// belongs to a downstream listener that needs the server and is awaited like `PersistedAwaited`; an optimistic
    /// dispatch the host fails or refuses rolls back as its flight's predictions drop. Its legs are the declared host's.
    fn post_unit(trait_name: &str, event: &str, dispatch: &ClientDispatch, plan: &DispatchPlan, base: jobs::Base) -> jobs::Unit {
        jobs::Unit::ByTopology(plan.by.as_ref().map(|planned| {
            vec![jobs::Unit::Post {
                legs: planned.legs.clone(),
                refusal: jobs::refusal_for(dispatch.mode, planned.layer),
                layer: planned.layer,
                base: base.clone(),
                origin: (trait_name.to_string(), event.to_string()),
            }]
        }))
    }

    /// Fold `answer`, which answers `layer`'s flight (none: a push): what it adds is the host's own renders and undelivered
    /// emits, then the fold's cascade. The legs the fold owes the host, the frame resync it asks for and the rejections it
    /// surfaced come with it.
    fn fold(
        &self,
        answer: &EventResponse,
        already: &std::collections::HashSet<(String, String)>,
        layer: Option<u64>,
    ) -> Result<Folded, BridgeError> {
        let applied = self
            .embedded
            .apply_server_response_since(answer, already, layer)
            .map_err(BridgeError::Server)?;
        let mut addition = EventResponse { success: true, ..Default::default() };
        addition.append_fold(server_own(answer, already, applied.host_paints));
        addition.append_fold(applied.response);
        Ok(Folded { addition, owed: applied.server_legs, resync: applied.resync, surfaced: applied.surfaced })
    }

}

/// The last response a job settled: the one a single-response settle answers.
fn last(responses: Vec<EventResponse>) -> EventResponse {
    responses.into_iter().last().unwrap_or_else(|| EventResponse { success: true, ..Default::default() })
}

/// `groups` in the order of their oldest seed's flight, as the web posts them (a group folds under that flight). `seeds`
/// are the mount's seeds in the order their flights opened, each with whether it opened one (it owed a server or stateful
/// leg); a group none of whose seeds opened a flight goes by its first seed, a group of no seed last.
fn in_flight_order(mut groups: Vec<MountLegWire>, seeds: &[(String, String, bool)]) -> Vec<MountLegWire> {
    groups.sort_by_key(|group| {
        let answered: Vec<(usize, bool)> = seeds
            .iter()
            .enumerate()
            .filter(|(_, (t, e, _))| group.seeds.iter().any(|s| &s.trait_name == t && &s.event == e))
            .map(|(at, (_, _, flown))| (at, *flown))
            .collect();
        let oldest_flown = answered.iter().filter(|(_, flown)| *flown).map(|(at, _)| *at).min();
        oldest_flown.or_else(|| answered.iter().map(|(at, _)| *at).min()).unwrap_or(usize::MAX)
    });
    groups
}

/// What one server answer's fold added, and what it asks for next.
struct Folded {
    addition: EventResponse,
    owed: Vec<RoutedLeg>,
    resync: Option<crate::kernel::FramesResync>,
    surfaced: Vec<crate::effects::response::TransitionRejection>,
}

/// What posting a dispatch's legs came to: every answer folded, or a planned leg's refusal after its rollback.
enum Sent {
    Folded(EventResponse),
    Refused(EventResponse),
}

impl Sent {
    fn response(self) -> EventResponse {
        match self {
            Sent::Folded(response) | Sent::Refused(response) => response,
        }
    }
}

/// What a server answer carries for the host beyond the fold: the kernel reconciles the server's states and rows but
/// hands back only the cascade it ran, so the server's renders that still apply (`host_paints`, never the answer's raw
/// renders, EXEC-DIST-4) and the emits this client has not already delivered ride along, before the fold's own (the
/// same rule the browser host applies to the answers it posts).
fn server_own(
    answer: &EventResponse,
    already: &std::collections::HashSet<(String, String)>,
    host_paints: Vec<crate::effects::response::ClientEffectByTrait>,
) -> EventResponse {
    EventResponse {
        success: true,
        client_effects_by_trait: answer.client_effects_by_trait.as_ref().map(|_| host_paints),
        emitted_events: answer
            .emitted_events
            .iter()
            .filter(|e| {
                let source = e.source.as_ref().and_then(|s| s.r#trait.clone()).unwrap_or_default();
                !already.contains(&(source, e.event.clone()))
            })
            .cloned()
            .collect(),
        ..Default::default()
    }
}

mod jobs;
mod legs;
mod port;
mod port_driver;

pub use port_driver::{FileKept, PortDriver, PortKeeper, PortWork};
pub use port::{ClientIn, ClientOut, ClientPort, Crumb, FailedCause, FeedFolded, HistoryStep, LazyAnswer, LegAnswer, MountedSeed, NavItem, TrailEntry};

#[cfg(test)]
mod tests;
