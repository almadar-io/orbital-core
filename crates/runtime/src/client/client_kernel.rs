//! Client-role kernel: one in-process `RuntimeKernel` (Client env) and its one `ServerLegCollector`, driven through
//! [`ClientPort`]: a host posts messages in and does the I/O the port hands out. Nothing here waits for an answer
//! (EXEC-CONC-9a). `KernelBridge` (`bridge.rs`, Server env) is the separate in-process host.
//!
//! Mode semantics (the ONE rule, `crate::DispatchMode::compute`, the trait's declared `dispatch`). The browser steps
//! only `[client]` traits; a server trait's state lives on the server and reaches this kernel as frames, painted as
//! received (EXEC-DIST-7):
//! - `HybridClientOnly` (`[client]` trait): the seed's own effects never post (`orbital-core`
//!   drops a bug-case leg and logs an error). A leg that remains belongs to a downstream
//!   listener that needs the server, and is posted and folded like a server trait's.
//! - `PersistedAwaited` (everything else): nothing runs here; the event is posted as a leg and the
//!   host's answer is folded (`apply_server_response`) before the input is done.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::client::bridge::{seed_into, seed_trait_into, ByTopology, HostTopology, PlannedDispatch, PlannedLeg, ServerBridge};
use crate::client::http::BridgeError;
use crate::effects::response::{EventResponse, LegResidence};
use crate::embed::wire::{MountLegWire, RoutedLeg};
use crate::embed::fold_order::{EmitOrigin, FoldOrder};
use crate::embed::wire::AppliedWire;
use crate::embed::{EmbeddedKernel, FoldSlot};
use crate::kernel::hop::{DeclaredByRef, DeclaredKind, HopFacts};
use crate::kernel::{ClientDispatch, HopKind, HopOutcome, HopProcess, HopReason, OpId, TraitSnapshot};
use orbital_core_base::dispatch_mode::DispatchMode;
use orbital_core_base::schema::types::{OrbitalSchema, ProgramTrace};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Where a dispatch begun as messages leaves what its last one made.
type BeginSlot = Arc<Mutex<Option<Result<ClientDispatch, String>>>>;

/// Fills its slot once; dropped with its dispatch unfinished, it says so.
struct BeginLanding(BeginSlot);

impl BeginLanding {
    fn land(self, ran: Result<ClientDispatch, String>) {
        *self.0.lock() = Some(ran);
    }
}

impl Drop for BeginLanding {
    fn drop(&mut self) {
        let mut held = self.0.lock();
        if held.is_none() {
            *held = Some(Err("the dispatch was dropped before it ran".to_string()));
        }
    }
}

/// A dispatch posted and not yet taken.
struct Beginning {
    slot: BeginSlot,
    trait_name: String,
    event: String,
    op: Option<OpId>,
    began: Option<u64>,
}

/// A begun dispatch, frame or mount whose answers are still to fold: open in the embedded kernel's registry until its
/// job is done, or until it is dropped unsettled.
struct Flight {
    order: Arc<FoldOrder>,
    number: u64,
    claimed: AtomicBool,
}

impl std::fmt::Debug for Flight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flight").field("number", &self.number).finish()
    }
}

