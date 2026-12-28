//! Server bridge abstraction.
//!
//! The client talks to a server runtime through one trait, regardless of transport:
//! `SyncServerBridge` (HTTP, production) or `KernelBridge` (in-process, headless
//! verification + embedded runs). Both produce the same `crate::EventResponse`
//! built by the **canonical** `EventResponse::from_process_result` — no per-transport
//! conversion logic.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::client::http::BridgeError;
use crate::row_query::RowPage;
use orbital_core_base::row_set::RowSetRef;
use crate::effects::response::{EventRequest, EventResponse, LegResidence};
use crate::effects::response::MountSeed;
use crate::embed::wire::{DispatchWire, RoutedLeg, StatefulLegWire};
use serde::{Deserialize, Serialize};
use crate::kernel::AwaitingTrait;
use crate::kernel::viewer_dispatch::{DispatchName, DispatchStart};
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::value::Value;
use std::sync::Arc;

/// Whether a host keeps the circuit state between requests: the one declared fact of a connection that picks which of
/// the kernel's planned legs a client posts (EXEC-DIST-2, -5, -11). The host declares it in its `/register` answer
/// (`topology`, absent meaning stateless); no client chooses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HostTopology {
    /// Each leg carries the circuit state the host runs it against.
    #[default]
    CarriesCircuitState,
    /// The host holds the circuit state (`orb serve`).
    HoldsCircuitState,
}

impl HostTopology {
    /// The topology a host's `/register` answer declares: `"stateful"` holds the circuit state, `"stateless"` or no
    /// `topology` carries it; anything else is refused.
    pub fn from_register_answer(answer: &serde_json::Value) -> Result<Self, String> {
        match answer.get("topology") {
            None | Some(serde_json::Value::Null) => Ok(Self::CarriesCircuitState),
            Some(serde_json::Value::String(declared)) if declared == "stateless" => Ok(Self::CarriesCircuitState),
            Some(serde_json::Value::String(declared)) if declared == "stateful" => Ok(Self::HoldsCircuitState),
            Some(other) => Err(format!("register: `topology` is \"stateless\" or \"stateful\", not {other}")),
        }
    }
}

/// One request a client posts and what folding its answer needs (the web's `PlannedLeg`).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedLeg {
    pub orbital: String,
    pub leg: Arc<EventRequest>,
    /// Posted as planned; otherwise shaped for a host that holds the circuit state (`EmbeddedKernel::stateful_leg`).
    pub keeps_state: bool,
    pub already_delivered: Vec<(String, String)>,
}

impl PlannedLeg {
    /// A leg a fold owes the host, posted as the kernel planned it.
    pub fn follow_on(routed: RoutedLeg) -> Self {
        Self { orbital: routed.orbital, leg: Arc::new(routed.leg), keeps_state: true, already_delivered: Vec::new() }
    }
}

/// What a dispatch posts to a host of one topology, and the traits awaiting it.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedDispatch {
    pub legs: Vec<PlannedLeg>,
    pub awaiting: Vec<AwaitingTrait>,
    /// The kernel flight the dispatch's predictions are layered under until its answer folds (EXEC-DIST-7a).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<u64>,
}

/// What a dispatch wire says about its legs: the part of a [`DispatchWire`] a plan reads, so a host that holds the wire
/// as JSON asks the kernel for its plan without the kernel owning a second reading of it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchLegs {
    pub server_legs: Vec<RoutedLeg>,
    pub mode: DispatchMode,
    pub already_delivered: Vec<(String, String)>,
    pub awaiting: Vec<AwaitingTrait>,
    #[serde(default)]
    pub flight: Option<u64>,
    pub stateful_leg: Option<StatefulLegWire>,
}

impl From<&DispatchWire> for DispatchLegs {
    fn from(wire: &DispatchWire) -> Self {
        Self {
            server_legs: wire.server_legs.clone(),
            mode: wire.mode,
            already_delivered: wire.already_delivered.clone(),
            awaiting: wire.awaiting.clone(),
            flight: wire.flight,
            stateful_leg: wire.stateful_leg.clone(),
        }
    }
}

impl HostTopology {
    /// The legs `wire` posts: its server legs when it has any (a client-only seed's keep the state they carry, since no
    /// host holds it), else its stateful leg on a host that holds the circuit state, so that host advances its copy.
    pub fn dispatch_legs(self, wire: &DispatchWire) -> PlannedDispatch {
        self.plan_dispatch(DispatchLegs::from(wire))
    }

    /// [`Self::dispatch_legs`] over the legs a dispatch wire carries, however the host holds it.
    pub fn plan_dispatch(self, wire: DispatchLegs) -> PlannedDispatch {
        let DispatchLegs { server_legs, mode, already_delivered, awaiting, flight, stateful_leg } = wire;
        if !server_legs.is_empty() {
            let keeps_state = self == Self::CarriesCircuitState || matches!(mode, DispatchMode::HybridClientOnly);
            let mut legs: Vec<PlannedLeg> = server_legs
                .into_iter()
                .map(|routed| PlannedLeg { orbital: routed.orbital, leg: Arc::new(routed.leg), keeps_state, already_delivered: Vec::new() })
                .collect();
            if let Some((last, rest)) = legs.split_last_mut() {
                for leg in rest {
                    leg.already_delivered = already_delivered.clone();
                }
                last.already_delivered = already_delivered;
            }
            return PlannedDispatch { legs, awaiting, layer: flight };
        }
        match (self, stateful_leg) {
            (Self::HoldsCircuitState, Some(stateful)) => PlannedDispatch {
                legs: vec![PlannedLeg {
                    orbital: stateful.orbital,
                    leg: Arc::new(stateful.leg),
                    keeps_state: true,
                    already_delivered,
                }],
                awaiting: stateful.awaiting,
                layer: flight,
            },
            _ => PlannedDispatch::default(),
        }
    }

