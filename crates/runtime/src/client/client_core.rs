//! Shared client circuit.
//!
//! `ClientCore` owns the non-render state machine + closed-circuit logic that the
//! `DesktopApp`, `GameApp` (and any future client) all need: the entity cache, the
//! `ui_slots`/`trait_content` render index, form state, and the `process_response`
//! → `execute_client_effect` → `parse_pattern` pipeline. The backends keep only
//! their window/renderer glue and delegate every circuit operation here, so there
//! is ONE event circuit and ONE `@trait` index, not one copy per backend.
//!
//! The async (threaded) send path stays in `DesktopApp` (it drives the egui frame
//! loop); the synchronous [`ClientCore::drive_blocking`] path serves `GameApp` and
//! the Layer-2 verifier.
use orbital_core_base::json_value::from_json_value;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::client::client_kernel::{ClientIn, ClientKernel, ClientOut, FailedNotice, PortDriver, PortWork, TraitOutput};
use crate::client::helpers::{get_string, SlotContent};
use crate::client::http::BridgeError;
use crate::effects::response::EventResponse;
use orbital_core_base::client_effect::{ClientEffect, HostAskCompletion};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_base::value::ValueMap;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::debug;

/// Shared, render-agnostic client state + circuit.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingHostAsk {
    pub source_trait: String,
    pub op: String,
    pub args: Vec<Value>,
    pub completion: Option<HostAskCompletion>,
}

/// How a client host turns its answer to one of its kernel's asks into the asking trait's route event and payload
/// (EXEC-DIST-13): base's one implementation, the same a guest relay returns through.
pub use orbital_core_base::host_ask::RelayedAnswer as HostAskOutcome;

/// The route event and payload a host's outcome fires: an `unprovided` outcome is worded from the kernel's one table
/// and fires the failure route typed `unavailable`.
pub fn host_ask_route(completion: &HostAskCompletion, outcome: &HostAskOutcome) -> Option<(String, Value)> {
    let settled = match &completion.reply {
        Some(reply) => crate::host_contract::HostContracts::settle_against_reply_text(reply, outcome.clone()),
        None => outcome.clone(),
    };
    let worded = settled.refuse_unprovided(crate::resumable::unprovided_message);
    orbital_core_base::host_ask::return_route(completion, &worded)
}

/// The dispatch a client host's answer to a host ask starts: the asking trait and row, and the route event and payload
/// its outcome fires (EXEC-DIST-13).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HostAskRouteWire {
    #[serde(rename = "trait")]
    pub trait_name: String,
    #[serde(rename = "entityId", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(all(test, feature = "ts-export"), ts(optional))]
    pub entity_id: Option<String>,
    pub event: String,
    #[cfg_attr(all(test, feature = "ts-export"), ts(type = "JsonObject"))]
    pub payload: Value,
}

/// [`host_ask_route`] over JSON, the one door every client host returns a host ask through: `completion_json` is the
/// ask's [`HostAskCompletion`], `outcome_json` its [`HostAskOutcome`]; `None` when the ask declared no route for it.
pub fn host_ask_route_json(completion_json: &str, outcome_json: &str) -> Result<Option<HostAskRouteWire>, String> {
    let completion: HostAskCompletion = orbital_core_base::json_value::parse_deep_json(completion_json, "completion_json")?;
    let outcome: HostAskOutcome = orbital_core_base::json_value::parse_deep_json(outcome_json, "outcome_json")?;
    Ok(host_ask_route(&completion, &outcome).map(|(event, payload)| HostAskRouteWire { trait_name: completion.trait_name, entity_id: completion.entity_id, event, payload }))
}

/// A page mount whose trait failed to start (the web paints it as the `error-state` named by `TRAIT_MOUNT_ERROR_TESTID`).
#[derive(Debug, Clone, PartialEq)]
pub struct MountFault {
    /// The trait the kernel named, or the entering traits joined by `, ` when it names none.
    pub trait_name: String,
    /// The kernel's message.
    pub message: String,
}

/// The test id the web's trait-mount error panel carries.
pub const TRAIT_MOUNT_ERROR_TESTID: &str = "trait-mount-error";
/// The source the web's trait-mount error panel is written under.
/// The `data-testid` the web paints on a client circuit the kernel refused.
pub const PAGE_CIRCUIT_ERROR_TESTID: &str = "page-circuit-error";

pub const MOUNT_ERROR_SOURCE: &str = "$mount";

pub struct ClientCore {
    /// Orbital schema (resolved).
    pub schema: OrbitalSchema,
    /// The kernel's client port and the host I/O it asks for; `None` when the kernel refused the program.
    driver: Option<PortDriver>,
    /// What the clients before a restart asked the server and this host has not sent. A release leg their ports had not
    /// made yet needs no carrying: each client is a session of its own, which the server frees whole once its stream drops.
    leaving: Vec<HostCall>,
    /// Active orbital index.
    pub current_orbital_idx: usize,
    /// Active trait name; empty when no trait is active.
    pub current_trait_name: String,
    /// Active state.
    pub current_state: String,
    /// UI slots populated from render-ui effects.
    pub ui_slots: HashMap<String, Vec<SlotContent>>,
    /// Slots whose last repaint failed to resolve, with the rejection's error; a slot leaves it when painted again.
    pub slot_faults: HashMap<String, String>,
    /// Per-trait `main` render-ui content, keyed by trait name — resolves `@trait.X`.
    pub trait_content: ValueMap,
    /// Traits whose last `main` render-ui was `null`: resolved, and empty on purpose (a gate that admits nobody).
    pub trait_rendered_empty: HashSet<String>,
    /// Form field values for the active form.
    pub form_data: HashMap<String, String>,
    /// Entity cache populated from server responses.
    pub entities: HashMap<String, Vec<Arc<Value>>>,
    /// Status message (text, is_error).
    pub status_message: Option<(String, bool)>,
    /// The last page mount's failure; a new mount clears it.
    pub mount_fault: Option<MountFault>,
    /// The unanswered post the person is told of; a new mount clears it. Its button is [`Self::retry`].
    pub notice: Option<FailedNotice>,
    /// Why the client circuit could not start (the kernel refused the program); the host paints it.
    pub circuit_fault: Option<String>,
    /// The traits the current mount is entering.
    mounting_traits: Vec<String>,
    /// Events a renderer's controls queued during a frame, fired on the next one, each as the trait whose content
    /// rendered the control (`None`: the active trait).
    pub pending_events: Vec<(String, Option<String>, Value)>,
    /// Ordered client-site asks handed to the host under EXEC-DIST-13.
    pub pending_host_asks: Vec<PendingHostAsk>,
    /// Addresses an `external` navigate asked the host to open outside the app (system browser), in order.
    pub pending_external_opens: Vec<String>,
    /// Entity currently being edited (for form pre-population).
    pub editing_entity: Option<Value>,
    /// Traits a host embeds: they render at the host's `@trait.X` site, never as a `main` writer of their own. The
    /// open page's `embeddedBy` as the kernel answers it; program-wide while no page is open.
    embedded: std::collections::HashSet<String>,
    /// The program-wide set the port last named ([`ClientOut::Mounted`], or a pageless start's [`ClientOut::Done`]).
    program_embedded: std::collections::HashSet<String>,
    /// The compiler's `awaitRender` predictions outside portal slots, the dispatches awaiting
    /// their server legs, and the theme's busy delay (`None`: the theme shows no skeletons).
    /// The page on screen (its name); `main` shows only its traits' writers, as the web and
    /// native routers do. `None` when the orbital declares no pages.
    pub current_page: Option<String>,
    /// The current page's route params (`:param` segments, then the navigate params, which win):
    /// the payload its traits' INIT runs with (the web router's `initPayload`).
    pub route_params: ValueMap,
    /// The traits the open page's mount entered, as the kernel answered them.
    page_scope: Option<HashSet<String>>,
    /// The path the open page is at.
    pub page_path: Option<String>,
    /// The open page's trail, root first (EXEC-NAV-1).
    pub trail: Vec<crate::client::client_kernel::Crumb>,
    /// The kernel opened the host's own sign-in screen, with the path to return to; the host takes it.
    pub sign_in: Option<Option<String>>,
    /// Where the kernel's traced hops go; the host sets it, and a client started afresh keeps it.
    pub on_traced: Option<TracedSink>,
    asked: HashMap<u64, Asked>,
    awaiting_by_input: HashMap<u64, Vec<u64>>,
    next_wake_ms: Option<u64>,
    painted: bool,
    await_rows: Vec<orbital_core_base::ir::types::AwaitRenderRow>,
    awaiting: Vec<AwaitingEntry>,
    next_await_token: u64,
    awaiting_motion: Option<std::time::Duration>,
    ticks_started: orbital_core_base::time_util::Instant,
    /// What was last posted of each trait's output: absent when nothing was.
    shown_reported: HashMap<String, TraitOutput>,
}

