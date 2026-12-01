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

use crate::client::bridge::{seed_into, HostTopology, PlannedDispatch, PlannedLeg, ServerBridge};
use crate::client::http::BridgeError;
use crate::effects::response::EventResponse;
use crate::embed::wire::{MountLegWire, RoutedLeg};
use crate::embed::EmbeddedKernel;
use crate::kernel::{ClientDispatch, TraitSnapshot};
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::sync::{Condvar, Mutex};
use orbital_core_base::value::Value;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

#[derive(Default)]
struct FlightOrder {
    state: Mutex<FlightState>,
    ready: Condvar,
}

#[derive(Default)]
struct FlightState {
    next: u64,
    oldest: u64,
    finished: std::collections::BTreeSet<u64>,
}

impl FlightOrder {
    fn open(self: &Arc<Self>) -> Arc<Flight> {
        let mut state = self.state.lock();
        let number = state.next;
        state.next += 1;
        Arc::new(Flight {
            order: Arc::clone(self),
            number,
            status: AtomicU8::new(0),
        })
    }

    fn finish(&self, number: u64) {
        let mut state = self.state.lock();
        state.finished.insert(number);
        while {
            let oldest = state.oldest;
            state.finished.remove(&oldest)
        } {
            state.oldest += 1;
        }
        self.ready.notify_all();
    }
}

struct Flight {
    order: Arc<FlightOrder>,
    number: u64,
    status: AtomicU8,
}

impl std::fmt::Debug for Flight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flight")
            .field("number", &self.number)
            .finish()
    }
}

impl Flight {
    fn claim(self: &Arc<Self>) -> Result<FlightLease, BridgeError> {
        self.status
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                BridgeError::InvalidRequest("a server flight was already settled".into())
            })?;
        let lease = FlightLease(Arc::clone(self));
        let mut state = self.order.state.lock();
        while state.oldest != self.number {
            self.order.ready.wait(&mut state);
        }
        Ok(lease)
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        if self.status.swap(2, Ordering::AcqRel) == 0 {
            self.order.finish(self.number);
        }
    }
}

struct FlightLease(Arc<Flight>);

impl Drop for FlightLease {
    fn drop(&mut self) {
        if self.0.status.swap(2, Ordering::AcqRel) != 2 {
            self.0.order.finish(self.0.number);
        }
    }
}

fn next_client_id() -> String {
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
    flights: Arc<FlightOrder>,
    feed: Mutex<Option<Box<dyn crate::client::http::HostFeed>>>,
    /// Per orbital, the seeds this client mounted there and the request they were mounted with: a leg the host refuses
    /// because the session ended is resent after a mount of them (EXEC-DIST-9; the web's `mountedSeeds`/`mountedBase`).
    mounted: Mutex<Vec<MountedOrbital>>,
    /// The route this client last opened and its crumb: a client that holds nothing to mount sets its session up with an
    /// empty mount of it (G-CROSS-706).
    opened: Mutex<Option<(String, Option<String>)>>,
}

/// What a client mounted on one orbital, for the mount that revives its ended session.
struct MountedOrbital {
    orbital: String,
    seeds: Vec<crate::effects::response::MountSeed>,
    payload: Value,
    route: Option<String>,
    crumb: Option<String>,
}

/// A dispatch whose local cascade ran ([`ClientKernel::begin`]) and whose server legs, if any,
/// are still to be posted ([`ClientKernel::settle`]).
#[derive(Debug, Clone)]
pub struct BegunDispatch {
    trait_name: String,
    entity_id: Option<String>,
    event: String,
    /// The local response, ready to paint.
    pub local: EventResponse,
    dispatch: ClientDispatch,
    /// What this dispatch posts to the bridge's host.
    planned: PlannedDispatch,
    flight: Option<Arc<Flight>>,
}

impl BegunDispatch {
    pub fn event(&self) -> &str {
        &self.event
    }

    pub fn trait_name(&self) -> &str {
        &self.trait_name
    }