    /// The mount legs a host of this topology is posted, of the two the kernel plans.
    pub fn mount_legs<T>(self, legs: Vec<T>, stateful_legs: Vec<T>) -> Vec<T> {
        ByTopology { carries: legs, holds: stateful_legs }.select(self)
    }
}

/// What a client posts to a host of each topology, held until the host has declared its own: the local half of a
/// dispatch runs before the register answer, and only its posts wait for it.
#[derive(Debug, Clone, Default)]
pub struct ByTopology<T> {
    pub carries: T,
    pub holds: T,
}

impl<T> ByTopology<T> {
    pub fn select(self, topology: HostTopology) -> T {
        match topology {
            HostTopology::CarriesCircuitState => self.carries,
            HostTopology::HoldsCircuitState => self.holds,
        }
    }

    pub fn get(&self, topology: HostTopology) -> &T {
        match topology {
            HostTopology::CarriesCircuitState => &self.carries,
            HostTopology::HoldsCircuitState => &self.holds,
        }
    }

    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> ByTopology<U> {
        ByTopology { carries: f(self.carries), holds: f(self.holds) }
    }

    pub fn as_ref(&self) -> ByTopology<&T> {
        ByTopology { carries: &self.carries, holds: &self.holds }
    }
}

impl ByTopology<PlannedDispatch> {
    /// What `wire` posts to a host of each topology.
    pub fn of_dispatch(wire: &DispatchWire) -> Self {
        Self::of_legs(DispatchLegs::from(wire))
    }

    /// What `legs` posts to a host of each topology.
    pub fn of_legs(legs: DispatchLegs) -> Self {
        let server_backed = !legs.server_legs.is_empty();
        let holds = HostTopology::HoldsCircuitState.plan_dispatch(legs);
        // With no server leg a host that carries the circuit state is posted nothing.
        let carries = if server_backed {
            let mut carries = holds.clone();
            for leg in &mut carries.legs {
                leg.keeps_state = true;
            }
            carries
        } else {
            PlannedDispatch::default()
        };
        ByTopology { carries, holds }
    }
}

/// What a client mounted on one orbital, for the mount that revives its ended session.
#[derive(Debug, Clone)]
pub struct MountedOrbital {
    pub orbital: String,
    pub seeds: Vec<MountSeed>,
    pub payload: Option<Value>,
}

/// The route a client last opened and the crumb of the navigate that opened it.
#[derive(Debug, Clone)]
pub struct OpenedRoute {
    pub route: String,
    pub crumb: Option<String>,
}

/// What a client kernel mounted, kept by the kernel from its own mounts and page entries: what a mount that revives
/// an ended session sets up again (EXEC-DIST-19).
#[derive(Debug, Clone, Default)]
pub struct ReseedRecord {
    pub mounted: Vec<MountedOrbital>,
    pub opened: Option<OpenedRoute>,
}

/// What only the host knows when it refuses a leg with `SESSION_ENDED`: where the leg went and what it carried.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHeld {
    /// The orbital the refused leg was posted to.
    pub orbital: String,
    #[serde(default)]
    pub entity_id: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
}

/// One request that sets a client's session up again.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReseedLeg {
    pub orbital: String,
    pub leg: EventRequest,
    /// Its answer is folded only when it succeeded (an empty mount of the opened route); otherwise always.
    pub fold_only_on_success: bool,
}

/// What a client posts when its host refuses a leg with `SESSION_ENDED` (EXEC-DIST-19, G-CROSS-706): `legs` in order, each
/// answer folded as a push, then the refused leg `retries` times; a refusal of that retry is the client's failure.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReseedPlan {
    pub legs: Vec<ReseedLeg>,
    pub retries: u32,
}

/// The mounts that revive a session its kernel, the one at `at`, ended: what the client mounted on the refused orbital with
/// the frames it holds, else what it mounted on every orbital, else an empty `$MOUNT` of the route it last opened. The
/// store kernel is asked for the session alone: only traits the browser runs post to it, and each leg carries their state.
pub fn plan_reseed(embedded: &crate::embed::EmbeddedKernel, held: &SessionHeld, topology: HostTopology, at: LegResidence) -> ReseedPlan {
    let stateful = topology == HostTopology::HoldsCircuitState;
    let served = at == LegResidence::Server;
    let record = embedded.reseed_record();
    let revive = |mounted: &MountedOrbital| {
        let mut leg = embedded.reseed_leg_for(&mounted.seeds, held.entity_id.as_deref(), stateful);
        leg.payload = mounted.payload.clone().filter(|payload| !payload.is_null());
        leg.locale = held.locale.clone();
        ReseedLeg { orbital: mounted.orbital.clone(), leg, fold_only_on_success: false }
    };
    let mounts: Vec<&MountedOrbital> = record.mounted.iter().filter(|mounted| served && !mounted.seeds.is_empty()).collect();
    let here: Vec<&MountedOrbital> = mounts.iter().copied().filter(|mounted| mounted.orbital == held.orbital).collect();
    let mut legs: Vec<ReseedLeg> = if !here.is_empty() {
        here.into_iter().map(revive).collect()
    } else if !mounts.is_empty() {
        mounts.into_iter().map(revive).collect()
    } else {
        let mut leg = embedded.reseed_leg(&[], None);
        leg.event = crate::effects::response::LifecycleEvent::Mount.as_str().to_string();
        leg.residence = crate::embed::stated(at);
        leg.locale = held.locale.clone();
        vec![ReseedLeg { orbital: held.orbital.clone(), leg, fold_only_on_success: true }]
    };
    // The open page is announced once, as an ordinary mount announces it, and to the server alone.
    if let (Some(first), Some(opened)) = (legs.first_mut(), record.opened.as_ref().filter(|_| served)) {
        first.leg.route = Some(opened.route.clone());
        first.leg.crumb = opened.crumb.clone();
    }
    ReseedPlan { legs, retries: 1 }
}

