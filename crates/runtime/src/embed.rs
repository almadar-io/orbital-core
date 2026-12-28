//! The one embedding of the client-role kernel every host drives: the C ABI and JNI
//! (`orbital-ffi`), the WASM package and the Rust renderers. A host marshals arguments in and the
//! [`wire`] types out; every decision (leg routing, merged responses, the tick clock's frame,
//! repaints) is made here.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

pub mod eval_wire;
mod client_gpu;
pub(crate) mod fold_order;
pub mod host_port;
pub mod memory;
pub mod server;
pub mod wire;

pub use crate::kernel::contract_query::contract_query_without_program;
pub use server::{
    os_deferring_ops_json, os_stream_ops_json, tab_url_matches,
    CallOutcomeWire, CompletionRequestWire, CompletionWire, DriveDue, EmbeddedServer, InboundAnswered, tick_request, HeldGpuAsk, HeldGpuCompletion, ServerProgress, ServerRefusal, ServerResolve,
};
#[cfg(feature = "std")]
pub use server::os_glob_matches;

use crate::config::{KernelConfig, ProgramHalves};
use crate::effects::response::{ClientEffectByTrait, EventRequest, EventResponse, LegResidence};
use crate::effects::response::MountSeed;
use orbital_core_base::bus_event::EmittedEvent;
use crate::entity_source::EntitySource;
use crate::entity_source::InMemoryEntityCache;
use crate::kernel::{already_delivered_from, ClientDispatch, EntryError, RuntimeKernel};
use crate::process_result::ProcessEventResult;
use crate::server_leg::ServerLegCollector;
use crate::tick_clock::Calendar;
use crate::trait_owners::TraitOwners;
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::effect_types::{Effect, RuntimeEnvironment};
use orbital_core_base::schema::types::{OrbitalSchema, TraitDefinition};
use orbital_core_base::theme::ThemeMode;
use orbital_core_base::value::Value;
use orbital_core_base::value::ValueMap;
use orbital_core_base::sync::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// What a mount batch made later answers.
pub(crate) type MountWireDone = Box<dyn FnOnce(Result<MountWire, String>) + Send + 'static>;

/// A mount batch: what it was entered with and what its seeds have dispatched. Its two drivers differ only in how they
/// make each ask: here, or as a message of the kernel's mailbox.
struct MountBatch {
    pending: std::collections::VecDeque<MountSeed>,
    route: Option<String>,
    crumb: Option<String>,
    entity_id: Option<String>,
    payload: Value,
    seed_payload: Value,
    announced: Option<DispatchWire>,
    dispatched: Vec<(MountSeed, DispatchWire)>,
    failed: Option<MountFailure>,
}

impl MountBatch {
    fn open(
        turn: &crate::kernel::Turn<'_>,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[MountSeed],
        entity_id: Option<&str>,
        payload: Value,
    ) -> Result<Self, String> {
        if let Some(refusal) = crate::kernel::awaiting_sidecar_refusal(&payload) {
            return Err(refusal.to_string());
        }
        let seed_payload = turn.mount_payload(route, seeds, payload.clone());
        if let Some(route) = route {
            turn.record_route_page(route)?;
        }
        Ok(Self {
            pending: seeds.iter().cloned().collect(),
            route: route.map(str::to_string),
            crumb: crumb.map(str::to_string),
            entity_id: entity_id.map(str::to_string),
            payload,
            seed_payload,
            announced: None,
            dispatched: Vec::new(),
            failed: None,
        })
    }

    fn take(&mut self) -> Option<MountSeed> {
        self.pending.pop_front()
    }

    /// What `seed`'s dispatch answered: a failure stops the batch and is named.
    fn landed(&mut self, seed: MountSeed, wire: Result<DispatchWire, String>) {
        match wire {
            Ok(wire) => self.dispatched.push((seed, wire)),
            Err(message) => {
                self.failed = Some(MountFailure { trait_name: seed.r#trait, event: seed.event.as_str().to_string(), message });
                self.pending.clear();
            }
        }
    }

    /// The batch's answer from what its seeds dispatched.
    fn finish(self, embedded: &EmbeddedKernel) -> Result<MountWire, String> {
        let Self { route, crumb, entity_id, payload, announced, dispatched, failed, .. } = self;
        let (ran, wires): (Vec<MountSeed>, Vec<DispatchWire>) = dispatched.into_iter().unzip();
        let mut dispatched: Vec<(&MountSeed, DispatchWire)> = ran.iter().zip(wires).collect();
        let MountPlan { legs, stateful_legs, hops } = if failed.is_some() {
            MountPlan { legs: Vec::new(), stateful_legs: Vec::new(), hops: Vec::new() }
        } else {
            embedded.record_mounted(&ran, &payload, route.as_deref(), crumb.as_deref())?;
            embedded.plan_mount(&dispatched, route.as_deref(), crumb.as_deref(), entity_id.as_deref())?
        };
        // A seed in no group posted only hops, which fold as follow-ons: no group answer ends its flight (EXEC-CONC-8).
        for (_, wire) in &mut dispatched {
            let grouped = legs.iter().chain(&stateful_legs).any(|g| g.seeds.iter().any(|s| s.trait_name == wire.seed.trait_name && s.event == wire.seed.event));
            if !grouped {
                if let Some(flight) = wire.flight.take() {
                    embedded.fold_order.end(flight);
                }
            }
        }
        Ok(MountWire {
            announced,
            seeds: dispatched.into_iter().map(|(_, wire)| wire).collect(),
            legs,
            stateful_legs,
            hops,
            failed,
        })
    }
}

/// One mount batch run seed by seed on the kernel's mailbox: each posts one dispatch and goes on when it lands.
struct MountRun {
    embedded: Arc<EmbeddedKernel>,
    batch: MountBatch,
    op: Option<crate::kernel::OpId>,
    done: MountWireDone,
}

/// What [`EmbeddedKernel::dispatch_route_mount_later`] mounts, and the operation asking for it.
pub(crate) struct MountAsk<'a> {
    pub(crate) route: Option<&'a str>,
    pub(crate) crumb: Option<&'a str>,
    pub(crate) seeds: &'a [MountSeed],
    pub(crate) entity_id: Option<&'a str>,
    pub(crate) payload: Value,
    pub(crate) op: Option<crate::kernel::OpId>,
}

impl MountRun {
    fn announce(self, route: &str) {
        let embedded = Arc::clone(&self.embedded);
        let crumb = self.batch.crumb.clone();
        embedded.kernel.announce_with_server_leg_later(
            route,
            crumb.as_deref(),
            Some(&embedded.client_id),
            self.op,
            Box::new(move |announced| {
                let mut run = self;
                let wire = announced.map_err(|e| e.to_string()).and_then(|dispatch| {
                    dispatch
                        .map(|dispatch| {
                            let orbital = run.embedded.owning_orbital(&dispatch.seed.0)?;
                            run.embedded.dispatch_wire(&orbital, dispatch)
                        })
                        .transpose()
                });
                match wire {
                    Ok(wire) => {
                        run.batch.announced = wire;
                        run.next();
                    }
                    Err(error) => run.in_turn(move |run| (run.done)(Err(error))),
                }
            }),
        );
    }