impl Flight {
    /// Settle with a job its caller holds: the flight stays open until [`ClientKernel::finish_flight`].
    fn claim(&self) -> Result<(), BridgeError> {
        if self.claimed.swap(true, Ordering::AcqRel) {
            return Err(BridgeError::InvalidRequest("a server flight was already settled".into()));
        }
        Ok(())
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        if !self.claimed.load(Ordering::Acquire) {
            self.order.end(self.number);
        }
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
/// delegate.
pub struct ClientKernel {
    embedded: EmbeddedKernel,
    begin_order: Mutex<()>,
    /// What the host declared in answer to it; read once, before the first leg is planned.
    topology: Mutex<Option<HostTopology>>,
    /// The host declared there is no host (a preview, an offline page): planned legs are dropped.
    no_host: std::sync::atomic::AtomicBool,
    /// The host declared it observes transitions: a local answer carries `transitions[]` only then.
    observes_transitions: AtomicBool,
    /// The trace the program asks this client to keep of its own hops.
    trace: Option<ProgramTrace>,
    /// The fold whose run parked, until it lands (EXEC-DIST-7).
    open_fold: Mutex<Option<FoldSlot>>,
    /// The dispatch whose run parked, until it lands.
    open_begin: Mutex<Option<BeginSlot>>,
}

/// A dispatch whose local cascade ran and whose server legs, if any, are still to be posted.
#[derive(Debug, Clone)]
pub struct BegunDispatch {
    trait_name: String,
    event: String,
    /// The local response, ready to paint.
    pub local: EventResponse,
    dispatch: ClientDispatch,
    /// What this dispatch posts to the host.
    planned: DispatchPlan,
    flight: Option<Arc<Flight>>,
    /// The operation this began under; its answers fold under it.
    op: Option<OpId>,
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

    /// Whether anything is still to be posted.
    pub fn has_legs(&self) -> bool {
        self.planned.posts()
    }
}

/// A mount batch whose seeds' local cascades ran ([`ClientKernel::begin_route_mount_seeded`]); the one
/// `mount` leg per owning orbital is still to be posted.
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
    /// The operation the mount began under; its answers fold under it.
    op: Option<OpId>,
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

    /// Whether anything is still to be posted.
    pub fn has_legs(&self) -> bool {
        let groups = match self.known {
            Some(topology) => !self.groups.get(topology).is_empty(),
            None => !self.groups.carries.is_empty() || !self.groups.holds.is_empty(),
        };
        self.announced.as_ref().is_some_and(BegunDispatch::has_legs) || groups || !self.hops.is_empty()
    }
}

impl ClientKernel {
    fn new(schema: OrbitalSchema, client_id: String, lazy: Option<Arc<dyn crate::LazySource>>, halves: crate::config::ProgramHalves, scheduler: crate::config::HostScheduler) -> Result<Self, crate::kernel::EntryError> {
        let lazy = lazy.unwrap_or_else(|| Arc::new(crate::HostReadLazy));
        let trace = schema.trace;
        let embedded = EmbeddedKernel::with_halves(schema, client_id, Some(lazy), halves, scheduler)?;
        Ok(Self {
            embedded,
            begin_order: Mutex::new(()),
            topology: Mutex::new(None),
            no_host: std::sync::atomic::AtomicBool::new(false),
            observes_transitions: AtomicBool::new(false),
            trace,
            open_fold: Mutex::new(None),
            open_begin: Mutex::new(None),
        })
    }

    /// One hop of this client's own work; nothing when the operation is not traced.
    fn hop(&self, kind: HopKind, op: Option<OpId>, facts: HopFacts<'_>) {
        if op.is_none() {
            return;
        }
        self.embedded.kernel().hop_of(kind, op, HopProcess::session(self.embedded.client_id()), facts);
    }

    /// The hop of an input entering this client as `op`; `target` names the trait and event it was accepted for.
    fn door(&self, op: Option<OpId>, name: &str, began: Option<u64>, accepted: bool, target: Option<(&str, &str)>) {
        let (outcome, reason) = if accepted { (HopOutcome::Ok, None) } else { (HopOutcome::Refused, Some(HopReason::RequestRefused)) };
        self.hop(
            HopKind::Door,
            op,
            HopFacts {
                name: Some(name),
                trait_name: target.map(|(trait_name, _)| trait_name),
                event: target.map(|(_, event)| event),
                t_in_ns: began,
                outcome,
                reason,
                declared_by: target.map_or_else(Default::default, |(trait_name, event)| DeclaredByRef { kind: DeclaredKind::Transition, trait_name: Some(trait_name), event: Some(event), ..Default::default() }),
                ..Default::default()
            },
        );
    }