/// Hears each batch of hops the client's kernel traced (a program with a `trace`).
pub type TracedSink = Arc<dyn Fn(&crate::kernel::HopBatch) + Send + Sync>;

/// What an input posted to the port was, for painting its outs.
enum Asked {
    Dispatch { trait_name: String, event: String },
    Mount { traits: Vec<String> },
    Frame,
}

/// I/O that blocks, for the host to do off the thread that paints ([`ClientCore::run`]).
#[derive(Debug)]
pub struct HostCall {
    /// The client that asked: its answer is nobody else's.
    client: String,
    io: HostIo,
}

#[derive(Debug)]
enum HostIo {
    Register { schema: Box<OrbitalSchema> },
    Leg { ask: u64, orbital: String, leg: Box<crate::effects::response::EventRequest> },
}

/// A [`HostCall`]'s answer.
#[derive(Debug)]
pub struct HostAnswer {
    client: String,
    answered: HostAnswered,
}

#[derive(Debug)]
enum HostAnswered {
    Registered(Result<crate::client::bridge::HostTopology, BridgeError>),
    Leg { ask: u64, response: Box<Result<EventResponse, BridgeError>> },
}

impl HostCall {
    /// Do the call on `bridge`; any thread.
    pub fn call(self, bridge: &dyn crate::client::bridge::ServerBridge) -> HostAnswer {
        let answered = match self.io {
            HostIo::Register { schema } => HostAnswered::Registered(bridge.register(&schema)),
            HostIo::Leg { ask, orbital, leg } => HostAnswered::Leg { ask, response: Box::new(bridge.send_request(&orbital, &leg)) },
        };
        HostAnswer { client: self.client, answered }
    }
}

struct AwaitingEntry {
    token: u64,
    since: orbital_core_base::time_util::Instant,
    renders: Vec<orbital_core_base::ir::types::AwaitRender>,
}

impl ClientCore {
    /// A core for `schema` on the kernel's client port, its legs posted through `bridge` (none: a host with no server).
    pub fn new(schema: OrbitalSchema, server_bridge: Option<Arc<dyn crate::client::bridge::ServerBridge>>, scheduler: crate::config::HostScheduler) -> Self {
        Self::reading(schema, server_bridge, None, crate::config::ProgramHalves::Whole, scheduler)
    }

    /// [`Self::new`] reading the program's lazy pages through `lazy` (EXEC-LOAD-2; none: they cannot open here, and say
    /// so). A program the kernel refuses has no circuit: the core paints the refusal ([`Self::circuit_fault_content`]).
    pub fn reading(
        schema: OrbitalSchema,
        server_bridge: Option<Arc<dyn crate::client::bridge::ServerBridge>>,
        lazy: Option<Arc<dyn crate::LazySource>>,
        halves: crate::config::ProgramHalves,
        scheduler: crate::config::HostScheduler,
    ) -> Self {
        let driver = PortDriver::with_halves(schema.clone(), crate::client::client_kernel::next_client_id(), server_bridge, lazy, halves, scheduler);
        Self::over(schema, driver)
    }

    /// A core painting what `driver`'s port answers for `schema`.
    fn over(schema: OrbitalSchema, driver: Result<PortDriver, crate::kernel::EntryError>) -> Self {
        let current_trait_name = schema
            .orbitals
            .first()
            .and_then(|orbital| orbital.traits.first())
            .and_then(|t| t.trait_name())
            .map(str::to_string)
            .unwrap_or_default();
        let mut core = Self {
            schema,
            driver: None,
            leaving: Vec::new(),
            current_orbital_idx: 0,
            current_trait_name,
            current_state: String::new(),
            ui_slots: HashMap::new(),
            slot_faults: HashMap::new(),
            trait_content: ValueMap::default(),
            trait_rendered_empty: HashSet::new(),
            form_data: HashMap::new(),
            entities: HashMap::new(),
            status_message: None,
            mount_fault: None,
            circuit_fault: None,
            notice: None,
            mounting_traits: Vec::new(),
            pending_events: Vec::new(),
            pending_host_asks: Vec::new(),
            pending_external_opens: Vec::new(),
            editing_entity: None,
            embedded: Default::default(),
            program_embedded: Default::default(),
            current_page: None,
            page_scope: None,
            page_path: None,
            route_params: ValueMap::default(),
            trail: Vec::new(),
            sign_in: None,
            on_traced: None,
            asked: HashMap::new(),
            awaiting_by_input: HashMap::new(),
            next_wake_ms: None,
            painted: false,
            await_rows: Vec::new(),
            awaiting: Vec::new(),
            next_await_token: 0,
            awaiting_motion: None,
            ticks_started: orbital_core_base::time_util::instant_now(),
            shown_reported: HashMap::new(),
        };
        match driver {
            Ok(driver) => {
                core.awaiting_motion = driver.port().kernel().awaiting_motion();
                core.driver = Some(driver);
            }
            Err(error) => core.refuse_circuit(error.to_string()),
        }
        core
    }

    /// Keep what the port asks to keep across a restart (identity, locale) in `keeper`, and hand back what it kept.
    pub fn keeping(mut self, keeper: Arc<dyn crate::client::client_kernel::PortKeeper>) -> Self {
        if let Some(driver) = self.driver.take() {
            driver.post(keeper.kept());
            self.driver = Some(driver.keeping(keeper));
        }
        self
    }