    /// The traits awaiting this dispatch's server legs (empty when nothing will be posted).
    pub fn awaiting(&self) -> &[crate::kernel::AwaitingTrait] {
        &self.planned.awaiting
    }

    /// Whether [`ClientKernel::settle`] has anything to post.
    pub fn has_legs(&self) -> bool {
        !self.planned.legs.is_empty()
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
    /// The mount legs the kernel planned for the bridge's host, one per owning orbital (EXEC-SEED-2, EXEC-DIST-10).
    groups: Vec<MountLegWire>,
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

/// A frame's local tick and emit results, before any server leg is posted.
#[derive(Debug, Clone)]
pub struct BegunFrame {
    local: Vec<EventResponse>,
    dispatches: Vec<(String, ClientDispatch, PlannedDispatch)>,
    flight: Option<Arc<Flight>>,
}

impl BegunFrame {
    pub fn local(&self) -> &[EventResponse] {
        &self.local
    }

    pub fn awaiting(&self) -> Vec<crate::kernel::AwaitingTrait> {
        self.dispatches
            .iter()
            .flat_map(|(_, _, planned)| planned.awaiting.iter().cloned())
            .collect()
    }

    pub fn has_legs(&self) -> bool {
        self.flight.is_some()
    }
}

impl BegunMount {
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

    /// Whether [`ClientKernel::settle_mount`] has anything to post.
    pub fn has_legs(&self) -> bool {
        self.announced.as_ref().is_some_and(BegunDispatch::has_legs) || !self.groups.is_empty() || !self.hops.is_empty()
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
        let embedded = EmbeddedKernel::new(schema, next_client_id())?;
        Ok(Self {
            embedded,
            bridge,
            server_hosted,
            begin_order: Mutex::new(()),
            flights: Arc::new(FlightOrder::default()),
            feed: Mutex::new(None),
            mounted: Mutex::new(Vec::new()),
            opened: Mutex::new(None),
        })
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
        match &self.bridge {
            Some(bridge) if self.server_hosted.contains(&reference.entity_type) => {
                bridge.resolve_rows(reference).map_err(|e| e.to_string())
            }
            _ => self.embedded.resolve_rows(reference),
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


    /// Open this client's live stream on the bridge, under the client id its legs are posted with. `false` when there is no
    /// bridge or the bridge has no stream.
    pub fn open_feed(&self) -> bool {
        // One stream per client, kept across page mounts: replacing it drops the session's only stream (EXEC-DIST-9).
        if self.feed.lock().is_some() {
            return true;
        }
        let Some(feed) = self.bridge.as_ref().and_then(|bridge| bridge.open_feed(self.embedded.client_id())) else {
            return false;
        };
        *self.feed.lock() = Some(feed);
        true
    }

    /// Hold the bearer the host obtained for its viewer on the bridge, for every later leg, ticket and stream reconnect.
    pub fn set_bearer(&self, bearer: Option<String>) {
        if let Some(bridge) = &self.bridge {
            bridge.set_bearer(bearer);
        }
    }

    /// What the live stream carried since the last call, in arrival order (empty when no stream is open): dispatches the
    /// host ran on its own, and persists other clients made.
    pub fn drain_feed(&self) -> Vec<crate::client::http::FeedItem> {
        self.feed.lock().as_ref().map(|feed| feed.drain()).unwrap_or_default()
    }

    /// Deliver another client's persist to the listeners declared here (Orbital_Core §6, the web's `deliverToListeners`):
    /// the kernel's one peer fold, then the legs it owes the host are posted, as a host dispatch's fold posts its own.
    pub fn fold_peer_emit(
        &self,
        emitted: &orbital_core_base::bus_event::EmittedEvent,
    ) -> Result<EventResponse, BridgeError> {
        let Some(bridge) = &self.bridge else {
            return Err(BridgeError::InvalidRequest("a peer's emit needs the bridge it came through".into()));
        };
        let applied = self.embedded.apply_peer_emit(emitted.clone()).map_err(BridgeError::Server)?;
        let mut settled = EventResponse { success: true, ..Default::default() };
        settled.append_fold(applied.response);
        let owed = applied.server_legs.into_iter().map(PlannedLeg::follow_on).collect();
        let mut settled = self.send_legs(bridge.as_ref(), owed, OnRefusal::Fold, settled, None)?.response();
        settled.fold_rerenders(&self.embedded.kernel().rerender_stale());
        Ok(settled)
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
        let response = &pushed.response;
        if !response.success {
            return Ok(EventResponse { client_effects_by_trait: Some(Vec::new()), ..response.clone() });
        }
        let in_view = pushed.request.target_trait.as_deref().is_some_and(|t| self.declares_trait(t))
            || response.states.keys().any(|t| self.declares_trait(t))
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
        let Some(bridge) = &self.bridge else {
            return Err(BridgeError::InvalidRequest("a host dispatch needs the bridge it came through".into()));
        };
        let none = std::collections::HashSet::new();
        let mut settled = EventResponse { success: true, ..Default::default() };
        let (owed, resync) = self.fold(&answer, &none, None, &mut settled)?;
        let owed = owed.into_iter().map(PlannedLeg::follow_on).collect();
        let mut settled = self.send_legs(bridge.as_ref(), owed, OnRefusal::Fold, settled, None)?.response();
        if let Some(resync) = resync {
            settled = self.resync_frames(bridge.as_ref(), &pushed.orbital_name, Some(resync.session), resync.since, settled)?;
        }
        settled.fold_rerenders(&self.embedded.kernel().rerender_stale());
        for trait_name in answer.states.keys().filter(|t| self.declares_trait(t)) {
            let held = self.embedded.kernel().snapshot_trait(trait_name, None);
            if !held.state.is_empty() {
                settled.states.insert(trait_name.clone(), held.state);
            }
        }
        Ok(settled)
    }

    /// The page's locale `i18n/t` paints in when a dispatch names none (see `RuntimeKernel::set_viewer_locale`).
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), crate::kernel::KernelError> {
        self.embedded.kernel().set_viewer_locale(locale)
    }

    /// The locale the kernel resolves `@locale` to now (`RuntimeKernel::effective_locale`).
    pub fn effective_locale(&self) -> Option<String> {
        self.embedded.kernel().effective_locale()
    }

    pub fn resolved_theme(&self) -> orbital_core_base::theme::ResolvedTheme {
        self.embedded.kernel().resolved_theme()
    }

    /// The resolved theme's `canvasTheme` (orbital-core `canvas_theme`): what the Rust-drawn scenes
    /// paint with, as the mobile hosts read it from the kernel snapshot.
    pub fn canvas_theme(&self) -> serde_json::Value {
        let theme = self.embedded.kernel().resolved_theme();
        serde_json::to_value(crate::canvas_theme::canvas_theme(&theme.tokens)).unwrap_or_default()
    }

    /// The theme's busy delay for awaiting skeletons, or `None` when the theme leaves them off
    /// (`motion.awaitingSkeleton`, default off as on the web).
    pub fn awaiting_motion(&self) -> Option<std::time::Duration> {
        let theme = self.embedded.kernel().resolved_theme();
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
        let _ordered = self.begin_order.lock();
        let orbital = &self.owning_orbital(trait_name)?;
        let ticked = self
            .embedded
            .kernel()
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
            .map(|emit| self.planned(&emit.dispatch))
            .collect::<Result<Vec<_>, BridgeError>>()?;
        let flight = planned.iter().any(|p| !p.legs.is_empty()).then(|| self.flights.open());
        drop(_ordered);
        let _flight = flight.as_ref().map(Flight::claim).transpose()?;
        let mut settled = self.embedded.kernel().response_for(&outcomes, "", "");
        settled.fold_rerenders(&ticked.rerenders);
        settled.emitted_events.clear();
        for (emit, planned) in ticked.emits.iter().zip(&planned) {
            settled =
                self.post_legs(trait_name, entity_id, &emit.event, &emit.dispatch, planned, settled)?;
            if !settled.success {
                break;
            }
        }
        Ok(settled)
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
            .map(|(_, (_, dispatch))| self.planned(dispatch))
            .collect::<Result<Vec<_>, BridgeError>>()?;
        let flight = planned.iter().any(|p| !p.legs.is_empty()).then(|| self.flights.open());
        for error in &parts.errors {
            tracing::error!(target: orbital_core_base::logging::ns::BRIDGE, %error, "frame tick failed");
        }
        if parts.fired.is_empty() {
            return Err(BridgeError::Server(parts.errors.join("; ")));
        }
        let mut frame = parts.response;
        frame.emitted_events.clear();
        let mut local = vec![frame];
        let mut dispatches = Vec::new();
        for ((trait_name, (_, dispatch)), planned) in parts.dispatches.into_iter().zip(planned) {
            let mut base = dispatch.response.clone();
            base.emitted_events.clear();
            local.push(base);
            dispatches.push((trait_name, dispatch, planned));
        }
        Ok(Some(BegunFrame {
            local,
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
        let _flight = begun.flight.as_ref().map(Flight::claim).transpose()?;
        let mut responses = if include_local {
            vec![begun.local[0].clone()]
        } else {
            Vec::new()
        };
        for (index, (trait_name, dispatch, planned)) in begun.dispatches.iter().enumerate() {
            let base = if include_local {
                begun.local[index + 1].clone()
            } else {
                EventResponse {
                    success: true,
                    ..Default::default()
                }
            };
            let response = self.post_legs(trait_name, None, &dispatch.seed.1, dispatch, planned, base)?;
            responses.push(response);
        }
        Ok(responses)
    }

    /// The seeds that mount `page`: its own traits, then every trait they embed through `@trait.X` (EXEC-EVAL-9).
    pub fn page_mounts(&self, page: &str) -> Result<Vec<crate::effects::response::MountSeed>, BridgeError> {
        self.embedded
            .page_circuit(Some(page), None)
            .map(|circuit| circuit.mounts)
            .map_err(BridgeError::Server)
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
        self.embedded.kernel().snapshot_trait(trait_name, entity_id)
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
        self.embedded
            .kernel()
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
        let _flight = begun.flight.as_ref().map(Flight::claim).transpose()?;
        self.post_legs(
            &begun.trait_name,
            begun.entity_id.as_deref(),
            &begun.event,
            &begun.dispatch,
            &begun.planned,
            base,
        )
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
        let _ordered = self.begin_order.lock();
        self.embedded.kernel().begin_prediction();
        let begun = self.begin_untracked(trait_name, entity_id, event, payload);
        if let Ok(begun) = &begun {
            self.embedded.kernel().note_moves(&begun.dispatch.outcomes);
        }
        let layer = begun.as_ref().ok().filter(|begun| begun.has_legs()).map(|_| self.embedded.open_flight());
        let optimistic = begun.as_ref().is_ok_and(|begun| matches!(begun.dispatch.mode, DispatchMode::RuntimeOptimistic));
        self.embedded.kernel().end_prediction(layer, optimistic);
        let mut begun = begun?;
        begun.planned.layer = layer;
        if begun.has_legs() {
            begun.flight = Some(self.flights.open());
        }
        Ok(begun)
    }

    fn begin_untracked(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
    ) -> Result<BegunDispatch, BridgeError> {
        let orbital = &self.owning_orbital(trait_name)?;
        let dispatch = self
            .embedded
            .kernel()
            .dispatch_with_server_leg(
                orbital,
                trait_name,
                entity_id,
                event,
                payload,
                Some(self.embedded.client_id()),
            )
            .map_err(|e| BridgeError::Server(e.to_string()))?;
        let mut local = dispatch.response.clone();
        // The cascade inside `dispatch_with_server_leg` already delivered every emit to its
        // listeners; the caller's pending-event queue must not replay them to the emitter.
        local.emitted_events.clear();
        let planned = self.planned(&dispatch)?;
        Ok(BegunDispatch {
            trait_name: trait_name.to_string(),
            entity_id: entity_id.map(str::to_string),
            event: event.to_string(),
            local,
            dispatch,
            planned,
            flight: None,
        })
    }

    /// The topology of the bridge's host; an offline kernel posts nothing, so any answer serves it.
    fn topology(&self) -> HostTopology {
        self.bridge.as_ref().map(|bridge| bridge.topology()).unwrap_or_default()
    }

    /// What `dispatch` posts to the bridge's host: the kernel's planned legs, selected by the host's topology.
    fn planned(&self, dispatch: &ClientDispatch) -> Result<PlannedDispatch, BridgeError> {
        let orbital = self.owning_orbital(&dispatch.seed.0)?;
        let wire = self.embedded.unflown_wire(&orbital, dispatch.clone()).map_err(BridgeError::Server)?;
        Ok(self.topology().dispatch_legs(&wire))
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
        let _ordered = self.begin_order.lock();
        let announced = match route {
            Some(route) => self.begin_announce(route, crumb)?,
            None => None,
        };
        let seeds = seeds
            .iter()
            .map(|seed| {
                Ok((
                    seed.clone(),
                    self.begin_untracked(
                        &seed.r#trait,
                        None,
                        seed.event.as_str(),
                        payload.clone(),
                    )?,
                ))
            })
            .collect::<Result<Vec<_>, BridgeError>>()?;
        // The one mount planner the web posts from, so the hosts cannot differ (EXEC-SEED-2, EXEC-DIST-10).
        let dispatched: Vec<(crate::effects::response::MountSeed, ClientDispatch)> =
            seeds.iter().map(|(seed, b)| (seed.clone(), b.dispatch.clone())).collect();
        let plan = self.embedded.plan_dispatched_mount(&dispatched, route, crumb).map_err(BridgeError::Server)?;
        let flown: Vec<(String, String, bool)> = seeds
            .iter()
            .map(|(_, b)| (b.trait_name.clone(), b.event.clone(), !b.dispatch.server_legs.is_empty() || b.dispatch.stateful_leg.is_some()))
            .collect();
        let groups = in_flight_order(self.topology().mount_legs(plan.legs, plan.stateful_legs), &flown);
        let flight = (!groups.is_empty() || !plan.hops.is_empty()).then(|| self.flights.open());
        Ok(BegunMount {
            announced,
            seeds,
            groups,
            hops: plan.hops,
            flight,
            route: route.map(str::to_string),
            crumb: crumb.map(str::to_string),
            payload,
        })
    }

    fn begin_announce(&self, route: &str, crumb: Option<&str>) -> Result<Option<BegunDispatch>, BridgeError> {
        let Some(dispatch) = self
            .embedded
            .kernel()
            .announce_with_server_leg(route, crumb, Some(self.embedded.client_id()))
            .map_err(|e| BridgeError::Server(e.to_string()))?
        else {
            return Ok(None);
        };
        let mut local = dispatch.response.clone();
        local.emitted_events.clear();
        let planned = self.planned(&dispatch)?;
        let mut begun = BegunDispatch {
            trait_name: dispatch.seed.0.clone(),
            entity_id: None,
            event: dispatch.seed.1.clone(),
            local,
            dispatch,
            planned,
            flight: None,
        };
        if begun.has_legs() {
            begun.flight = Some(self.flights.open());
        }
        Ok(Some(begun))
    }

    /// The server half of a mount: the seeds with server work are posted as ONE `mount` leg per
    /// owning orbital (the server replays them in order) and each leg is folded once. A failed
    /// leg rolls back every optimistic seed it carried. JS twin: `postMountLeg`.
    pub fn settle_mount(&self, begun: &BegunMount) -> Result<EventResponse, BridgeError> {
        let mut settled = EventResponse {
            success: true,
            ..Default::default()
        };
        if let Some(announced) = begun.announced.as_ref().filter(|a| a.has_legs()) {
            settled = self.settle_with_base(announced, settled)?;
        }
        let _flight = begun.flight.as_ref().map(Flight::claim).transpose()?;
        self.record_mounted(begun)?;
        if begun.groups.is_empty() && begun.hops.is_empty() {
            return Ok(settled);
        }
        let Some(bridge) = &self.bridge else {
            tracing::warn!(
                target: orbital_core_base::logging::ns::BRIDGE,
                seeds = begun.seeds.len(),
                "offline client kernel: dropping the mount legs",
            );
            return Ok(settled);
        };
        for group in &begun.groups {
            let rollback = || {
                for seed in &group.seeds {
                    let Some((_, b)) = begun.seeds.iter().find(|(s, _)| s.r#trait == seed.trait_name) else { continue };
                    if let Some(snapshot) = b.dispatch.snapshot.clone() {
                        self.embedded.kernel().restore_trait(&seed.trait_name, None, snapshot);
                    }
                }
            };
            let leg = PlannedLeg {
                orbital: group.orbital.clone(),
                leg: group.leg.clone(),
                keeps_state: true,
                already_delivered: group.already_delivered.clone(),
            };
            settled = self.send_legs(bridge.as_ref(), vec![leg], OnRefusal::RollBackAndFold(&rollback), settled, None)?.response();
        }
        // The hops the host's replay of the mount cannot reach leave after it, each folded as a dispatch's leg (EXEC-DIST-10).
        for hop in &begun.hops {
            settled = self.send_legs(bridge.as_ref(), vec![PlannedLeg::follow_on(hop.clone())], OnRefusal::Fold, settled, None)?.response();
        }
        Ok(settled)
    }

    /// Keep what `begun` mounts on each orbital, so a mount can revive the session if the host ends it.
    fn record_mounted(&self, begun: &BegunMount) -> Result<(), BridgeError> {
        if let Some(route) = &begun.route {
            *self.opened.lock() = Some((route.clone(), begun.crumb.clone()));
        }
        let mut mounted = self.mounted.lock();
        for (seed, _) in &begun.seeds {
            let orbital = self.owning_orbital(&seed.r#trait)?;
            let at = match mounted.iter().position(|m| m.orbital == orbital) {
                Some(at) => at,
                None => {
                    mounted.push(MountedOrbital { orbital, seeds: Vec::new(), payload: Value::Null, route: None, crumb: None });
                    mounted.len() - 1
                }
            };
            let entry = &mut mounted[at];
            if !entry.seeds.iter().any(|kept| kept.r#trait == seed.r#trait) {
                entry.seeds.push(seed.clone());
            }
            entry.payload = begun.payload.clone();
            entry.route = begun.route.clone();
            entry.crumb = begun.crumb.clone();
        }
        Ok(())
    }

    /// Post `leg`; when the host refuses it because this client's session ended or was never set up there (EXEC-DIST-9,
    /// G-CROSS-706), mount again and post it once more (the web's `sendReseeding`): the seeds this client mounted on
    /// `orbital` with the frames it holds, else those of every orbital it mounted, else an empty mount of the route it
    /// last opened. A second refusal is answered as is.
    fn send_reseeding(
        &self,
        bridge: &dyn ServerBridge,
        orbital: &str,
        leg: &crate::effects::response::EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        match bridge.send_request(orbital, leg) {
            Err(BridgeError::SessionEnded(reason)) => {
                tracing::info!(target: orbital_core_base::logging::ns::BRIDGE, %orbital, %reason, "session refused: mounting again");
                if !self.revive_session(bridge, Some(orbital))? && !self.revive_session(bridge, None)? {
                    self.mount_opened_route(bridge, orbital)?;
                }
                bridge.send_request(orbital, leg)
            }
            other => other,
        }
    }

    /// Set this client's session up on `orbital` when it holds nothing to mount (G-CROSS-706): a `$MOUNT` of no traits
    /// naming the route it last opened, its answer folded.
    fn mount_opened_route(&self, bridge: &dyn ServerBridge, orbital: &str) -> Result<(), BridgeError> {
        let mut leg = self.embedded.reseed_leg(&[], None);
        leg.event = crate::effects::response::LifecycleEvent::Mount.as_str().to_string();
        if let Some((route, crumb)) = self.opened.lock().clone() {
            leg.route = Some(route);
            leg.crumb = crumb;
        }
        let answer = bridge.send_request(orbital, &leg)?;
        if answer.success {
            let none = std::collections::HashSet::new();
            self.embedded.apply_server_response_since(&answer, &none, None).map_err(BridgeError::Server)?;
        }
        Ok(())
    }

    /// Mount again what this client mounted on `orbital` (every orbital when `None`), folding each answer as a push, so the
    /// flight whose leg was refused keeps its predictions until its retry folds or fails; whether any mount was posted.
    fn revive_session(&self, bridge: &dyn ServerBridge, orbital: Option<&str>) -> Result<bool, BridgeError> {
        let held: Vec<(String, crate::effects::response::EventRequest)> = self
            .mounted
            .lock()
            .iter()
            .filter(|m| !m.seeds.is_empty() && orbital.is_none_or(|o| o == m.orbital))
            .map(|m| {
                let mut leg = self.embedded.reseed_leg(&m.seeds, None);
                if !m.payload.is_null() {
                    leg.payload = Some(m.payload.clone());
                }
                leg.route = m.route.clone();
                leg.crumb = m.crumb.clone();
                (m.orbital.clone(), leg)
            })
            .collect();
        for (orbital, leg) in &held {
            let answer = bridge.send_request(orbital, leg)?;
            let none = std::collections::HashSet::new();
            self.embedded.apply_server_response_since(&answer, &none, None).map_err(BridgeError::Server)?;
        }
        Ok(!held.is_empty())
    }

    /// Fold `answer`, which answers `layer`'s flight (none: a push), into `settled`: the host's own renders and undelivered
    /// emits, then the fold's cascade. The legs the fold owes the host and the frame resync it asks for are handed back.
    fn fold(
        &self,
        answer: &EventResponse,
        already: &std::collections::HashSet<(String, String)>,
        layer: Option<u64>,
        settled: &mut EventResponse,
    ) -> Result<(Vec<RoutedLeg>, Option<crate::kernel::FramesResync>), BridgeError> {
        let applied = self
            .embedded
            .apply_server_response_since(answer, already, layer)
            .map_err(BridgeError::Server)?;
        settled.append_fold(server_own(answer, already, applied.host_paints));
        settled.append_fold(applied.response);
        Ok((applied.server_legs, applied.resync))
    }

    /// The host numbered frames past the version this kernel holds: its frames since that version are fetched and
    /// folded (EXEC-DIST-7, the web's `resyncFrames`).
    fn resync_frames(
        &self,
        bridge: &dyn ServerBridge,
        orbital: &str,
        client_id: Option<String>,
        since: u64,
        mut settled: EventResponse,
    ) -> Result<EventResponse, BridgeError> {
        let Some(client_id) = client_id else {
            return Err(BridgeError::InvalidRequest("a frame resync needs the client id the leg was posted under".into()));
        };
        let mut request = self.embedded.frames_since_leg(since);
        request.client_id = Some(client_id);
        let answer = self.send_reseeding(bridge, orbital, &request)?;
        if answer.success {
            self.fold(&answer, &std::collections::HashSet::new(), None, &mut settled)?;
        }
        Ok(settled)
    }

    /// Post each planned leg, shaped for the host it goes to, and fold its answer against the rows it carried; the legs
    /// a fold owes the host follow in order, and a fold that finds a frame gap resyncs (the web's `sendLegs`).
    /// `on_refusal` is what a planned leg the host fails or refuses does; a leg a fold owed folds its answer as is.
    fn send_legs(
        &self,
        bridge: &dyn ServerBridge,
        legs: Vec<PlannedLeg>,
        on_refusal: OnRefusal<'_>,
        mut settled: EventResponse,
        layer: Option<u64>,
    ) -> Result<Sent, BridgeError> {
        let mut queue: std::collections::VecDeque<(PlannedLeg, bool)> = legs.into_iter().map(|leg| (leg, true)).collect();
        while let Some((planned, owned)) = queue.pop_front() {
            let on_refusal = if owned { on_refusal } else { OnRefusal::Fold };
            let sent = if planned.keeps_state { planned.leg } else { self.embedded.stateful_leg(planned.leg) };
            let answer = match self.send_reseeding(bridge, &planned.orbital, &sent) {
                Ok(answer) => answer,
                Err(e) => {
                    if let OnRefusal::RollBack(undo) | OnRefusal::RollBackAndFold(undo) = on_refusal {
                        undo();
                    }
                    return Err(e);
                }
            };
            if !answer.success {
                match on_refusal {
                    OnRefusal::RollBack(undo) => {
                        undo();
                        let mut refused = answer;
                        refused.fold_rerenders(&self.embedded.kernel().rerender_stale());
                        return Ok(Sent::Refused(refused));
                    }
                    OnRefusal::RollBackAndFold(undo) => {
                        undo();
                        settled.success = false;
                        if answer.error.is_some() {
                            settled.error = answer.error.clone();
                        }
                    }
                    OnRefusal::Fold => {}
                }
            }
            let already: std::collections::HashSet<(String, String)> = planned.already_delivered.into_iter().collect();
            let (owed, resync) = self.fold(&answer, &already, layer, &mut settled)?;
            queue.extend(owed.into_iter().map(|routed| (PlannedLeg::follow_on(routed), false)));
            if let Some(resync) = resync {
                settled = self.resync_frames(bridge, &planned.orbital, sent.client_id.clone(), resync.since, settled)?;
            }
            settled.fold_rerenders(&self.embedded.kernel().rerender_stale());
        }
        Ok(Sent::Folded(settled))
    }

    /// Post `planned`, `dispatch`'s legs, and fold the answers, per the dispatch's [`DispatchMode`]. `base` is the
    /// response presented when nothing is posted; server effect results are appended to it. A `[client]` seed's leg
    /// belongs to a downstream listener that needs the server and is awaited like `PersistedAwaited`; an optimistic
    /// dispatch the host fails or refuses rolls back as its flight's predictions drop.
    fn post_legs(
        &self,
        trait_name: &str,
        _entity_id: Option<&str>,
        event: &str,
        dispatch: &ClientDispatch,
        planned: &PlannedDispatch,
        base: EventResponse,
    ) -> Result<EventResponse, BridgeError> {
        let layer = planned.layer;
        if planned.legs.is_empty() {
            if let Some(layer) = layer {
                self.embedded.end_flight(layer);
            }
            return Ok(base);
        }
        let Some(bridge) = &self.bridge else {
            tracing::warn!(
                target: orbital_core_base::logging::ns::BRIDGE,
                trait_name = %trait_name, event = %event, mode = ?dispatch.mode,
                "offline client kernel: dropping server legs",
            );
            if let Some(layer) = layer {
                self.embedded.end_flight(layer);
            }
            return Ok(base);
        };
        // The rollback is the flight's predictions dropping: every frame its cascade wrote and every state it moved (EXEC-DIST-3).
        let roll_back = || {
            if let Some(layer) = layer {
                self.embedded.kernel().drop_prediction(layer);
            }
        };
        let on_refusal = match dispatch.mode {
            DispatchMode::RuntimeOptimistic => OnRefusal::RollBack(&roll_back),
            DispatchMode::PersistedAwaited | DispatchMode::HybridClientOnly => OnRefusal::Fold,
        };
        let sent = self.send_legs(bridge.as_ref(), planned.legs.clone(), on_refusal, base, layer);
        if let Some(layer) = layer {
            self.embedded.end_flight(layer);
        }
        Ok(sent?.response())
    }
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

/// What a planned leg the host fails or refuses does (the web's `sendLegs` flags).
#[derive(Clone, Copy)]
enum OnRefusal<'a> {
    /// Its answer folds as any other.
    Fold,
    /// It rolls back and its refusal is the answer: an optimistic dispatch.
    RollBack(&'a dyn Fn()),
    /// It rolls back, its refusal folds and the next leg goes: a mount group.
    RollBackAndFold(&'a dyn Fn()),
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

#[cfg(test)]
mod tests;