/// The `$FRAMES` request that answers `resync`: this client's frames of the session the host numbered past, from the
/// version it holds.
pub fn resync_leg(embedded: &crate::embed::EmbeddedKernel, resync: &crate::kernel::FramesResync) -> EventRequest {
    let mut leg = embedded.frames_since_leg(resync.since);
    leg.client_id = Some(resync.session.clone());
    leg.residence = crate::embed::stated(resync.at);
    leg
}

/// The kernel's client plans for a host that holds a dispatch wire, a mount wire or its mount ledger as text (wasm, the
/// C ABI): the wires are read as JSON and the typed plan is handed back for the host to write as it writes every wire.
pub mod plans {
    use super::{plan_reseed, resync_leg, DispatchLegs, HostTopology, PlannedDispatch, ReseedPlan, SessionHeld};
    use crate::effects::response::{EventRequest, LegResidence};

    fn read<T: serde::de::DeserializeOwned>(json: &str, what: &str) -> Result<T, String> {
        orbital_core_base::json_value::from_json_str(json).map_err(|e| format!("{what}: {e}"))
    }

    /// The topology a host's `/register` answer (JSON) declares.
    pub fn declare_topology(register_answer_json: &str) -> Result<HostTopology, String> {
        HostTopology::from_register_answer(&read(register_answer_json, "register answer")?)
    }

    /// The legs a dispatch wire (`DispatchWire` JSON) posts to a host of `topology`.
    pub fn plan_dispatch(topology: HostTopology, dispatch_wire_json: &str) -> Result<PlannedDispatch, String> {
        let wire: DispatchLegs = read(dispatch_wire_json, "dispatch wire")?;
        Ok(topology.plan_dispatch(wire))
    }

    /// The mount legs a host of `topology` is posted: a `MountWire`'s `legs` or `statefulLegs`, each a JSON array.
    pub fn mount_legs(topology: HostTopology, legs_json: &str, stateful_legs_json: &str) -> Result<Vec<serde_json::Value>, String> {
        let legs: Vec<serde_json::Value> = read(legs_json, "mount legs")?;
        let stateful: Vec<serde_json::Value> = read(stateful_legs_json, "stateful mount legs")?;
        Ok(topology.mount_legs(legs, stateful))
    }

    /// What to post when the host refuses a leg with `SESSION_ENDED` (`SessionHeld` JSON).
    pub fn reseed(embedded: &crate::embed::EmbeddedKernel, held_json: &str, topology: HostTopology) -> Result<ReseedPlan, String> {
        let held: SessionHeld = read(held_json, "session held")?;
        Ok(plan_reseed(embedded, &held, topology, LegResidence::Server))
    }

    /// The `$FRAMES` request for a host that numbered `session`'s frames past version `since`.
    pub fn resync(embedded: &crate::embed::EmbeddedKernel, session: &str, since: u64) -> EventRequest {
        resync_leg(embedded, &crate::kernel::FramesResync { session: session.to_string(), since, at: LegResidence::Server })
    }
}

/// Abstract event transport. `Send + Sync` so the desktop/game clients can move an
/// `Arc<dyn ServerBridge>` into their background request thread.
pub trait ServerBridge: Send + Sync {
    /// Bind `user` as the identity this bridge's requests run as, for a replayed step's render (EXEC-STEP-7). A bridge
    /// whose server holds the identity elsewhere refuses rather than rendering as the anonymous viewer.
    fn hold_replay_identity(&self, _user: Value) -> Result<(), String> {
        Err("this bridge cannot run requests as a replay identity".to_string())
    }

    /// Tell the host the program this client runs and learn from its answer whether it holds the circuit state. A bridge
    /// whose requests run in this process carries the state on every leg.
    fn register(&self, _schema: &orbital_core_base::schema::types::OrbitalSchema) -> Result<HostTopology, BridgeError> {
        Ok(HostTopology::CarriesCircuitState)
    }

    fn send_event_with_options(
        &self,
        orbital: &str,
        event: &str,
        entity_id: Option<&str>,
        trait_name: Option<&str>,
        payload: Value,
    ) -> Result<EventResponse, BridgeError>;

    /// Post a full `EventRequest` — the [`crate::runtime::RuntimeKernel::
    /// dispatch_with_server_leg`] "server leg" (`event` + `traits`/`entityByTrait`/
    /// `clientId`, not just the narrower `(event, entity_id, trait_name, payload)`
    /// shape [`Self::send_event_with_options`] takes). Default maps down to
    /// [`Self::send_event_with_options`], which drops `traits`/`entity_by_trait`/
    /// `client_id` — a transport that can carry the full request overrides this
    /// (`SyncServerBridge`, over HTTP, does).
    fn send_request(
        &self,
        orbital: &str,
        request: &EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        self.send_event_with_options(
            orbital,
            &request.event,
            request.entity_id.as_deref(),
            request.target_trait.as_deref(),
            request.payload.clone().unwrap_or(Value::Null),
        )
    }

    /// `reference` resolved by the server that holds the rows, for the viewer this bridge is signed in as (the
    /// server's one resolver, `@read` applied there). A bridge with no such route refuses rather than answering
    /// an empty page.
    fn resolve_rows(&self, _reference: &RowSetRef) -> Result<RowPage, BridgeError> {
        Err(BridgeError::InvalidRequest(
            "this bridge cannot resolve a row set".to_string(),
        ))
    }

