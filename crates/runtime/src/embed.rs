//! The one embedding of the client-role kernel every host drives: the C ABI and JNI
//! (`orbital-ffi`), the WASM package and the Rust renderers. A host marshals arguments in and the
//! [`wire`] types out; every decision (leg routing, merged responses, the tick clock's frame,
//! repaints) is made here.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

pub mod eval_wire;
mod client_gpu;
mod fold_order;
pub mod host_port;
mod tick_relay;
pub mod memory;
pub mod server;
pub mod wire;

pub use crate::kernel::contract_query::contract_query_without_program;
pub use fold_order::{FoldProgress, FoldedNext};
pub use server::{
    os_deferring_ops_json, os_stream_ops_json, tab_url_matches,
    CallOutcomeWire, CompletionRequestWire, CompletionWire, EmbeddedServer, HeldGpuAsk, HeldGpuCompletion, ServerProgress, ServerRefusal, ServerResolve,
};
#[cfg(feature = "std")]
pub use server::os_glob_matches;

use crate::config::KernelConfig;
use crate::effects::response::{EventRequest, EventResponse};
use crate::effects::response::MountSeed;
use crate::effects::FrameOp;
use orbital_core_base::bus_event::EmittedEvent;
use crate::entity_source::EntitySource;
use crate::entity_source::InMemoryEntityCache;
use crate::kernel::{already_delivered_from, ClientDispatch, EntryError, FrameWrite, RuntimeKernel, TraitSnapshot};
use crate::process_result::ProcessEventResult;
use crate::server_leg::ServerLegCollector;
use crate::tick_clock::{Calendar, TickClock};
use crate::trait_owners::TraitOwners;
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::theme::ThemeMode;
use orbital_core_base::value::Value;
use orbital_core_base::value::ValueMap;
use orbital_core_base::sync::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// Joins a page's mount key and the locale it was entered under (EXEC-SEED-9).
const LOCALE_MOUNT_MARK: char = '\u{1}';

use wire::{
    AmbiguousTrait, AppliedWire, BatchStep, Entered, Left, DispatchWire, FiredTick, FrameDispatch, FrameWire, MountFailure,
    MountLegWire, MountWire, RoutedLeg, SeedWire, SnapshotWire, StatefulLegWire,
};

/// One host frame, before it is given a wire form: each emit cascade is the `D` the caller asked for.
pub struct FrameParts<D> {
    pub fired: BTreeMap<String, Vec<FiredTick>>,
    pub response: EventResponse,
    pub dispatches: Vec<(String, D)>,
    pub browser_legs: Vec<RoutedLeg>,
    pub dropped_server_effects: usize,
    pub errors: Vec<String>,
}

/// `payload` with the client's mount as `_awaitingInit`.
fn with_awaiting_init(payload: Value, awaiting: Value) -> Value {
    match payload {
        Value::Object(mut map) => {
            map.insert("_awaitingInit".into(), awaiting);
            Value::Object(map)
        }
        Value::Null => Value::object(ValueMap::from_iter([("_awaitingInit".into(), awaiting)])),
        other => other,
    }
}