    /// Answer the client's `gpu/` asks through `answerers` ([`PortDriver::answering_gpu`]).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn answering_gpu(mut self, answerers: crate::client::client_kernel::GpuAnswerers) -> Self {
        self.driver = self.driver.take().map(|driver| driver.answering_gpu(answerers));
        self
    }

    /// Start the program afresh at `path` (its first page when none) for another viewer: nothing the last one read or
    /// entered stays, and an answer still on its way to them is nobody's ([`Self::answer`]).
    fn restart(&mut self, path: Option<&str>) {
        let Some(driver) = self.driver.take() else { return };
        let mut next = Self::over(self.schema.clone(), driver.afresh());
        next.leaving = std::mem::take(&mut self.leaving);
        next.on_traced = self.on_traced.take();
        if driver.bridge().is_some() {
            let client = driver.port().kernel().embedded().client_id();
            let asked = driver.rest(self.now_ms()).into_iter().filter_map(|work| match work {
                PortWork::Leg { ask, orbital, leg } => Some(HostCall { client: client.to_string(), io: HostIo::Leg { ask, orbital, leg } }),
                _ => None,
            });
            next.leaving.extend(asked);
        }
        next.await_rows = std::mem::take(&mut self.await_rows);
        next.awaiting_motion = self.awaiting_motion;
        next.next_await_token = self.next_await_token;
        next.pending_external_opens = std::mem::take(&mut self.pending_external_opens);
        next.painted = true;
        *self = next;
        self.start(path);
    }

    /// The client the port runs as; `None` when the kernel refused the program.
    fn client(&self) -> Option<&str> {
        self.driver.as_ref().map(|driver| driver.port().kernel().embedded().client_id())
    }

    /// The client kernel the port runs, for the reads a host makes directly (theme, ticks, rows); `None` when the kernel
    /// refused the program.
    pub fn kernel(&self) -> Option<&ClientKernel> {
        self.driver.as_ref().map(|driver| driver.port().kernel())
    }

    /// [`PortDriver::on_landed`]: `told` only wakes the host's loop, whose next [`Self::run`] drains; a restart keeps it.
    pub fn on_landed(&self, told: Arc<dyn Fn() + Send + Sync>) {
        if let Some(driver) = &self.driver {
            driver.on_landed(told);
        }
    }

    /// The bridge legs are posted through.
    pub fn bridge(&self) -> Option<Arc<dyn crate::client::bridge::ServerBridge>> {
        self.driver.as_ref().and_then(PortDriver::bridge)
    }

    /// Store `rows` of `entity_type` on the kernel that steps `reader`, the trait that reads them: this client's when its
    /// dispatch mode steps in the browser, else the server's (as [`Self::seed_trait`]).
    pub fn seed_rows(&self, reader: &str, entity_type: &str, rows: Vec<Value>) -> Result<(), String> {
        let kernel = self.kernel().ok_or_else(|| "this core has no client kernel to seed".to_string())?;
        if kernel.embedded().dispatch_mode(reader)?.steps_in_browser() {
            return kernel.seed(entity_type, rows);
        }
        let bridge = self.bridge().ok_or_else(|| format!("{reader} is stepped by a server, and this core has none"))?;
        bridge.seed_rows(entity_type, rows).map_err(|e| e.to_string())
    }

    /// Hold `trait_name` in `from` with `entity` written over its row on every kernel that holds its state: this client's,
    /// which checks each event against it before any leg, and the server's too when the server steps the trait.
    pub fn seed_trait(
        &self,
        trait_name: &str,
        from: &str,
        entity: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(), String> {
        let kernel = self.kernel().ok_or_else(|| "this core has no client kernel to seed".to_string())?;
        kernel.seed_trait(trait_name, from, entity)?;
        if kernel.embedded().dispatch_mode(trait_name)?.steps_in_browser() {
            return Ok(());
        }
        let bridge = self.bridge().ok_or_else(|| format!("{trait_name} is stepped by a server, and this core has none"))?;
        bridge.seed_trait(trait_name, from, entity).map_err(|e| e.to_string())
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.ticks_started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Post `input` to the port; the next [`Self::run`] answers it. `None` when there is no circuit.
    pub fn post(&mut self, input: ClientIn) -> Option<u64> {
        let asked = match &input {
            ClientIn::Dispatch { trait_name, event, .. } => Asked::Dispatch { trait_name: trait_name.clone(), event: event.clone() },
            ClientIn::Mount { seeds, .. } => Asked::Mount { traits: seeds.iter().map(|seed| seed.r#trait.clone()).collect() },
            ClientIn::Start
            | ClientIn::Navigate { .. }
            | ClientIn::OpenOrbital { .. }
            | ClientIn::Location { .. }
            | ClientIn::Back
            | ClientIn::NavigateBack
            | ClientIn::Reopen
            | ClientIn::ViewerChanged
            | ClientIn::Credential { .. } => Asked::Mount { traits: Vec::new() },
            _ => Asked::Frame,
        };
        let number = self.driver.as_ref()?.post(input);
        self.asked.insert(number, asked);
        Some(number)
    }

    fn trait_names(&self) -> Vec<String> {
        self.schema
            .orbitals
            .iter()
            .flat_map(|orbital| orbital.traits.iter().filter_map(|t| t.trait_name().map(str::to_string)))
            .collect()
    }

    /// The host's report of which traits' output is near the viewport: one `(trait, visible)` per box painted now, so a
    /// trait with no box is absent and any visible box puts it on screen. A change posts [`ClientIn::Shown`]; the
    /// kernel decides which `[visible]` ticks that pauses.
    pub fn report_presence(&mut self, boxes: &[(&str, bool)]) {
        let mut outputs: HashMap<&str, TraitOutput> = HashMap::new();
        for (trait_name, visible) in boxes {
            let output = outputs.entry(trait_name).or_insert(TraitOutput::OffScreen);
            if *visible {
                *output = TraitOutput::OnScreen;
            }
        }
        for trait_name in self.trait_names() {
            let output = outputs.get(trait_name.as_str()).copied().unwrap_or(TraitOutput::Absent);
            let last = self.shown_reported.get(&trait_name).copied().unwrap_or(TraitOutput::Absent);
            if output == last {
                continue;
            }
            self.shown_reported.insert(trait_name.clone(), output);
            self.post(ClientIn::Shown { trait_name, output });
        }
    }

    /// Open the kernel's first page (EXEC-ENDPOINT-3), or the page at `path` when the host was opened at one, and start
    /// the live stream when the host has one. No presence is posted: an unreported trait is on screen by the kernel's default (EXEC-TICK-4).
    pub fn start(&mut self, path: Option<&str>) {
        if self.driver.as_ref().is_some_and(PortDriver::feeds) {
            self.post(ClientIn::Views { frames: true, feed: true });
        }
        self.post(match path {
            Some(path) => ClientIn::Location { path: path.to_string() },
            None => ClientIn::Start,
        });
    }

    /// Run what was posted and paint every out; hand back the I/O that blocks (register, legs) for the host to do off the
    /// thread that paints and answer with [`Self::answer`]. A core with no bridge refuses its legs here.
    pub fn run(&mut self) -> Vec<HostCall> {
        self.run_work(false)
    }

    /// [`Self::run`], stopping at the first I/O when the host does `one` at a time ([`PortDriver::run_to_io`]).
    fn run_work(&mut self, one: bool) -> Vec<HostCall> {
        let mut calls = Vec::new();
        loop {
            calls.append(&mut self.leaving);
            let Some(driver) = self.driver.as_ref().filter(|_| !one || calls.is_empty()) else { return calls };
            let now = self.now_ms();
            let work = if one { driver.run_to_io(now) } else { driver.run(now) };
            if work.is_empty() {
                return calls;
            }
            let bridged = driver.bridge().is_some();
            let client = driver.port().kernel().embedded().client_id().to_string();
            let mut again = false;
            for item in work {
                match item {
                    PortWork::Register => calls.push(HostCall { client: client.clone(), io: HostIo::Register { schema: Box::new(self.schema.clone()) } }),
                    PortWork::Leg { ask, .. } if !bridged => {
                        again = true;
                        if let Some(driver) = self.driver.as_ref().filter(|_| self.client() == Some(client.as_str())) {
                            driver.answer(ask, Err(BridgeError::InvalidRequest("this host has no server".to_string())));
                        }
                    }
                    PortWork::Leg { ask, orbital, leg } => calls.push(HostCall { client: client.clone(), io: HostIo::Leg { ask, orbital, leg } }),
                    // The rest of what a client that was restarted painted is the last viewer's; what it asked the server still goes.
                    PortWork::Out(_) if self.client() != Some(client.as_str()) => {}
                    PortWork::Out(out) => {
                        again = true;
                        self.fold(*out, now);
                    }
                }
            }
            if !again {
                return calls;
            }
        }
    }

    /// The answer to a [`HostCall`]; the next [`Self::run`] paints what it led to. One the client before a restart asked
    /// for is dropped.
    pub fn answer(&mut self, answer: HostAnswer) {
        let Some(driver) = self.driver.as_ref().filter(|_| self.client() == Some(answer.client.as_str())) else { return };
        match answer.answered {
            HostAnswered::Registered(topology) => driver.registered(topology),
            HostAnswered::Leg { ask, response } => driver.answer(ask, *response),
        }
    }

    /// [`Self::run`] doing the I/O on the calling thread until nothing waits on the bridge: a terminal, a probe, a test.
    /// A register the host refused is asked once per call: the port asks again on a later run.
    pub fn run_blocking(&mut self) {
        let mut refused = false;
        loop {
            let calls = self.run_work(true);
            if calls.is_empty() {
                return;
            }
            let Some(bridge) = self.bridge() else { return };
            for call in calls {
                if refused && matches!(call.io, HostIo::Register { .. }) {
                    return;
                }
                let answer = call.call(bridge.as_ref());
                refused |= matches!(answer.answered, HostAnswered::Registered(Err(_)));
                self.answer(answer);
            }
        }
    }

    /// Whether anything was painted since the last call (the host repaints then).
    pub fn take_painted(&mut self) -> bool {
        std::mem::take(&mut self.painted)
    }

    /// When the port next wants a [`ClientIn::Wake`], in milliseconds from now (`None`: nothing is due).
    pub fn next_wake_in_ms(&self) -> Option<u64> {
        self.next_wake_ms.map(|at| at.saturating_sub(self.now_ms()))
    }

    /// Post the port's wake when it is due; `true` when one was posted. A frame loop calls it each frame.
    pub fn wake_if_due(&mut self) -> bool {
        if self.next_wake_in_ms() != Some(0) {
            return false;
        }
        self.next_wake_ms = None;
        self.post(ClientIn::Wake { picture: true }).is_some()
    }

    /// Paint one out of the port.
    fn fold(&mut self, out: ClientOut, now_ms: u64) {
        match out {
            ClientOut::Page { input, path, page, params, host_sign_in, left, trail, rewritten, .. } => {
                self.trail = trail;
                if rewritten {
                    self.page_path = Some(path);
                    self.route_params = match params {
                        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                        _ => ValueMap::default(),
                    };
                    return;
                }
                if host_sign_in {
                    let return_to = params.get("returnTo").and_then(|v| v.as_str()).map(str::to_string);
                    self.sign_in = Some(return_to);
                    return;
                }
                let Some(page) = page else {
                    tracing::warn!(target: "almadar::client", path = %path, "navigate: no page matches");
                    self.status_message = Some((format!("No page at {path}"), true));
                    return;
                };
                for contents in self.ui_slots.values_mut() {
                    contents.retain(|content| content.source_trait.as_ref().is_none_or(|source| !left.contains(source)));
                }
                for gone in &left {
                    self.trait_content.shift_remove(gone.as_str());
                    self.trait_rendered_empty.remove(gone);
                }
                let Some(circuit) = self.kernel().map(|kernel| kernel.embedded().page_circuit(Some(&page), None)) else { return };
                let circuit = match circuit {
                    Ok(circuit) => circuit,
                    Err(error) => return self.report_fault(&BridgeError::Server(error).to_string()),
                };
                self.embedded = circuit.embedded_by.into_iter().collect();
                let scope: Vec<String> = circuit.mounts.into_iter().map(|seed| seed.r#trait).collect();
                if let Some(idx) = (0..self.schema.orbitals.len()).find(|&idx| pages_of(&self.schema, idx).any(|p| p.name == page)) {
                    self.current_orbital_idx = idx;
                }
                if let Some(first) = scope.first() {
                    self.current_trait_name = first.clone();
                }
                self.read_active_state();
                self.page_scope = Some(scope.iter().cloned().collect());
                self.current_page = Some(page);
                self.page_path = Some(path);
                self.route_params = match params {
                    Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                    _ => ValueMap::default(),
                };
                self.asked.insert(input, Asked::Mount { traits: scope.clone() });
                self.begin_mount(scope);
                self.painted = true;
            }
            ClientOut::ViewerChanged { path, .. } => self.restart(path.as_deref()),
            ClientOut::Mounted { input, seeds, awaiting, embedded } => {
                self.name_program_embedded(embedded);
                if let Some(Asked::Mount { traits }) = self.asked.get(&input) {
                    if traits.is_empty() {
                        let entered: Vec<String> = seeds.iter().map(|seed| seed.trait_name.clone()).collect();
                        self.asked.insert(input, Asked::Mount { traits: entered.clone() });
                        self.begin_mount(entered);
                    }
                }
                for seed in seeds {
                    self.process_response("INIT", Some(seed.trait_name), seed.response);
                }
                self.await_input(input, &awaiting);
            }
            ClientOut::Local { input, responses, awaiting } => {
                for response in responses {
                    self.fold_response(input, response);
                }
                self.await_input(input, &awaiting);
            }
            ClientOut::Awaiting { input, awaiting } => self.await_input(input, &awaiting),
            ClientOut::Folded { input, response } => self.fold_response(input, *response),
            ClientOut::Done { input, responses, item, external, embedded, .. } => {
                if let Some(embedded) = embedded {
                    self.name_program_embedded(embedded);
                }
                self.pending_external_opens.extend(external);
                for response in responses {
                    if item.is_some() && !response.success {
                        tracing::warn!(target: "almadar::client", ?item, error = ?response.error, "a dispatch the host ran on its own was refused; nothing applied");
                        continue;
                    }
                    self.fold_response(input, response);
                }
                self.painted |= item.is_some();
                self.end_input(input);
            }
            ClientOut::Failed { input, message, item: Some(item), notice, .. } => {
                tracing::warn!(target: "almadar::client", ?item, %message, "a live frame was not applied");
                if notice.is_some() {
                    self.notice = notice;
                }
                self.painted = true;
                self.end_input(input);
            }
            ClientOut::Failed { input, message, trait_name, notice, .. } => {
                tracing::error!(target: "almadar::client", input, trait = ?trait_name, %message, "port input failed");
                let mounting = matches!(self.asked.get(&input), Some(Asked::Mount { traits }) if !traits.is_empty());
                if notice.is_some() {
                    if mounting {
                        self.drop_mounting();
                    }
                    self.notice = notice;
                } else if mounting {
                    self.fail_mount(trait_name.as_deref(), message.clone());
                }
                self.report_fault(&message);
                self.painted = true;
                self.end_input(input);
            }
            ClientOut::NoticeCleared { .. } => self.painted |= self.notice.take().is_some(),
            ClientOut::Trail { trail, .. } => {
                self.trail = trail;
                self.painted = true;
            }
            ClientOut::NextWake { in_ms, picture } => {
                self.next_wake_ms = if picture { Some(now_ms) } else { in_ms.map(|ms| now_ms.saturating_add(ms)) };
            }
            ClientOut::Entered { .. } => {}
            ClientOut::Traced { batch } => {
                if let Some(told) = &self.on_traced {
                    told(&batch);
                }
            }
            other => tracing::debug!(target: "almadar::client", out = ?other, "port out with nothing to paint"),
        }
    }

    /// Paint `message` as the status error; one already shown repaints nothing.
    fn report_fault(&mut self, message: &str) {
        let status = Some((format!("Error: {message}"), true));
        if self.status_message == status {
            return;
        }
        tracing::error!(target: "almadar::client", %message, "client fault");
        self.status_message = status;
        self.painted = true;
    }

    fn fold_response(&mut self, input: u64, response: EventResponse) {
        let (event, trait_name) = match self.asked.get(&input) {
            Some(Asked::Dispatch { trait_name, event }) => (event.clone(), Some(trait_name.clone())),
            Some(Asked::Mount { .. }) => ("INIT".to_string(), None),
            _ => ("frame".to_string(), None),
        };
        self.process_response(&event, trait_name, response);
    }

    fn await_input(&mut self, input: u64, awaiting: &[crate::kernel::AwaitingTrait]) {
        if awaiting.is_empty() {
            return;
        }
        if let Some(token) = self.begin_awaiting(awaiting, orbital_core_base::time_util::instant_now()) {
            self.awaiting_by_input.entry(input).or_default().push(token);
        }
    }

    fn end_input(&mut self, input: u64) {
        self.asked.remove(&input);
        for token in self.awaiting_by_input.remove(&input).unwrap_or_default() {
            self.end_awaiting(token);
        }
    }

    /// A row-set reference resolved for the viewer it is signed in as, by the store's location: a server-held entity's
    /// rows by the bridge (the server holds them and applies `@read`), the rest by the client kernel. Renderers reach
    /// `@read`-checked rows only through here.
    pub fn resolve_rows(
        &self,
        reference: &orbital_core_base::row_set::RowSetRef,
    ) -> Result<crate::row_query::RowPage, String> {
        let bridge = self.bridge();
        match self.kernel() {
            Some(kernel) => kernel.resolve_rows_through(reference, bridge.as_deref()),
            None => Err("no store to resolve a row set against".to_string()),
        }
    }



    /// Whether this core posts to a server.
    pub fn is_online(&self) -> bool {
        self.driver.as_ref().is_some_and(PortDriver::feeds)
    }

    /// The active orbital's name (server addressing); empty when the program has none.
    pub fn orbital_name(&self) -> String {
        self.schema
            .orbitals
            .get(self.current_orbital_idx)
            .map(|o| o.name.to_string())
            .unwrap_or_default()
    }

    /// Trait names of the active orbital (for the per-trait INIT sweep).
    pub fn current_orbital_traits(&self) -> Vec<String> {
        self.schema
            .orbitals
            .get(self.current_orbital_idx)
            .map(|o| {
                o.traits
                    .iter()
                    .filter_map(|t| t.trait_name().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Index of the orbital that owns `trait_name` (for switching the active orbital to a
    /// trait being driven in isolation, e.g. by the screenshot frame-walker).
    pub fn orbital_index_of_trait(&self, trait_name: &str) -> Option<usize> {
        self.schema
            .orbitals
            .iter()
            .position(|o| o.traits.iter().any(|t| t.trait_name() == Some(trait_name)))
    }

    /// Mount every trait of the active orbital and paint it, synchronously (the Layer-2 verifier walks orbitals so).
    pub fn init_all_traits_blocking(&mut self) {
        let seeds = init_seeds(&self.current_orbital_traits());
        self.begin_mount(seeds.iter().map(|seed| seed.r#trait.clone()).collect());
        self.post(ClientIn::Mount { route: None, crumb: None, seeds, payload: None });
        self.run_blocking();
    }

    fn name_program_embedded(&mut self, embedded: Vec<String>) {
        self.program_embedded = embedded.into_iter().collect();
        if self.page_scope.is_none() {
            self.embedded = self.program_embedded.clone();
        }
    }

    fn begin_mount(&mut self, traits: Vec<String>) {
        self.mount_fault = None;
        self.notice = None;
        self.mounting_traits = traits;
    }

    /// Record that the mount in flight failed with `message`, rolling back what its traits painted (the web's `slotFlush.rollback`).
    /// `failed` is the trait the kernel named.
    pub fn fail_mount(&mut self, failed: Option<&str>, message: String) {
        self.drop_mounting();
        self.mount_fault = Some(MountFault { trait_name: self.named_or_entering(failed), message });
    }

    fn drop_mounting(&mut self) {
        let mounting = &self.mounting_traits;
        for contents in self.ui_slots.values_mut() {
            contents.retain(|content| content.source_trait.as_ref().is_none_or(|source| !mounting.contains(source)));
        }
    }

    /// The notice's Try again: the open page mounts again. The next [`Self::run`] does it.
    pub fn retry(&mut self) {
        self.notice = None;
        self.painted = true;
        self.post(ClientIn::Reopen);
    }

    fn named_or_entering(&self, failed: Option<&str>) -> String {
        failed.map_or_else(|| self.mounting_traits.join(", "), str::to_string)
    }

    /// Record that the kernel refused the client program, so there is no circuit to run.
    pub fn refuse_circuit(&mut self, message: String) {
        self.circuit_fault = Some(message);
    }

    /// The circuit refusal as the `error-state` the web's `OrbPreview` paints (default title, the kernel message).
    pub fn circuit_fault_content(&self) -> Option<SlotContent> {
        let message = self.circuit_fault.as_ref()?;
        let mut fields = ValueMap::new();
        fields.insert("type".into(), Value::string("error-state"));
        fields.insert("message".into(), Value::string(message.as_str()));
        fields.insert(
            "data-testid".into(),
            Value::string(PAGE_CIRCUIT_ERROR_TESTID),
        );
        Some(SlotContent {
            pattern: "error-state".to_string(),
            props: Value::object(fields),
            entity: None,
            source_trait: None,
        })
    }

    /// The mount failure as the `main` slot entry the web paints: an `error-state` naming the trait and the kernel message.
    pub fn mount_fault_content(&self) -> Option<SlotContent> {
        let fault = self.mount_fault.as_ref()?;
        let mut fields = ValueMap::new();
        fields.insert("type".into(), Value::string("error-state"));
        fields.insert(
            "title".into(),
            Value::string(format!("{} failed to start", fault.trait_name)),
        );
        fields.insert("message".into(), Value::string(fault.message.as_str()));
        fields.insert(
            "data-testid".into(),
            Value::string(TRAIT_MOUNT_ERROR_TESTID),
        );
        let props = Value::object(fields);
        Some(SlotContent {
            pattern: "error-state".to_string(),
            props,
            entity: None,
            source_trait: Some(MOUNT_ERROR_SOURCE.to_string()),
        })
    }

    /// Dispatch a control's event as the trait whose content rendered it (`source`), or the
    /// active trait when the content carries none, and paint its answer.
    pub fn dispatch_control(&mut self, event: &str, source: Option<&str>, payload: Value) {
        self.drive_blocking(event, source, payload);
    }

    /// Post a control's event as the trait whose content rendered it (`source`, else the active trait); the next
    /// [`Self::run`] paints its local half and hands back its legs. The row it addresses is the payload's `entityId`.
    pub fn post_control(&mut self, event: &str, source: Option<&str>, payload: Value) -> Option<u64> {
        let trait_name = source.unwrap_or(&self.current_trait_name).to_string();
        if trait_name.is_empty() {
            self.report_fault(&format!("{event}: no trait is active to dispatch it to"));
            return None;
        }
        let entity_id = payload.as_object().and_then(|o| o.get("entityId")).and_then(Value::as_str).map(str::to_string);
        let payload = (!payload.is_null()).then_some(payload);
        self.post(ClientIn::Dispatch { trait_name, entity_id, event: event.to_string(), payload })
    }

    /// Return a host-ask outcome to its authored trait and row address.
    pub fn post_host_completion(&mut self, completion: &HostAskCompletion, event: &str, payload: Value) -> Option<u64> {
        let payload = (!payload.is_null()).then_some(payload);
        self.post(ClientIn::Dispatch {
            trait_name: completion.trait_name.clone(),
            entity_id: completion.entity_id.clone(),
            event: event.to_string(),
            payload,
        })
    }

    /// What a host paints in `slot`: `main` holds the current page's writers only.
    pub fn slot_contents(&self, slot: &str) -> Vec<SlotContent> {
        if slot == "main" {
            return self.page_main_contents();
        }
        self.ui_slots.get(slot).cloned().unwrap_or_default()
    }

    /// Dispatch one event through the port and paint its answer, doing its legs on this thread.
    pub fn drive_blocking(&mut self, event: &str, trait_name: Option<&str>, payload: Value) {
        if self.post_control(event, trait_name, payload).is_some() {
            self.run_blocking();
        }
    }



    /// Whether the schema declares any tick: a host requests continuous repaint then.
    pub fn has_ticks(&self) -> bool {
        self.kernel().is_some_and(|kernel| kernel.tick_count() > 0)
    }

    /// One host frame: when the port's next wake is due, post it and paint what ran, legs on this thread. Answers whether
    /// anything was painted.
    pub fn drive_ticks_blocking(&mut self) -> bool {
        self.wake_if_due();
        self.run_blocking();
        self.take_painted()
    }

    /// The displayed state is the one the kernel holds for the active trait, never a guess.
    fn read_active_state(&mut self) {
        if let Some(kernel) = self.kernel() {
            self.current_state = kernel.embedded().get_state(&self.current_trait_name, None);
        }
    }

    /// Drive and display `trait_name` (its orbital and page), clearing what was shown.
    pub fn set_active_trait(&mut self, trait_name: &str) {
        if let Some(idx) = self.orbital_index_of_trait(trait_name) {
            self.current_orbital_idx = idx;
        }
        self.current_trait_name = trait_name.to_string();
        self.read_active_state();
        self.show_page_of(trait_name);
        self.ui_slots.clear();
        self.trait_content.clear();
        self.trait_rendered_empty.clear();
    }

    /// Switch the active orbital (caller re-inits to repopulate).
    pub fn set_orbital(&mut self, idx: usize) {
        if let Some(orbital) = self.schema.orbitals.get(idx) {
            self.current_orbital_idx = idx;
            self.current_trait_name = orbital.traits.first().and_then(|t| t.trait_name()).map(str::to_string).unwrap_or_default();
            let name = orbital.name.to_string();
            self.read_active_state();
            self.ui_slots.clear();
            self.trait_content.clear();
            self.trait_rendered_empty.clear();
            self.current_page = None;
            let first = self.kernel().and_then(|kernel| {
                let path = kernel.embedded().kernel().program_turn().first_page_of_orbital(&name)?;
                Some(kernel.embedded().page_circuit(None, Some(&path)))
            });
            match first {
                Some(Ok(circuit)) => self.current_page = circuit.page,
                Some(Err(error)) => self.report_fault(&BridgeError::Server(error).to_string()),
                None => {}
            }
            self.embedded = self.program_embedded.clone();
            self.page_scope = None;
            self.route_params.clear();
        }
    }

    /// The current page's `main` writers, in first-write order (every writer when the orbital
    /// declares no pages).
    pub fn page_main_contents(&self) -> Vec<SlotContent> {
        let page_traits = self.page_traits();
        self.ui_slots
            .get("main")
            .into_iter()
            .flatten()
            .filter(|c| match (&page_traits, c.source_trait.as_deref()) {
                (Some(traits), Some(src)) => traits.contains(src),
                (Some(_), None) => false,
                (None, _) => true,
            })
            .cloned()
            .collect()
    }

    /// The current page's trait names (those its mount enters), or `None` when there is no page to scope by.
    pub fn page_traits(&self) -> Option<std::collections::HashSet<String>> {
        if let Some(scope) = &self.page_scope {
            return Some(scope.clone());
        }
        let page = self.current_page.as_deref()?;
        let def = pages_of(&self.schema, self.current_orbital_idx).find(|p| p.name == page)?;
        Some(def.listed_traits().map(str::to_string).collect())
    }

    /// Show the current orbital's first page that holds `trait_name` (unchanged when none does).
    pub fn show_page_of(&mut self, trait_name: &str) {
        let page = pages_of(&self.schema, self.current_orbital_idx)
            .find(|p| {
                p.traits
                    .iter()
                    .flatten()
                    .any(|t| t.trait_name() == Some(trait_name))
            })
            .map(|p| p.name.clone());
        if page.is_some() {
            self.page_scope = None;
            self.current_page = page;
        }
    }

    /// The locale this client paints in (the kernel's effective one); `None` for a program that declares no locales.
    pub fn locale(&self) -> Option<String> {
        self.kernel().and_then(|kernel| kernel.effective_locale())
    }

    /// The kernel's `canvasTheme`, when this core is driven by a [`ClientKernel`].
    pub fn canvas_theme(&self) -> Option<serde_json::Value> {
        match self.kernel()?.canvas_theme() {
            Ok(theme) => Some(theme),
            Err(error) => {
                tracing::error!(target: "almadar::client", %error, "canvas theme");
                None
            }
        }
    }

    pub fn resolved_theme(&self) -> Option<orbital_core_base::theme::ResolvedTheme> {
        self.kernel()
            .map(|kernel| kernel.resolved_theme())
    }

    pub fn set_theme_mode(&self, mode: orbital_core_base::theme::ThemeMode) {
        if let Some(kernel) = self.kernel() {
            kernel.set_theme_mode(mode);
        }
    }

    /// The compiler's predictions (`crate::ir::await_render_rows_from_resolved`); a
    /// portal slot never opens for a skeleton, as on the web.
    pub fn set_await_renders(&mut self, rows: Vec<orbital_core_base::ir::types::AwaitRenderRow>) {
        self.await_rows = rows
            .into_iter()
            .filter(|r| !orbital_core_base::slots::is_portal_slot(&r.slot))
            .collect();
    }

    /// The theme's busy delay, or `None` when it turns awaiting skeletons off.
    pub fn set_awaiting_motion(&mut self, delay: Option<std::time::Duration>) {
        self.awaiting_motion = delay;
    }

    /// Raise the predictions for a dispatch whose server legs are in flight; `None` when the
    /// theme shows no skeletons or nothing is predicted. End it with [`Self::end_awaiting`].
    pub fn begin_awaiting(
        &mut self,
        awaiting: &[crate::kernel::AwaitingTrait],
        now: orbital_core_base::time_util::Instant,
    ) -> Option<u64> {
        self.awaiting_motion?;
        let renders: Vec<_> = self
            .await_rows
            .iter()
            .filter(|row| {
                awaiting.iter().any(|a| {
                    row.request_trait == a.trait_name
                        && row.event == a.event
                        && row.from.as_ref().is_none_or(|from| from.contains(&a.from))
                })
            })
            .map(|row| orbital_core_base::ir::types::AwaitRender {
                trait_name: row.trait_name.clone(),
                slot: row.slot.clone(),
                skeleton: row.skeleton.clone(),
            })
            .collect();
        if renders.is_empty() {
            return None;
        }
        self.next_await_token += 1;
        self.awaiting.push(AwaitingEntry {
            token: self.next_await_token,
            since: now,
            renders,
        });
        Some(self.next_await_token)
    }

    pub fn end_awaiting(&mut self, token: u64) {
        self.awaiting.retain(|entry| entry.token != token);
    }

    fn visible_awaiting(
        &self,
        now: orbital_core_base::time_util::Instant,
    ) -> impl Iterator<Item = &orbital_core_base::ir::types::AwaitRender> {
        let delay = self.awaiting_motion.unwrap_or_default();
        self.awaiting
            .iter()
            .filter(move |entry| now.duration_since(entry.since) >= delay)
            .flat_map(|entry| entry.renders.iter())
    }

    fn skeleton_content(
        &self,
        render: &orbital_core_base::ir::types::AwaitRender,
    ) -> Option<SlotContent> {
        let node = serde_json::json!({ "type": "skeleton", "spec": render.skeleton });
        let mut content = self.parse_pattern(&from_json_value(&node).ok()?)?;
        content.source_trait = Some(render.trait_name.clone());
        Some(content)
    }

    /// Skeletons standing in for the `main` writers still awaiting their first content.
    pub fn awaiting_main_contents(&self, now: orbital_core_base::time_util::Instant) -> Vec<SlotContent> {
        let written: Vec<&str> = self
            .ui_slots
            .get("main")
            .map(|c| c.iter().filter_map(|c| c.source_trait.as_deref()).collect())
            .unwrap_or_default();
        let page_traits = self.page_traits();
        let mut out: Vec<SlotContent> = Vec::new();
        for render in self.visible_awaiting(now) {
            let fresh = render.slot == "main"
                && page_traits
                    .as_ref()
                    .is_none_or(|t| t.contains(&render.trait_name))
                && !self.embedded.contains(&render.trait_name)
                && !written.contains(&render.trait_name.as_str())
                && !out
                    .iter()
                    .any(|c| c.source_trait.as_deref() == Some(render.trait_name.as_str()));
            if fresh {
                out.extend(self.skeleton_content(render));
            }
        }
        out
    }

    /// `trait_content` with a skeleton for an embedded trait that awaits its first content (its
    /// host's `@trait.X` frame shows it).
    pub fn trait_content_with_awaiting(&self, now: orbital_core_base::time_util::Instant) -> ValueMap {
        let mut content = self.trait_content.clone();
        for render in self.visible_awaiting(now) {
            if self.embedded.contains(&render.trait_name)
                && !content.contains_key(&render.trait_name)
            {
                if let Some(skeleton) = self.skeleton_content(render) {
                    content.insert(render.trait_name.clone().into(), skeleton.props);
                }
            }
        }
        content
    }

    /// Every empty non-`main`, non-portal slot with a visible prediction, with its skeleton.
    pub fn awaiting_slot_contents(&self, now: orbital_core_base::time_util::Instant) -> Vec<(String, SlotContent)> {
        let mut slots: Vec<String> = self.visible_awaiting(now).map(|r| r.slot.clone()).collect();
        slots.sort();
        slots.dedup();
        slots
            .into_iter()
            .filter_map(|slot| {
                self.awaiting_slot_content(&slot, now)
                    .map(|content| (slot, content))
            })
            .collect()
    }

    /// Whether any dispatch still awaits its server legs (the frame loop keeps repainting so a
    /// skeleton appears once the busy delay passes).
    pub fn has_awaiting(&self) -> bool {
        !self.awaiting.is_empty()
    }

    /// A skeleton for a non-`main`, non-portal slot that is still empty.
    pub fn awaiting_slot_content(&self, slot: &str, now: orbital_core_base::time_util::Instant) -> Option<SlotContent> {
        if slot == "main" || self.ui_slots.get(slot).is_some_and(|c| !c.is_empty()) {
            return None;
        }
        let render = self
            .visible_awaiting(now)
            .find(|r| r.slot == slot && !self.embedded.contains(&r.trait_name))?;
        self.skeleton_content(render)
    }

    /// `src`'s `main` render: replaces its earlier one in place (first-write order, as web
    /// `useUISlots.aggregateSlot` and the native shells stack them), appends a first one, and
    /// a `None` (a `null` render) clears only `src`'s.
    fn write_main(&mut self, src: &str, component: Option<SlotContent>) {
        let main = self.ui_slots.entry("main".to_string()).or_default();
        let at = main
            .iter()
            .position(|c| c.source_trait.as_deref() == Some(src));
        match (component, at) {
            (Some(mut component), Some(i)) => {
                component.source_trait = Some(src.to_string());
                main[i] = component;
            }
            (Some(mut component), None) => {
                component.source_trait = Some(src.to_string());
                main.push(component);
            }
            (None, Some(i)) => {
                main.remove(i);
            }
            (None, None) => {}
        }
        if main.is_empty() {
            self.ui_slots.remove("main");
        }
    }

    /// Process a server response into state/entities/slots. `_req_trait` is the trait the event was fired for; the
    /// kernel already attributed every effect and delivered every emit.
    pub fn process_response(
        &mut self,
        event: &str,
        _req_trait: Option<String>,
        response: EventResponse,
    ) {
        if !response.success {
            // A failure with no text is told by the codes the kernel sent.
            let reason = response.error.unwrap_or_else(|| {
                response.rejections.iter().flatten().map(|r| wire_code(r.code)).collect::<Vec<_>>().join(", ")
            });
            self.status_message = Some((reason, true));
            return;
        }

        let active = self.current_trait_name.clone();

        for (entity_type, rows) in response.data.into_iter().flatten() {
            debug!(entity_type = %entity_type, count = rows.len(), "Caching entities");
            self.entities.insert(entity_type, rows.into_iter().map(Arc::new).collect());
        }
        // Rows the client kernel holds are its own: a fold lands a server's rows there, not in the response it presents.
        if let Some(kernel) = self.driver.as_ref().map(|driver| driver.port().kernel()) {
            self.entities.extend(kernel.held_tables());
        }

        // The trait that produced each client effect: `clientEffectsByTrait` is the one spelling of source attribution.
        let paired: Vec<(String, ClientEffect)> = response
            .client_effects_by_trait
            .into_iter()
            .flatten()
            .map(|e| (e.trait_name, e.effect))
            .collect();

        // Every trait writes its own slots; an embedded trait never writes `main` (its host
        // splices it in via `@trait.X`).
        let is_main = |slot: &str| {
            orbital_core_base::slots::slot_role(slot) == orbital_core_base::slots::SlotRole::Main
        };
        let writes = |embedded: &HashSet<String>, slot: &str, src: &str| !is_main(slot) || !embedded.contains(src);

        // Index every render-ui's (config+props merged) content under its SOURCE trait so
        // `@trait.X` composition resolves each peer's current view — including peers that
        // render only to an overlay slot (e.g. a popover). A `main` render-ui always wins
        // over an overlay one for the same source, so a peer's overlay content never
        // shadows its primary view.
        for (src, effect) in &paired {
            if let ClientEffect::RenderUi { slot, config, .. } = effect {
                if config.is_none() {
                    if is_main(slot) {
                        self.trait_content.shift_remove(src);
                        self.trait_rendered_empty.insert(src.clone());
                    }
                } else if let Some(content) = effect.render_ui_value() {
                    if is_main(slot) {
                        self.trait_rendered_empty.remove(src);
                        self.trait_content.insert(src.clone().into(), content);
                    } else {
                        self.trait_content
                            .entry(src.clone().into())
                            .or_insert(content);
                    }
                }
            }
        }

        // Advance the displayed state from the whole-orbital snapshot only when the
        // ACTIVE trait is present in it (a background per-trait INIT elsewhere must not
        // clobber the view the user is looking at).
        match response.states.get(&active) {
            Some(state) => self.current_state = state.clone(),
            None => self.read_active_state(),
        }

        // Clear the non-`main` slots about to be re-rendered; `main` is per source (below).
        // A `null` config leaves the slot cleared (parse_pattern → None below).
        let to_clear: std::collections::HashSet<String> = paired
            .iter()
            .filter_map(|(src, effect)| match effect {
                ClientEffect::RenderUi { slot, .. } if writes(&self.embedded, slot, src) && !is_main(slot) => {
                    Some(slot.clone())
                }
                _ => None,
            })
            .collect();
        for slot in &to_clear {
            self.ui_slots.remove(slot);
        }
        for (_, effect) in &paired {
            if let ClientEffect::RenderUi { slot, .. } = effect {
                self.slot_faults.remove(slot);
            }
        }
        for rejection in response.rejections.iter().flatten() {
            if let (crate::effects::response::TransitionRejectionCode::RepaintFailed, Some(slot)) =
                (rejection.code, &rejection.slot)
            {
                self.slot_faults
                    .insert(slot.clone(), rejection.error.clone().unwrap_or_else(|| wire_code(rejection.code)));
            }
        }

        for (src, effect) in paired {
            let rendered = effect.render_ui_value();
            match effect {
                ClientEffect::RenderUi { slot, .. } => {
                    if !writes(&self.embedded, &slot, &src) {
                        continue; // embedded `main`: spliced by its host
                    }
                    if is_main(&slot) {
                        let component = rendered.and_then(|content| self.parse_pattern(&content));
                        self.write_main(&src, component);
                        continue;
                    }
                    if let Some(content) = rendered {
                        if let Some(mut component) = self.parse_pattern(&content) {
                            component.source_trait = Some(src);
                            self.ui_slots.entry(slot).or_default().push(component);
                        }
                    }
                }
                other => self.execute_client_effect(other, &src),
            }
        }

        // `emit` no longer appears in `clientEffects` (§156): the kernel delivered every emit its response carries (the
        // emitter's own arm and its listeners, a server answer's emits included), so the core queues none.

        if event == "INIT" {
            let failure = response.rejections.iter().flatten().find(|r| {
                r.code == crate::effects::response::TransitionRejectionCode::EffectFailed
            });
            if let Some(failure) = failure {
                self.mount_fault = Some(MountFault {
                    trait_name: self.named_or_entering(failure.trait_name.as_deref()),
                    message: failure.error.clone().unwrap_or_else(|| wire_code(failure.code)),
                });
            }
        }

        self.status_message = None;
        self.painted = true;
    }

    /// Execute a non-render client-side effect (navigate/navigate-back → status).
    /// `origin_trait` is the trait this effect came from. `render-ui` is handled inline
    /// by [`process_response`] (it needs the per-slot suppression rule); this covers the
    /// navigation and host asks, and stays defensive for a direct `RenderUi` call.
    pub fn execute_client_effect(&mut self, effect: ClientEffect, origin_trait: &str) {
        match &effect {
            ClientEffect::RenderUi { slot, .. } => {
                let slot = slot.clone();
                if let Some(content) = effect.render_ui_value() {
                    if let Some(mut component) = self.parse_pattern(&content) {
                        component.source_trait = Some(origin_trait.to_string());
                        self.ui_slots.entry(slot).or_default().push(component);
                    }
                }
            }
            ClientEffect::Navigate { path, params, options } => {
                debug!(path = %path, "Navigate effect");
                let crumb = options.as_ref().and_then(|o| o.crumb.clone());
                let replace = options.as_ref().and_then(|o| o.replace);
                self.post(ClientIn::Navigate { path: path.clone(), params: params.clone(), crumb, replace });
            }
            ClientEffect::NavigateBack => {
                debug!("Navigate-back effect");
                self.post(ClientIn::NavigateBack);
            }
            ClientEffect::HostAsk {
                op,
                args,
                completion,
            } => {
                self.pending_host_asks.push(PendingHostAsk {
                    source_trait: origin_trait.to_string(),
                    op: op.clone(),
                    args: args.clone(),
                    completion: completion.clone(),
                });
            }
        }
    }

    /// Parse a render-ui pattern into a [`SlotContent`] (registry provides a fallback). A bare `@trait.X` string
    /// (`(render-ui main "@trait.X")`) is a whole-slot embed: its content keeps the string as `props`, as the web's
    /// `SlotContent` does, and the host paints that trait's content there.
    /// Whether `trait_name` is embedded (`@trait.X`) by another trait: its `main` render is kept in `trait_content` for
    /// its host to splice, never written to the `main` slot.
    pub fn is_embedded(&self, trait_name: &str) -> bool {
        self.embedded.contains(trait_name)
    }

    pub fn parse_pattern(&self, pattern: &Value) -> Option<SlotContent> {
        if let Some(reference) = pattern
            .as_str()
            .filter(|text| crate::client::recurse::trait_ref_name(text).is_some())
        {
            return Some(SlotContent {
                pattern: "trait-frame".to_string(),
                props: Value::string(reference),
                entity: None,
                source_trait: None,
            });
        }
        let pattern_type = get_string(pattern, "type")?;
        Some(SlotContent {
            pattern: pattern_type,
            props: pattern.clone(),
            entity: None,
            source_trait: None,
        })
    }
}

/// The inline pages of orbital `idx` (a resolved schema inlines them).
fn pages_of(
    schema: &OrbitalSchema,
    idx: usize,
) -> impl Iterator<Item = &orbital_core_base::schema::types::PageDefinition> {
    schema
        .orbitals
        .get(idx)
        .and_then(|o| o.pages.as_ref())
        .into_iter()
        .flatten()
        .filter_map(|p| match p {
            orbital_core_base::schema::types::PageRef::Inline(def) => Some(def),
            _ => None,
        })
}

/// A rejection code as the kernel writes it on the wire.
fn wire_code(code: crate::effects::response::TransitionRejectionCode) -> String {
    serde_json::json!(code).to_string().trim_matches('"').to_string()
}

/// A route pattern matched against a path segment by segment: a `:param` segment matches any
/// value and binds it. `None` when the path is not this route.
fn init_seeds(traits: &[String]) -> Vec<crate::effects::response::MountSeed> {
    traits
        .iter()
        .map(|t| crate::effects::response::MountSeed {
            r#trait: t.clone(),
            event: crate::effects::response::LifecycleEvent::Init,
        })
        .collect()
}

#[cfg(test)]
mod tests;