    /// Hold `trait_name` in the state `from` with `entity` written over its row, as a `program/step` request seeds
    /// its trait before the event runs. A bridge whose rows live elsewhere refuses.
    fn seed_trait(
        &self,
        _trait_name: &str,
        _from: &str,
        _entity: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), BridgeError> {
        Err(BridgeError::InvalidRequest(
            "this bridge cannot seed a trait".to_string(),
        ))
    }

    /// Hold `rows` of the server-held entity `entity_type` in the server's store, so a later fetch reads them. A bridge
    /// whose rows live elsewhere refuses.
    fn seed_rows(&self, _entity_type: &str, _rows: Vec<Value>) -> Result<(), BridgeError> {
        Err(BridgeError::InvalidRequest(
            "this bridge cannot seed rows".to_string(),
        ))
    }

    /// `client_id`'s live stream of the dispatches the host runs on its own (an `os/*` completion, a process stream, an
    /// `http` call a client action started). A bridge with no such stream has none.
    fn open_feed(&self, _client_id: &str, _since: Option<&str>) -> Option<Box<dyn crate::client::http::HostFeed>> {
        None
    }

    /// Hold the bearer the host obtained for its viewer for every later request (EXEC-IDENTITY-4); `None` signs out.
    /// A bridge whose requests carry no credential (an in-process kernel) ignores it.
    fn set_bearer(&self, _bearer: Option<String>) {}

    /// Call `told` whenever an answer lands off the host's thread on a kernel this bridge runs in process; it is called on
    /// the answering thread and only wakes the host's loop. A bridge whose server runs elsewhere has none.
    fn on_landed(&self, _told: Arc<dyn Fn() + Send + Sync>) {}

    /// Run the turns landed answers left on the kernel this bridge runs in process.
    fn settle_landed(&self) {}

    /// Run one scheduled tick of `trait_name` (effects + guard) against the in-memory
    /// entity and return the resulting client effects, so a game's per-frame/interval
    /// `set` effects advance the entity locally. Only the in-process [`KernelBridge`]
    /// runs ticks; an HTTP server runs its own scheduler, so [`SyncServerBridge`]
    /// returns an empty response. Default = no-op for any other bridge.
    fn tick(
        &self,
        _orbital: &str,
        _trait_name: &str,
        _tick_name: &str,
        _entity_id: Option<&str>,
    ) -> Result<EventResponse, BridgeError> {
        Ok(EventResponse::success(""))
    }
}

#[cfg(feature = "client-http")]
impl ServerBridge for crate::client::http::SyncServerBridge {
    fn register(&self, schema: &orbital_core_base::schema::types::OrbitalSchema) -> Result<HostTopology, BridgeError> {
        crate::client::http::SyncServerBridge::register(self, schema)
    }

    fn send_event_with_options(
        &self,
        orbital: &str,
        event: &str,
        entity_id: Option<&str>,
        trait_name: Option<&str>,
        payload: Value,
    ) -> Result<EventResponse, BridgeError> {
        // Disambiguate from the trait method (same name).
        crate::client::http::SyncServerBridge::send_event_with_options(
            self, orbital, event, entity_id, trait_name, payload,
        )
    }

    fn send_request(
        &self,
        orbital: &str,
        request: &EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        // Disambiguate from the trait method (same name) — posts `request` AS-IS,
        // preserving `traits`/`entity_by_trait`/`client_id` the default impl drops.
        crate::client::http::SyncServerBridge::send_request(self, orbital, request)
    }

    fn resolve_rows(&self, reference: &RowSetRef) -> Result<RowPage, BridgeError> {
        crate::client::http::SyncServerBridge::resolve_rows(self, reference)
    }

    fn open_feed(&self, client_id: &str, since: Option<&str>) -> Option<Box<dyn crate::client::http::HostFeed>> {
        Some(Box::new(crate::client::http::SyncServerBridge::open_feed(self, client_id, since)))
    }

    fn set_bearer(&self, bearer: Option<String>) {
        crate::client::http::SyncServerBridge::set_bearer(self, bearer)
    }
}

/// Seed one entity's rows into `entities` once they all fit `kernel`'s declaration of the entity (EXEC-EVAL-10).
/// Shared by `KernelBridge::seed` and `client_kernel::ClientKernel::seed` so the two in-process bridges don't carry
/// two copies of the same loop.
pub(crate) fn seed_into(
    kernel: &crate::kernel::RuntimeKernel,
    entities: &crate::entity_source::InMemoryEntityCache,
    entity_type: &str,
    rows: &[Value],
) -> Result<(), String> {
    use crate::entity_source::EntitySource;
    let rows = kernel.new_rows(entity_type, rows);
    if let Some(misfit) = kernel.created_rows_misfit(entity_type, &rows) {
        return Err(format!("seed: {misfit}"));
    }
    for row in &rows {
        match row.as_object().and_then(|o| o.get("id")).and_then(|v| v.as_str()).filter(|id| !id.is_empty()) {
            Some(id) => entities.write(entity_type, id, row)?,
            None => entities.create(entity_type, row)?,
        };
    }
    Ok(())
}