/// The steps a dispatch ran, in order: each executed outcome, the trait whose emit delivered it, and whether it delegated.
fn batch_steps(outcomes: &[(String, ProcessEventResult)]) -> Vec<BatchStep> {
    outcomes
        .iter()
        .filter(|(_, r)| r.executed)
        .map(|(t, r)| {
            let delivery = r.entry.as_ref().and_then(|entry| crate::effects::response::DeliveryRecord::from_value(&entry.view.event));
            BatchStep {
            trait_name: t.clone(),
            event: r.event.clone(),
            emitter: delivery.as_ref().and_then(|d| d.source.r#trait.clone()),
            delivered: delivery.map(|d| d.event),
            emitted: r
                .effect_results
                .iter()
                .filter_map(|e| match &e.effect {
                    Effect::Emit { event, .. } => Some(event.clone()),
                    _ => None,
                })
                .collect(),
            delegated: r
                .effect_results
                .iter()
                .any(|e| matches!(e.outcome, orbital_core_base::effect_types::EffectOutcome::Delegated(_))),
            }
        })
        .collect()
}

/// What a mount batch posts: `legs` for a host that carries the circuit state, `stateful_legs` for one that holds it, then
/// `hops` on every topology ([`MountWire`]).
pub(crate) struct MountPlan {
    pub(crate) legs: Vec<MountLegWire>,
    pub(crate) stateful_legs: Vec<MountLegWire>,
    pub(crate) hops: Vec<RoutedLeg>,
}

/// Whether a mount seed's dispatch hands the host nothing: no leg, and on a stateful host no stateful leg either.
fn posts_nothing(wire: &DispatchWire, stateful: bool) -> bool {
    matches!(wire.mode, DispatchMode::HybridClientOnly)
        || (wire.server_legs.is_empty() && !(stateful && wire.stateful_leg.is_some()))
}

/// Whether `leg`, owed by the dispatch of `seed` that ran `steps`, is a hop to another trait that a step delivered
/// through a browser-run trait ([`EmbeddedKernel::mount_hops`]).
fn is_unreachable_hop(seed: (&str, &str), steps: &[BatchStep], leg: &EventRequest, browser_run: &HashSet<String>, seeds: &HashSet<(&str, &str)>) -> bool {
    // A leg to the seed trait for its own event is its replay; one for an event delivered to it (a held ask) is not.
    let Some(target) = leg.target_trait.as_deref().filter(|t| (*t, leg.event.as_str()) != seed) else { return false };
    steps
        .iter()
        .rposition(|s| s.trait_name == target && s.emitter.as_deref() == leg.source_trait.as_deref())
        .is_some_and(|hop| delivered_through_browser(steps, hop, browser_run, seeds))
}

/// Whether the step at `at` cannot run in the host's replay of the mount: walking back from it to the steps whose effects
/// emitted the event that delivered it (an earlier step of its emitter that emitted that event), one ran as a delivery to
/// a trait in `browser_run`. A seed step (no emitter, or the lifecycle event of one of the batch's `seeds`, which the
/// host replays itself) and an emitter no earlier step of `steps` ran end the walk as reachable. When several steps
/// emitted the event, the step is unreachable only when every one of them is, so a step the replay may reach is never
/// posted twice.
fn delivered_through_browser<S: core::borrow::Borrow<BatchStep>>(steps: &[S], at: usize, browser_run: &HashSet<String>, seeds: &HashSet<(&str, &str)>) -> bool {
    fn walk<S: core::borrow::Borrow<BatchStep>>(steps: &[S], at: usize, browser_run: &HashSet<String>, seeds: &HashSet<(&str, &str)>, memo: &mut [Option<bool>]) -> bool {
        if let Some(known) = memo[at] {
            return known;
        }
        let step = steps[at].borrow();
        let unreachable = match step.emitter.as_deref() {
            None => false,
            Some(_) if step.event.as_deref().is_some_and(|event| seeds.contains(&(step.trait_name.as_str(), event))) => false,
            Some(_) if browser_run.contains(&step.trait_name) => true,
            Some(emitter) => {
                let emitters: Vec<usize> = (0..at)
                    .filter(|j| {
                        let earlier = steps[*j].borrow();
                        earlier.trait_name == emitter && step.delivered.as_ref().is_some_and(|event| earlier.emitted.contains(event))
                    })
                    .collect();
                !emitters.is_empty() && emitters.into_iter().all(|j| walk(steps, j, browser_run, seeds, memo))
            }
        };
        memo[at] = Some(unreachable);
        unreachable
    }
    walk(steps, at, browser_run, seeds, &mut vec![None; at + 1])
}

/// One `mount` leg for `seeds`: the seeds in order, and the union of the carried legs' stateless
/// addressing (`traits`, `entityByTrait`), each trait at its first occurrence. The payload is that
/// of `payload_from` (it carries the client's mount, `_awaitingInit`).
pub fn mount_leg_request(
    seeds: Vec<MountSeed>,
    carried: &[&crate::effects::response::EventRequest],
    payload_from: Option<&crate::effects::response::EventRequest>,
    entity_id: Option<String>,
    client_id: &str,
) -> crate::effects::response::EventRequest {
    let mut traits: Vec<crate::effects::response::TraitFrom> = Vec::new();
    let mut entity_by_trait: ValueMap = ValueMap::default();
    for leg in carried {
        for t in leg.traits.iter().flatten() {
            if !traits.iter().any(|seen| seen.r#trait == t.r#trait) {
                traits.push(t.clone());
            }
        }
        for (name, row) in leg.entity_by_trait.iter().flatten() {
            entity_by_trait
                .entry(name.clone())
                .or_insert_with(|| row.clone());
        }
    }
    crate::effects::response::EventRequest {
        event: seeds
            .first()
            .map(|seed| seed.event.as_str().to_string())
            .unwrap_or_default(),
        payload: payload_from.and_then(|leg| leg.payload.clone()),
        entity_id,
        client_id: Some(client_id.to_string()),
        mount: Some(seeds),
        frames_protocol: crate::kernel::FRAMES_PROTOCOL_LOG,
        residence: carried.first().and_then(|leg| leg.residence),
        traits: (!traits.is_empty()).then_some(traits),
        entity_by_trait: (!entity_by_trait.is_empty()).then_some(entity_by_trait),
        ..Default::default()
    }
}

/// A `Client`-environment kernel with its entity cache, trait index, client id and tick clock.
pub struct EmbeddedKernel {
    kernel: Arc<RuntimeKernel>,
    entities: Arc<InMemoryEntityCache>,
    trait_owners: Mutex<Arc<TraitOwners>>,
    client_id: String,
    ticks: Mutex<TickClock>,
    /// The mounted traits whose ticks run; `None` until a host declares a mount (the whole schema).
    mounted: Mutex<Option<BTreeSet<String>>>,
    /// A frame carries its ticks' `effectResults` only for a host that asked ([`Self::set_frame_effect_results`]).
    frame_effect_results: std::sync::atomic::AtomicBool,
    /// The flights of the dispatches that owe the host a leg, and the answers waiting for their turn (EXEC-CONC-8).
    fold_order: fold_order::FoldOrder,
    /// The traits whose lifecycle seed the host has been answered, by owning orbital: what the page entered and has not left.
    entered: Mutex<std::collections::BTreeMap<String, String>>,
    /// The identity of the page the host last entered: another key is a new mount.
    mount_key: Mutex<Option<String>>,
    /// The page the host just left and the traits it had entered: a re-enter under the same key before any other page is
    /// that mount continuing (a strict-mode remount), not a new one.
    departed: Mutex<Option<(String, std::collections::BTreeMap<String, String>)>>,
    /// What this client mounted on each orbital and the route it last opened: what revives a session its host ended.
    reseed: Mutex<crate::client::bridge::ReseedRecord>,
    /// The `gpu/` asks held for a host that installed a GPU answerer ([`Self::hold_gpu`]).
    gpu: std::sync::Arc<client_gpu::ClientGpu>,
}

/// Parse the host's light/dark toggle.
pub fn parse_theme_mode(mode: &str) -> Result<ThemeMode, String> {
    match mode {
        "light" => Ok(ThemeMode::Light),
        "dark" => Ok(ThemeMode::Dark),
        other => Err(format!("unknown theme mode: {other}")),
    }
}

impl EmbeddedKernel {
    /// Register an already-resolved schema (what `orb compile` embeds) in a fresh client kernel
    /// whose delegate is the one `ServerLegCollector`.
    pub fn new(schema: OrbitalSchema, client_id: impl Into<String>) -> Result<Self, EntryError> {
        Self::with_lazy_source(schema, client_id, None)
    }

    /// [`Self::new`] with `lazy` installed before the program registers, so its lazy orbitals stay stubs that load on
    /// first use (EXEC-LOAD-2).
    pub fn with_lazy_source(schema: OrbitalSchema, client_id: impl Into<String>, lazy: Option<Arc<dyn crate::LazySource>>) -> Result<Self, EntryError> {
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        orbital_core_eval::language_loader::preflight().map_err(EntryError::Language)?;
        let ticks = TickClock::browser_from_schema(&schema);
        let entities = Arc::new(InMemoryEntityCache::new());
        let collector = Arc::new(ServerLegCollector::new());
        let config = KernelConfig {
            environment: RuntimeEnvironment::Client,
            delegate: Some(collector as Arc<dyn crate::effects::executor::EffectDelegate>),
            step_budget: crate::config::SERVED_STEP_BUDGET,
            ..KernelConfig::default()
        };
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Client,
            Arc::clone(&entities) as Arc<dyn EntitySource>,
            config,
        );
        kernel.attach_self();
        if let Some(lazy) = lazy {
            kernel.set_lazy_source(lazy);
        }
        kernel
            .register_schema(schema)
            .map_err(EntryError::Register)?;
        let trait_owners = TraitOwners::from_kernel(&kernel);
        let gpu = std::sync::Arc::new(client_gpu::ClientGpu::default());
        kernel.set_direct_os(Some(gpu.clone() as std::sync::Arc<dyn crate::resumable::DirectOs>));
        Self {
            kernel,
            entities,
            trait_owners: Mutex::new(Arc::new(trait_owners)),
            client_id: client_id.into(),
            ticks: Mutex::new(ticks),
            mounted: Mutex::new(None),
            frame_effect_results: std::sync::atomic::AtomicBool::new(false),
            fold_order: fold_order::FoldOrder::default(),
            entered: Mutex::new(std::collections::BTreeMap::new()),
            mount_key: Mutex::new(None),
            departed: Mutex::new(None),
            reseed: Mutex::new(crate::client::bridge::ReseedRecord::default()),
            gpu,
        }
        .mounted_at_load()
    }

    /// The traits the program's `dispatchKernel` lists, mounted before any page: each runs its lifecycle event.
    fn mounted_at_load(self) -> Result<Self, EntryError> {
        let seeds: Vec<MountSeed> = self
            .kernel
            .dispatch_kernel_mounts()
            .into_iter()
            .map(|name| MountSeed { r#trait: name, event: crate::effects::response::LifecycleEvent::Init })
            .collect();
        if !seeds.is_empty() {
            self.dispatch_mount(&seeds, None, Value::Null).map_err(EntryError::Mount)?;
        }
        Ok(self)
    }

    /// [`RuntimeKernel::seed_cached_identity`]: the identity the browser kept, taken only while no server frame set one.
    pub fn seed_cached_identity(&self, identity: &crate::effects::frame_delta::FrameIdentity) -> bool {
        let turn = self.kernel().program_turn();
        turn.seed_cached_identity(identity)
    }

    /// [`RuntimeKernel::seed_cached_locale`]: the locale the browser kept, taken only while this client holds none.
    pub fn seed_cached_locale(&self, code: &str) -> bool {
        let turn = self.kernel().program_turn();
        turn.seed_cached_locale(code)
    }

    /// [`RuntimeKernel::session_identity_frame`]: the identity this client holds, for the browser to keep.
    pub fn session_identity_frame(&self) -> Option<crate::effects::frame_delta::FrameIdentity> {
        let turn = self.kernel().program_turn();
        turn.session_identity_frame()
    }

    pub fn kernel(&self) -> &RuntimeKernel {
        &self.kernel
    }

    pub fn kernel_arc(&self) -> Arc<RuntimeKernel> { Arc::clone(&self.kernel) }

    pub fn entities(&self) -> &Arc<InMemoryEntityCache> {
        &self.entities
    }

    pub fn trait_owners(&self) -> Arc<TraitOwners> {
        Arc::clone(&self.trait_owners.lock())
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// The orbital declaring `trait_name`; an error for an unknown or ambiguous trait.
    pub fn owning_orbital(&self, trait_name: &str) -> Result<String, String> {
        self.trait_owners.lock().owning_orbital(trait_name).map(str::to_string)
    }

    /// Load a lazy page's program into this kernel (EXEC-LOAD-2: the viewer's kernel loads a lazy page when its route
    /// first needs it), so the frames its session sends for that page's traits are this kernel's own. A program whose
    /// orbitals are all registered already is loaded.
    pub fn register_lazy(&self, schema: OrbitalSchema) -> Result<(), EntryError> {
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        if schema.orbitals.iter().all(|o| self.kernel.get_orbital(&o.name).is_some()) {
            return Ok(());
        }
        let ticks = TickClock::browser_from_schema(&schema);
        self.kernel.register_schema(schema).map_err(EntryError::Register)?;
        *self.trait_owners.lock() = Arc::new(TraitOwners::from_kernel(&self.kernel));
        self.ticks.lock().extend(ticks);
        Ok(())
    }

    /// Load the pending lazy orbital `orbital` from `schema`, the file its host read (EXEC-LOAD-2), as [`Self::register_lazy`]
    /// loads a program: its traits then dispatch and its ticks run.
    pub fn load_lazy_orbital(&self, orbital: &str, schema: OrbitalSchema) -> Result<(), String> {
        let ticks = TickClock::browser_from_schema(&schema);
        self.kernel.load_orbital_from(orbital, crate::LazyProgram { schema }).map_err(|e| e.to_string())?;
        *self.trait_owners.lock() = Arc::new(TraitOwners::from_kernel(&self.kernel));
        self.ticks.lock().extend(ticks);
        Ok(())
    }

    fn dispatch_wire(&self, orbital: &str, dispatch: ClientDispatch) -> Result<DispatchWire, String> {
        let mut wire = self.unflown_wire(orbital, dispatch)?;
        wire.flight = (!wire.server_legs.is_empty() || wire.stateful_leg.is_some()).then(|| self.fold_order.open());
        Ok(wire)
    }

    pub(crate) fn unflown_wire(
        &self,
        orbital: &str,
        mut dispatch: ClientDispatch,
    ) -> Result<DispatchWire, String> {
        let mut already_delivered: Vec<(String, String)> =
            already_delivered_from(&dispatch).into_iter().collect();
        already_delivered.sort();
        let hops = self.kernel.hops_of(&dispatch.outcomes, self.kernel.hop_effects());
        dispatch.response.transitions = (!hops.is_empty()).then_some(hops);
        let stateful_leg = dispatch
            .stateful_leg
            .map(|mut stateful| {
                stateful.leg.frames_protocol = crate::kernel::FRAMES_PROTOCOL_LOG;
                let target = stateful.leg.target_trait.as_deref().unwrap_or_default();
                self.owning_orbital(target)
                    .map(|orbital| StatefulLegWire {
                        orbital,
                        leg: stateful.leg,
                        awaiting: stateful.awaiting,
                    })
            })
            .transpose()?;
        let server_legs = dispatch
            .server_legs
            .into_iter()
            .map(|mut leg| {
                leg.frames_protocol = crate::kernel::FRAMES_PROTOCOL_LOG;
                let target = leg.target_trait.as_deref().unwrap_or_default();
                self.owning_orbital(target).map(|orbital| RoutedLeg { orbital, leg })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let steps = batch_steps(&dispatch.outcomes);
        Ok(DispatchWire {
            orbital: orbital.to_string(),
            flight: None,
            seed: SeedWire {
                trait_name: dispatch.seed.0,
                event: dispatch.seed.1,
            },
            response: dispatch.response,
            server_legs,
            mode: dispatch.mode,
            snapshot: dispatch.snapshot,
            already_delivered,
            awaiting: dispatch.awaiting,
            stateful_leg,
            steps,
        })
    }

    /// Dispatch one event through the cross-trait cascade.
    pub fn dispatch(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
    ) -> Result<DispatchWire, String> {
        let orbital = &self.owning_orbital(trait_name)?;
        self.predicted(
            || {
                let dispatch = self
                    .kernel
                    .program_turn()
                    .dispatch_with_server_leg(
                        orbital,
                        trait_name,
                        entity_id,
                        event,
                        payload,
                        Some(&self.client_id),
                    )
                    .map_err(|e| e.to_string())?;
                self.kernel.program_turn().note_moves(&dispatch.outcomes);
                self.dispatch_wire(orbital, dispatch)
            },
            |wire| (wire.flight, matches!(wire.mode, DispatchMode::RuntimeOptimistic)),
        )
    }

    /// Run a client dispatch whose frame writes are its predictions (EXEC-DIST-7a): they join the layer of the flight
    /// it opened, or are acknowledged at once when it opened none. `flight` names that flight and whether the dispatch
    /// is optimistic, the one kind a flight ending unanswered rolls back (EXEC-DIST-3).
    fn predicted<T>(&self, run: impl FnOnce() -> Result<T, String>, flight: impl FnOnce(&T) -> (Option<u64>, bool)) -> Result<T, String> {
        let turn = self.kernel.program_turn();
        self.kernel.begin_prediction();
        let ran = run();
        let (flight, rolls_back) = ran.as_ref().ok().map_or((None, false), flight);
        turn.end_prediction(flight, rolls_back);
        ran
    }

    /// The host installed a GPU answerer: from now on every `gpu/` ask is held here in ask order and answered
    /// `ServiceDeferred`; the host takes each ([`Self::take_gpu_ask`]), answers it, and dispatches its completion
    /// ([`Self::gpu_completion`], [`Self::dispatch_held`]).
    pub fn hold_gpu(&self) {
        self.gpu.hold();
    }

    /// The oldest held `gpu/` ask, taken once.
    pub fn take_gpu_ask(&self) -> Option<server::HeldGpuAsk> {
        self.gpu.take_ask()
    }

    /// The route event a held ask's `outcome` fires, its payload held under the returned ticket; `None` when the ask
    /// has no route for this outcome.
    pub fn gpu_completion(
        &self,
        ask: &server::HeldGpuAsk,
        outcome: Result<Value, orbital_core_base::os::OsError>,
    ) -> Option<server::HeldGpuCompletion> {
        self.gpu.completion(&self.kernel, ask, outcome)
    }

    /// [`Self::dispatch`] with the payload held under `ticket`, taken once.
    pub fn dispatch_held(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        ticket: u64,
    ) -> Result<DispatchWire, String> {
        let payload = self.take_held_payload(ticket)?;
        self.dispatch(trait_name, entity_id, event, payload)
    }

    /// The completion payload held as `ticket`, taken once.
    pub fn take_held_payload(&self, ticket: u64) -> Result<Value, String> {
        self.gpu.take_payload(ticket).ok_or_else(|| format!("no completion payload is held as {ticket}"))
    }

    /// Drop a held completion payload no dispatch will take; whether one was held.
    pub fn drop_held_payload(&self, ticket: u64) -> bool {
        self.gpu.take_payload(ticket).is_some()
    }

    /// The kernel's mounts for a host start on `side` (EXEC-ENDPOINT-3).
    pub fn boot_mounts(&self, side: orbital_core_base::protocols::ProtocolSide) -> Vec<MountSeed> {
        let turn = self.kernel.program_turn();
        turn.boot_mounts(side)
    }

    /// The kernel's mounts for a client opening `route_path` (EXEC-ENDPOINT-3).
    pub fn page_circuit(&self, page: Option<&str>, route: Option<&str>) -> Result<crate::kernel::page_circuit::PageCircuit, String> {
        let turn = self.kernel.program_turn();
        turn.page_circuit(page, route)
    }

    /// The answer to one [`crate::kernel::contract_query::ContractQuery`] about the registered program, as JSON.
    pub fn contract_query(&self, query: crate::kernel::contract_query::ContractQuery) -> Result<serde_json::Value, String> {
        self.kernel.contract_query(query)
    }

    pub fn route_mounts(&self, route_path: &str) -> Vec<MountSeed> {
        let turn = self.kernel.program_turn();
        turn.route_mounts(route_path)
    }

    /// Dispatch a mount batch: every seed's lifecycle event runs locally, in order, and the legs to
    /// post are one `mount` leg per owning orbital (JS twin: `postMountLeg`). `legs` is for a host
    /// that carries the circuit state; `stateful_legs` for one that holds it, which is also posted the
    /// seeds that delegated nothing. A seed that fails stops the batch and is named in `failed`.
    pub fn dispatch_mount(
        &self,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<MountWire, String> {
        self.dispatch_route_mount(None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_mount`] for a mount that opens `route`: the host's first posted leg names it, so the host
    /// delivers that route's `$MOUNT` once before the seeds it runs (EXEC-SEED-7).
    pub fn dispatch_route_mount(
        &self,
        route: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<MountWire, String> {
        self.dispatch_route_mount_crumbed(route, None, seeds, entity_id, payload)
    }

    /// [`Self::dispatch_route_mount`] for a route a `(navigate path payload { crumb })` opened: the posted leg carries
    /// `crumb` beside `route`, so the server's `$MOUNT` delivers it (EXEC-SEED-7).
    pub fn dispatch_route_mount_crumbed(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<MountWire, String> {
        let turn = self.kernel.program_turn();
        let announced = match route {
            Some(route) => {
                turn.record_route_page(route)?;
                self.announce(route, crumb)?
            }
            None => None,
        };
        let mut dispatched: Vec<(&MountSeed, DispatchWire)> = Vec::new();
        let mut failed = None;
        for seed in seeds {
            match self.dispatch(
                &seed.r#trait,
                entity_id,
                seed.event.as_str(),
                payload.clone(),
            ) {
                Ok(wire) => dispatched.push((seed, wire)),
                Err(message) => {
                    failed = Some(MountFailure {
                        trait_name: seed.r#trait.clone(),
                        event: seed.event.as_str().to_string(),
                        message,
                    });
                    break;
                }
            }
        }
        let MountPlan { legs, stateful_legs, hops } = if failed.is_some() {
            MountPlan { legs: Vec::new(), stateful_legs: Vec::new(), hops: Vec::new() }
        } else {
            let ran: Vec<MountSeed> = dispatched.iter().map(|(seed, _)| (*seed).clone()).collect();
            self.record_mounted(&ran, &payload, route, crumb)?;
            self.plan_mount(&dispatched, route, crumb, entity_id)?
        };
        Ok(MountWire {
            announced,
            seeds: dispatched.into_iter().map(|(_, wire)| wire).collect(),
            legs,
            stateful_legs,
            hops,
            failed,
        })
    }

    /// The legs and hops a mount batch's dispatched seeds owe the host, for every host (EXEC-SEED-2, EXEC-SEED-7, EXEC-DIST-10).
    fn plan_mount(
        &self,
        dispatched: &[(&MountSeed, DispatchWire)],
        route: Option<&str>,
        crumb: Option<&str>,
        entity_id: Option<&str>,
    ) -> Result<MountPlan, String> {
        let mut legs = self.mount_legs(dispatched, entity_id, false);
        let mut stateful_legs = self.mount_legs(dispatched, entity_id, true);
        for posted in [legs.first_mut(), stateful_legs.first_mut()].into_iter().flatten() {
            posted.leg.route = route.map(str::to_string);
            posted.leg.crumb = route.and(crumb).map(str::to_string);
        }
        if let Some(route) = route {
            if legs.is_empty() || stateful_legs.is_empty() {
                if let Some(listener) = self.kernel.route_server_mount_listener(route).map_err(|e| e.to_string())? {
                    let orbital = self.owning_orbital(&listener)?.to_string();
                    for posted in [(&mut legs), (&mut stateful_legs)] {
                        if posted.is_empty() {
                            posted.push(self.route_only_leg(&orbital, route, crumb, entity_id));
                        }
                    }
                }
            }
        }
        let hops = self.mount_hops(dispatched.iter().map(|(_, wire)| wire)).into_iter().cloned().collect();
        Ok(MountPlan { legs, stateful_legs, hops })
    }

    /// [`Self::plan_mount`] for a host that ran the seeds itself (the native client kernel): the same plan the web posts.
    pub(crate) fn plan_dispatched_mount(
        &self,
        seeds: &[(MountSeed, ClientDispatch)],
        route: Option<&str>,
        crumb: Option<&str>,
    ) -> Result<MountPlan, String> {
        let wires = seeds
            .iter()
            .map(|(seed, dispatch)| {
                let orbital = self.owning_orbital(&seed.r#trait)?.to_string();
                self.unflown_wire(&orbital, dispatch.clone()).map(|wire| (seed, wire))
            })
            .collect::<Result<Vec<_>, String>>()?;
        self.plan_mount(&wires, route, crumb, None)
    }

    /// The browser's own `$MOUNT` for `route` (EXEC-SEED-7): every `[client]` route trait that listens folds against its
    /// pre-announce frame, and the legs its cascade owes are posted before the mount's.
    fn announce(&self, route: &str, crumb: Option<&str>) -> Result<Option<DispatchWire>, String> {
        self.predicted(
            || {
                let Some(dispatch) = self
                    .kernel
                    .program_turn()
                    .announce_with_server_leg(route, crumb, Some(&self.client_id))
                    .map_err(|e| e.to_string())?
                else {
                    return Ok(None);
                };
                self.kernel.program_turn().note_moves(&dispatch.outcomes);
                let orbital = &self.owning_orbital(&dispatch.seed.0)?;
                self.dispatch_wire(orbital, dispatch).map(Some)
            },
            |wire: &Option<DispatchWire>| (wire.as_ref().and_then(|wire| wire.flight), false),
        )
    }

    /// The server hops a mount's seeds owe that the host's replay of the mount cannot reach, in seed order: walking back
    /// from the hop through the steps that delivered it, one ran as a delivery to a `[client]` trait a browser runs, which
    /// the host leaves to the browser (EXEC-ENDPOINT-3a). A hop the walk reaches from a seed step without one is the
    /// host's cascade from that seed's replay; a leg for the seed itself is its replay (EXEC-SEED-2).
    pub fn mount_hops<'w>(&self, wires: impl IntoIterator<Item = &'w DispatchWire>) -> Vec<&'w RoutedLeg> {
        let browser_run = self.kernel.browser_run_traits();
        let wires: Vec<&DispatchWire> = wires.into_iter().collect();
        let seeds: HashSet<(&str, &str)> = wires.iter().map(|w| (w.seed.trait_name.as_str(), w.seed.event.as_str())).collect();
        let mut hops = Vec::new();
        for wire in wires {
            for routed in &wire.server_legs {
                if is_unreachable_hop((&wire.seed.trait_name, &wire.seed.event), &wire.steps, &routed.leg, &browser_run, &seeds) {
                    hops.push(routed);
                }
            }
        }
        hops
    }

    /// The leg a route posts when its page mounts no trait the server runs but a server trait listens for its `$MOUNT`
    /// (EXEC-SEED-7): a mount of no traits that names the route, which the server announces and never opens a session for.
    fn route_only_leg(&self, orbital: &str, route: &str, crumb: Option<&str>, entity_id: Option<&str>) -> MountLegWire {
        let mut leg = mount_leg_request(Vec::new(), &[], None, entity_id.map(str::to_string), &self.client_id);
        leg.route = Some(route.to_string());
        leg.crumb = crumb.map(str::to_string);
        MountLegWire {
            orbital: orbital.to_string(),
            seeds: Vec::new(),
            leg,
            already_delivered: Vec::new(),
            awaiting: Vec::new(),
        }
    }

    fn mount_legs(
        &self,
        dispatched: &[(&MountSeed, DispatchWire)],
        entity_id: Option<&str>,
        stateful: bool,
    ) -> Vec<MountLegWire> {
        // A client-only seed whose held emit a later seed delivered to a server trait (EXEC-SEED-2) is replayed with
        // the mount: the host runs no other copy of it, so the delivery is no part of its cascade (EXEC-DIST-10).
        // A hop the replay cannot reach is posted after the mount (`mount_hops`): replaying its emitter would not reach it.
        let hops = self.mount_hops(dispatched.iter().map(|(_, wire)| wire));
        let held_emitters: std::collections::BTreeSet<&str> = dispatched
            .iter()
            .flat_map(|(_, wire)| wire.server_legs.iter())
            .filter(|routed| !hops.iter().any(|hop| std::ptr::eq(*hop, *routed)))
            .filter_map(|routed| {
                routed
                    .leg
                    .source_trait
                    .as_deref()
                    .filter(|source| Some(*source) != routed.leg.target_trait.as_deref())
            })
            .collect();
        // Across seeds too: a client-only seed's held emit can reach a server trait that runs client-side and posts
        // nothing, while the work that needs the host is a later seed's held step deeper in that cascade. The host
        // only runs that cascade from the client-only seed, so it is replayed with the mount (EXEC-DIST-10).
        let mut held_emitters = held_emitters;
        // A seed that posts nothing (a client-only one, or a server-aware one whose own step needed no server) is the
        // leg when its held emit reaches server work (EXEC-DIST-2: the first server trait of the cascade that reaches
        // a trait that needs the server, the seed included).
        let quiet_seeds: BTreeSet<&str> = dispatched
            .iter()
            .filter(|(_, wire)| posts_nothing(wire, stateful))
            .map(|(_, wire)| wire.seed.trait_name.as_str())
            .collect();
        let client_only_seeds: BTreeSet<&str> = dispatched
            .iter()
            .filter(|(_, wire)| matches!(wire.mode, DispatchMode::HybridClientOnly))
            .map(|(_, wire)| wire.seed.trait_name.as_str())
            .collect();
        let steps: Vec<&BatchStep> = dispatched.iter().flat_map(|(_, wire)| wire.steps.iter()).collect();
        let chain: Vec<(&str, Option<&str>)> = steps
            .iter()
            .map(|s| (s.trait_name.as_str(), s.emitter.as_deref()))
            .collect();
        let browser_run = self.kernel.browser_run_traits();
        let seeds: HashSet<(&str, &str)> = dispatched.iter().map(|(_, w)| (w.seed.trait_name.as_str(), w.seed.event.as_str())).collect();
        for (i, step) in steps.iter().enumerate() {
            let Some(emitter) = step.emitter.as_deref() else { continue };
            if emitter != step.trait_name
                && !client_only_seeds.contains(step.trait_name.as_str())
                && quiet_seeds.contains(emitter)
                && crate::kernel::chain_needs_server(&chain, i, |j| steps[j].delegated)
                && !delivered_through_browser(&steps, i, &browser_run, &seeds)
            {
                held_emitters.insert(emitter);
            }
        }
        let mut groups: Vec<(&str, Vec<&(&MountSeed, DispatchWire)>)> = Vec::new();
        for item in dispatched {
            let wire = &item.1;
            let posts = !wire.server_legs.is_empty()
                || (stateful && wire.stateful_leg.is_some())
                || (posts_nothing(wire, stateful) && held_emitters.contains(wire.seed.trait_name.as_str()));
            if !posts {
                continue;
            }
            match groups
                .iter_mut()
                .find(|(orbital, _)| *orbital == wire.orbital)
            {
                Some((_, group)) => group.push(item),
                None => groups.push((wire.orbital.as_str(), vec![item])),
            }
        }
        groups
            .into_iter()
            .map(|(orbital, group)| {
                // A client-only seed's leg carries its state on every topology: no host holds it.
                let carried: Vec<&crate::effects::response::EventRequest> = group
                    .iter()
                    .filter(|(_, wire)| {
                        !stateful || matches!(wire.mode, DispatchMode::HybridClientOnly)
                    })
                    .flat_map(|(_, wire)| wire.server_legs.iter().map(|routed| &routed.leg))
                    .collect();
                let payload_from = carried.first().copied().or_else(|| {
                    group
                        .iter()
                        .find_map(|(_, wire)| wire.stateful_leg.as_ref().map(|s| &s.leg))
                });
                let mut already_delivered: Vec<(String, String)> = group
                    .iter()
                    .flat_map(|(_, wire)| wire.already_delivered.iter().cloned())
                    .collect();
                already_delivered.sort();
                already_delivered.dedup();
                let awaiting = group
                    .iter()
                    .flat_map(
                        |(_, wire)| match (&wire.stateful_leg, wire.server_legs.is_empty()) {
                            (Some(plain), true) => plain.awaiting.clone(),
                            _ => wire.awaiting.clone(),
                        },
                    )
                    .collect();
                MountLegWire {
                    orbital: orbital.to_string(),
                    seeds: group
                        .iter()
                        .map(|(_, wire)| SeedWire {
                            trait_name: wire.seed.trait_name.clone(),
                            event: wire.seed.event.clone(),
                        })
                        .collect(),
                    leg: {
                        let mut leg = mount_leg_request(
                            group.iter().map(|(seed, _)| (*seed).clone()).collect(),
                            &carried,
                            payload_from,
                            entity_id.map(str::to_string),
                            &self.client_id,
                        );
                        // A stateful host replays each seed from the shared frame it ran from (EXEC-DIST-2).
                        if stateful {
                            let shared = group
                                .iter()
                                .flat_map(|(_, wire)| {
                                    wire.stateful_leg
                                        .iter()
                                        .map(|stateful| &stateful.leg)
                                        .chain(wire.server_legs.iter().map(|routed| &routed.leg))
                                })
                                .flat_map(|leg| leg.entity_by_trait.iter().flatten())
                                .filter(|(name, _)| self.kernel.reads_shared_frame(name));
                            for (name, row) in shared {
                                leg.entity_by_trait
                                    .get_or_insert_with(ValueMap::default)
                                    .entry(name.clone())
                                    .or_insert_with(|| row.clone());
                            }
                        }
                        // A seed the browser ran and posted nothing for is still run by the host when another seed's cascade
                        // reaches it (EXEC-DIST-10): the leg carries the row its lifecycle step wrote, or the host's report
                        // of that trait folds its defaults over the browser's write.
                        for (_, wire) in dispatched.iter().filter(|(_, wire)| {
                            wire.orbital == orbital
                                && !matches!(wire.mode, DispatchMode::HybridClientOnly)
                                && !group.iter().any(|(_, posted)| posted.seed.trait_name == wire.seed.trait_name)
                        }) {
                            let trait_name = wire.seed.trait_name.as_str();
                            let frame = self.kernel.trait_frame_key(trait_name);
                            let wrote = wire.response.frames.iter().flat_map(|delta| delta.ops.iter()).any(|op| match op {
                                FrameOp::Put { frame: written, fields } => *written == frame && !fields.is_empty(),
                                FrameOp::Set { frames } => frames.iter().any(|(written, fields)| *written == frame && !fields.is_empty()),
                                _ => false,
                            });
                            if !wrote {
                                continue;
                            }
                            let row = self.kernel.program_turn().snapshot_trait(trait_name, entity_id).entity;
                            if row.as_object().is_some_and(|fields| !fields.is_empty()) {
                                leg.entity_by_trait
                                    .get_or_insert_with(ValueMap::default)
                                    .insert(trait_name.into(), row);
                            }
                        }
                        // Every seed has run by now: what the host must still hold is what is left.
                        leg.payload = Some(with_awaiting_init(
                            leg.payload.take().unwrap_or(Value::Null),
                            self.kernel.program_turn().awaiting_init_value(),
                        ));
                        leg
                    },
                    already_delivered,
                    awaiting,
                }
            })
            .collect()
    }

    /// Fold a server response, skipping every `(trait, event)` in `already_delivered`, for a host that posts and folds
    /// synchronously: it has no overlapping dispatch, so the answer ends every flight its dispatches opened. A host
    /// that posts concurrently folds through [`Self::fold_in_order`] and ends flights itself.
    pub fn apply_server_response(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
    ) -> Result<AppliedWire, String> {
        let mut applied = self.fold_answer(response, already_delivered, crate::kernel::FoldFlight::Every);
        self.fold_order.end_all();
        if let Ok(applied) = &mut applied {
            applied.resync = applied.resync.take().or_else(|| self.kernel.frames_gap());
        }
        applied
    }

    /// The `framesSince` this client owes now (EXEC-DIST-7): a delta is held behind a gap and no flight is open whose
    /// answer could close it. A host that ends flights itself asks after each [`Self::end_flight`].
    pub fn frames_resync(&self) -> Option<crate::kernel::FramesResync> {
        (self.fold_order.open_count() == 0).then(|| self.kernel.frames_gap()).flatten()
    }

    /// The `$FRAMES` request a resync posts: this client's frames of its session from version `since`, in the frame
    /// protocol this kernel folds.
    pub fn frames_since_leg(&self, since: u64) -> EventRequest {
        EventRequest {
            event: "$FRAMES".to_string(),
            client_id: Some(self.client_id.clone()),
            frames_since: Some(since),
            frames_protocol: crate::kernel::FRAMES_PROTOCOL_LOG,
            ..Default::default()
        }
    }

    /// [`Self::deliver_emit_to_listeners`] for a host that folds as it goes (the native client), as
    /// [`Self::apply_server_response`] is for an answer: another client's persist reaches its declared listeners here.
    pub fn apply_peer_emit(&self, emitted: EmittedEvent) -> Result<AppliedWire, String> {
        let applied = self.fold_ready(fold_order::Work::Emit(emitted, fold_order::EmitOrigin::Peer));
        self.fold_order.end_all();
        applied
    }

    /// [`Self::apply_peer_emit`] for a live message of this client's own running call ([`Self::deliver_origin_emit`]).
    pub fn apply_origin_emit(&self, emitted: EmittedEvent) -> Result<AppliedWire, String> {
        let applied = self.fold_ready(fold_order::Work::Emit(emitted, fold_order::EmitOrigin::Own));
        self.fold_order.end_all();
        applied
    }

    /// The mount a reconnecting client posts to rebuild its session (EXEC-DIST-9): `seeds` with the state and the frame this
    /// client acknowledged for each seeded trait (never an open flight's predictions, EXEC-DIST-7a), as the host trusts them. A trait the client holds nothing for is left out of
    /// the carried copies, so the host runs its lifecycle event from defaults.
    pub fn reseed_leg(&self, seeds: &[MountSeed], entity_id: Option<&str>) -> EventRequest {
        let turn = self.kernel.program_turn();
        let mut traits: Vec<crate::effects::response::TraitFrom> = Vec::new();
        let mut rows = ValueMap::default();
        for seed in seeds {
            let held = turn.confirmed_trait(&seed.r#trait, entity_id);
            if !held.state.is_empty() {
                traits.push(crate::effects::response::TraitFrom { r#trait: seed.r#trait.clone(), from: held.state, event: None });
            }
            if !held.entity.is_null() {
                rows.insert(seed.r#trait.clone().into(), held.entity);
            }
        }
        EventRequest {
            event: seeds.first().map(|seed| seed.event.as_str().to_string()).unwrap_or_default(),
            entity_id: entity_id.map(str::to_string),
            client_id: Some(self.client_id.clone()),
            mount: Some(seeds.to_vec()),
            traits: (!traits.is_empty()).then_some(traits),
            entity_by_trait: (!rows.is_empty()).then_some(rows),
            frames_protocol: crate::kernel::FRAMES_PROTOCOL_LOG,
            ..Default::default()
        }
    }

    /// `leg` as a host that holds the circuit state takes it: no carried states, and only the rows of the `[shared]`
    /// frames its traits read, since a client-side write into a shared frame is the one piece of state that host lacks.
    pub fn stateful_leg(&self, mut leg: EventRequest) -> EventRequest {
        leg.traits = None;
        leg.entity_by_trait = leg
            .entity_by_trait
            .take()
            .map(|rows| {
                rows.into_iter()
                    .filter(|(trait_name, _)| self.kernel.reads_shared_frame(trait_name))
                    .collect::<ValueMap>()
            })
            .filter(|rows| !rows.is_empty());
        leg
    }

    /// Fold a server response that answers `flight` (none: a push), skipping every `(trait, event)` in
    /// `already_delivered`: its delta folds by version into what the client acknowledged, and that flight's predictions
    /// close (EXEC-DIST-7a).
    pub fn apply_server_response_since(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
        flight: Option<u64>,
    ) -> Result<AppliedWire, String> {
        self.fold_answer(response, already_delivered, flight.map_or(crate::kernel::FoldFlight::None, crate::kernel::FoldFlight::One))
    }

    fn fold_answer(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
        flight: crate::kernel::FoldFlight,
    ) -> Result<AppliedWire, String> {
        let turn = self.kernel.program_turn();
        let stale = turn.stale_host_paints(response);
        let host_paints = response
            .client_effects_by_trait
            .iter()
            .flatten()
            .enumerate()
            .filter(|(index, _)| !stale.contains(index))
            .map(|(_, paint)| paint.clone())
            .collect();
        let (outcomes, frames) = turn
            .apply_server_response_with(response, already_delivered, flight)
            .map_err(|e| e.to_string())?;
        turn.note_moves(&outcomes);
        let mut merged = EventResponse::from_process_results(&outcomes, "", "")
            .with_server_effect_results(response);
        // The fold's own cascade ran after the states the answer moved, so its states win.
        let ran: HashSet<String> = merged.states.keys().cloned().collect();
        for (trait_name, state) in frames.states.iter().filter(|(trait_name, _)| !ran.contains(trait_name)) {
            merged.states.insert(trait_name.clone(), state.clone());
        }
        let painted = turn.diff_frames(frames.writes);
        turn.seal_outcomes(&mut merged, &outcomes, None, false);
        if let Some(mut painted) = painted {
            if let Some(cascade) = merged.frames.take() {
                painted.ops.extend(cascade.ops);
                painted.to = cascade.to;
            }
            merged.frames = Some(painted);
        }
        // A gap is asked for only while no other flight's answer could still close it (EXEC-DIST-7).
        let resync = (self.fold_order.open_count() <= 1)
            .then(|| frames.resync.clone().and_then(|resync| self.kernel.claim_resync(resync)).or_else(|| self.kernel.frames_gap()))
            .flatten();
        self.applied_wire(outcomes, merged, host_paints, resync, false, &frames.host_left)
    }

    /// The wire a fold answers with: its outcomes merged into `merged` (already sealed), the legs its arms owe the host.
    fn applied_wire(
        &self,
        outcomes: Vec<(String, ProcessEventResult)>,
        mut merged: EventResponse,
        host_paints: Vec<crate::effects::response::ClientEffectByTrait>,
        resync: Option<crate::kernel::FramesResync>,
        pushed: bool,
        host_left: &[String],
    ) -> Result<AppliedWire, String> {
        let turn = self.kernel.program_turn();
        merged.fold_rerenders(&turn.rerender_stale());
        let hops = self.kernel.hops_of(&outcomes, self.kernel.hop_effects());
        merged.transitions = (!hops.is_empty()).then_some(hops);
        let server_legs = turn
            .fold_follow_on_legs(&outcomes, Some(&self.client_id), pushed, host_left)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|mut leg| {
                leg.frames_protocol = crate::kernel::FRAMES_PROTOCOL_LOG;
                let target = leg.target_trait.as_deref().unwrap_or_default();
                self.owning_orbital(target).map(|orbital| RoutedLeg { orbital, leg })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let applied = outcomes
            .into_iter()
            .map(|(trait_name, result)| (trait_name, result.new_state))
            .collect();
        let surfaced = merged.rejections.iter().flatten().filter(|rejection| rejection.code.is_failure()).cloned().collect();
        Ok(AppliedWire {
            applied,
            response: merged,
            host_paints,
            server_legs,
            resync,
            surfaced,
        })
    }

    /// [`Self::fold_in_order`] for an emit that entered from outside the kernel (another client's push): it is delivered
    /// to its declared listeners only, guards and payload mapping included, whatever `host_fans_out` and the emit's
    /// `dispatched` stamp say. Folded now or queued behind older flights, exactly as an answer is.
    pub fn deliver_emit_to_listeners(&self, flight: u64, emitted: EmittedEvent) -> Result<FoldProgress, String> {
        self.deliver_emit(flight, emitted, fold_order::EmitOrigin::Peer)
    }

    /// [`Self::deliver_emit_to_listeners`] for a live message of this client's own running call, whose emitter ran its own
    /// arm as that call's progress dispatch: a listener route back to the emitter under the emitted name is that arm again
    /// and does not run twice; every other listener hears the emit.
    pub fn deliver_origin_emit(&self, flight: u64, emitted: EmittedEvent) -> Result<FoldProgress, String> {
        self.deliver_emit(flight, emitted, fold_order::EmitOrigin::Own)
    }

    fn deliver_emit(&self, flight: u64, emitted: EmittedEvent, origin: fold_order::EmitOrigin) -> Result<FoldProgress, String> {
        match self.fold_order.admit(flight, fold_order::Work::Emit(emitted, origin))? {
            Ok(ready) => self.fold_ready(ready.work).map(|applied| FoldProgress::Applied(Box::new(applied))),
            Err(ticket) => Ok(FoldProgress::Queued { ticket }),
        }
    }

    fn fold_ready(&self, work: fold_order::Work) -> Result<AppliedWire, String> {
        let turn = self.kernel.program_turn();
        match work {
            fold_order::Work::Answer { response, already_delivered, flight } => {
                self.fold_answer(&response, &already_delivered, crate::kernel::FoldFlight::One(flight))
            }
            fold_order::Work::Emit(emitted, origin) => {
                let pushed = matches!(origin, fold_order::EmitOrigin::Peer);
                let outcomes = match origin {
                    fold_order::EmitOrigin::Peer => turn.deliver_emit_to_listeners(&emitted),
                    fold_order::EmitOrigin::Own => turn.deliver_origin_emit_to_listeners(&emitted),
                }
                .map_err(|e| e.to_string())?;
                turn.note_moves(&outcomes);
                let mut merged = EventResponse::from_process_results(&outcomes, "", "");
                turn.seal_outcomes(&mut merged, &outcomes, None, false);
                self.applied_wire(outcomes, merged, Vec::new(), None, pushed, &[])
            }
        }
    }

    /// Open a flight for work the kernel did not wire (a dispatch the host ran on its own, a frame's browser leg).
    pub fn open_flight(&self) -> u64 {
        self.fold_order.open()
    }

    /// [`Self::apply_server_response_since`] in flight order (EXEC-CONC-8): folded now when `flight` is the oldest
    /// flight still open, else queued behind the older ones and folded by [`Self::next_fold`] once they end.
    pub fn fold_in_order(
        &self,
        flight: u64,
        response: EventResponse,
        already_delivered: HashSet<(String, String)>,
    ) -> Result<FoldProgress, String> {
        match self.fold_order.admit(flight, fold_order::Work::Answer { response, already_delivered, flight })? {
            Ok(ready) => self.fold_ready(ready.work).map(|applied| FoldProgress::Applied(Box::new(applied))),
            Err(ticket) => Ok(FoldProgress::Queued { ticket }),
        }
    }

    /// The oldest queued answer that can fold now, folded, with the ticket [`Self::fold_in_order`] queued it under.
    /// The host calls it after each flight ends until it is `None`.
    pub fn next_fold(&self) -> Option<FoldedNext> {
        let (ticket, ready) = self.fold_order.take_next()?;
        let outcome = self.fold_ready(ready.work);
        Some(FoldedNext { ticket, outcome })
    }

    /// `flight` is done (its answers are folded, or the host gave up on them): the next flight's answers may fold. An
    /// optimistic dispatch's flight that ends with its predictions still open (its leg failed or was refused) drops them:
    /// the rollback (EXEC-DIST-3); any other flight's are acknowledged as an answer would (a leg its host never needed).
    pub fn end_flight(&self, flight: u64) -> bool {
        let turn = self.kernel.program_turn();
        turn.drop_prediction(flight);
        self.fold_order.end(flight)
    }

    /// What a painter at version `since` of this kernel's frames is missing: nothing when current, else the snapshot.
    pub fn frames_since(&self, since: u64) -> Result<crate::effects::FrameDelta, String> {
        let turn = self.kernel.program_turn();
        turn.frames_since(since).ok_or_else(|| "this kernel keeps no frame record".to_string())
    }

    /// Roll a trait instance back to `snapshot`; the response carries the repaint it owes.
    pub fn restore(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        snapshot: TraitSnapshot,
    ) -> EventResponse {
        let turn = self.kernel.program_turn();
        let restored_entity = snapshot.entity.as_object().cloned();
        turn.restore_trait(trait_name, entity_id, snapshot);
        let mut repaint = EventResponse::from_process_results(&[], "", "");
        let write = match restored_entity {
            Some(fields) => FrameWrite::Replaced(fields),
            None => FrameWrite::Removed,
        };
        turn.seal_frames(&mut repaint, vec![(self.kernel.trait_frame_key(trait_name), write)]);
        repaint.fold_rerenders(&turn.rerender_stale());
        repaint
    }

    /// Run one named tick.
    pub fn tick(
        &self,
        trait_name: &str,
        tick_name: &str,
        entity_id: Option<&str>,
    ) -> Result<EventResponse, String> {
        let turn = self.kernel.program_turn();
        let outcome = turn
            .process_tick(trait_name, entity_id, tick_name)
            .map_err(|e| e.to_string())?;
        let outcomes = [(trait_name.to_string(), outcome)];
        turn.note_moves(&outcomes);
        let mut response = turn.response_for(&outcomes, "", "");
        response.fold_rerenders(&turn.rerender_stale());
        Ok(response)
    }

    /// One host frame of the tick clock at monotonic `now_ms`: every due tick runs at most once.
    /// `None` when nothing fired and nothing failed.
    pub fn frame(&self, now_ms: u64) -> Result<Option<FrameWire>, String> {
        Ok(self
            .frame_with(now_ms, |orbital, dispatch| self.dispatch_wire(orbital, dispatch), |wire| &mut wire.response)?
            .map(|parts| FrameWire {
                fired: parts.fired,
                response: parts.response,
                dispatches: parts
                    .dispatches
                    .into_iter()
                    .map(|(trait_name, dispatch)| FrameDispatch { trait_name, dispatch })
                    .collect(),
                browser_legs: parts.browser_legs,
                dropped_server_effects: parts.dropped_server_effects,
                errors: parts.errors,
            }))
    }

    /// The one fact a host's frame clock needs: how many milliseconds after monotonic `now_ms` the next [`Self::frame`]
    /// can fire anything, this kernel's declared ticks and its armed deadlines alike; `None` while nothing is ever due
    /// (no tick declared, or the clock paused).
    pub fn next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        let mounted = self.mounted.lock();
        let clock = self.ticks.lock();
        let deadlines = if clock.is_paused() { None } else { self.kernel.next_deadline_in_ms() };
        clock.next_due_among(now_ms, mounted.as_ref()).into_iter().chain(deadlines).min()
    }

    /// [`Self::frame`] for the client role: the emit cascades stay [`ClientDispatch`]es, which the client kernel posts
    /// and folds itself (no wire flight is opened).
    pub fn frame_client(&self, now_ms: u64) -> Result<Option<FrameParts<(String, ClientDispatch)>>, String> {
        self.frame_with(now_ms, |orbital, dispatch| Ok((orbital.to_string(), dispatch)), |(_, dispatch)| &mut dispatch.response)
    }

    fn frame_with<D>(
        &self,
        now_ms: u64,
        mut wrap: impl FnMut(&str, ClientDispatch) -> Result<D, String>,
        response_of: impl Fn(&mut D) -> &mut EventResponse,
    ) -> Result<Option<FrameParts<D>>, String> {
        let turn = self.kernel.program_turn();
        let due = {
            let mounted = self.mounted.lock();
            let mut clock = self.ticks.lock();
            let mut due = clock.due_among(now_ms, || Calendar::at(self.kernel.clock_now() as i64), mounted.as_ref());
            if !clock.is_paused() {
                due.extend(
                    self.kernel
                        .due_deadline_ticks()
                        .into_iter()
                        .filter(|(trait_name, tick)| mounted.as_ref().is_none_or(|m| m.contains(trait_name)) && !self.kernel.tick_is_background(trait_name, tick)),
                );
            }
            due
        };
        if due.is_empty() {
            return Ok(None);
        }
        let due_count = due.len();
        let mut outcomes: Vec<(String, ProcessEventResult)> = Vec::new();
        let mut rerenders = Vec::new();
        let mut last_repaint: HashMap<(String, String), usize> = HashMap::new();
        let mut dispatch_tick_at: Vec<usize> = Vec::new();
        let mut fired: BTreeMap<String, Vec<FiredTick>> = BTreeMap::new();
        let mut dispatches = Vec::new();
        let mut browser_legs = Vec::new();
        let mut errors = Vec::new();
        let mut dropped_server_effects = 0;
        // Each tick keeps the server host's order: its own effects, sealed against the view record, then its emit
        // cascades (whose deltas continue from the record), then the next tick. The frame's response carries the
        // concatenation of those deltas in order, so no absolute field value from before a cascade is written after it (K5).
        let mut frames: Option<crate::effects::FrameDelta> = None;
        let mut sealed = 0;
        let absorb = |frames: &mut Option<crate::effects::FrameDelta>, delta: crate::effects::FrameDelta| match frames {
            None => *frames = Some(delta),
            Some(held) => {
                held.to = delta.to;
                held.ops.extend(delta.ops);
            }
        };
        for (trait_name, tick) in due {
            let orbital = &self.owning_orbital(&trait_name)?;
            match turn.dispatch_tick_own(&trait_name, None, &tick, Some(&self.client_id)) {
                Ok(dispatched) => {
                    dropped_server_effects += dispatched.discarded_server_effects;
                    if !dispatched.outcome.executed {
                        continue;
                    }
                    if let Some(leg) = dispatched.browser_leg {
                        browser_legs.push(RoutedLeg {
                            orbital: orbital.to_string(),
                            leg,
                        });
                    }
                    let at = outcomes.len();
                    outcomes.push((trait_name.clone(), dispatched.outcome));
                    // Own writes are sealed only when a cascade is about to read them, in tick order; ticks with no
                    // cascade between them seal together.
                    if outcomes[at].1.effect_results.iter().any(|r| matches!(r.effect, Effect::Emit { .. })) {
                        let mut own = EventResponse::default();
                        turn.seal_outcomes(&mut own, &outcomes[sealed..], None, false);
                        sealed = outcomes.len();
                        if let Some(delta) = own.frames {
                            absorb(&mut frames, delta);
                        }
                    }
                    let emitted = turn.dispatch_tick_emits(orbital, &trait_name, None, &tick, Some(&self.client_id), &outcomes[at].1);
                    match emitted {
                        Ok(emits) => {
                            for emit in emits {
                                if let Some(delta) = emit.dispatch.response.frames.clone() {
                                    absorb(&mut frames, delta);
                                }
                                turn.note_moves(&emit.dispatch.outcomes);
                                match wrap(orbital, emit.dispatch) {
                                    Ok(dispatch) => {
                                        dispatch_tick_at.push(at);
                                        dispatches.push((trait_name.clone(), dispatch));
                                    }
                                    Err(e) => errors.push(format!("tick {trait_name}.{tick}: {e}")),
                                }
                            }
                        }
                        Err(e) => errors.push(format!("tick {trait_name}.{tick}: {e}")),
                    }
                    let entry = FiredTick { trait_name, tick };
                    match fired.get_mut(orbital) {
                        Some(ticks) => ticks.push(entry),
                        None => {
                            let mut ticks = Vec::with_capacity(due_count);
                            ticks.push(entry);
                            fired.insert(orbital.to_string(), ticks);
                        }
                    }
                }
                Err(e) => errors.push(format!("tick {trait_name}.{tick}: {e}")),
            }
        }
        turn.note_moves(&outcomes);
        let mut response = EventResponse::from_process_results(&outcomes, "", "");
        if sealed < outcomes.len() {
            let mut rest = EventResponse::default();
            turn.seal_outcomes(&mut rest, &outcomes[sealed..], None, false);
            if let Some(delta) = rest.frames {
                absorb(&mut frames, delta);
            }
        }
        response.frames = frames;
        if fired.is_empty() && errors.is_empty() {
            return Ok(None);
        }
        // One repaint pass for the whole frame: it sees the newest content of every slot, so it
        // supersedes the dispatch renders of every tick fired before it.
        if !fired.is_empty() {
            let tail = turn.rerender_stale();
            for rerender in &tail {
                for effect in &rerender.effects {
                    if let Effect::RenderUi { slot, .. } = effect {
                        last_repaint
                            .insert((rerender.trait_name.clone(), slot.clone()), fired.len() - 1);
                    }
                }
            }
            rerenders.extend(tail);
        }
        // The host folds `response` before the dispatches, so a dispatch render of a slot that the
        // same or a later tick repainted would land last with older content: the repaint is the
        // slot's newest paint, and the dispatch's stale copy is dropped from the envelope.
        for (dispatch, tick_at) in dispatches.iter_mut().zip(&dispatch_tick_at) {
            let superseded: HashSet<(String, String)> = last_repaint
                .iter()
                .filter(|(_, repainted_at)| *repainted_at >= tick_at)
                .map(|(key, _)| key.clone())
                .collect();
            response_of(&mut dispatch.1).drop_renders_of(&superseded);
        }
        response.fold_rerenders(&rerenders);
        // A frame names only the traits a tick moved; the host holds every other state (P-015).
        response
            .states
            .retain(|name, _| outcomes.iter().any(|(t, r)| t == name && r.previous_state != r.new_state));
        if !self.frame_effect_results.load(std::sync::atomic::Ordering::Relaxed) {
            response.effect_results = None;
        }
        Ok(Some(FrameParts {
            fired,
            response,
            dispatches,
            browser_legs,
            dropped_server_effects,
            errors,
        }))
    }

    /// Stop the tick clock (host backgrounded); declared ticks and their phase are kept.
    pub fn frame_pause(&self) {
        self.ticks.lock().pause();
    }

    /// Restart the tick clock; the paused span is never counted.
    pub fn frame_resume(&self) {
        self.ticks.lock().resume();
    }

    /// The kernel's dispatch mode for a registered trait (the client reads it, never derives it).
    pub fn dispatch_mode(&self, trait_name: &str) -> Result<DispatchMode, String> {
        self.kernel
            .trait_dispatch_mode(trait_name)
            .ok_or_else(|| format!("dispatch mode: '{trait_name}' is not a registered trait"))
    }

    /// The mode of a dispatch the host ran that this browser folds: the trait's own mode when this program holds it, else
    /// server-awaited, since a trait the browser does not hold (a boot-only trait whose completion stepped this tab's page
    /// trait) is the host's (EXEC-DIST-1, G-ORBITAL-CORE-240).
    pub fn host_dispatch_mode(&self, trait_name: &str) -> DispatchMode {
        self.kernel.trait_dispatch_mode(trait_name).unwrap_or(DispatchMode::PersistedAwaited)
    }

    /// The config the kernel binds as `@config` for a registered trait (render markers resolve against it).
    pub fn trait_config(&self, trait_name: &str) -> Result<Value, String> {
        let turn = self.kernel.program_turn();
        turn
            .trait_config(trait_name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("trait config: '{trait_name}' is not a registered trait"))
    }

    /// How many `(trait, tick)` pairs the schema declares.
    pub fn tick_count(&self) -> usize {
        self.ticks.lock().len()
    }

    /// The current state of a trait instance, `""` when unset.
    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        let turn = self.kernel.program_turn();
        turn
            .get_state(trait_name, entity_id)
            .map(|s| s.current_state)
            .unwrap_or_default()
    }

    /// Every unambiguous trait's state plus the resolved theme, canvas theme and motion.
    pub fn snapshot(&self) -> SnapshotWire {
        let mut states = serde_json::Map::new();
        let mut ambiguous_traits = Vec::new();
        let owners = self.trait_owners();
        for (trait_name, orbitals) in owners.iter() {
            if orbitals.len() > 1 {
                ambiguous_traits.push(AmbiguousTrait {
                    trait_name: trait_name.clone(),
                    orbitals: orbitals.iter().cloned().collect(),
                });
                continue;
            }
            states.insert(
                trait_name.clone(),
                serde_json::Value::String(self.get_state(trait_name, None)),
            );
        }
        let theme = self.kernel.program_turn().resolved_theme();
        let canvas_theme = crate::canvas_theme::canvas_theme(&theme.tokens);
        let motion = crate::motion::resolve_motion(&theme.tokens);
        SnapshotWire {
            states,
            ambiguous_traits,
            theme,
            canvas_theme,
            motion,
        }
    }

    pub fn set_theme_mode(&self, mode: ThemeMode) {
        self.kernel.set_theme_mode(mode);
    }

    /// The page's locale `i18n/t` paints in when a dispatch names none; the program carries its own messages.
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), crate::kernel::KernelError> {
        self.kernel.set_viewer_locale(locale)
    }

    /// Declare that the host runs the listeners of every emit it marks `dispatched` (see
    /// [`RuntimeKernel::set_host_fans_out`]).
    pub fn set_host_fans_out(&self, fans_out: bool) {
        self.kernel.set_host_fans_out(fans_out);
    }

    /// Record every step's `@entity` after its effects and carry it on its `TransitionHop` (`observed`), for a
    /// verifier judging `@ensures` ([`RuntimeKernel::set_record_entity_after`], EXEC-STEP-10).
    pub fn set_record_entity_after(&self, record: bool) {
        self.kernel.set_record_entity_after(record);
    }

    /// Carry each executed hop's effects on the answers' `transitions`, for a verifier or debugger (P-049).
    pub fn set_hop_effects(&self, carry: bool) {
        self.kernel.set_hop_effects(carry);
    }

    /// Carry each tick's `effectResults` on the frame response, for a host that verifies them (P-015).
    pub fn set_frame_effect_results(&self, carry: bool) {
        self.frame_effect_results.store(carry, std::sync::atomic::Ordering::Relaxed);
    }

    /// A row-set reference resolved against this client's rows for its session's identity: the one kernel resolver
    /// ([`RuntimeKernel::resolve_rows`]) every renderer reaches. A store the client does not hold answers
    /// nothing here; the host resolves those through the server leg.
    pub fn resolve_rows(
        &self,
        reference: &orbital_core_base::row_set::RowSetRef,
    ) -> Result<crate::row_query::RowPage, String> {
        let turn = self.kernel.program_turn();
        turn.resolve_rows(reference)
    }

    /// Seed `entity_type` rows into the entity cache; each row's own `id` is honored, and a blank stamp or default is
    /// set as a create sets it (EXEC-DATA-1).
    pub fn seed(&self, entity_type: &str, rows: Vec<Value>) -> Result<(), String> {
        let rows = self.kernel.new_rows(entity_type, &rows);
        if let Some(misfit) = self.kernel.created_rows_misfit(entity_type, &rows) {
            return Err(format!("seed: {misfit}"));
        }
        for row in rows {
            self.entities
                .create(entity_type, &row)
                .map_err(|e| format!("seed create: {e}"))?;
        }
        Ok(())
    }

    /// Declare a new mount: a routed delivery reaches none of `traits` before its own INIT, and
    /// the tick clock runs the ticks of `traits` only.
    /// The page it replaces is gone: the answer is the traits it had entered that the new mount does not hold, with the
    /// legs that release them on their hosts. The new mount has entered none yet ([`Self::enter`]).
    pub fn remount(&self, traits: Vec<String>) -> Vec<Left> {
        let turn = self.kernel.program_turn();
        *self.mounted.lock() = Some(traits.iter().cloned().collect());
        turn.remount_traits(traits.clone());
        let mut entered = self.entered.lock();
        let gone = std::mem::take(&mut *entered);
        self.release_legs(gone.into_iter().filter(|(name, _)| !traits.contains(name)))
    }

    /// The page identified by `mount_key` now holds `traits`, opened at `route_path` (`None`: no route, nothing seeded).
    /// A key other than the one held is a new mount: [`Self::remount`] first, so every trait enters afresh and the old
    /// page's traits that are gone leave. Otherwise the traits not entered yet are added to the mount and answered with the
    /// seeds the kernel mounts them by (route order, a child awaiting its composer left out), and the traits entered
    /// earlier that are no longer in the set leave. Every leave carries the leg that releases the trait on its host.
    /// A key re-entered right after [`Self::leave`] with no other page between is the same mount continuing: the traits it
    /// had entered are entered again without their seeds, so a lifecycle event never runs twice for one mount.
    /// A page entered under another bound locale than the one it was mounted under is a new mount (EXEC-SEED-9).
    pub fn enter(&self, route_path: Option<&str>, mount_key: &str, traits: Vec<String>) -> Result<Entered, String> {
        let turn = self.kernel.program_turn();
        let keyed = match turn.session_locale() {
            Some(locale) => format!("{mount_key}{LOCALE_MOUNT_MARK}{locale}"),
            None => mount_key.to_string(),
        };
        let mount_key = keyed.as_str();
        let mut owned = Vec::with_capacity(traits.len());
        for name in &traits {
            owned.push((name.clone(), self.owning_orbital(name)?.to_string()));
        }
        let resumed = match self.departed.lock().take() {
            Some((key, held)) if key == mount_key => held,
            _ => std::collections::BTreeMap::new(),
        };
        let fresh = self.mount_key.lock().replace(mount_key.to_string()).as_deref() != Some(mount_key);
        let mut left = if fresh { self.remount(traits.clone()) } else { Vec::new() };
        let resumed: Vec<String> = resumed.into_keys().filter(|name| traits.contains(name)).collect();
        if !resumed.is_empty() {
            self.entered.lock().extend(owned.iter().filter(|(name, _)| resumed.contains(name)).cloned());
            turn.unmount_traits(resumed.clone());
        }
        let (entering, leaving) = {
            let mut entered = self.entered.lock();
            let leaving: Vec<String> = entered.keys().filter(|name| !traits.contains(name)).cloned().collect();
            let entering: Vec<String> = traits.iter().filter(|name| !entered.contains_key(*name)).cloned().collect();
            entered.extend(owned);
            (entering, leaving)
        };
        left.extend(self.unmount(leaving));
        if !entering.is_empty() {
            self.mount(entering.clone());
        }
        let seeds = match route_path {
            Some(path) => {
                let mut record = self.reseed.lock();
                if record.opened.as_ref().map(|opened| opened.route.as_str()) != Some(path) {
                    record.opened = Some(crate::client::bridge::OpenedRoute { route: path.to_string(), crumb: None });
                }
                drop(record);
                self.route_mounts(path).into_iter().filter(|seed| entering.contains(&seed.r#trait)).collect()
            }
            None => Vec::new(),
        };
        Ok(Entered { seeds, left })
    }

    /// Keep what a mount ran on each orbital and the request it carried, and the route it opened: a mount that revives
    /// the session the host ended sets them up again (EXEC-DIST-19, G-CROSS-706).
    pub(crate) fn record_mounted(&self, seeds: &[MountSeed], payload: &Value, route: Option<&str>, crumb: Option<&str>) -> Result<(), String> {
        let mut record = self.reseed.lock();
        if let Some(route) = route {
            record.opened = Some(crate::client::bridge::OpenedRoute { route: route.to_string(), crumb: crumb.map(str::to_string) });
        }
        for seed in seeds {
            let orbital = self.owning_orbital(&seed.r#trait)?;
            let at = match record.mounted.iter().position(|m| m.orbital == orbital) {
                Some(at) => at,
                None => {
                    record.mounted.push(crate::client::bridge::MountedOrbital { orbital, seeds: Vec::new(), payload: None, route: None, crumb: None });
                    record.mounted.len() - 1
                }
            };
            let entry = &mut record.mounted[at];
            if !entry.seeds.iter().any(|kept| kept.r#trait == seed.r#trait) {
                entry.seeds.push(seed.clone());
            }
            entry.payload = Some(payload.clone()).filter(|payload| !payload.is_null());
            entry.route = route.map(str::to_string);
            entry.crumb = crumb.map(str::to_string);
        }
        Ok(())
    }

    /// What this client mounted and last opened ([`Self::record_mounted`]).
    pub fn reseed_record(&self) -> crate::client::bridge::ReseedRecord {
        self.reseed.lock().clone()
    }

    /// Every trait the page entered leaves (the page closes): the legs that release them on their hosts.
    pub fn leave(&self) -> Vec<Left> {
        let key = self.mount_key.lock().take();
        let held = self.entered.lock().clone();
        *self.departed.lock() = key.map(|key| (key, held));
        let all: Vec<String> = self.entered.lock().keys().cloned().collect();
        self.unmount(all)
    }

    /// [`Self::leave`] for the page entered under `mount_key` only: a page that closes after the next page of the same
    /// kernel entered (one kernel per program, its lazy pages loaded into it) already left then, and leaves nothing.
    pub fn leave_mount(&self, mount_key: &str) -> Vec<Left> {
        let held = self.mount_key.lock().clone();
        let page = held.as_deref().map(|held| held.split_once(LOCALE_MOUNT_MARK).map_or(held, |(page, _)| page));
        if page != Some(mount_key) {
            return Vec::new();
        }
        self.leave()
    }

    /// One leg per orbital, in the order its first trait left, releasing every `(trait, orbital)` of it.
    fn release_legs(&self, left: impl IntoIterator<Item = (String, String)>) -> Vec<Left> {
        let mut by_orbital: Vec<(String, Vec<String>)> = Vec::new();
        for (name, orbital) in left {
            match by_orbital.iter_mut().find(|(o, _)| *o == orbital) {
                Some((_, names)) => names.push(name),
                None => by_orbital.push((orbital, vec![name])),
            }
        }
        by_orbital.into_iter().map(|(orbital, names)| self.unmount_leg(orbital, names)).collect()
    }

    fn unmount_leg(&self, orbital: String, traits: Vec<String>) -> Left {
        let leg = EventRequest {
            event: orbital_core_base::bus_event::UNMOUNT_EVENT.to_string(),
            unmount: Some(traits.clone()),
            client_id: Some(self.client_id.clone()),
            ..Default::default()
        };
        Left { orbital, traits, leg }
    }

    /// Add traits to the current mount without dropping those already mounted. The first mount a
    /// host declares scopes the tick clock to it.
    pub fn mount(&self, traits: Vec<String>) {
        let turn = self.kernel.program_turn();
        self.mounted
            .lock()
            .get_or_insert_with(BTreeSet::new)
            .extend(traits.iter().cloned());
        turn.mount_traits(traits);
    }

    /// Traits leaving the mount: their ticks stop and nothing stays held for them. The answer is the legs that release
    /// the traits the page had entered on their hosts.
    pub fn unmount(&self, traits: Vec<String>) -> Vec<Left> {
        let turn = self.kernel.program_turn();
        if let Some(mounted) = self.mounted.lock().as_mut() {
            for t in &traits {
                mounted.remove(t);
            }
        }
        let left = {
            let mut entered = self.entered.lock();
            traits.iter().filter_map(|name| entered.remove_entry(name)).collect::<Vec<_>>()
        };
        turn.unmount_traits(traits);
        self.release_legs(left)
    }

    /// The host's report of whether `trait_name`'s rendered output is on screen (its `[visible]` ticks).
    pub fn set_trait_on_screen(&self, trait_name: &str, on_screen: bool) {
        self.ticks.lock().set_on_screen(trait_name, on_screen);
    }
}