    /// The embedded kernel this client runs, for the reads a host makes directly (state, snapshot, rows, theme).
    pub fn embedded(&self) -> &EmbeddedKernel {
        &self.embedded
    }

    /// Whether a planned leg has a host to go to.
    fn online(&self) -> bool {
        !self.no_host.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The host declares at boot whether it observes transitions; off by default.
    pub fn set_observes_transitions(&self, on: bool) {
        self.observes_transitions.store(on, Ordering::Release);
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

    /// The rows a reference names: a server-held entity's rows are resolved by
    /// `bridge`, the rest against this client's cache.
    pub fn resolve_rows_through(
        &self,
        reference: &orbital_core_base::row_set::RowSetRef,
        bridge: Option<&dyn ServerBridge>,
    ) -> Result<crate::row_query::RowPage, String> {
        if !self.server_holds(&reference.entity_type) {
            return self.embedded.resolve_rows(reference);
        }
        match bridge {
            Some(bridge) => bridge.resolve_rows(reference).map_err(|e| e.to_string()),
            None => Err(format!("{}'s rows are held by a server, and this client has none", reference.entity_type)),
        }
    }

    /// Whether `entity_type`'s rows live in a server's database, by its definition in the program loaded now (a lazy
    /// page's entities among them).
    fn server_holds(&self, entity_type: &str) -> bool {
        self.embedded.kernel().program().entity_definitions.get(entity_type).is_some_and(|def| !def.is_client_resident())
    }

    /// Each client-resident entity of the program loaded now, with the rows this client's kernel holds.
    pub fn held_tables(&self) -> Vec<(String, Vec<Arc<Value>>)> {
        let program = self.embedded.kernel().program();
        program.entity_definitions.keys().filter_map(|name| self.held_rows(name).map(|rows| (name.clone(), rows))).collect()
    }

    /// The rows of `entity_type` this client's kernel holds; `None` for an entity a server holds, whose rows only reach
    /// the client in a response.
    pub fn held_rows(&self, entity_type: &str) -> Option<Vec<Arc<Value>>> {
        if self.server_holds(entity_type) {
            return None;
        }
        match crate::entity_source::EntitySource::list(self.embedded.entities().as_ref(), entity_type) {
            Ok(rows) => Some(rows),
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


    /// A peer emit folded here, and the job that posts the legs its fold owes the host.
    fn peer_emit_job(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<jobs::Job, BridgeError> {
        if !self.online() {
            return Err(BridgeError::InvalidRequest("a peer's emit needs the host it came from".into()));
        }
        let slot = self.holding(self.embedded.fold_emit_later(None, emitted.clone(), EmitOrigin::Peer));
        Ok(jobs::Job::folding(slot, |job, _, applied, _| {
            let mut settled = EventResponse { success: true, ..Default::default() };
            settled.append_fold(applied.response);
            let owed = applied.server_legs.into_iter().map(PlannedLeg::follow_on).collect();
            job.open(settled, vec![Self::owed_unit(owed, "peer emit"), jobs::Unit::Rerender], Vec::new());
            Ok(())
        }))
    }

    /// The unit that posts the legs a pushed answer's fold owes the host; their answers fold as they come.
    fn owed_unit(owed: Vec<PlannedLeg>, origin: &str) -> jobs::Unit {
        jobs::Unit::Post {
            legs: owed,
            base: jobs::Base::Carry,
            origin: (origin.to_string(), String::new()),
        }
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
            return Err(BridgeError::InvalidRequest("a host dispatch needs the host it came from".into()));
        }
        let answer = Arc::new(answer);
        let already = Arc::default();
        let (answer, slot) = self.fold(None, &answer, &already, LegResidence::Server, None);
        let orbital = pushed.orbital_name.clone();
        Ok(jobs::Job::folding(slot, move |job, client, applied, _| {
            let folded = folded(&answer, &already, applied);
            let mut settled = EventResponse { success: true, ..Default::default() };
            settled.append_fold(folded.addition);
            let owed = folded.owed.into_iter().map(PlannedLeg::follow_on).collect();
            let mut units = vec![Self::owed_unit(owed, "host dispatch")];
            if let Some(resync) = folded.resync {
                units.push(jobs::Unit::Resync { orbital, resync });
            }
            units.push(jobs::Unit::Rerender);
            units.push(jobs::Unit::HeldStates(answer.states.keys().filter(|t| client.declares_trait(t)).cloned().collect()));
            job.open(settled, units, folded.surfaced);
            Ok(())
        }))
    }

    /// The page's locale `i18n/t` paints in when a dispatch names none (see `RuntimeKernel::set_viewer_locale`).
    pub fn set_viewer_locale(&self, locale: Option<String>) -> Result<(), crate::kernel::KernelError> {
        self.embedded.kernel().set_viewer_locale(locale)
    }

    /// The viewer's locale follows the route, as the web's `LocaleRoot` does: the declared locale the path names, else
    /// the session's own when declared, else the first declared; a program that declares none keeps the kernel's default.
    pub fn follow_route_locale(&self, path: &str) {
        if let Some(locale) = self.route_locale(path) {
            if let Err(error) = self.set_viewer_locale(Some(locale)) {
                tracing::warn!(target: "almadar::client", path = %path, "route locale refused: {error}");
            }
        }
    }

    /// The declared locale `path` renders under for this viewer; `None` when the program declares none.
    pub(crate) fn route_locale(&self, path: &str) -> Option<String> {
        let program = self.embedded.kernel().program();
        orbital_core_base::messages::viewer_locale_of_path(&program.locales, path, self.effective_locale().as_deref()).map(str::to_string)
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
    pub fn canvas_theme(&self) -> Result<serde_json::Value, BridgeError> {
        let theme = self.embedded.kernel().program_turn().resolved_theme();
        serde_json::to_value(crate::canvas_theme::canvas_theme(&theme.tokens)).map_err(|e| BridgeError::Parse(format!("canvas theme: {e}")))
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

    /// Run the local half of one frame; its responses are ready to paint immediately.
    pub fn begin_frame(&self, now_ms: u64, picture: bool) -> Result<Option<BegunFrame>, BridgeError> {
        let _ordered = self.begin_order.lock();
        let Some(parts) = self
            .embedded
            .frame_client(now_ms, picture)
            .map_err(BridgeError::Server)?
        else {
            return Ok(None);
        };
        let planned = parts
            .dispatches
            .iter()
            .map(|(_, (_, dispatch))| self.plan(dispatch))
            .collect::<Result<Vec<_>, BridgeError>>()?;
        let flight = (!parts.browser_legs.is_empty() || planned.iter().any(DispatchPlan::posts)).then(|| self.open_flight());
        for error in &parts.errors {
            tracing::error!(target: orbital_core_base::logging::ns::BRIDGE, %error, "frame tick failed");
        }
        if parts.fired.is_empty() {
            return Err(BridgeError::Server(parts.errors.join("; ")));
        }
        let browser_legs = parts.browser_legs;
        let mut frame = parts.response;
        self.embedded.drop_unheld_paints(&mut frame);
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

    /// The job that settles a frame's dispatches, each into a response of its own.
    fn frame_job(begun: &BegunFrame) -> jobs::Job {
        let ticks_own = begun.browser_legs.iter().map(|routed| jobs::Unit::Post {
            origin: (routed.leg.target_trait.clone().unwrap_or_default(), routed.leg.event.clone()),
            legs: vec![PlannedLeg::follow_on(routed.clone())],
            base: jobs::Base::Fresh(Box::new(EventResponse { success: true, ..Default::default() })),
        });
        let cascades = begun.dispatches.iter().map(|(trait_name, dispatch, planned)| {
            let base = EventResponse { success: true, ..Default::default() };
            Self::post_unit(trait_name, &dispatch.seed.1, planned, jobs::Base::Fresh(Box::new(base)))
        });
        jobs::Job::new(None, ticks_own.chain(cascades).collect())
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

    /// A trait instance's state and entity frame as this client holds them.
    pub fn snapshot_trait(&self, trait_name: &str, entity_id: Option<&str>) -> TraitSnapshot {
        let turn = self.embedded.kernel().program_turn();
        turn.snapshot_trait(trait_name, entity_id)
    }

    /// The job that settles `begun`, folding into `base`.
    fn dispatch_job(begun: &BegunDispatch, base: EventResponse) -> jobs::Job {
        let unit = Self::post_unit(&begun.trait_name, &begun.event, &begun.planned, jobs::Base::Carry);
        jobs::Job::new(Some(base), vec![unit]).under(begun.op)
    }

    /// Post a dispatch as one chain of messages and run what of it can run now; no thread waits on it. The local half is
    /// taken by [`Self::take_begun`]; nothing is posted to the host here, the port posts the server legs.
    fn post_begin(&self, trait_name: &str, entity_id: Option<&str>, event: &str, payload: Value) -> Result<Beginning, BridgeError> {
        let op = self.embedded.kernel().root_op();
        let began = self.embedded.kernel().hop_clock();
        let orbital = match self.owning_orbital(trait_name) {
            Ok(orbital) => orbital,
            Err(error) => {
                self.door(op, "client", began, false, None);
                return Err(error);
            }
        };
        let slot = BeginSlot::default();
        let landing = BeginLanding(Arc::clone(&slot));
        *self.open_begin.lock() = Some(Arc::clone(&slot));
        let _call = self.embedded.kernel().host_drain();
        self.embedded.kernel_arc().dispatch_with_server_leg_later(
            crate::kernel::ClientFire { orbital: &orbital, trait_name, entity_id, event, payload, client_id: Some(self.embedded.client_id()), op },
            Box::new(move |ran| landing.land(ran.map_err(|e| e.to_string()))),
        );
        self.embedded.kernel().settle_host_work();
        Ok(Beginning { slot, trait_name: trait_name.to_string(), event: event.to_string(), op, began })
    }

    /// What the dispatch behind `waiting` made, once its last message ran.
    fn take_begun(&self, waiting: &Beginning) -> Option<Result<BegunDispatch, BridgeError>> {
        let landed = waiting.slot.lock().take()?;
        *self.open_begin.lock() = None;
        let begun = landed.map_err(BridgeError::Server).and_then(|dispatch| {
            let local = self.local_of(&dispatch);
            let planned = self.plan(&dispatch)?;
            Ok(BegunDispatch {
                trait_name: waiting.trait_name.clone(),
                event: waiting.event.clone(),
                local,
                dispatch,
                planned,
                flight: None,
                op: waiting.op,
            })
        });
        let target = begun.is_ok().then_some((waiting.trait_name.as_str(), waiting.event.as_str()));
        self.door(waiting.op, "client", waiting.began, begun.is_ok(), target);
        let _ordered = self.begin_order.lock();
        Some(begun.map(|mut begun| {
            begun.flight = begun.has_legs().then(|| self.open_flight());
            begun
        }))
    }

    /// Every answer of `flight`'s job folded, or it failed.
    fn finish_flight(&self, flight: u64) {
        self.embedded.end_flight(flight);
    }

    fn open_flight(&self) -> Arc<Flight> {
        let number = self.embedded.open_flight();
        Arc::new(Flight { order: Arc::clone(self.embedded.fold_order()), number, claimed: AtomicBool::new(false) })
    }

    fn begin_untracked(
        &self,
        op: Option<OpId>,
        trait_name: &str,
        entity_id: Option<&str>,
        event: &str,
        payload: Value,
        pushed: bool,
    ) -> Result<BegunDispatch, BridgeError> {
        let turn = self.embedded.kernel().program_turn();
        let _op = op.map(|op| turn.enter_op(op));
        let orbital = &self.owning_orbital(trait_name)?;
        let client = Some(self.embedded.client_id());
        let dispatch = match pushed {
            true => turn.dispatch_pushed_with_server_leg(orbital, trait_name, entity_id, event, payload, client),
            false => turn.dispatch_with_server_leg(orbital, trait_name, entity_id, event, payload, client),
        }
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
            op,
        })
    }

    /// The topology a job posts by: the port runs no job before the host answered the register.
    fn topology(&self) -> Result<HostTopology, BridgeError> {
        self.known_topology().ok_or_else(|| BridgeError::InvalidRequest("the host has not answered this client's register yet".into()))
    }

    /// The topology the host has declared; `None` until it answers the register.
    fn known_topology(&self) -> Option<HostTopology> {
        *self.topology.lock()
    }

    /// What `dispatch` posts to the host: the kernel's planned legs for a host of each topology.
    fn plan(&self, dispatch: &ClientDispatch) -> Result<DispatchPlan, BridgeError> {
        self.owning_orbital(&dispatch.seed.0)?;
        let legs = self
            .embedded
            .routed_legs(
                dispatch.server_legs.clone(),
                dispatch.stateful_leg.clone(),
                dispatch.awaiting.clone(),
                dispatch.mode,
                crate::embed::sorted_already_delivered(dispatch),
            )
            .map_err(BridgeError::Server)?;
        Ok(DispatchPlan { by: ByTopology::of_legs(legs), known: self.known_topology() })
    }

    /// [`Self::begin_route_mount_crumbed`], naming the seed whose own lifecycle event failed here when one did.
    pub(crate) fn begin_route_mount_seeded(
        &self,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[crate::effects::response::MountSeed],
        payload: Value,
    ) -> Result<BegunMount, MountBeginFailed> {
        // An empty route names no page (a guest whose viewer may open none): it opens no route (G-CROSS-1206).
        let route = route.filter(|route| !route.is_empty());
        let _ordered = self.begin_order.lock();
        let op = self.embedded.kernel().root_op();
        let began = self.embedded.kernel().hop_clock();
        let begun = self.mount_under(op, route, crumb, seeds, payload);
        self.door(op, "$MOUNT", began, begun.is_ok(), None);
        begun
    }

    fn mount_under(
        &self,
        op: Option<OpId>,
        route: Option<&str>,
        crumb: Option<&str>,
        seeds: &[crate::effects::response::MountSeed],
        payload: Value,
    ) -> Result<BegunMount, MountBeginFailed> {
        let unseeded = |error| MountBeginFailed { seed: None, error };
        let announced = match route {
            Some(route) => self.begin_announce(op, route, crumb).map_err(unseeded)?,
            None => None,
        };
        let seeds = seeds
            .iter()
            .map(|seed| {
                let begun = self
                    .begin_untracked(op, &seed.r#trait, None, seed.event.as_str(), payload.clone(), false)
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
        let known = self.known_topology();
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
            op,
        };
        if begun.has_legs() {
            begun.flight = Some(self.open_flight());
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
            return Err(BridgeError::InvalidRequest("a live message needs the host it came from".into()));
        }
        self.own_emit_job(Some(caller), emitted, true)
    }

    /// An emit raised on this page outside any trait (the web's bus ingress): the trait it names as its source, when
    /// declared here, runs it as its own event first; then every other listener hears it.
    pub(crate) fn page_emit_job(&self, emitted: &orbital_core_base::bus_event::EmittedEvent) -> Result<jobs::Job, BridgeError> {
        self.own_emit_job(self.origin_caller(emitted).as_deref(), emitted, false)
    }

    fn own_emit_job(&self, caller: Option<&str>, emitted: &orbital_core_base::bus_event::EmittedEvent, pushed: bool) -> Result<jobs::Job, BridgeError> {
        let op = self.embedded.kernel().root_op();
        let began = self.embedded.kernel().hop_clock();
        let job = self.emit_under(op, caller, emitted, pushed);
        self.door(op, "client", began, job.is_ok(), job.is_ok().then(|| caller.map(|c| (c, &*emitted.event))).flatten());
        job
    }

    fn emit_under(&self, op: Option<OpId>, caller: Option<&str>, emitted: &orbital_core_base::bus_event::EmittedEvent, pushed: bool) -> Result<jobs::Job, BridgeError> {
        let payload = emitted.payload.clone().unwrap_or(Value::Null);
        let entity_id = payload.get("entityId").and_then(Value::as_str).map(str::to_string);
        let progress = match caller {
            Some(caller) => {
                let _turn = self.embedded.kernel().program_turn();
                let _ordered = self.begin_order.lock();
                Some(self.begin_untracked(op, caller, entity_id.as_deref(), &emitted.event, payload, pushed)?)
            }
            None => None,
        };
        let slot = self.holding(self.embedded.fold_emit_later(op, emitted.clone(), EmitOrigin::Own));
        let origin = if pushed { "live message" } else { "emit" };
        let job = jobs::Job::folding(slot, move |job, _, applied, _| {
            let mut settled = EventResponse { success: true, ..Default::default() };
            let mut units = Vec::new();
            if let Some(progress) = &progress {
                settled.append_fold(progress.local.clone());
                units.push(Self::post_unit(&progress.trait_name, &progress.event, &progress.planned, jobs::Base::Carry));
            }
            settled.append_fold(applied.response);
            let owed = applied.server_legs.into_iter().map(PlannedLeg::follow_on).collect();
            units.push(Self::owed_unit(owed, origin));
            units.push(jobs::Unit::Rerender);
            job.open(settled, units, Vec::new());
            Ok(())
        });
        Ok(job.under(op))
    }

    /// What `dispatch` painted here, without the emits its cascade already delivered, with the hops it ran.
    fn local_of(&self, dispatch: &ClientDispatch) -> EventResponse {
        let mut local = dispatch.response.clone();
        self.embedded.drop_unheld_paints(&mut local);
        local.emitted_events.clear();
        if self.observes_transitions.load(Ordering::Acquire) {
            let hops = self.embedded.kernel().hops_of(&dispatch.outcomes, self.embedded.kernel().hop_effects());
            local.transitions = (!hops.is_empty()).then_some(hops);
        } else {
            local.transitions = None;
        }
        local
    }

    fn begin_announce(&self, op: Option<OpId>, route: &str, crumb: Option<&str>) -> Result<Option<BegunDispatch>, BridgeError> {
        let turn = self.embedded.kernel().program_turn();
        let _op = op.map(|op| turn.enter_op(op));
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
            op,
        }))
    }

    /// The job that settles a mount: the route's announce, the record that can revive the session, the one mount leg
    /// per owning orbital, then the hops the host's replay cannot reach.
    fn mount_job(begun: &BegunMount) -> jobs::Job {
        let mut units = Vec::new();
        if let Some(announced) = begun.announced.as_ref().filter(|a| a.has_legs()) {
            units.push(Self::post_unit(&announced.trait_name, &announced.event, &announced.planned, jobs::Base::Carry));
        }
        units.push(jobs::Unit::Record(jobs::Recorded {
            seeds: begun.seeds.iter().map(|(seed, _)| seed.clone()).collect(),
            payload: begun.payload.clone(),
            route: begun.route.clone(),
            crumb: begun.crumb.clone(),
        }));
        let mount = ("$MOUNT".to_string(), begun.route.clone().unwrap_or_default());
        let group_unit = |group: &MountLegWire| {
            let leg = PlannedLeg {
                orbital: group.orbital.clone(),
                leg: Arc::new(group.leg.clone()),
                keeps_state: true,
                already_delivered: group.already_delivered.clone(),
            };
            jobs::Unit::Post {
                legs: vec![leg],
                base: jobs::Base::Carry,
                origin: mount.clone(),
            }
        };
        units.push(jobs::Unit::ByTopology(begun.groups.as_ref().map(|groups| groups.iter().map(&group_unit).collect())));
        // The hops the host's replay of the mount cannot reach leave after it, each folded as a dispatch's leg (EXEC-DIST-10).
        for hop in &begun.hops {
            units.push(jobs::Unit::Post {
                legs: vec![PlannedLeg::follow_on(hop.clone())],
                base: jobs::Base::Carry,
                origin: mount.clone(),
            });
        }
        jobs::Job::new(Some(EventResponse { success: true, ..Default::default() }), units).under(begun.op)
    }

    /// The unit that posts `plan`, `dispatch`'s legs: a `[client]` seed's leg belongs to a downstream listener that needs
    /// the server and is awaited like a server trait's. Its legs are the declared host's.
    fn post_unit(trait_name: &str, event: &str, plan: &DispatchPlan, base: jobs::Base) -> jobs::Unit {
        jobs::Unit::ByTopology(plan.by.as_ref().map(|planned| {
            vec![jobs::Unit::Post {
                legs: planned.legs.clone(),
                base: base.clone(),
                origin: (trait_name.to_string(), event.to_string()),
            }]
        }))
    }

    /// Begin the fold of `answer`, an answer or a push of the kernel at `from`. The answer comes back as it was folded,
    /// for [`folded`] to read once the slot fills.
    fn fold(
        &self,
        op: Option<OpId>,
        answer: &Arc<EventResponse>,
        already: &Arc<std::collections::HashSet<(String, String)>>,
        from: LegResidence,
        flight: Option<u64>,
    ) -> (Arc<EventResponse>, FoldSlot) {
        // Cut once, so the fold and what rides along to the host read the same answer.
        let answer = self.embedded.answer_in_visit(answer, flight);
        let slot = self.holding(self.embedded.fold_answer_later(op, Arc::clone(&answer), Arc::clone(already), from, flight));
        (answer, slot)
    }

    /// Note a fold whose run parked: nothing else folds until it lands.
    fn holding(&self, slot: FoldSlot) -> FoldSlot {
        if slot.lock().is_none() {
            *self.open_fold.lock() = Some(Arc::clone(&slot));
        }
        slot
    }

    pub(crate) fn fold_parked(&self) -> bool {
        self.open_fold.lock().as_ref().is_some_and(|slot| slot.lock().is_none())
            || self.open_begin.lock().as_ref().is_some_and(|slot| slot.lock().is_none())
    }

    /// What the fold behind `slot` made, once its run ended.
    fn take_fold(&self, slot: &FoldSlot) -> Option<Result<AppliedWire, String>> {
        let landed = slot.lock().take()?;
        let mut open = self.open_fold.lock();
        if open.as_ref().is_some_and(|held| Arc::ptr_eq(held, slot)) {
            *open = None;
        }
        Some(landed)
    }

}

/// What a landed fold of `answer` adds: the host's own renders and undelivered emits, then the fold's cascade. The legs
/// the fold owes the host, the frame resync it asks for and the rejections it surfaced come with it.
fn folded(answer: &EventResponse, already: &std::collections::HashSet<(String, String)>, applied: AppliedWire) -> Folded {
    let mut addition = EventResponse { success: true, ..Default::default() };
    addition.append_fold(server_own(answer, already, applied.host_paints));
    addition.append_fold(applied.response);
    Folded { addition, owed: applied.server_legs, resync: applied.resync, surfaced: applied.surfaced }
}

/// `groups` in the order of their oldest seed's flight, the order they are posted in. `seeds`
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
        // A host refusal reaches the settled response: no prediction is rolled back, the refusal is reported (P-071).
        success: answer.success,
        error: answer.error.clone().filter(|_| !answer.success),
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
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
mod gpu_worker;
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub use gpu_worker::GpuAnswerers;

pub use port_driver::{FileKept, PortDriver, PortKeeper, PortWork};
pub use port::{ClientIn, ClientOut, ClientPort, Crumb, FailedCause, FailedNotice, FeedFolded, HistoryStep, LazyAnswer, LegAnswer, MountedSeed, NavItem, TraitOutput, TrailEntry};

#[cfg(test)]
mod tests;