/// Hold `trait_name` in `from` with `entity` written over its row on `kernel`, as a `program/step` request seeds its
/// trait before the event runs. Shared by `KernelBridge::seed_trait` and `ClientKernel::seed_trait`.
pub(crate) fn seed_trait_into(
    kernel: &crate::kernel::RuntimeKernel,
    trait_name: &str,
    from: &str,
    entity: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<(), String> {
    seed_trait_in(&kernel.program_turn(), trait_name, from, entity)
}

fn seed_trait_in(
    turn: &crate::kernel::Turn<'_>,
    trait_name: &str,
    from: &str,
    entity: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Result<(), String> {
    let snapshot = crate::step_replay::seeded_snapshot(turn.snapshot_trait(trait_name, None), Some(from), entity)?;
    turn.restore_trait(trait_name, None, snapshot);
    turn.seeded_past_lifecycle(trait_name);
    Ok(())
}

/// In-process bridge: registers a schema in `crate::RuntimeKernel` and answers
/// events directly (no HTTP). Used by the headless verifier (Layer 2) and embedded runs.
pub struct KernelBridge {
    /// The signed-out visitor every call of this bridge runs as; declared first, so it ends before the kernel drops.
    visitor: crate::kernel::SessionEntry,
    kernel: std::sync::Arc<crate::kernel::RuntimeKernel>,
    schema: orbital_core_base::schema::types::OrbitalSchema,
    /// Typed handle to the same cache the kernel reads through `Arc<dyn EntitySource>`.
    /// Kept so callers can [`seed`](Self::seed) rows before driving INIT.
    entities: std::sync::Arc<crate::entity_source::InMemoryEntityCache>,
    /// Answers every ask a dispatch makes (`os/*`, `http`, credentials, rows) under the program's grants and
    /// egress, as `orbital-server` does; without one an ask fails as having no host.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    host: Option<std::sync::Arc<crate::native_host::NativeHost>>,
    /// The identity a replayed step runs its requests as, held until the bridge is dropped.
    replay_identity: std::sync::Mutex<Option<crate::kernel::ReplayIdentity>>,
}

impl KernelBridge {
    /// Register a resolved schema in a fresh server-environment kernel.
    pub fn new(schema: orbital_core_base::schema::types::OrbitalSchema, scheduler: crate::config::HostScheduler) -> Result<Self, crate::kernel::EntryError> {
        use {crate::entity_source::{EntitySource, InMemoryEntityCache}, crate::config::KernelConfig, crate::kernel::RuntimeKernel};
        use std::sync::Arc;

        // Keep a typed clone before erasing to `Arc<dyn EntitySource>` for the kernel —
        // writes through it are visible to the kernel immediately (shared allocation).
        let entities = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            Arc::clone(&entities) as Arc<dyn EntitySource>,
            KernelConfig { halves: crate::config::ProgramHalves::Whole, ..KernelConfig::new(scheduler) },
        );
        kernel
            .register_schema(schema.clone())
            .map_err(crate::kernel::EntryError::Register)?;
        Ok(Self {
            visitor: kernel.enter_scratch_session(),
            kernel,
            schema,
            entities,
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            host: None,
            replay_identity: std::sync::Mutex::new(None),
        })
    }


    /// Answer this bridge's asks in process through a [`NativeHost`](crate::native_host::NativeHost) built over the
    /// bridge's own rows, with the registered program's egress and `os/` grants, so a standalone binary runs a
    /// program that touches the operating system without a server.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn host_natively(
        mut self,
        secrets: std::sync::Arc<dyn crate::secret_source::SecretSource>,
        handles: std::sync::Arc<crate::os_host::OsHandles>,
    ) -> Self {
        self.kernel.set_os_anchors(handles.anchors.clone());
        self.kernel.answer_calls_by_host();
        let host = crate::native_host::NativeHost::new(
            std::sync::Arc::clone(&self.entities) as std::sync::Arc<dyn crate::entity_source::EntitySource>,
            secrets,
            self.kernel.os_grant_table(),
            handles,
        );
        self.host = Some(std::sync::Arc::new(host));
        self
    }

    fn visitor_turn(&self) -> crate::kernel::Turn<'_> {
        self.kernel.host_turn(self.visitor.scratch_id())
    }

    /// The turn that holds `trait_name`'s state: a program-wide trait's is the program's, any other the visitor's.
    fn turn_holding(&self, trait_name: &str) -> crate::kernel::Turn<'_> {
        if self.kernel.program_wide(trait_name) {
            self.kernel.program_turn()
        } else {
            self.visitor_turn()
        }
    }

    /// Run a dispatch as the visitor: posted to its process with its host asks answered by the native host when there
    /// is one, else straight through with no host.
    fn run(
        &self,
        locale: Option<&str>,
        hosted: impl FnOnce() -> crate::kernel::viewer_dispatch::DispatchStart,
        bare: impl FnOnce(&crate::kernel::Turn<'_>) -> Result<crate::resumable::DispatchOutcomes, crate::kernel::KernelError>,
    ) -> Result<crate::resumable::DispatchOutcomes, BridgeError> {
        if locale.is_none() {
            self.visitor_turn().enter_no_locale();
        }
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        if let Some(host) = &self.host {
            return self.post_hosted(host, hosted(), locale).map_err(|e| BridgeError::Server(e.to_string()));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = hosted;
        let turn = self.visitor_turn();
        let _locale = locale.map(|locale| turn.enter_locale(Some(locale))).transpose().map_err(|e| BridgeError::Server(e.to_string()))?;
        bare(&turn).map_err(|e| BridgeError::Server(e.to_string()))
    }

    /// One dispatch posted to the visitor's mailbox as its process's message; each ask its turn parks on is answered by
    /// `host`, as the embedded server's host answers its flights.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn post_hosted(
        &self,
        host: &crate::native_host::NativeHost,
        start: crate::kernel::viewer_dispatch::DispatchStart,
        locale: Option<&str>,
    ) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
        use crate::kernel::scheduler::{drive, outcome, refuse_in_turn, Driven, OnAsk};
        use crate::kernel::viewer_dispatch::{PostTo, ViewerDispatch};
        let kernel = &self.kernel;
        let token = kernel
            .host_token()
            .ok_or_else(|| crate::kernel::KernelError::Internal("the bridge's kernel has no host runner to park a dispatch's host asks under".to_string()))?;
        let dispatch = ViewerDispatch::new(None, None, start).asked_by_host(token).in_locale(locale);
        refuse_in_turn()?;
        let reply = self.visitor_turn().post_dispatch(dispatch, PostTo::Viewer);
        let driven = drive(kernel, token, &reply, &mut |asked| {
            let requests = kernel.posted_requests(asked);
            let replies = crate::resumable::answer_batch(&requests, &|request| host.answer(&crate::kernel::Answering::outside(), request));
            if kernel.answer_posted(asked, replies) { OnAsk::Answered } else { OnAsk::Handed }
        })?;
        match driven {
            Driven::Replied => outcome(reply),
            Driven::Handed(_) => Err(crate::kernel::KernelError::Internal("the host's answers reached no dispatch parked on its asks".to_string()).into()),
            Driven::Idle => {
                kernel.owner_pool().withdraw(&reply);
                Err(crate::kernel::KernelError::SelfWait("the bridge's dispatch can never be answered: nothing is runnable on its calling-thread scheduler, so its caller would wait on itself (EXEC-CONC-2)".to_string()).into())
            }
        }
    }

    /// Seed entity rows so a subsequent INIT `fetch`/`list` on `entity_type` returns them; a row that contradicts
    /// the entity's declaration refuses the seed. Call before `init_all_traits_blocking`.
    pub fn seed(&self, entity_type: &str, rows: Vec<Value>) -> Result<(), String> {
        let _call = self.kernel.host_drain();
        seed_into(&self.kernel, &self.entities, entity_type, &rows)
    }

    /// The inline trait names of `orbital`, in declaration order.
    fn orbital_traits(&self, orbital: &str) -> Vec<String> {
        self.schema
            .orbitals
            .iter()
            .find(|o| o.name == orbital)
            .map(|o| {
                o.traits
                    .iter()
                    .filter_map(orbital_core_eval::link::linked)
                    .map(|td| td.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One event as a request carrying `locale` runs it (EXEC-SEED-1): the viewer's locale reads in every step; a request
    /// that names none runs in the first declared.
    fn send_event_in(
        &self,
        orbital: &str,
        event: &str,
        entity_id: Option<&str>,
        trait_name: Option<&str>,
        payload: Value,
        locale: Option<&str>,
    ) -> Result<EventResponse, BridgeError> {
        let turn = self.visitor_turn();
        let Some(trait_name) = trait_name.map(str::to_string) else {
            return self.send_discovered_event(orbital, event, entity_id, payload, locale);
        };
        // Full cross-trait dispatch: the target trait plus every trait that listens for
        // this event (and any it emits) — so a button's CREATE reaches the modal trait
        // that listens for it. `dispatch` is the canonical fan-out in orbital-core.
        let outcomes = self.run(
            locale,
            || {
                let (named, entity_id, event, payload) = (trait_name.clone(), entity_id.map(str::to_string), event.to_string(), payload.clone());
                let name = DispatchName::Event { trait_name: named.clone(), event: event.clone() };
                DispatchStart::new(name, move |turn| turn.start_dispatch(&named, entity_id.as_deref(), &event, payload, None, None))
            },
            |turn| turn.dispatch(&trait_name, entity_id, event, payload.clone()),
        )?;
        let response = turn.response_for(&outcomes, &trait_name, event);
        tracing::debug!(
            target: orbital_core_base::logging::ns::BRIDGE,
            orbital = %orbital,
            trait_name = %trait_name,
            event = %event,
            traits_fired = outcomes.len(),
            success = response.success,
            data_types = ?response.data.as_ref().map(|d| d.keys().collect::<Vec<_>>()).unwrap_or_default(),
            client_effects = response.client_effects_by_trait.as_ref().map_or(0, |e| e.len()),
            "bridge:event",
        );
        Ok(response)
    }

    /// A request that names no trait: every trait of `orbital` whose held state handles the event
    /// runs it (the server route's discovery); none handling it is a `no-dispatchable-traits`
    /// rejection.
    fn send_discovered_event(
        &self,
        orbital: &str,
        event: &str,
        entity_id: Option<&str>,
        payload: Value,
        locale: Option<&str>,
    ) -> Result<EventResponse, BridgeError> {
        let turn = self.visitor_turn();
        let candidates = self.orbital_traits(orbital);
        let handlers = turn.discover_handlers(&candidates, entity_id, event);
        let held = turn.held_states(&candidates, entity_id);
        let outcomes = if handlers.is_empty() {
            Vec::new()
        } else {
            self.run(
                locale,
                || {
                let (handlers, entity_id, event, payload) = (handlers.clone(), entity_id.map(str::to_string), event.to_string(), payload.clone());
                let name = DispatchName::Each { event: event.clone() };
                DispatchStart::new(name, move |turn| turn.start_dispatch_each(&handlers, entity_id.as_deref(), &event, payload, None, None))
            },
                |turn| turn.dispatch_each(&handlers, entity_id, event, payload.clone()),
            )?
        };
        Ok(EventResponse::from_discovery(&outcomes, &handlers, event, held))
    }
}

impl ServerBridge for KernelBridge {
    fn on_landed(&self, told: Arc<dyn Fn() + Send + Sync>) {
        self.kernel.on_landed(told);
    }

    fn settle_landed(&self) {
        // A host call: on scheduler threads it takes the wake, so the next landing tells the host again.
        let _call = self.kernel.host_drain();
        self.kernel.settle_host_work();
    }

    fn hold_replay_identity(&self, user: Value) -> Result<(), String> {
        let _call = self.kernel.host_drain();
        let held = self.visitor_turn().hold_replay_identity(user)?;
        *self.replay_identity.lock().map_err(|_| "the replay identity lock is poisoned".to_string())? = Some(held);
        Ok(())
    }

    fn resolve_rows(&self, reference: &RowSetRef) -> Result<RowPage, BridgeError> {
        let _call = self.kernel.host_drain();
        let turn = self.visitor_turn();
        turn.resolve_rows(reference).map_err(BridgeError::Server)
    }

    /// A `mount` request runs every seed's lifecycle event in one dispatch, as
    /// `orbital-server`'s event route does; anything else is a single event.
    fn send_request(
        &self,
        orbital: &str,
        request: &EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        let _call = self.kernel.host_drain();
        let turn = self.visitor_turn();
        let Some(seeds) = request.mount.as_ref().filter(|seeds| !seeds.is_empty() || request.route.is_some()) else {
            return self.send_event_in(
                orbital,
                &request.event,
                request.entity_id.as_deref(),
                request.target_trait.as_deref(),
                request.payload.clone().unwrap_or(Value::Null),
                request.locale.as_deref(),
            );
        };
        let entity_id = request.entity_id.as_deref();
        let payload = request.payload.clone().unwrap_or(Value::Null);
        let outcomes = self.run(
            request.locale.as_deref(),
            || {
                let (route, crumb, seeds, entity_id, payload) = (request.route.clone(), request.crumb.clone(), seeds.clone(), entity_id.map(str::to_string), payload.clone());
                let name = match route.clone() {
                    Some(route) => DispatchName::Mount { route },
                    None => DispatchName::Seeds,
                };
                DispatchStart::new(name, move |turn| turn.start_dispatch_route_mount_crumbed(route.as_deref(), crumb.as_deref(), &seeds, entity_id.as_deref(), payload))
            },
            |turn| turn.dispatch_route_mount_crumbed(request.route.as_deref(), request.crumb.as_deref(), seeds, entity_id, payload.clone()),
        )?;
        let (seed_trait, seed_event) = seeds.first().map(|seed| (seed.r#trait.as_str(), seed.event.as_str())).unwrap_or(("", request.event.as_str()));
        let mut response = EventResponse::from_process_results(&outcomes, seed_trait, seed_event);
        turn.seal_outcomes(&mut response, &outcomes, entity_id, true);
        Ok(response)
    }

    fn send_event_with_options(
        &self,
        orbital: &str,
        event: &str,
        entity_id: Option<&str>,
        trait_name: Option<&str>,
        payload: Value,
    ) -> Result<EventResponse, BridgeError> {
        let _call = self.kernel.host_drain();
        self.send_event_in(orbital, event, entity_id, trait_name, payload, None)
    }

    fn seed_trait(
        &self,
        trait_name: &str,
        from: &str,
        entity: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), BridgeError> {
        let _call = self.kernel.host_drain();
        seed_trait_in(&self.turn_holding(trait_name), trait_name, from, entity).map_err(BridgeError::Server)
    }

    fn seed_rows(&self, entity_type: &str, rows: Vec<Value>) -> Result<(), BridgeError> {
        self.seed(entity_type, rows).map_err(BridgeError::Server)
    }

    fn tick(
        &self,
        _orbital: &str,
        trait_name: &str,
        tick_name: &str,
        entity_id: Option<&str>,
    ) -> Result<EventResponse, BridgeError> {
        let _call = self.kernel.host_drain();
        let turn = self.turn_holding(trait_name);
        let result = turn
            .process_tick(trait_name, entity_id, tick_name)
            .map_err(|e| BridgeError::Server(e.to_string()))?;
        let outcomes = [(trait_name.to_string(), result)];
        Ok(turn.response_for(&outcomes, "", ""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;
    use std::sync::Arc;

    fn bridge(granted: &std::path::Path, path: &std::path::Path) -> KernelBridge {
        let (granted, path) = (granted.canonicalize().unwrap(), path.canonicalize().unwrap());
        let to = |state: &str, event: &str| {
            json!({ "from": "reading", "to": state, "event": event,
                "effects": [["render-ui", "main", { "type": "typography", "content": "@payload" }]] })
        };
        let schema = from_json_value(&json!({
            "name": "Reader",
            "osGrants": { "fs": [{ "glob": format!("{}/**", granted.display()), "modes": ["read"] }] },
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Read", "linkedEntity": "Doc",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "reading" }, { "name": "read" }, { "name": "failed" }],
                        "events": [{ "key": "READ" }, { "key": "READ_OK" }, { "key": "READ_FAILED" }],
                        "transitions": [
                            { "from": "idle", "to": "reading", "event": "READ",
                              "effects": [["os/read-file", path.display().to_string(),
                                           { "emit": { "success": "READ_OK", "failure": "READ_FAILED" } }]] },
                            to("read", "READ_OK"),
                            to("failed", "READ_FAILED")
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        KernelBridge::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn hosted(b: KernelBridge) -> KernelBridge {
        b.host_natively(
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            Arc::new(crate::os_host::OsHandles::default()),
        )
    }

    fn read(b: &KernelBridge) -> (String, String) {
        let response = b.send_event_with_options("Main", "READ", None, Some("Read"), Value::Null).unwrap();
        (b.visitor_turn().held_states(&["Read".to_string()], None)["Read"].clone(), format!("{response:?}"))
    }

    /// `Writer`, mounted only on `boot`, creates an `Invite` on `SAVE` and on its tick.
    fn boot_writer(create: serde_json::Value) -> KernelBridge {
        let writes = |id: &str| json!([["persist", "create", "Invite", { "id": id, "name": "Ada" }]]);
        let mut entity = json!({ "name": "Invite", "persistence": "persistent", "collection": "invites",
            "read_policy": true, "update_policy": true, "delete_policy": true,
            "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] });
        for (key, value) in create.as_object().unwrap() {
            entity[key.as_str()] = value.clone();
        }
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": entity,
                "traits": [{
                    "name": "Writer", "linkedEntity": "Invite",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE", "effects": writes("sent") }]
                    },
                    "ticks": [{ "name": "t", "interval": 1000, "effects": writes("ticked") }]
                }],
                "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }]
            }]
        }))
        .unwrap();
        KernelBridge::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn server_only() -> serde_json::Value {
        json!({ "access_waivers": { "create_server": "the program makes invites" } })
    }

    fn holds_invite(b: &KernelBridge, id: &str) -> bool {
        use crate::entity_source::EntitySource;
        b.entities.find("Invite", id).unwrap().is_some()
    }

    #[test]
    fn q1_a_bridge_call_with_no_session_is_the_visitor_not_the_program() {
        let b = boot_writer(server_only());
        let _ = b.send_event_with_options("Main", "SAVE", None, Some("Writer"), Value::Null);
        assert!(!holds_invite(&b, "sent"));
    }

    #[test]
    fn control_q1_a_boot_tick_is_the_program() {
        let b = boot_writer(server_only());
        ServerBridge::tick(&b, "Main", "Writer", "t", None).unwrap();
        assert!(holds_invite(&b, "ticked"));
    }

    #[test]
    fn control_q1_a_bridge_call_writes_an_entity_anyone_may_create() {
        let b = boot_writer(json!({ "create_policy": true }));
        b.send_event_with_options("Main", "SAVE", None, Some("Writer"), Value::Null).unwrap();
        assert!(holds_invite(&b, "sent"));
    }

    #[test]
    fn a_bridge_wakes_its_host_on_a_landed_answer_and_runs_the_turn_when_the_host_settles_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "x").unwrap();
        let b = bridge(dir.path(), &file);
        let (woke, heard) = std::sync::mpsc::channel();
        ServerBridge::on_landed(&b, Arc::new(move || {
            let _ = woke.send(());
        }));
        let (ran, done) = std::sync::mpsc::channel();
        assert!(heard.try_recv().is_err(), "control: nothing is queued, nobody is woken");
        std::thread::scope(|answering| {
            answering.spawn(|| b.kernel.post_host_run(None, false, Box::new(move |_| {
                let _ = ran.send(());
            })));
        });
        assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)), Ok(()));
        assert!(done.try_recv().is_err(), "the hook runs no turn");
        b.settle_landed();
        assert_eq!(done.try_recv(), Ok(()));
    }

    #[test]
    fn a_granted_os_read_through_the_native_host_delivers_the_file_to_the_success_emit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hello from disk").unwrap();
        let (state, response) = read(&hosted(bridge(dir.path(), &file)));
        let data = b"hello from disk".to_vec();
        assert_eq!(state, "read", "{response}");
        assert!(response.contains(&format!("\"data\": Bytes({data:?})")), "{response}");
    }

    #[test]
    fn control_an_ungranted_path_is_denied_by_the_same_host() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let file = other.path().join("secret.txt");
        std::fs::write(&file, "do not read").unwrap();
        let (state, response) = read(&hosted(bridge(dir.path(), &file)));
        assert_eq!(state, "failed", "{response}");
        assert!(!response.contains("do not read"), "{response}");
        assert!(response.to_lowercase().contains("denied"), "{response}");
    }

    struct SendsInTurn {
        bridge: Arc<KernelBridge>,
        told: std::sync::mpsc::Sender<Result<String, String>>,
    }

    impl crate::kernel::scheduler::Runnable for SendsInTurn {
        fn turn(&self) -> crate::kernel::scheduler::TurnEnd {
            let sent = self.bridge.send_event_with_options("Main", "READ", None, Some("Read"), Value::Null);
            let _ = self.told.send(sent.map(|response| format!("{response:?}")).map_err(|e| e.to_string()));
            crate::kernel::scheduler::TurnEnd::Empty
        }
        fn label(&self) -> String {
            "sends".to_string()
        }
        fn abandoned(&self) {}
    }

    #[test]
    fn a_hosted_post_from_inside_a_turn_is_refused() {
        let (finished, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("note.txt");
            std::fs::write(&file, "hello from disk").unwrap();
            let b = Arc::new(hosted(bridge(dir.path(), &file)));
            let (told, sent) = std::sync::mpsc::channel();
            let turn = Arc::new(SendsInTurn { bridge: Arc::clone(&b), told });
            b.kernel.owner_pool().with_here_queue(|queue| {
                queue.offer(turn);
                queue.settle();
            });
            let state = b.visitor_turn().held_states(&["Read".to_string()], None)["Read"].clone();
            finished.send((sent.try_recv(), state))
        });
        let (sent, state) = done.recv_timeout(std::time::Duration::from_secs(5)).expect("the send did not end");
        let refused = sent.expect("the turn did not run").expect_err("a turn was served a hosted post");
        assert!(refused.contains("a host drive was entered from inside a turn"), "{refused}");
        assert_eq!(state, "idle", "a refused post left a dispatch posted");
    }

    #[test]
    fn control_a_bridge_with_no_host_answers_no_os_ask() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hello from disk").unwrap();
        let (state, response) = read(&bridge(dir.path(), &file));
        assert_eq!(state, "failed", "{response}");
        assert!(response.contains("no http host") || response.to_lowercase().contains("unsupported"), "{response}");
    }
}