    fn next(mut self) {
        let Some(seed) = self.batch.take() else {
            return self.finish();
        };
        let orbital = match self.embedded.owning_orbital(&seed.r#trait) {
            Ok(orbital) => orbital,
            Err(message) => return self.fail(seed, message),
        };
        let embedded = Arc::clone(&self.embedded);
        let (entity_id, payload) = (self.batch.entity_id.clone(), self.batch.seed_payload.clone());
        let (trait_name, event) = (seed.r#trait.clone(), seed.event.as_str().to_string());
        embedded.kernel.dispatch_with_server_leg_later(
            crate::kernel::ClientFire { orbital: &orbital.clone(), trait_name: &trait_name, entity_id: entity_id.as_deref(), event: &event, payload, client_id: Some(&embedded.client_id), op: self.op },
            Box::new(move |dispatch| {
                let mut run = self;
                let wire = dispatch.map_err(|e| e.to_string()).and_then(|dispatch| run.embedded.dispatch_wire(&orbital, dispatch));
                match wire {
                    Ok(wire) => {
                        run.batch.landed(seed, Ok(wire));
                        run.next();
                    }
                    Err(message) => run.fail(seed, message),
                }
            }),
        );
    }

    fn fail(mut self, seed: MountSeed, message: String) {
        self.batch.landed(seed, Err(message));
        self.in_turn(Self::finish);
    }

    /// A failure is heard where the reply landed, off any turn: what ends the batch runs as a message, as success does.
    fn in_turn(self, end: impl FnOnce(Self) + Send + 'static) {
        let kernel = Arc::clone(&self.embedded.kernel);
        kernel.post_host_run(None, false, Box::new(move |_| end(self)));
    }

    fn finish(self) {
        (self.done)(self.batch.finish(&self.embedded))
    }
}

/// Joins a page's mount key and the locale it was entered under (EXEC-SEED-9).
const LOCALE_MOUNT_MARK: char = '\u{1}';

use wire::{
    AmbiguousTrait, AppliedWire, BatchStep, Entered, Left, DispatchWire, FiredTick, FrameDispatch, FrameWire, MountFailure,
    MountLegWire, MountWire, RoutedLeg, SeedWire, SnapshotWire, StatefulLegWire, TraitConfigWire,
};

pub(crate) fn sorted_already_delivered(dispatch: &ClientDispatch) -> Vec<(String, String)> {
    let mut delivered: Vec<(String, String)> = already_delivered_from(dispatch).into_iter().collect();
    delivered.sort();
    delivered
}

/// One host frame, before it is given a wire form: each emit cascade is the `D` the caller asked for.
pub struct FrameParts<D> {
    pub fired: BTreeMap<String, Vec<FiredTick>>,
    pub response: EventResponse,
    pub dispatches: Vec<(String, D)>,
    pub browser_legs: Vec<RoutedLeg>,
    pub dropped_server_effects: usize,
    pub errors: Vec<String>,
}

/// What every leg carries as it leaves the kernel: the frame protocol it folds (EXEC-DIST-7) and, for a leg that
/// carries the client's mount, that mount as the payload's `_awaitingInit`.
fn seal_leg(leg: &mut EventRequest) {
    leg.frames_protocol = crate::kernel::FRAMES_PROTOCOL_LOG;
}

/// [`seal_leg`] for a leg that carries the client's mount. A payload that is not a record has no place for one.
fn seal_mount_leg(leg: &mut EventRequest, awaiting: Value) -> Result<(), String> {
    seal_leg(leg);
    leg.payload = match leg.payload.take() {
        Some(Value::Object(mut map)) => {
            map.insert("_awaitingInit".into(), awaiting);
            Some(Value::Object(map))
        }
        None | Some(Value::Null) => Some(Value::object(ValueMap::from_iter([("_awaitingInit".into(), awaiting)]))),
        Some(other) if awaiting.as_list().is_some_and(|names| names.iter().next().is_none()) => Some(other),
        Some(_) => return Err(format!("leg {}: a payload that is not a record cannot carry the traits still awaiting INIT", leg.event)),
    };
    Ok(())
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

/// Whether `leg` is `wire`'s seed leg: the seed's own event to the seed trait, which the mount leg runs on the host. Every
/// other leg is a hop posted after the mount (P-071: the host never replays a browser step to reach it).
fn is_seed_leg(wire: &DispatchWire, leg: &EventRequest) -> bool {
    leg.target_trait.as_deref() == Some(wire.seed.trait_name.as_str()) && leg.event == wire.seed.event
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
    let mut leg = crate::effects::response::EventRequest {
        event: seeds
            .first()
            .map(|seed| seed.event.as_str().to_string())
            .unwrap_or_default(),
        payload: payload_from.and_then(|leg| leg.payload.clone()),
        entity_id,
        client_id: Some(client_id.to_string()),
        mount: Some(seeds),
        // One seed that needs the server takes the request there.
        residence: if carried.iter().any(|leg| leg.residence == Some(LegResidence::Server)) {
            Some(LegResidence::Server)
        } else {
            carried.iter().find_map(|leg| leg.residence)
        },
        traits: (!traits.is_empty()).then_some(traits),
        entity_by_trait: (!entity_by_trait.is_empty()).then_some(entity_by_trait),
        ..Default::default()
    };
    seal_leg(&mut leg);
    leg
}

/// A `Client`-environment kernel with its entity cache, trait index, client id and tick clock.
pub struct EmbeddedKernel {
    kernel: Arc<RuntimeKernel>,
    entities: Arc<InMemoryEntityCache>,
    trait_owners: Arc<Mutex<Arc<TraitOwners>>>,
    client_id: String,
    /// A frame carries its ticks' `effectResults` only for a host that asked ([`Self::set_frame_effect_results`]).
    frame_effect_results: std::sync::atomic::AtomicBool,
    /// This client's host opened a kernel over the rows the browser stores ([`Self::state_browser_store`]).
    browser_store: std::sync::atomic::AtomicBool,
    /// The traits whose last mount ran in the kernel that keeps the browser's rows ([`Self::leg_destination`]): that one
    /// holds them, so it is where they are released.
    stored: Mutex<std::collections::BTreeSet<String>>,
    /// The flights of the dispatches that owe the host a leg, and the answers waiting for their turn (EXEC-CONC-8).
    fold_order: Arc<fold_order::FoldOrder>,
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

/// The residence a request to the session of the kernel at `at` names: none reaches the host of the circuit state, which
/// is this page's own kernel when it has no server.
pub(crate) fn stated(at: LegResidence) -> Option<LegResidence> {
    (at == LegResidence::Browser).then_some(at)
}

/// The orbital that runs `leg`: the one declaring its target trait.
fn leg_orbital(owners: &Mutex<Arc<TraitOwners>>, leg: &EventRequest) -> Result<String, String> {
    let target = leg.target_trait.as_deref().ok_or_else(|| format!("leg {} names no target_trait", leg.event))?;
    owners.lock().owning_orbital(target).map(str::to_string)
}

/// Keeps the paints of the traits the client's mount ledger holds (EXEC-TICK-4). A client that has mounted nothing has
/// told the kernel nothing of its page, so it lacks none.
fn retain_held_paints(kernel: &RuntimeKernel, owners: &TraitOwners, paints: &mut Vec<ClientEffectByTrait>) {
    if owners.iter().any(|(name, _)| kernel.trait_mounted(name)) {
        paints.retain(|paint| kernel.trait_mounted(&paint.trait_name));
    }
}

/// What a fold's message holds of its [`EmbeddedKernel`].
struct Folding {
    trait_owners: Arc<Mutex<Arc<TraitOwners>>>,
    fold_order: Arc<fold_order::FoldOrder>,
    client_id: String,
}

/// Where a fold that nothing waits for leaves its wire.
pub(crate) type FoldSlot = Arc<Mutex<Option<Result<AppliedWire, String>>>>;

/// Fills its slot once; dropped with its run unfinished, it says so.
struct Landing(FoldSlot);

impl Landing {
    fn land(self, wire: Result<AppliedWire, String>) {
        *self.0.lock() = Some(wire);
    }
}

impl Drop for Landing {
    fn drop(&mut self) {
        self.0.lock().get_or_insert_with(|| Err("a fold's run ended before it finished".to_string()));
    }
}

/// What the first message of an answer's fold keeps for its last.
struct BegunAnswer {
    response: Arc<EventResponse>,
    host_paints: Vec<ClientEffectByTrait>,
    frames: crate::kernel::FramesApplied,
}

impl Folding {
    fn begin_answer(
        &self,
        turn: &crate::kernel::Turn<'_>,
        response: Arc<EventResponse>,
        already_delivered: &HashSet<(String, String)>,
        from: LegResidence,
        flight: Option<u64>,
    ) -> Result<(crate::kernel::FoldDeliveries, BegunAnswer), crate::kernel::KernelError> {
        let response = turn.without_left_visits(&response, flight).map_or(response, Arc::new);
        let stale = turn.stale_host_paints(&response);
        let mut host_paints: Vec<ClientEffectByTrait> = response
            .client_effects_by_trait
            .iter()
            .flatten()
            .enumerate()
            .filter(|(index, _)| !stale.contains(index))
            .map(|(_, paint)| paint.clone())
            .collect();
        retain_held_paints(turn.kernel(), &self.trait_owners.lock(), &mut host_paints);
        let (deliveries, frames) = turn.begin_server_fold(&response, already_delivered, from)?;
        Ok((deliveries, BegunAnswer { response, host_paints, frames }))
    }

    fn finish_answer(
        &self,
        turn: &crate::kernel::Turn<'_>,
        begun: BegunAnswer,
        outcomes: Vec<(String, ProcessEventResult)>,
        flight: Option<u64>,
    ) -> Result<AppliedWire, String> {
        let BegunAnswer { response, mut host_paints, frames } = begun;
        // The fold may have parked since `begin`: what it says for a page left or a trait released since is dropped now.
        let mut left: HashSet<String> = HashSet::new();
        let response = match turn.without_left_visits(&response, flight) {
            Some(cut) => {
                left.extend(response.states.keys().filter(|t| !cut.states.contains_key(*t)).cloned());
                host_paints.retain(|paint| cut.client_effects_by_trait.iter().flatten().any(|kept| kept.trait_name == paint.trait_name));
                Arc::new(cut)
            }
            None => response,
        };
        retain_held_paints(turn.kernel(), &self.trait_owners.lock(), &mut host_paints);
        let mut merged = EventResponse::from_process_results(&outcomes, "", "")
            .with_server_effect_results(&response);
        // The fold's own cascade ran after the states the answer moved, so its states win.
        let ran: HashSet<String> = merged.states.keys().cloned().collect();
        for (trait_name, state) in frames.states.iter().filter(|(trait_name, _)| !ran.contains(trait_name) && !left.contains(trait_name.as_str())) {
            // Other messages ran since `begin`: the state reported is the one held now.
            let row = frames.ids.get(&turn.kernel().trait_frame_key(trait_name)).map(String::as_str);
            let held = turn.snapshot_trait(trait_name, row).state;
            merged.states.insert(trait_name.clone(), if held.is_empty() { state.clone() } else { held });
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
        // A gap is asked for only once no flight opened before this one can still close it (EXEC-DIST-7).
        let resync = (!self.fold_order.open_before(flight))
            .then(|| frames.resync.and_then(|resync| turn.kernel().claim_resync(resync)).or_else(|| turn.kernel().frames_gap()))
            .flatten();
        let wire = self.applied_wire(turn, outcomes, merged, false, &frames.host_left)?;
        Ok(AppliedWire { host_paints, resync, ..wire })
    }

    /// The wire a fold answers with: its outcomes merged into `merged` (already sealed), the legs its arms owe the host.
    fn applied_wire(
        &self,
        turn: &crate::kernel::Turn<'_>,
        outcomes: Vec<(String, ProcessEventResult)>,
        mut merged: EventResponse,
        pushed: bool,
        host_left: &[String],
    ) -> Result<AppliedWire, String> {
        merged.fold_rerenders(&turn.rerender_stale());
        if let Some(paints) = merged.client_effects_by_trait.as_mut() {
            retain_held_paints(turn.kernel(), &self.trait_owners.lock(), paints);
        }
        let hops = turn.kernel().hops_of(&outcomes, turn.kernel().hop_effects());
        merged.transitions = (!hops.is_empty()).then_some(hops);
        let server_legs = turn
            .fold_follow_on_legs(&outcomes, Some(&self.client_id), pushed, host_left)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|mut leg| {
                seal_leg(&mut leg);
                leg_orbital(&self.trait_owners, &leg).map(|orbital| RoutedLeg { orbital, leg })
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
            host_paints: Vec::new(),
            server_legs,
            resync: None,
            surfaced,
        })
    }

    fn finish_emit(&self, turn: &crate::kernel::Turn<'_>, outcomes: Vec<(String, ProcessEventResult)>, origin: fold_order::EmitOrigin) -> Result<AppliedWire, String> {
        let pushed = matches!(origin, fold_order::EmitOrigin::Peer);
        let mut merged = EventResponse::from_process_results(&outcomes, "", "");
        turn.seal_outcomes(&mut merged, &outcomes, None, false);
        self.applied_wire(turn, outcomes, merged, pushed, &[])
    }
}

/// The traits each of `traits` embeds (`@trait.<Name>` in its config or state machine), itself excluded: one list per
/// trait, in the order given. Direct embeds only, and no program need be registered.
pub fn embedded_trait_refs(traits: &[TraitDefinition]) -> Result<Vec<Vec<String>>, String> {
    traits
        .iter()
        .map(|def| orbital_core_base::schema::embedded_trait_refs(def).map_err(|e| format!("embedded trait refs: '{}': {e}", def.name)))
        .collect()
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
    pub fn new(schema: OrbitalSchema, client_id: impl Into<String>, scheduler: crate::config::HostScheduler) -> Result<Self, EntryError> {
        Self::with_lazy_source(schema, client_id, None, scheduler)
    }

    /// [`Self::new`] for a program that arrived as `program`: a content hash resolves against `held` (a hash `held` does
    /// not hold is [`EntryError::Program`], and the sender sends the program whole), a whole program is held for the next.
    pub fn from_program_ref(
        program: orbital_core_base::program_ref::ProgramRef,
        held: &orbital_core_base::program_ref::HeldPrograms,
        client_id: impl Into<String>,
        scheduler: crate::config::HostScheduler,
    ) -> Result<Self, EntryError> {
        let schema = program.resolve(held).map_err(EntryError::Program)?;
        Self::new((*schema).clone(), client_id, scheduler)
    }

    /// [`Self::new`] with `lazy` installed before the program registers, so its lazy orbitals stay stubs that load on
    /// first use (EXEC-LOAD-2).
    pub fn with_lazy_source(schema: OrbitalSchema, client_id: impl Into<String>, lazy: Option<Arc<dyn crate::LazySource>>, scheduler: crate::config::HostScheduler) -> Result<Self, EntryError> {
        Self::with_halves(schema, client_id, lazy, ProgramHalves::Whole, scheduler)
    }

    /// [`Self::with_lazy_source`] on a host that states the program's halves (EXEC-TICK-3).
    pub fn with_halves(mut schema: OrbitalSchema, client_id: impl Into<String>, lazy: Option<Arc<dyn crate::LazySource>>, halves: ProgramHalves, scheduler: crate::config::HostScheduler) -> Result<Self, EntryError> {
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        orbital_core_eval::link::link(&mut schema).map_err(|e| EntryError::Register(crate::kernel::KernelError::LinkFailed(e)))?;
        orbital_core_eval::language_loader::preflight().map_err(EntryError::Language)?;
        let entities = Arc::new(InMemoryEntityCache::new());
        let collector = Arc::new(ServerLegCollector::new());
        let config = KernelConfig {
            environment: RuntimeEnvironment::Client,
            delegate: Some(collector as Arc<dyn crate::effects::executor::EffectDelegate>),
            halves,
            ..KernelConfig::for_role(crate::config::KernelRole::Served, scheduler)
        };
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Client,
            Arc::clone(&entities) as Arc<dyn EntitySource>,
            config,
        );
        if let Some(lazy) = lazy {
            kernel.set_lazy_source(lazy);
        }
        kernel
            .register_schema(schema)
            .map_err(EntryError::Register)?;
        let trait_owners = TraitOwners::from_kernel(&kernel);
        let gpu = std::sync::Arc::new(client_gpu::ClientGpu::default());
        kernel.set_direct_os(Some(gpu.clone() as std::sync::Arc<dyn crate::resumable::DirectOs>));
        let fold_order = Arc::new(fold_order::FoldOrder::counting(Arc::clone(&kernel.flights_opened)));
        Self {
            kernel,
            entities,
            trait_owners: Arc::new(Mutex::new(Arc::new(trait_owners))),
            client_id: client_id.into(),
            frame_effect_results: std::sync::atomic::AtomicBool::new(false),
            browser_store: std::sync::atomic::AtomicBool::new(false),
            stored: Mutex::default(),
            fold_order,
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
            self.record_page_mount(&self.kernel.dispatch_kernel_mounts()).map_err(EntryError::Mount)?;
            self.dispatch_mount(&seeds, None, Value::Null).map_err(EntryError::Mount)?;
        }
        Ok(self)
    }

    /// The client reads the anonymous viewer: its host holds no credential for the identity it held.
    pub(crate) fn mirror_anonymous(&self) {
        let _call = self.kernel.host_drain();
        let turn = self.kernel().program_turn();
        turn.mirror_identity(&crate::effects::frame_delta::FrameIdentity::default())
    }

    /// [`RuntimeKernel::seed_cached_identity`]: the identity the browser kept, taken only while no server frame set one.
    pub fn seed_cached_identity(&self, identity: &crate::effects::frame_delta::FrameIdentity) -> bool {
        let _call = self.kernel.host_drain();
        let turn = self.kernel().program_turn();
        turn.seed_cached_identity(identity)
    }

    /// [`RuntimeKernel::seed_cached_locale`]: the locale the browser kept, taken only while this client holds none.
    pub fn seed_cached_locale(&self, code: &str) -> bool {
        let _call = self.kernel.host_drain();
        let turn = self.kernel().program_turn();
        turn.seed_cached_locale(code)
    }

    /// [`RuntimeKernel::session_identity_frame`]: the identity this client holds, for the browser to keep.
    pub fn session_identity_frame(&self) -> Option<crate::effects::frame_delta::FrameIdentity> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel().program_turn();
        turn.session_identity_frame()
    }

    pub fn kernel(&self) -> &RuntimeKernel {
        &self.kernel
    }

    pub fn kernel_arc(&self) -> Arc<RuntimeKernel> { Arc::clone(&self.kernel) }

    /// Call `told` whenever an answer lands off the host's thread, so the host drains
    /// ([`RuntimeKernel::settle_host_work`]). It is called on the answering thread: it only wakes the host.
    pub fn on_landed(&self, told: Arc<dyn Fn() + Send + Sync>) {
        self.kernel.on_landed(told);
    }

    pub fn entities(&self) -> &Arc<InMemoryEntityCache> {
        &self.entities
    }

    pub fn trait_owners(&self) -> Arc<TraitOwners> {
        Arc::clone(&self.trait_owners.lock())
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// [`retain_held_paints`] over a response this client's own dispatch answered, for the client port.
    pub(crate) fn drop_unheld_paints(&self, response: &mut EventResponse) {
        if let Some(paints) = response.client_effects_by_trait.as_mut() {
            retain_held_paints(&self.kernel, &self.trait_owners.lock(), paints);
        }
    }

    /// The orbital declaring `trait_name`; an error for an unknown or ambiguous trait.
    pub fn owning_orbital(&self, trait_name: &str) -> Result<String, String> {
        self.trait_owners.lock().owning_orbital(trait_name).map(str::to_string)
    }

    /// The host's statement, made when it creates this kernel, that a store kernel ([`ProgramHalves::Store`]) runs the legs
    /// whose residence is the browser. Unsaid, there is none, and a mount opens no session for one.
    pub fn state_browser_store(&self) {
        self.browser_store.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The kernel `leg` goes to: the store kernel when its residence is the browser and a server runs the other half. A
    /// leg that names no residence goes to the host of the circuit state. With no server, or no store kernel, one kernel
    /// takes every leg, so all of them are counted as one.
    pub(crate) fn leg_destination(&self, leg: &EventRequest) -> LegResidence {
        let apart = self.kernel.server_runs_a_half() && self.browser_store.load(std::sync::atomic::Ordering::SeqCst);
        leg.residence.filter(|_| apart).unwrap_or(LegResidence::Server)
    }

    fn leg_orbital(&self, leg: &EventRequest) -> Result<String, String> {
        leg_orbital(&self.trait_owners, leg)
    }

    /// Load a lazy page's program into this kernel (EXEC-LOAD-2: the viewer's kernel loads a lazy page when its route
    /// first needs it), so the frames its session sends for that page's traits are this kernel's own. A program whose
    /// orbitals are all registered already is loaded.
    pub fn register_lazy(&self, mut schema: OrbitalSchema) -> Result<(), EntryError> {
        let _call = self.kernel.host_drain();
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        orbital_core_eval::link::link(&mut schema).map_err(|e| EntryError::Register(crate::kernel::KernelError::LinkFailed(e)))?;
        if schema.orbitals.iter().all(|o| self.kernel.get_orbital(&o.name).is_some()) {
            return Ok(());
        }
        self.kernel.register_schema(schema).map_err(EntryError::Register)?;
        *self.trait_owners.lock() = Arc::new(TraitOwners::from_kernel(&self.kernel));
        Ok(())
    }

    /// Load the pending lazy orbital `orbital` from `schema`, the file its host read (EXEC-LOAD-2), as [`Self::register_lazy`]
    /// loads a program: its traits then dispatch and its ticks run.
    pub fn load_lazy_orbital(&self, orbital: &str, schema: OrbitalSchema) -> Result<(), String> {
        self.load_lazy_orbitals(vec![(orbital.to_string(), schema)])
    }

    /// [`Self::load_lazy_orbital`] for every part the host read together, as one registration; a part that cannot be loaded
    /// fails alone.
    pub fn load_lazy_orbitals(&self, parts: Vec<(String, OrbitalSchema)>) -> Result<(), String> {
        if parts.is_empty() {
            return Ok(());
        }
        let _call = self.kernel.host_drain();
        let mut refused = Vec::new();
        let mut linked = Vec::new();
        for (orbital, mut schema) in parts {
            match orbital_core_eval::link::link(&mut schema) {
                Ok(_) => linked.push((orbital, crate::LazyProgram { schema })),
                Err(e) => refused.push(format!("{orbital}: {}", crate::kernel::KernelError::LinkFailed(e))),
            }
        }
        match self.kernel.load_orbitals_from(linked) {
            Ok(left) => refused.extend(left.into_iter().map(|(_, e)| e.to_string())),
            Err(e) => refused.push(e.to_string()),
        }
        *self.trait_owners.lock() = Arc::new(TraitOwners::from_kernel(&self.kernel));
        if refused.is_empty() { Ok(()) } else { Err(refused.join("; ")) }
    }

    fn dispatch_wire(&self, orbital: &str, dispatch: ClientDispatch) -> Result<DispatchWire, String> {
        let mut wire = self.unflown_wire(orbital, dispatch)?;
        wire.flight = (!wire.server_legs.is_empty() || wire.stateful_leg.is_some()).then(|| self.fold_order.open());
        Ok(wire)
    }

    pub(crate) fn routed_legs(
        &self,
        server_legs: Vec<EventRequest>,
        stateful_leg: Option<crate::kernel::StatefulLeg>,
        awaiting: Vec<crate::kernel::AwaitingTrait>,
        mode: DispatchMode,
        already_delivered: Vec<(String, String)>,
    ) -> Result<crate::client::bridge::DispatchLegs, String> {
        let stateful_leg = stateful_leg
            .map(|mut stateful| {
                seal_leg(&mut stateful.leg);
                self.leg_orbital(&stateful.leg)
                    .map(|orbital| StatefulLegWire {
                        orbital,
                        leg: stateful.leg,
                        awaiting: stateful.awaiting,
                    })
            })
            .transpose()?;
        let server_legs = server_legs
            .into_iter()
            .map(|mut leg| {
                seal_leg(&mut leg);
                self.leg_orbital(&leg).map(|orbital| RoutedLeg { orbital, leg })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(crate::client::bridge::DispatchLegs { server_legs, mode, already_delivered, awaiting, flight: None, stateful_leg })
    }

    pub(crate) fn unflown_wire(
        &self,
        orbital: &str,
        mut dispatch: ClientDispatch,
    ) -> Result<DispatchWire, String> {
        let already_delivered = sorted_already_delivered(&dispatch);
        let hops = self.kernel.hops_of(&dispatch.outcomes, self.kernel.hop_effects());
        dispatch.response.transitions = (!hops.is_empty()).then_some(hops);
        let legs = self.routed_legs(
            dispatch.server_legs,
            dispatch.stateful_leg,
            dispatch.awaiting,
            dispatch.mode,
            already_delivered,
        )?;
        let steps = batch_steps(&dispatch.outcomes);
        Ok(DispatchWire {
            orbital: orbital.to_string(),
            flight: None,
            seed: SeedWire {
                trait_name: dispatch.seed.0,
                event: dispatch.seed.1,
            },
            response: dispatch.response,
            server_legs: legs.server_legs,
            mode: legs.mode,
            already_delivered: legs.already_delivered,
            awaiting: legs.awaiting,
            stateful_leg: legs.stateful_leg,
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
        let _call = self.kernel.host_drain();
        let orbital = &self.owning_orbital(trait_name)?;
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
        self.dispatch_wire(orbital, dispatch)
    }

    /// The host installed a GPU answerer: from now on every `gpu/` ask is held here in ask order and answered
    /// `ServiceDeferred`; the host takes those that may start ([`Self::take_gpu_ask`]), answers each, and dispatches the
    /// completions it gets for an answer ([`Self::gpu_completions`], [`Self::dispatch_held`]).
    pub fn hold_gpu(&self) {
        self.gpu.hold();
    }

    /// The oldest held `gpu/` ask when it may start beside those under way, taken once: `gpu/submit`s overlap, anything
    /// else runs alone (EXEC-GPU-1).
    pub fn take_gpu_ask(&self) -> Option<server::HeldGpuAsk> {
        self.gpu.take_ask()
    }

    /// Take the host's `outcome` for an ask it started, and return the route events that may be dispatched now, in ask
    /// order, each payload held under its ticket: an answer waits for those of the asks before it, and one whose ask has
    /// no route for it gives none.
    pub fn gpu_completions(
        &self,
        ask: &server::HeldGpuAsk,
        outcome: Result<Value, orbital_core_base::os::OsError>,
    ) -> Vec<server::HeldGpuCompletion> {
        self.gpu.completions(&self.kernel, ask, outcome)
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
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.boot_mounts(side)
    }

    /// The kernel's mounts for a client opening `route_path` (EXEC-ENDPOINT-3).
    pub fn page_circuit(&self, page: Option<&str>, route: Option<&str>) -> Result<crate::kernel::page_circuit::PageCircuit, String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.page_circuit(page, route)
    }

    /// The answer to one [`crate::kernel::contract_query::ContractQuery`] about the registered program, as JSON.
    pub fn contract_query(&self, query: crate::kernel::contract_query::ContractQuery) -> Result<serde_json::Value, String> {
        let _call = self.kernel.host_drain();
        self.kernel.contract_query(query)
    }

    pub fn route_mounts(&self, route_path: &str) -> Vec<MountSeed> {
        let _call = self.kernel.host_drain();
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
        let _call = self.kernel.host_drain();
        let mut batch = MountBatch::open(&self.kernel.program_turn(), route, crumb, seeds, entity_id, payload)?;
        if let Some(route) = route {
            batch.announced = self.announce(route, crumb)?;
        }
        while let Some(seed) = batch.take() {
            let wire = self.dispatch(&seed.r#trait, entity_id, seed.event.as_str(), batch.seed_payload.clone());
            batch.landed(seed, wire);
        }
        batch.finish(self)
    }

    /// [`Self::dispatch_route_mount_crumbed`] as messages of the kernel's mailbox, answered through `done`: for a poster
    /// inside a turn, which nothing may wait in.
    pub(crate) fn dispatch_route_mount_later(self: &Arc<Self>, ask: MountAsk<'_>, done: MountWireDone) {
        let MountAsk { route, crumb, seeds, entity_id, payload, op } = ask;
        let embedded = Arc::clone(self);
        let route = route.map(str::to_string);
        let crumb = crumb.map(str::to_string);
        let entity_id = entity_id.map(str::to_string);
        let seeds = seeds.to_vec();
        self.kernel.post_host_run(
            None,
            false,
            Box::new(move |turn| {
                let _op = op.map(|op| turn.enter_op(op));
                let opened = MountBatch::open(turn, route.as_deref(), crumb.as_deref(), &seeds, entity_id.as_deref(), payload);
                let run = match opened {
                    Ok(batch) => MountRun { embedded, batch, op, done },
                    Err(error) => return done(Err(error)),
                };
                match run.batch.route.clone() {
                    Some(route) => run.announce(&route),
                    None => run.next(),
                }
            }),
        );
    }

    /// The legs and hops a mount batch's dispatched seeds owe the host, for every host (EXEC-SEED-2, EXEC-SEED-7, EXEC-DIST-10).
    fn plan_mount(
        &self,
        dispatched: &[(&MountSeed, DispatchWire)],
        route: Option<&str>,
        crumb: Option<&str>,
        entity_id: Option<&str>,
    ) -> Result<MountPlan, String> {
        let mut legs = self.mount_legs(dispatched, entity_id, false)?;
        let mut stateful_legs = self.mount_legs(dispatched, entity_id, true)?;
        // A hop needs the client's session on the host (G-CROSS-706): an orbital the mount seeds no server trait of is
        // mounted with no seeds, so the session opens before the hop arrives. The store kernel's opens below.
        let served = |leg: &EventRequest| self.leg_destination(leg) == LegResidence::Server;
        for hop in self.mount_hops(dispatched.iter().map(|(_, wire)| wire)).into_iter().filter(|hop| served(&hop.leg)) {
            for posted in [&mut legs, &mut stateful_legs] {
                if !posted.iter().any(|group| group.orbital == hop.orbital && served(&group.leg)) {
                    posted.push(self.session_leg(&hop.orbital, entity_id)?);
                }
            }
        }
        if let Some(route) = route {
            let unserved = |posted: &[MountLegWire]| !posted.iter().any(|group| served(&group.leg));
            if unserved(&legs) || unserved(&stateful_legs) {
                let heard = match self.kernel.route_server_mount_listener(route).map_err(|e| e.to_string())? {
                    Some(listener) => Some(listener),
                    None => self.kernel.route_heard_server_emitter(route)?,
                };
                if let Some(server_trait) = heard {
                    let orbital = match self.kernel.lazy_trait_orbital(&server_trait) {
                        Some(unloaded) => unloaded,
                        None => self.owning_orbital(&server_trait)?,
                    };
                    for posted in [&mut legs, &mut stateful_legs] {
                        if unserved(posted) {
                            posted.push(self.route_only_leg(&orbital, route, crumb, entity_id));
                        }
                    }
                }
            }
            for posted in [&mut legs, &mut stateful_legs] {
                if let Some(first) = posted.iter_mut().find(|group| served(&group.leg)) {
                    first.leg.route = Some(route.to_string());
                    first.leg.crumb = crumb.map(str::to_string);
                }
            }
        }
        {
            let mut stored = self.stored.lock();
            for group in legs.iter().chain(&stateful_legs) {
                for seed in &group.seeds {
                    if served(&group.leg) {
                        stored.remove(&seed.trait_name);
                    } else {
                        stored.insert(seed.trait_name.clone());
                    }
                }
            }
        }
        // The kernel that keeps the browser's rows holds a session of its own (EXEC-DIST-19): it opens here too, so the
        // first write of a mounted trait, a tick's included, finds it.
        let stored = if self.browser_store.load(std::sync::atomic::Ordering::SeqCst) { self.kernel.mounted_store_trait()? } else { None };
        if let Some(name) = stored {
            let orbital = self.owning_orbital(&name)?;
            // It names nothing awaiting an INIT: those are the other host's, and no later leg would tell this one they ran.
            let mut leg = self.session_mount(entity_id);
            leg.residence = Some(LegResidence::Browser);
            for posted in [&mut legs, &mut stateful_legs] {
                if !posted.iter().any(|group| group.leg.residence == leg.residence) {
                    posted.push(MountLegWire { orbital: orbital.clone(), seeds: Vec::new(), leg: leg.clone(), already_delivered: Vec::new(), awaiting: Vec::new() });
                }
            }
        }
        // A hop leaves after the mount legs ran every server seed, so it names only what is still awaiting then.
        let turn = self.kernel.program_turn();
        for seed in legs.iter().chain(stateful_legs.iter()).flat_map(|posted| posted.seeds.iter()) {
            turn.release_posted_seed(&seed.trait_name, &seed.event);
        }
        let awaiting = turn.awaiting_init_value();
        let hops = self
            .mount_hops(dispatched.iter().map(|(_, wire)| wire))
            .into_iter()
            .cloned()
            .map(|mut hop| seal_mount_leg(&mut hop.leg, awaiting.clone()).map(|()| hop))
            .collect::<Result<Vec<_>, String>>()?;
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
                let orbital = self.owning_orbital(&seed.r#trait)?;
                self.unflown_wire(&orbital, dispatch.clone()).map(|wire| (seed, wire))
            })
            .collect::<Result<Vec<_>, String>>()?;
        self.plan_mount(&wires, route, crumb, None)
    }

    /// The browser's own `$MOUNT` for `route` (EXEC-SEED-7): every `[client]` route trait that listens folds against its
    /// pre-announce frame, and the legs its cascade owes are posted before the mount's.
    fn announce(&self, route: &str, crumb: Option<&str>) -> Result<Option<DispatchWire>, String> {
        let Some(dispatch) = self
            .kernel
            .program_turn()
            .announce_with_server_leg(route, crumb, Some(&self.client_id))
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let orbital = &self.owning_orbital(&dispatch.seed.0)?;
        self.dispatch_wire(orbital, dispatch).map(Some)
    }

    /// The server hops a mount's seeds owe, in seed order: every leg but a seed's own (P-071, EXEC-DIST-10). The host
    /// runs only the server seeds the mount leg names, so a delivery a browser step made reaches it only as a hop.
    pub fn mount_hops<'w>(&self, wires: impl IntoIterator<Item = &'w DispatchWire>) -> Vec<&'w RoutedLeg> {
        let mut hops = Vec::new();
        for wire in wires {
            hops.extend(wire.server_legs.iter().filter(|routed| !is_seed_leg(wire, &routed.leg)));
        }
        hops
    }

    /// A mount of no seeds: it names `$MOUNT`, since a request that names no event and no route is not a client's to send.
    fn session_mount(&self, entity_id: Option<&str>) -> EventRequest {
        let mut leg = mount_leg_request(Vec::new(), &[], None, entity_id.map(str::to_string), &self.client_id);
        leg.event = crate::effects::response::LifecycleEvent::Mount.as_str().to_string();
        leg
    }

    /// A mount of no seeds into `orbital`: it opens the client's session there and runs nothing.
    fn session_leg(&self, orbital: &str, entity_id: Option<&str>) -> Result<MountLegWire, String> {
        let mut leg = self.session_mount(entity_id);
        seal_mount_leg(&mut leg, self.kernel.program_turn().awaiting_init_value())?;
        Ok(MountLegWire { orbital: orbital.to_string(), seeds: Vec::new(), leg, already_delivered: Vec::new(), awaiting: Vec::new() })
    }

    /// The leg a route posts when its page mounts no trait the server runs but a server trait listens for its `$MOUNT`
    /// (EXEC-SEED-7) or a browser trait of the page listens to a server trait (EXEC-DIST-9): a mount of no traits that
    /// names the route, which records what the client mounted.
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
    ) -> Result<Vec<MountLegWire>, String> {
        fn seed_leg(wire: &DispatchWire) -> Option<&EventRequest> {
            wire.server_legs.iter().find(|routed| is_seed_leg(wire, &routed.leg)).map(|routed| &routed.leg)
        }
        let mut groups: Vec<((&str, LegResidence), Vec<&(&MountSeed, DispatchWire)>)> = Vec::new();
        for item in dispatched {
            let wire = &item.1;
            if seed_leg(wire).is_none() && !(stateful && wire.stateful_leg.is_some()) {
                continue;
            }
            let key = (wire.orbital.as_str(), seed_leg(wire).map_or(LegResidence::Server, |leg| self.leg_destination(leg)));
            match groups.iter_mut().find(|(grouped, _)| *grouped == key) {
                Some((_, group)) => group.push(item),
                None => groups.push((key, vec![item])),
            }
        }
        groups
            .into_iter()
            .map(|((orbital, _), group)| -> Result<MountLegWire, String> {
                let carried: Vec<&EventRequest> = group.iter().filter_map(|(_, wire)| seed_leg(wire)).collect();
                let payload_from = carried
                    .first()
                    .copied()
                    .or_else(|| group.iter().find_map(|(_, wire)| wire.stateful_leg.as_ref().map(|s| &s.leg)));
                let mut already_delivered: Vec<(String, String)> =
                    group.iter().flat_map(|(_, wire)| wire.already_delivered.iter().cloned()).collect();
                already_delivered.sort();
                already_delivered.dedup();
                let awaiting = group
                    .iter()
                    .flat_map(|(_, wire)| match (&wire.stateful_leg, seed_leg(wire).is_none()) {
                        (Some(plain), true) => plain.awaiting.clone(),
                        _ => wire.awaiting.clone(),
                    })
                    .collect();
                let mut leg = mount_leg_request(
                    group.iter().map(|(seed, _)| (*seed).clone()).collect(),
                    &carried,
                    payload_from,
                    entity_id.map(str::to_string),
                    &self.client_id,
                );
                // Every seed has run by now: what the host must still hold is what is left.
                seal_mount_leg(&mut leg, self.kernel.program_turn().awaiting_init_value())?;
                if stateful {
                    leg = self.narrow_leg(leg);
                }
                Ok(MountLegWire {
                    orbital: orbital.to_string(),
                    seeds: group
                        .iter()
                        .map(|(_, wire)| SeedWire { trait_name: wire.seed.trait_name.clone(), event: wire.seed.event.clone() })
                        .collect(),
                    leg,
                    already_delivered,
                    awaiting,
                })
            })
            .collect()
    }

    /// Fold a server response, skipping every `(trait, event)` in `already_delivered`, for a host that posts and folds
    /// synchronously: it has no overlapping dispatch, so the answer ends every flight its dispatches opened. A host
    /// that posts concurrently folds through the client port, which orders the flights.
    pub fn apply_server_response(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
    ) -> Result<AppliedWire, String> {
        let _call = self.kernel.host_drain();
        let mut applied = self.fold_answer(None, Arc::new(response.clone()), Arc::new(already_delivered.clone()), LegResidence::Server, None);
        self.fold_order.end_all();
        if let Ok(applied) = &mut applied {
            applied.resync = applied.resync.take().or_else(|| self.kernel.frames_gap());
        }
        applied
    }

    /// The `framesSince` this client owes now (EXEC-DIST-7): a delta is held behind a gap and no flight is open whose
    /// answer could close it. A host that ends flights itself asks after each [`Self::end_flight`].
    pub fn frames_resync(&self) -> Option<crate::kernel::FramesResync> {
        (!self.fold_order.open_before(None)).then(|| self.kernel.frames_gap()).flatten()
    }

    pub(crate) fn fold_order(&self) -> &Arc<fold_order::FoldOrder> {
        &self.fold_order
    }

    /// Each session record this client holds, as the resync that asks for its frames since the version held.
    pub fn held_frames(&self) -> Vec<crate::kernel::FramesResync> {
        self.kernel.held_frames()
    }

    /// The `$FRAMES` request a resync posts: this client's frames of its session from version `since`, in the frame
    /// protocol this kernel folds.
    pub fn frames_since_leg(&self, since: u64) -> EventRequest {
        let mut leg = EventRequest {
            event: "$FRAMES".to_string(),
            client_id: Some(self.client_id.clone()),
            frames_since: Some(since),
            ..Default::default()
        };
        seal_leg(&mut leg);
        leg
    }

    /// An emit delivered to its declared listeners for a host that folds as it goes (the native client), as
    /// [`Self::apply_server_response`] is for an answer: another client's persist reaches its declared listeners here.
    pub fn apply_peer_emit(&self, emitted: EmittedEvent) -> Result<AppliedWire, String> {
        let _call = self.kernel.host_drain();
        let applied = self.fold_peer_emit(emitted);
        self.fold_order.end_all();
        applied
    }

    /// [`Self::apply_peer_emit`] for the client port, which ends its own flights.
    pub(crate) fn fold_peer_emit(&self, emitted: EmittedEvent) -> Result<AppliedWire, String> {
        let _call = self.kernel.host_drain();
        self.fold_emit(None, emitted, fold_order::EmitOrigin::Peer)
    }

    /// [`Self::apply_origin_emit`] for the client port.
    pub(crate) fn fold_origin_emit(&self, op: Option<crate::kernel::OpId>, emitted: EmittedEvent) -> Result<AppliedWire, String> {
        let _call = self.kernel.host_drain();
        self.fold_emit(op, emitted, fold_order::EmitOrigin::Own)
    }

    /// [`Self::apply_peer_emit`] for a live message of this client's own running call (its emitter's own arm ran as that call's progress dispatch).
    pub fn apply_origin_emit(&self, op: Option<crate::kernel::OpId>, emitted: EmittedEvent) -> Result<AppliedWire, String> {
        let _call = self.kernel.host_drain();
        let applied = self.fold_origin_emit(op, emitted);
        self.fold_order.end_all();
        applied
    }

    /// The mount a reconnecting client posts to rebuild its session (EXEC-DIST-9): `seeds` with the state and the frame this
    /// client acknowledged for each seeded trait as the host trusts them. A trait the client holds nothing for is left out of
    /// the carried copies, so the host runs its lifecycle event from defaults.
    pub fn reseed_leg(&self, seeds: &[MountSeed], entity_id: Option<&str>) -> EventRequest {
        self.reseed_leg_for(seeds, entity_id, false)
    }

    /// [`Self::reseed_leg`] for a host of one topology: a host that holds the circuit state folds only the fields the
    /// browser holds of a carried row (EXEC-DIST-11, G-CROSS-412), so its leg carries no more; a host that carries the
    /// state takes every field. A seed the browser runs itself is neither named nor carried, as in any mount: the host has no
    /// copy of it to rebuild (EXEC-DIST-10).
    pub fn reseed_leg_for(&self, seeds: &[MountSeed], entity_id: Option<&str>, stateful: bool) -> EventRequest {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        let mut traits: Vec<crate::effects::response::TraitFrom> = Vec::new();
        let mut rows = ValueMap::default();
        let hosted: Vec<MountSeed> = seeds
            .iter()
            .filter(|seed| self.kernel.trait_dispatch_mode(&seed.r#trait) != Some(DispatchMode::HybridClientOnly))
            .cloned()
            .collect();
        for seed in &hosted {
            let held = turn.snapshot_trait(&seed.r#trait, entity_id);
            if !held.state.is_empty() {
                traits.push(crate::effects::response::TraitFrom { r#trait: seed.r#trait.clone(), from: held.state, event: None });
            }
            if !held.entity.is_null() {
                rows.insert(seed.r#trait.clone().into(), held.entity);
            }
        }
        let mut leg = EventRequest {
            event: hosted.first().map(|seed| seed.event.as_str().to_string()).unwrap_or_default(),
            entity_id: entity_id.map(str::to_string),
            client_id: Some(self.client_id.clone()),
            mount: Some(hosted),
            traits: (!traits.is_empty()).then_some(traits),
            entity_by_trait: (!rows.is_empty()).then_some(rows),
            ..Default::default()
        };
        if stateful {
            leg = self.narrow_leg(leg);
        }
        seal_leg(&mut leg);
        leg
    }

    /// `leg` with its rows as a host that holds the circuit state folds them: each narrowed to the fields the browser holds
    /// of it, a row narrowed to nothing left out (the host's `seed_leg` skips an empty row). A row the table does not
    /// narrow stays whole.
    fn narrow_leg(&self, mut leg: EventRequest) -> EventRequest {
        leg.entity_by_trait = leg
            .entity_by_trait
            .take()
            .map(|rows| {
                rows.into_iter()
                    .map(|(trait_name, row)| {
                        let held = self.kernel.narrow_to_browser_held(&trait_name, &row);
                        (trait_name, held.unwrap_or(row))
                    })
                    .filter(|(_, row)| row.as_object().is_none_or(|fields| !fields.is_empty()))
                    .collect::<ValueMap>()
            })
            .filter(|rows| !rows.is_empty());
        leg
    }

    /// The leg a client posts of a planned one: shaped by [`Self::stateful_leg`] unless the plan keeps its state, and then,
    /// to a host that holds the circuit state, with only the fields the browser holds in each carried row (EXEC-DIST-11).
    pub fn posted_leg(&self, leg: EventRequest, keeps_state: bool, topology: crate::client::bridge::HostTopology) -> EventRequest {
        match (keeps_state, topology) {
            (false, _) => self.stateful_leg(leg),
            (true, crate::client::bridge::HostTopology::HoldsCircuitState) => self.narrow_leg(leg),
            (true, crate::client::bridge::HostTopology::CarriesCircuitState) => leg,
        }
    }

    /// `leg` as a host that holds the circuit state takes it: no carried states, and only the rows of the `[shared]`
    /// frames its traits read, each narrowed to the fields the browser holds of it (EXEC-DIST-11, G-CROSS-412), since a client-side write into a shared frame is the one piece of state that host lacks.
    pub fn stateful_leg(&self, mut leg: EventRequest) -> EventRequest {
        leg.traits = None;
        if let Some(rows) = leg.entity_by_trait.as_mut() {
            rows.retain(|trait_name, _| self.kernel.reads_shared_frame(trait_name));
        }
        self.narrow_leg(leg)
    }

    /// Fold a server response (an answer or a push), skipping every `(trait, event)` in
    /// `already_delivered`: its delta folds by version into what the client acknowledged. `flight` is the one it answers.
    pub fn apply_server_response_since(
        &self,
        response: &EventResponse,
        already_delivered: &HashSet<(String, String)>,
        flight: Option<u64>,
    ) -> Result<AppliedWire, String> {
        let _call = self.kernel.host_drain();
        self.fold_answer(None, Arc::new(response.clone()), Arc::new(already_delivered.clone()), LegResidence::Server, flight)
    }

    /// `answer` as it may still land: without what it says for a trait whose visit ended since `flight` opened.
    pub(crate) fn answer_in_visit(&self, answer: &Arc<EventResponse>, flight: Option<u64>) -> Arc<EventResponse> {
        self.kernel.program_turn().without_left_visits(answer, flight).map_or_else(|| Arc::clone(answer), Arc::new)
    }

    /// [`Self::apply_server_response_since`] for a caller that hands the answer over: the fold is messages of the
    /// program: its rows and states land, its deliveries run (and may park), then its wire is read. `from` is the kernel that answered ([`Self::leg_destination`]), `flight` the one the answer settles.
    pub(crate) fn fold_answer(
        &self,
        op: Option<crate::kernel::OpId>,
        response: Arc<EventResponse>,
        already_delivered: Arc<HashSet<(String, String)>>,
        from: LegResidence,
        flight: Option<u64>,
    ) -> Result<AppliedWire, String> {
        let folding = Arc::new(self.folding());
        let finishing = Arc::clone(&folding);
        let turn = self.kernel.program_turn();
        let _op = op.map(|op| turn.enter_op(op));
        turn.fold(
            move |turn| folding.begin_answer(turn, response, &already_delivered, from, flight),
            move |turn, begun, outcomes| Ok(finishing.finish_answer(turn, begun, outcomes, flight)),
        )
        .map_err(|e| e.to_string())?
    }

    fn fold_emit(&self, op: Option<crate::kernel::OpId>, emitted: EmittedEvent, origin: fold_order::EmitOrigin) -> Result<AppliedWire, String> {
        let folding = self.folding();
        let turn = self.kernel.program_turn();
        let _op = op.map(|op| turn.enter_op(op));
        let emitter_ran = matches!(origin, fold_order::EmitOrigin::Own);
        turn.fold(
            move |turn| Ok((turn.emit_deliveries(&emitted, emitter_ran)?, ())),
            move |turn, (), outcomes| Ok(folding.finish_emit(turn, outcomes, origin)),
        )
        .map_err(|e| e.to_string())?
    }

    /// [`Self::fold_answer`] for the client port, which never waits: the slot fills when the fold's run has ended.
    pub(crate) fn fold_answer_later(
        &self,
        op: Option<crate::kernel::OpId>,
        response: Arc<EventResponse>,
        already_delivered: Arc<HashSet<(String, String)>>,
        from: LegResidence,
        flight: Option<u64>,
    ) -> FoldSlot {
        let folding = Arc::new(self.folding());
        let finishing = Arc::clone(&folding);
        self.fold_into_slot(
            op,
            move |turn| folding.begin_answer(turn, response, &already_delivered, from, flight),
            move |turn, begun, outcomes| Ok(finishing.finish_answer(turn, begun, outcomes, flight)),
        )
    }

    /// [`Self::fold_emit`] for the client port.
    pub(crate) fn fold_emit_later(&self, op: Option<crate::kernel::OpId>, emitted: EmittedEvent, origin: fold_order::EmitOrigin) -> FoldSlot {
        let folding = self.folding();
        let emitter_ran = matches!(origin, fold_order::EmitOrigin::Own);
        self.fold_into_slot(
            op,
            move |turn| Ok((turn.emit_deliveries(&emitted, emitter_ran)?, ())),
            move |turn, (), outcomes| Ok(folding.finish_emit(turn, outcomes, origin)),
        )
    }

    /// Run what of the fold can run now; a fold that parks fills the slot from a later drain.
    fn fold_into_slot<K: Send + 'static>(
        &self,
        op: Option<crate::kernel::OpId>,
        begin: impl for<'t> FnOnce(&crate::kernel::Turn<'t>) -> Result<(crate::kernel::FoldDeliveries, K), crate::kernel::KernelError> + Send + 'static,
        finish: impl for<'t> FnOnce(&crate::kernel::Turn<'t>, K, Vec<(String, ProcessEventResult)>) -> Result<Result<AppliedWire, String>, crate::kernel::KernelError> + Send + 'static,
    ) -> FoldSlot {
        let _call = self.kernel.host_drain();
        let slot = FoldSlot::default();
        let landing = Landing(Arc::clone(&slot));
        self.kernel.fold_later(op, begin, finish, Box::new(move |wire| landing.land(wire.map_err(|e| e.to_string()).and_then(|wire| wire))));
        self.kernel.settle_host_work();
        slot
    }

    fn folding(&self) -> Folding {
        Folding {
            trait_owners: Arc::clone(&self.trait_owners),
            fold_order: Arc::clone(&self.fold_order),
            client_id: self.client_id.clone(),
        }
    }

    /// Open a flight for work the kernel did not wire (a dispatch the host ran on its own, a frame's browser leg).
    pub fn open_flight(&self) -> u64 {
        self.fold_order.open()
    }

    /// `flight` is done (its answers are folded, or the host gave up on them): the next flight's answers may fold.
    pub fn end_flight(&self, flight: u64) -> bool {
        self.fold_order.end(flight)
    }

    /// What a painter at version `since` of this kernel's frames is missing: nothing when current, else the snapshot.
    pub fn frames_since(&self, since: u64) -> Result<crate::effects::FrameDelta, String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.frames_since(since).ok_or_else(|| "this kernel keeps no frame record".to_string())
    }

    /// One frame a host draws, at monotonic `now_ms`: every due tick runs at most once, the `"frame"` ones each time.
    /// `None` when nothing fired and nothing failed.
    pub fn frame(&self, now_ms: u64) -> Result<Option<FrameWire>, String> {
        let _call = self.kernel.host_drain();
        Ok(self
            .frame_with(now_ms, true, |orbital, dispatch| self.dispatch_wire(orbital, dispatch), |wire| &mut wire.response)?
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
        self.kernel.next_tick_in_ms(now_ms)
    }

    /// [`Self::next_wake_in_ms`] for a host that draws pictures (EXEC-TICK-11).
    pub fn next_wake(&self, now_ms: u64) -> crate::tick_clock::NextDue {
        self.kernel.next_tick(now_ms)
    }

    /// [`Self::frame`] for the client role: the emit cascades stay [`ClientDispatch`]es, which the client kernel posts
    /// and folds itself (no wire flight is opened).
    pub fn frame_client(&self, now_ms: u64, picture: bool) -> Result<Option<FrameParts<(String, ClientDispatch)>>, String> {
        let _call = self.kernel.host_drain();
        self.frame_with(now_ms, picture, |orbital, dispatch| Ok((orbital.to_string(), dispatch)), |(_, dispatch)| &mut dispatch.response)
    }

    fn frame_with<D>(
        &self,
        now_ms: u64,
        picture: bool,
        mut wrap: impl FnMut(&str, ClientDispatch) -> Result<D, String>,
        response_of: impl Fn(&mut D) -> &mut EventResponse,
    ) -> Result<Option<FrameParts<D>>, String> {
        let turn = self.kernel.program_turn();
        let due = self.kernel.ticks_due(now_ms, picture, || Calendar::at(self.kernel.clock_now() as i64));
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
        let owners = self.trait_owners();
        for crate::tick_clock::TickRef { trait_name, tick } in due {
            let orbital = owners.owning_orbital(&trait_name)?;
            // Each firing begins an operation of its own.
            let _op = self.kernel.root_op().map(|op| turn.enter_op(op));
            if self.kernel.is_armed_tick(&tick) {
                // An armed event is this browser's own dispatch, so it reads what the frame's earlier ticks wrote.
                if sealed < outcomes.len() {
                    let mut own = EventResponse::default();
                    turn.seal_outcomes(&mut own, &outcomes[sealed..], None, false);
                    sealed = outcomes.len();
                    if let Some(delta) = own.frames {
                        absorb(&mut frames, delta);
                    }
                }
                match turn.dispatch_armed_events(orbital, &trait_name, &tick, Some(&self.client_id)) {
                    Ok(done) => {
                        if !done.is_empty() {
                            fired.entry(orbital.to_string()).or_default().push(FiredTick { trait_name: trait_name.to_string(), tick: tick.to_string() });
                        }
                        for dispatched in done {
                            let wrapped = dispatched.map_err(|e| e.to_string()).and_then(|dispatch| {
                                if let Some(delta) = dispatch.response.frames.clone() {
                                    absorb(&mut frames, delta);
                                }
                                wrap(orbital, dispatch)
                            });
                            match wrapped {
                                Ok(dispatch) => {
                                    dispatch_tick_at.push(outcomes.len());
                                    dispatches.push((trait_name.to_string(), dispatch));
                                }
                                Err(e) => errors.push(format!("tick {trait_name}.{tick}: {e}")),
                            }
                        }
                    }
                    Err(e) => errors.push(format!("tick {trait_name}.{tick}: {e}")),
                }
                continue;
            }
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
                    outcomes.push((trait_name.to_string(), dispatched.outcome));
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
                                match wrap(orbital, emit.dispatch) {
                                    Ok(dispatch) => {
                                        dispatch_tick_at.push(at);
                                        dispatches.push((trait_name.to_string(), dispatch));
                                    }
                                    Err(e) => errors.push(format!("tick {trait_name}.{tick}: {e}")),
                                }
                            }
                        }
                        Err(e) => errors.push(format!("tick {trait_name}.{tick}: {e}")),
                    }
                    let entry = FiredTick { trait_name: trait_name.to_string(), tick: tick.to_string() };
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
        let mut response = EventResponse::from_frame_results(&outcomes);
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
        self.kernel.tick_pause();
    }

    /// Restart the tick clock; the paused span is never counted.
    pub fn frame_resume(&self) {
        self.kernel.tick_resume();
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
    pub fn trait_config(&self, trait_name: &str) -> Result<TraitConfigWire, String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn
            .trait_config(trait_name)
            .map_err(|e| e.to_string())?
            .map(TraitConfigWire)
            .ok_or_else(|| format!("trait config: '{trait_name}' is not a registered trait"))
    }

    /// The `@user` the kernel binds for this client's session ([`crate::kernel::Turn::session_viewer`]): an error when it
    /// cannot be read, never an absent viewer. `signed_in` says whether that session is bound to a subject.
    pub fn session_viewer(&self) -> Result<crate::kernel::SessionViewerWire, String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.session_viewer_wire().map_err(|e| e.to_string())
    }

    /// How many `(trait, tick)` pairs the schema declares.
    pub fn tick_count(&self) -> usize {
        self.kernel.browser_tick_count()
    }

    /// The state a trait instance holds: its current one, or its initial one while nothing has touched it (as after a
    /// mount restarts it); `""` for a trait the program does not declare.
    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn
            .held_states(&[trait_name.to_string()], entity_id)
            .remove(trait_name)
            .unwrap_or_default()
    }

    /// Every unambiguous trait's state plus the resolved theme, canvas theme and motion.
    pub fn snapshot(&self) -> SnapshotWire {
        let _call = self.kernel.host_drain();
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
        let _call = self.kernel.host_drain();
        self.kernel.set_theme_mode(mode);
    }

    /// The page's locale `i18n/t` paints in when a dispatch names none; the program carries its own messages.
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), crate::kernel::KernelError> {
        let _call = self.kernel.host_drain();
        self.kernel.set_viewer_locale(locale)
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
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.resolve_rows(reference)
    }

    /// Seed `entity_type` rows into the entity cache; each row's own `id` is honored, and a blank stamp or default is
    /// set as a create sets it (EXEC-DATA-1).
    pub fn seed(&self, entity_type: &str, rows: Vec<Value>) -> Result<(), String> {
        let _call = self.kernel.host_drain();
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
    pub fn remount(&self, traits: Vec<String>) -> Result<Vec<Left>, String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        let listed = self.kernel.dispatch_kernel_mounts();
        // Refused before anything is released.
        self.owned_traits(&listed)?;
        self.owned_traits(&traits)?;
        self.kernel.release_client(&self.client_id);
        self.record_page_mount(&listed)?;
        self.record_page_mount(&traits)?;
        turn.remount_traits(traits.clone());
        let mut entered = self.entered.lock();
        let gone: Vec<(String, String)> = std::mem::take(&mut *entered).into_iter().filter(|(name, _)| !traits.contains(name)).collect();
        turn.end_visits(&gone.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>());
        Ok(self.release_legs(gone))
    }

    /// The page identified by `mount_key` now holds `traits`, opened at `route_path` (`None`: no route, nothing seeded).
    /// A key other than the one held is a new mount: [`Self::remount`] first, so every trait enters afresh and the old
    /// page's traits that are gone leave. Otherwise the traits not entered yet are added to the mount and answered with the
    /// seeds the kernel mounts them by (route order, a child awaiting its composer left out), and the traits entered
    /// earlier that are no longer in the set leave. Every leave carries the leg that releases the trait on its host.
    /// A key re-entered right after [`Self::leave`] with no other page between is the same mount continuing: the traits it
    /// had entered are entered again as they stood, without their seeds, so nothing starts over and a lifecycle event never runs twice for one mount.
    /// A page entered under another bound locale than the one it was mounted under is a new mount (EXEC-SEED-9).
    pub fn enter(&self, route_path: Option<&str>, mount_key: &str, traits: Vec<String>) -> Result<Entered, String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        let keyed = match turn.session_locale() {
            Some(locale) => format!("{mount_key}{LOCALE_MOUNT_MARK}{locale}"),
            None => mount_key.to_string(),
        };
        let mount_key = keyed.as_str();
        let mut owned = Vec::with_capacity(traits.len());
        for name in &traits {
            owned.push((name.clone(), self.owning_orbital(name)?));
        }
        let resumed = match self.departed.lock().take() {
            Some((key, held)) if key == mount_key => held,
            Some((_, held)) => {
                turn.end_visits(&held.into_keys().filter(|name| !traits.contains(name)).collect::<Vec<_>>());
                std::collections::BTreeMap::new()
            }
            None => std::collections::BTreeMap::new(),
        };
        let resumed: Vec<String> = resumed.into_keys().filter(|name| traits.contains(name)).collect();
        let fresh = self.mount_key.lock().replace(mount_key.to_string()).as_deref() != Some(mount_key);
        let mut left = if fresh && resumed.is_empty() { self.remount(traits.clone())? } else { Vec::new() };
        if !resumed.is_empty() {
            self.record_page_mount(&resumed)?;
            self.entered.lock().extend(owned.iter().filter(|(name, _)| resumed.contains(name)).cloned());
        }
        let (entering, leaving) = {
            let mut entered = self.entered.lock();
            let leaving: Vec<(String, String)> =
                entered.iter().filter(|(name, _)| !traits.contains(name)).map(|(name, orbital)| (name.clone(), orbital.clone())).collect();
            let entering: Vec<String> = traits.iter().filter(|name| !entered.contains_key(*name)).cloned().collect();
            entered.extend(owned);
            (entering, leaving)
        };
        turn.end_visits(&leaving.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>());
        left.extend(self.unmount_owned(leaving));
        if !entering.is_empty() {
            self.mount(entering.clone())?;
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
                    record.mounted.push(crate::client::bridge::MountedOrbital { orbital, seeds: Vec::new(), payload: None });
                    record.mounted.len() - 1
                }
            };
            let entry = &mut record.mounted[at];
            if !entry.seeds.iter().any(|kept| kept.r#trait == seed.r#trait) {
                entry.seeds.push(seed.clone());
            }
            entry.payload = Some(payload.clone()).filter(|payload| !payload.is_null());
        }
        Ok(())
    }

    /// What this client mounted and last opened ([`Self::record_mounted`]).
    pub fn reseed_record(&self) -> crate::client::bridge::ReseedRecord {
        self.reseed.lock().clone()
    }

    /// Every trait the page entered leaves (the page closes): the legs that release them on their hosts.
    pub fn leave(&self) -> Vec<Left> {
        let _call = self.kernel.host_drain();
        let key = self.mount_key.lock().take();
        let held = self.entered.lock().clone();
        *self.departed.lock() = key.map(|key| (key, held));
        let all: Vec<(String, String)> = self.entered.lock().iter().map(|(name, orbital)| (name.clone(), orbital.clone())).collect();
        self.unmount_owned(all)
    }

    /// [`Self::leave`] for the page entered under `mount_key` only: a page that closes after the next page of the same
    /// kernel entered (one kernel per program, its lazy pages loaded into it) already left then, and leaves nothing.
    pub fn leave_mount(&self, mount_key: &str) -> Vec<Left> {
        let _call = self.kernel.host_drain();
        let held = self.mount_key.lock().clone();
        let page = held.as_deref().map(|held| held.split_once(LOCALE_MOUNT_MARK).map_or(held, |(page, _)| page));
        if page != Some(mount_key) {
            return Vec::new();
        }
        self.leave()
    }

    /// One leg per orbital and kernel that mounted its traits, in the order its first trait left, releasing every
    /// `(trait, orbital)` of it.
    fn release_legs(&self, left: impl IntoIterator<Item = (String, String)>) -> Vec<Left> {
        let mut by_orbital: Vec<((String, LegResidence), Vec<String>)> = Vec::new();
        let stored = self.stored.lock();
        for (name, orbital) in left {
            let key = (orbital, if stored.contains(&name) { LegResidence::Browser } else { LegResidence::Server });
            match by_orbital.iter_mut().find(|(grouped, _)| *grouped == key) {
                Some((_, names)) => names.push(name),
                None => by_orbital.push((key, vec![name])),
            }
        }
        by_orbital.into_iter().map(|((orbital, at), names)| self.unmount_leg(orbital, at, names)).collect()
    }

    fn unmount_leg(&self, orbital: String, at: LegResidence, traits: Vec<String>) -> Left {
        let leg = EventRequest {
            event: orbital_core_base::bus_event::UNMOUNT_EVENT.to_string(),
            unmount: Some(traits.clone()),
            residence: stated(at),
            client_id: Some(self.client_id.clone()),
            ..Default::default()
        };
        Left { orbital, traits, leg }
    }

    /// Each of `traits` with its owning orbital; an unknown or ambiguous name refuses them all (EXEC-BOUND-2).
    fn owned_traits(&self, traits: &[String]) -> Result<Vec<(String, String)>, String> {
        traits.iter().map(|name| self.owning_orbital(name).map(|orbital| (name.clone(), orbital))).collect()
    }

    /// The kernel's mount ledger holds `traits` for this client: the one record its ticks and its wake read (EXEC-TICK-6).
    fn record_page_mount(&self, traits: &[String]) -> Result<(), String> {
        for (name, orbital) in self.owned_traits(traits)? {
            self.kernel.mount_client(&self.client_id, &orbital, [name]);
        }
        Ok(())
    }

    /// Add traits to the current mount without dropping those already mounted.
    pub fn mount(&self, traits: Vec<String>) -> Result<(), String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        self.record_page_mount(&traits)?;
        turn.mount_traits(traits);
        Ok(())
    }

    /// Traits leaving the mount: their ticks stop and nothing stays held for them. The answer is the legs that release
    /// the traits the page had entered on their hosts.
    pub fn unmount(&self, traits: Vec<String>) -> Result<Vec<Left>, String> {
        let _call = self.kernel.host_drain();
        Ok(self.unmount_owned(self.owned_traits(&traits)?))
    }

    fn unmount_owned(&self, traits: Vec<(String, String)>) -> Vec<Left> {
        let turn = self.kernel.program_turn();
        for (name, orbital) in &traits {
            self.kernel.unmount_client(&self.client_id, orbital, [name.as_str()]);
        }
        let names: Vec<String> = traits.into_iter().map(|(name, _)| name).collect();
        let left = {
            let mut entered = self.entered.lock();
            names.iter().filter_map(|name| entered.remove_entry(name)).collect::<Vec<_>>()
        };
        turn.unmount_traits(names);
        self.release_legs(left)
    }

    /// The host's report of whether `trait_name`'s rendered output is on screen (its `[visible]` ticks).
    pub fn set_trait_on_screen(&self, trait_name: &str, on_screen: bool) {
        let _call = self.kernel.host_drain();
        self.kernel.set_on_screen(trait_name, on_screen);
    }

    /// The host's report that its viewer is away (the page is hidden) or back (EXEC-TICK-4, [`TickClock::set_away`]).
    pub fn set_away(&self, away: bool) {
        let _call = self.kernel.host_drain();
        self.kernel.set_away(away);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    fn ticking() -> EmbeddedKernel {
        let tick = |name: &str, visible: bool| serde_json::json!({ "name": name, "interval": 100, "whileVisible": visible, "effects": [["set", "@entity.n", 1]] });
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "traits": [{
                    "name": "A", "linkedEntity": "E", "dispatch": "client",
                    "stateMachine": { "states": [{ "name": "on", "isInitial": true }], "transitions": [] },
                    "ticks": [tick("seen", true), tick("beat", false)]
                }]
            }]
        }))
        .unwrap();
        EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap()
    }

    fn fired_at(embedded: &EmbeddedKernel, now_ms: u64) -> Vec<String> {
        embedded.frame(now_ms).unwrap().map_or_else(Vec::new, |frame| frame.fired.into_values().flatten().map(|fired| fired.tick).collect())
    }

    #[test]
    fn away_skips_a_visible_interval_tick_and_back_resumes_without_a_burst() {
        let embedded = ticking();
        embedded.remount(vec!["A".to_string()]).unwrap();
        fired_at(&embedded, 0);
        embedded.set_away(true);
        assert_eq!(fired_at(&embedded, 100), ["beat"]);
        embedded.set_away(false);
        assert_eq!(fired_at(&embedded, 10_000), ["beat"], "the beats of the away span are dropped");
        assert_eq!(fired_at(&embedded, 10_100), ["seen", "beat"]);
    }

    #[test]
    fn control_a_present_viewer_fires_both_ticks() {
        let embedded = ticking();
        embedded.remount(vec!["A".to_string()]).unwrap();
        fired_at(&embedded, 0);
        assert_eq!(fired_at(&embedded, 100), ["seen", "beat"]);
    }

    fn routed(embedded: &EmbeddedKernel, target: Option<&str>) -> Result<Vec<String>, String> {
        let leg = EventRequest { event: "GO".to_string(), target_trait: target.map(str::to_string), ..Default::default() };
        let stateful = crate::kernel::StatefulLeg { leg: leg.clone(), awaiting: Vec::new() };
        let hop = embedded.routed_legs(vec![leg], None, Vec::new(), DispatchMode::HybridClientOnly, Vec::new());
        let carried = embedded.routed_legs(Vec::new(), Some(stateful), Vec::new(), DispatchMode::HybridClientOnly, Vec::new());
        match (hop, carried) {
            (Ok(hop), Ok(carried)) => Ok(hop.server_legs.into_iter().map(|l| l.orbital).chain(carried.stateful_leg.map(|l| l.orbital)).collect()),
            (Err(hop), Err(carried)) => {
                assert_eq!(hop, carried);
                Err(hop)
            }
            (hop, carried) => panic!("the two leg kinds disagree: {:?} / {:?}", hop.err(), carried.err()),
        }
    }

    #[test]
    fn a_leg_with_no_target_trait_is_refused_naming_the_field() {
        assert_eq!(routed(&ticking(), None), Err("leg GO names no target_trait".to_string()));
    }

    #[test]
    fn control_a_leg_with_a_target_trait_is_routed_to_its_orbital() {
        assert_eq!(routed(&ticking(), Some("A")), Ok(vec!["Main".to_string(), "Main".to_string()]));
    }

    fn awaiting(sidecar: serde_json::Value) -> Value {
        from_json_value(&serde_json::json!({ "_awaitingInit": sidecar })).unwrap()
    }

    #[test]
    fn a_client_mount_whose_awaiting_sidecar_is_malformed_is_refused() {
        let embedded = Arc::new(ticking());
        let refusal = "`_awaitingInit` is a list of trait names";
        for sidecar in [serde_json::json!("A"), serde_json::json!(["A", 1])] {
            assert_eq!(embedded.dispatch_mount(&[], None, awaiting(sidecar.clone())).err().as_deref(), Some(refusal));
            let (heard, hearing) = std::sync::mpsc::channel();
            embedded.dispatch_route_mount_later(MountAsk { route: None, crumb: None, seeds: &[], entity_id: None, payload: awaiting(sidecar), op: None }, Box::new(move |wire| {
                let _ = heard.send(wire.err());
            }));
            embedded.kernel.settle_host_work();
            assert_eq!(hearing.recv_timeout(std::time::Duration::from_secs(5)).unwrap().as_deref(), Some(refusal));
        }
    }

    #[test]
    fn control_a_client_mount_with_a_list_of_trait_names_runs() {
        assert!(ticking().dispatch_mount(&[], None, awaiting(serde_json::json!(["A"]))).is_ok());
    }

    #[test]
    fn a_mount_leg_whose_payload_is_not_a_record_refuses_to_drop_the_awaiting_traits() {
        let mut leg = EventRequest { event: "GO".to_string(), payload: Some(Value::string("raw".to_string())), ..Default::default() };
        let names = Value::Array(vec![Value::string("A".to_string())].into());
        assert!(seal_mount_leg(&mut leg, names).is_err());
    }

    #[test]
    fn control_a_mount_leg_with_no_payload_carries_the_awaiting_traits() {
        let mut leg = EventRequest { event: "GO".to_string(), ..Default::default() };
        seal_mount_leg(&mut leg, Value::Array(vec![Value::string("A".to_string())].into())).unwrap();
        assert!(leg.payload.unwrap().get_path("_awaitingInit").is_some());
    }

    #[test]
    fn a_failed_guest_route_mount_finishes_in_a_guest_message() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "guest",
            "typeContractVersion": 1,
            "orbitals": [{ "name": "Guest", "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] }]
        }))
        .unwrap();
        let embedded = Arc::new(EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap());
        let (heard, hearing) = std::sync::mpsc::channel();
        let run = MountRun {
            embedded: Arc::clone(&embedded),
            batch: MountBatch::open(&embedded.kernel.program_turn(), None, None, &[], None, Value::Null).unwrap(),
            op: None,
            done: Box::new(move |wire| {
                let _ = heard.send(wire.map(|wire| wire.failed.map(|failed| failed.message)));
            }),
        };
        run.fail(MountSeed { r#trait: "Lister".to_string(), event: crate::effects::response::LifecycleEvent::Init }, "boom".to_string());
        assert!(hearing.try_recv().is_err(), "the failure finished on the thread that heard it");
        embedded.kernel.settle_host_work();
        assert_eq!(hearing.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), Ok(Some("boom".to_string())));
    }

    fn listing() -> EmbeddedKernel {
        let lister = |name: &str| serde_json::json!({
            "name": name, "linkedEntity": "Item",
            "stateMachine": {
                "states": [{ "name": "on", "isInitial": true }],
                "events": [{ "key": "INIT", "name": "INIT" }],
                "transitions": [{ "from": "on", "to": "on", "event": "INIT", "effects": [["fetch", "Item"]] }]
            }
        });
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Item", "persistence": "persistent", "collection": "items", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [lister("A"), lister("B")]
            }]
        }))
        .unwrap();
        EmbeddedKernel::new(schema, "c1", crate::support::SCHEDULER).unwrap()
    }

    #[test]
    fn both_mount_entries_give_the_same_legs_for_the_same_batch() {
        let seeds: Vec<MountSeed> = ["A", "B"]
            .into_iter()
            .map(|name| MountSeed { r#trait: name.to_string(), event: crate::effects::response::LifecycleEvent::Init })
            .collect();
        let legs = |wire: &MountWire| serde_json::to_value((&wire.legs, &wire.stateful_legs, &wire.hops)).unwrap();
        let here = listing().dispatch_mount(&seeds, None, Value::Null).unwrap();
        assert!(!here.legs.is_empty(), "the batch posts nothing to compare");
        let embedded = Arc::new(listing());
        let (heard, hearing) = std::sync::mpsc::channel();
        embedded.dispatch_route_mount_later(MountAsk { route: None, crumb: None, seeds: &seeds, entity_id: None, payload: Value::Null, op: None }, Box::new(move |wire| {
            let _ = heard.send(wire);
        }));
        embedded.kernel.settle_host_work();
        let later = hearing.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(legs(&later), legs(&here));
    }

    fn painted_for(embedded: &EmbeddedKernel, names: &[&str]) -> (Vec<String>, Vec<String>) {
        let paints: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({ "traitName": name, "effect": ["render-ui", "main", { "type": "box" }] }))
            .collect();
        let response: EventResponse = from_json_value(&serde_json::json!({
            "success": true, "transitioned": true, "states": {}, "emittedEvents": [], "clientEffectsByTrait": paints
        }))
        .unwrap();
        let applied = embedded.apply_server_response(&response, &HashSet::new()).unwrap();
        let of = |paints: &[ClientEffectByTrait]| paints.iter().map(|paint| paint.trait_name.clone()).collect::<Vec<_>>();
        (of(&applied.host_paints), of(applied.response.client_effects_by_trait.as_deref().unwrap_or_default()))
    }

    #[test]
    fn a_fold_hands_the_host_only_the_paints_of_traits_this_client_mounted() {
        let embedded = listing();
        embedded.remount(vec!["A".to_string()]).unwrap();
        let (host, merged) = painted_for(&embedded, &["A", "B"]);
        assert_eq!(host, ["A"]);
        assert!(!merged.contains(&"B".to_string()));
    }

    #[test]
    fn control_a_fold_keeps_every_paint_of_a_client_that_mounted_nothing() {
        assert_eq!(painted_for(&listing(), &["A", "B"]).0, ["A", "B"]);
    }

    #[test]
    fn the_session_viewer_is_the_user_the_kernel_binds() {
        let embedded = listing();
        let user: Value = from_json_value(&serde_json::json!({ "id": "u1" })).unwrap();
        assert!(embedded.seed_cached_identity(&crate::effects::frame_delta::FrameIdentity { user: Some(user) }));
        assert_eq!(embedded.session_viewer().unwrap().user.get("id"), Some(&Value::string("u1".to_string())));
    }

    #[test]
    fn a_signed_out_session_viewer_is_named_not_signed_in() {
        let viewer = listing().session_viewer().unwrap();
        assert_eq!(viewer.user.get("id"), Some(&Value::string("anonymous".to_string())));
        assert!(viewer.user.get("signedIn").is_none(), "the fact is not part of `@user`");
        assert_eq!(serde_json::to_value(&viewer).unwrap()["signedIn"], serde_json::json!(false));
    }

    #[test]
    fn control_a_signed_in_session_viewer_is_named_signed_in() {
        let embedded = listing();
        let user: Value = from_json_value(&serde_json::json!({ "id": "anonymous" })).unwrap();
        assert!(embedded.seed_cached_identity(&crate::effects::frame_delta::FrameIdentity { user: Some(user) }));
        assert!(embedded.session_viewer().unwrap().signed_in, "a bound subject is signed in, whatever its id");
    }

    #[test]
    fn a_trait_config_answers_the_knob_map_and_refuses_an_unknown_trait() {
        let embedded = listing();
        assert_eq!(serde_json::to_value(embedded.trait_config("A").unwrap()).unwrap(), serde_json::json!({}));
        assert!(embedded.trait_config("Nope").is_err());
    }

    #[test]
    fn mounting_an_unknown_trait_is_refused_by_name() {
        let embedded = listing();
        embedded.mount(vec!["A".to_string()]).unwrap();
        let unknown = || vec!["Nope".to_string()];
        assert!(embedded.mount(unknown()).unwrap_err().contains("Nope"));
        assert!(embedded.unmount(unknown()).unwrap_err().contains("Nope"));
        assert!(embedded.remount(unknown()).unwrap_err().contains("Nope"));
        assert!(embedded.kernel.trait_mounted("A"), "a refused remount releases nothing");
    }

    #[test]
    fn control_mounting_a_declared_trait_is_held_and_released() {
        let embedded = listing();
        embedded.mount(vec!["A".to_string()]).unwrap();
        assert!(embedded.kernel.trait_mounted("A"));
        embedded.unmount(vec!["A".to_string()]).unwrap();
        assert!(!embedded.kernel.trait_mounted("A"));
    }

    fn painting(name: &str, children: &[&str]) -> TraitDefinition {
        let refs: Vec<String> = children.iter().map(|child| format!("@trait.{child}")).collect();
        from_json_value(&serde_json::json!({
            "name": name,
            "stateMachine": {
                "states": [{ "name": "on", "isInitial": true }],
                "transitions": [{ "from": "on", "to": "on", "event": "INIT", "effects": [["render-ui", "main", { "type": "box", "children": refs }]] }]
            }
        }))
        .unwrap()
    }

    #[test]
    fn the_embedded_refs_door_answers_what_registration_reads_two_levels_deep() {
        let traits = [painting("A", &["B", "A"]), painting("B", &["C"]), painting("C", &[])];
        let answered = embedded_trait_refs(&traits).unwrap();
        let internal: Vec<Vec<String>> = traits.iter().map(|def| orbital_core_base::schema::embedded_trait_refs(def).unwrap()).collect();
        assert_eq!(answered, internal);
        assert_eq!(answered, [vec!["B".to_string()], vec!["C".to_string()], Vec::new()]);
    }

    #[test]
    fn control_traits_with_no_embed_answer_no_refs() {
        let answered = embedded_trait_refs(&[painting("A", &[]), painting("B", &[])]).unwrap();
        assert_eq!(answered, [Vec::<String>::new(), Vec::new()]);
    }

    #[test]
    fn a_hook_on_the_embedded_kernel_hears_an_answer_landing() {
        let embedded = ticking();
        let (woke, heard) = std::sync::mpsc::channel();
        embedded.on_landed(Arc::new(move || {
            let _ = woke.send(());
        }));
        assert!(heard.try_recv().is_err(), "registering wakes nobody");
        std::thread::scope(|answering| {
            answering.spawn(|| embedded.kernel.post_host_run(None, false, Box::new(|_| {})));
        });
        assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(5)), Ok(()));
    }
}
