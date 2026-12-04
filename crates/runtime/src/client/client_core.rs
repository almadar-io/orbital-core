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

use crate::client::client_kernel::{BegunDispatch, BegunFrame, BegunMount, ClientKernel};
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

/// Pull the target entity id from an event payload (`row.id`, `id`, or `data.id`).
pub fn extract_entity_id(payload: &Value) -> Option<String> {
    let obj = payload.as_object()?;
    let as_id = |v: Option<&Value>| v.and_then(|x| x.as_str()).map(|s| s.to_string());
    as_id(
        obj.get("row")
            .and_then(|r| r.as_object())
            .and_then(|r| r.get("id")),
    )
    .or_else(|| as_id(obj.get("id")))
    .or_else(|| {
        as_id(
            obj.get("data")
                .and_then(|d| d.as_object())
                .and_then(|d| d.get("id")),
        )
    })
}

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
    let worded = outcome.refuse_unprovided(|op| crate::resumable::unprovided_message(op));
    orbital_core_base::host_ask::return_route(completion, &worded)
}

/// The dispatch a client host's answer to a host ask starts: the asking trait and row, and the route event and payload
/// its outcome fires (EXEC-DIST-13).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HostAskRoute {
    #[serde(rename = "trait")]
    pub trait_name: String,
    #[serde(rename = "entityId", skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    pub event: String,
    pub payload: Value,
}

/// [`host_ask_route`] over JSON, the one door every client host returns a host ask through: `completion_json` is the
/// ask's [`HostAskCompletion`], `outcome_json` its [`HostAskOutcome`]; `None` when the ask declared no route for it.
pub fn host_ask_route_json(completion_json: &str, outcome_json: &str) -> Result<Option<HostAskRoute>, String> {
    let completion: HostAskCompletion = orbital_core_base::json_value::parse_deep_json(completion_json, "completion_json")?;
    let outcome: HostAskOutcome = orbital_core_base::json_value::parse_deep_json(outcome_json, "outcome_json")?;
    Ok(host_ask_route(&completion, &outcome).map(|(event, payload)| HostAskRoute { trait_name: completion.trait_name, entity_id: completion.entity_id, event, payload }))
}

/// A page mount whose trait failed to start (the web paints it as the `error-state` named by `TRAIT_MOUNT_ERROR_TESTID`).
#[derive(Debug, Clone, PartialEq)]
pub struct MountFault {
    /// The failing trait, or the entering traits joined by `, ` when the failure names none.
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
    /// Server bridge (HTTP or in-process kernel) for the closed circuit. Legacy
    /// path — a core constructed with [`ClientKernel::new`] (`Self::client_kernel`
    /// is `Some`) drives `drive_blocking`/`drive_ticks_blocking` through the client
    /// kernel instead; this field stays populated ONLY for `KernelBridge`/verify
    /// callers ([`ClientCore::new`]), which never set `client_kernel`.
    pub server_bridge: Option<Arc<dyn crate::client::bridge::ServerBridge>>,
    /// The client-role kernel (Client env + `ServerLegCollector` + mode-aware
    /// post/fold), when this core was built with [`ClientCore::with_client_kernel`].
    /// `drive_blocking`/`drive_ticks_blocking` prefer this over `server_bridge`.
    pub client_kernel: Option<Arc<ClientKernel>>,
    /// Active orbital index.
    pub current_orbital_idx: usize,
    /// Active trait name.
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
    pub entities: HashMap<String, Vec<Value>>,
    /// Status message (text, is_error).
    pub status_message: Option<(String, bool)>,
    /// The last page mount's failure; a new mount clears it.
    pub mount_fault: Option<MountFault>,
    /// Why the client circuit could not start (the kernel refused the program); the host paints it.
    pub circuit_fault: Option<String>,
    /// The traits the current mount is entering.
    mounting_traits: Vec<String>,
    /// Events queued during rendering, fired on the next frame.
    /// Events queued during a frame to be re-fired afterward. Each carries its
    /// **origin trait** (`Some` for an effect-emitted follow-up, which must be
    /// re-dispatched to the trait that emitted it — e.g. a `fetch`'s `BrowseItemLoaded`
    /// back to the browse trait; `None` for a user action, which targets the active trait).
    pub pending_events: Vec<(String, Option<String>, Value)>,
    /// Ordered client-site asks handed to the host under EXEC-DIST-13.
    pub pending_host_asks: Vec<PendingHostAsk>,
    /// Entity currently being edited (for form pre-population).
    pub editing_entity: Option<Value>,
    /// Traits a host embeds (`traitEmbedIds`): they render at the host's `@trait.X` site,
    /// never as a `main` writer of their own.
    embedded: std::collections::HashSet<String>,
    /// The compiler's `awaitRender` predictions outside portal slots, the dispatches awaiting
    /// their server legs, and the theme's busy delay (`None`: the theme shows no skeletons).
    /// The page on screen (its name); `main` shows only its traits' writers, as the web and
    /// native routers do. `None` when the orbital declares no pages.
    pub current_page: Option<String>,
    /// The current page's route params (`:param` segments, then the navigate params, which win):
    /// the payload its traits' INIT runs with (the web router's `initPayload`).
    pub route_params: ValueMap,
    /// Set when a `navigate` entered a page: the host mounts it ([`Self::mount_page_blocking`]).
    pub page_entered: bool,
    page_history: Vec<PageVisit>,
    await_rows: Vec<orbital_core_base::ir::types::AwaitRenderRow>,
    awaiting: Vec<AwaitingEntry>,
    next_await_token: u64,
    awaiting_motion: Option<std::time::Duration>,
    ticks_started: web_time::Instant,
    /// Where the program's lazy pages are read from (EXEC-LOAD-2); `None` opens no lazy page.
    lazy_source: Option<Arc<dyn crate::LazySource>>,
}

#[derive(Debug, Clone)]
pub enum PendingPageMount {
    Batch(BegunMount),
    Single(BegunDispatch),
}

impl PendingPageMount {
    pub fn awaiting(&self) -> Vec<crate::kernel::AwaitingTrait> {
        match self {
            Self::Batch(begun) => begun.awaiting().cloned().collect(),
            Self::Single(begun) => begun.awaiting().to_vec(),
        }
    }

    pub fn has_legs(&self) -> bool {
        match self {
            Self::Batch(begun) => begun.has_legs(),
            Self::Single(begun) => begun.has_legs(),
        }
    }

    pub fn settle(&self, kernel: &ClientKernel) -> Result<EventResponse, BridgeError> {
        match self {
            Self::Batch(begun) => kernel.settle_mount(begun),
            Self::Single(begun) => kernel.settle(begun),
        }
    }
}

struct AwaitingEntry {
    token: u64,
    since: web_time::Instant,
    renders: Vec<orbital_core_base::ir::types::AwaitRender>,
}

impl ClientCore {
    /// Build a core for `schema` wired to an optional bridge, seeded with the first
    /// orbital's first trait as the active trait.
    pub fn new(
        schema: OrbitalSchema,
        server_bridge: Option<Arc<dyn crate::client::bridge::ServerBridge>>,
    ) -> Self {
        let (start_idx, current_page) = match default_page(&schema) {
            Some((idx, page)) => (idx, Some(page)),
            None => (0, None),
        };
        let current_trait_name = schema
            .orbitals
            .get(start_idx)
            .and_then(|orbital| orbital.traits.first())
            .and_then(|t| t.trait_name())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Unknown".to_string());
        let embedded = embedded_traits(&schema);

        Self {
            schema,
            server_bridge,
            client_kernel: None,
            current_orbital_idx: start_idx,
            current_trait_name,
            current_state: "browsing".to_string(),
            ui_slots: HashMap::new(),
            slot_faults: HashMap::new(),
            trait_content: ValueMap::default(),
            trait_rendered_empty: HashSet::new(),
            form_data: HashMap::new(),
            entities: HashMap::new(),
            status_message: None,
            mount_fault: None,
            circuit_fault: None,
            mounting_traits: Vec::new(),
            pending_events: Vec::new(),
            pending_host_asks: Vec::new(),
            editing_entity: None,
            embedded,
            current_page,
            route_params: ValueMap::default(),
            page_entered: false,
            page_history: Vec::new(),
            await_rows: Vec::new(),
            awaiting: Vec::new(),
            next_await_token: 0,
            awaiting_motion: None,
            ticks_started: web_time::Instant::now(),
            lazy_source: None,
        }
    }

    /// Declare where this client reads its program's lazy pages from (EXEC-LOAD-2), as the web preview's lazy loader.
    pub fn set_lazy_source(&mut self, source: Arc<dyn crate::LazySource>) {
        self.lazy_source = Some(source);
    }

    /// When a lazy page not loaded yet is the best match for `path` among the route pages and the lazy pages (the web's
    /// one ranking), load its program into the client kernel and add its orbitals to this client's program. `false` when
    /// it could not be loaded; the status says why.
    fn load_lazy_route(&mut self, path: &str) -> bool {
        let loaded = |schema: &OrbitalSchema, orbital: &str| schema.orbitals.iter().any(|o| o.name == orbital);
        let pending: Vec<orbital_core_base::schema::types::LazyPage> = self
            .schema
            .lazy_pages
            .iter()
            .flatten()
            .filter(|page| page.protocol.is_none() && !loaded(&self.schema, &page.orbital))
            .cloned()
            .collect();
        if pending.is_empty() {
            return true;
        }
        let routes: Vec<String> = (0..self.schema.orbitals.len())
            .flat_map(|idx| route_pages_of(&self.schema, idx).map(|p| p.path.clone()))
            .chain(pending.iter().map(|page| page.path.clone()))
            .collect();
        let Some(best) = orbital_core_base::route::best_path_match(path, routes.iter().map(String::as_str)) else {
            return true;
        };
        let Some(page) = pending.iter().find(|page| page.path == best) else {
            return true;
        };
        let failed = |reason: String| (format!("Could not open {} ({}): {reason}", page.path, page.orb_ref), true);
        let Some(source) = self.lazy_source.clone() else {
            tracing::warn!(target: "almadar::client", path = %path, file = %page.orb_ref, "navigate: no lazy source for a lazy page");
            self.status_message = Some(failed("this host loads no lazy pages".into()));
            return false;
        };
        let program = match source.read(&page.orb_ref) {
            Ok(program) => program.schema,
            Err(reason) => {
                tracing::warn!(target: "almadar::client", path = %path, file = %page.orb_ref, %reason, "navigate: lazy page not read");
                self.status_message = Some(failed(reason));
                return false;
            }
        };
        if let Some(kernel) = &self.client_kernel {
            if let Err(error) = kernel.register_lazy(program.clone()) {
                self.status_message = Some(failed(error.to_string()));
                return false;
            }
        }
        let added: Vec<_> = program.orbitals.into_iter().filter(|o| !loaded(&self.schema, &o.name)).collect();
        self.schema.orbitals.extend(added);
        true
    }

    /// A row-set reference resolved for the viewer it is signed in as, by the store's location: the client-role
    /// kernel when there is one, else the server bridge (the server holds the rows and applies `@read`); `Err`
    /// when this core has neither. Renderers reach `@read`-checked rows only through here.
    pub fn resolve_rows(
        &self,
        reference: &orbital_core_base::row_set::RowSetRef,
    ) -> Result<crate::row_query::RowPage, String> {
        match (&self.client_kernel, &self.server_bridge) {
            (Some(kernel), _) => kernel.resolve_rows(reference),
            (None, Some(bridge)) => bridge.resolve_rows(reference).map_err(|e| e.to_string()),
            (None, None) => Err("no store to resolve a row set against".to_string()),
        }
    }

    /// Build a core driven by the client-role kernel (`client_kernel.rs`) instead
    /// of a bare [`crate::client::bridge::ServerBridge`] — `drive_blocking`/
    /// `drive_ticks_blocking` route through [`ClientKernel::dispatch`]/[`ClientKernel::frame`],
    /// which apply the mode-aware post/fold circuit (`HybridClientOnly` never
    /// posts, `RuntimeOptimistic` snapshots + rolls back, `PersistedAwaited` folds
    /// before presenting). `server_bridge` stays `None` on this path.
    pub fn with_client_kernel(schema: OrbitalSchema, client_kernel: Arc<ClientKernel>) -> Self {
        let mut core = Self::new(schema, None);
        core.awaiting_motion = client_kernel.awaiting_motion();
        core.client_kernel = Some(client_kernel);
        if let Some(route) = core.page_mount_route() {
            core.set_route_locale(&route);
        }
        core
    }

    /// Whether this core has a live transport — a `client_kernel` core reads its
    /// own [`ClientKernel::is_online`] (its `server_bridge` field stays `None`),
    /// a legacy bridge core reads `server_bridge.is_some()` directly.
    pub fn is_online(&self) -> bool {
        match &self.client_kernel {
            Some(k) => k.is_online(),
            None => self.server_bridge.is_some(),
        }
    }

    /// The active orbital's name (server addressing).
    pub fn orbital_name(&self) -> String {
        self.schema
            .orbitals
            .get(self.current_orbital_idx)
            .map(|o| o.name.to_string())
            .unwrap_or_else(|| "Unknown".to_string())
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

    /// Fire `INIT` for every trait of the active orbital, synchronously (no thread).
    /// Used by `GameApp` and the Layer-2 verifier.
    pub fn init_all_traits_blocking(&mut self) {
        let seeds = init_seeds(&self.current_orbital_traits());
        self.mount_seeds_blocking(&seeds, Value::Null, None);
    }

    fn begin_mount(&mut self, traits: Vec<String>) {
        self.mount_fault = None;
        self.mounting_traits = traits;
    }

    /// Record that the mount in flight failed with `message`, rolling back what its traits painted (the web's `slotFlush.rollback`).
    pub fn fail_mount(&mut self, message: String) {
        let mounting = &self.mounting_traits;
        for contents in self.ui_slots.values_mut() {
            contents.retain(|content| {
                content
                    .source_trait
                    .as_ref()
                    .is_none_or(|source| !mounting.contains(source))
            });
        }
        self.mount_fault = Some(MountFault {
            trait_name: self.mounting_traits.join(", "),
            message,
        });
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

    fn mount_seeds_blocking(
        &mut self,
        seeds: &[crate::effects::response::MountSeed],
        payload: Value,
        route: Option<String>,
    ) {
        self.begin_mount(if seeds.is_empty() {
            vec![self.current_trait_name.clone()]
        } else {
            seeds.iter().map(|seed| seed.r#trait.clone()).collect()
        });
        if seeds.is_empty() {
            self.drive_blocking("INIT", None, payload);
            return;
        }
        if let Some(client_kernel) = self.client_kernel.clone() {
            client_kernel.remount(seeds.iter().map(|seed| seed.r#trait.clone()));
            let settled = client_kernel
                .begin_route_mount(route.as_deref(), &seeds, payload)
                .and_then(|begun| {
                    for (trait_name, local) in begun.locals() {
                        self.process_response("INIT", Some(trait_name.to_string()), local.clone());
                    }
                    client_kernel.settle_mount(&begun)
                });
            match settled {
                Ok(response) => self.process_response("INIT", None, response),
                Err(e) => {
                    tracing::error!(target: "almadar::client", error = %e, "mount refused");
                    self.fail_mount(e.to_string());
                    self.status_message = Some((format!("Error: {e}"), true));
                }
            }
            self.mount_entered_page();
            return;
        }
        for seed in seeds {
            self.drive_blocking("INIT", Some(&seed.r#trait), payload.clone());
        }
    }

    /// Mount the page a `navigate` just entered.
    fn mount_entered_page(&mut self) {
        if std::mem::take(&mut self.page_entered) {
            self.mount_page_blocking();
        }
    }

    /// The seeds a page mount runs: the kernel's mounts of the current page (its traits, then the
    /// traits they embed); the orbital's traits' INITs when it declares no pages.
    pub fn page_mount_seeds(&self) -> Vec<crate::effects::response::MountSeed> {
        let mounts = self
            .client_kernel
            .as_ref()
            .zip(self.current_page.as_deref())
            .and_then(|(kernel, page)| kernel.page_mounts(page).ok())
            .filter(|seeds| !seeds.is_empty());
        mounts.unwrap_or_else(|| init_seeds(&self.page_mount_traits()))
    }

    /// The traits a page mount runs: the current page's, in its declared order (the orbital's
    /// every trait when it declares no pages).
    pub fn page_mount_traits(&self) -> Vec<String> {
        let page = self.current_page.as_deref().and_then(|name| {
            pages_of(&self.schema, self.current_orbital_idx).find(|p| p.name == name)
        });
        match page {
            Some(def) => def
                .traits
                .iter()
                .flatten()
                .filter_map(|t| t.trait_name().map(str::to_string))
                .collect(),
            None => self.current_orbital_traits(),
        }
    }

    /// The INIT payload of a page mount: its route params (`null` when it has none).
    pub fn page_mount_payload(&self) -> Value {
        if self.route_params.is_empty() {
            Value::Null
        } else {
            Value::object(self.route_params.clone())
        }
    }

    /// Mount the current page: its traits' INIT in one round trip, with the route params.
    pub fn mount_page_blocking(&mut self) {
        let seeds = self.page_mount_seeds();
        let payload = self.page_mount_payload();
        let route = self.page_mount_route();
        self.mount_seeds_blocking(&seeds, payload, route);
    }

    /// The path the current page is open at: its declared path with each `:param` segment filled from the route
    /// params (`None` when the orbital declares no such page).
    pub fn page_mount_route(&self) -> Option<String> {
        let name = self.current_page.as_deref()?;
        let page = pages_of(&self.schema, self.current_orbital_idx).find(|p| p.name == name)?;
        Some(fill_route(&page.path, &self.route_params))
    }

    /// Run a page's local mount now; the caller settles its server flight off the UI thread.
    pub fn begin_mount_page(&mut self) -> Result<PendingPageMount, BridgeError> {
        let kernel = self.client_kernel.clone().ok_or_else(|| {
            BridgeError::InvalidRequest("split page mount needs a client kernel".into())
        })?;
        let seeds = self.page_mount_seeds();
        let payload = self.page_mount_payload();
        self.begin_mount(if seeds.is_empty() {
            vec![self.current_trait_name.clone()]
        } else {
            seeds.iter().map(|seed| seed.r#trait.clone()).collect()
        });
        self.page_entered = false;
        if seeds.is_empty() {
            let begun = kernel.begin(&self.current_trait_name, None, "INIT", payload)?;
            self.process_response(
                "INIT",
                Some(self.current_trait_name.clone()),
                begun.local.clone(),
            );
            return Ok(PendingPageMount::Single(begun));
        }
        kernel.remount(seeds.iter().map(|seed| seed.r#trait.clone()));
        let route = self.page_mount_route();
        let begun = kernel.begin_route_mount(route.as_deref(), &seeds, payload)?;
        for (trait_name, local) in begun.locals() {
            self.process_response("INIT", Some(trait_name.to_string()), local.clone());
        }
        Ok(PendingPageMount::Batch(begun))
    }

    pub fn finish_mount_page(&mut self, result: Result<EventResponse, BridgeError>) {
        match result {
            Ok(response) => self.process_response("INIT", None, response),
            Err(error) => {
                self.fail_mount(error.to_string());
                self.status_message = Some((format!("Error: {error}"), true));
            }
        }
    }

    pub fn needs_page_mount(&self) -> bool {
        self.page_entered
    }

    /// Dispatch a control's event as the trait whose content rendered it (`source`), or the
    /// active trait when the content carries none.
    pub fn dispatch_control(&mut self, event: &str, source: Option<&str>, payload: Value) {
        let origin = source
            .map(str::to_string)
            .unwrap_or_else(|| self.current_trait_name.clone());
        self.drive_blocking(event, Some(&origin), payload);
    }

    /// Drive a control's local cascade and paint it before its server leg is posted.
    pub fn begin_control(
        &mut self,
        event: &str,
        source: Option<&str>,
        payload: Value,
    ) -> Result<BegunDispatch, BridgeError> {
        let kernel = self.client_kernel.clone().ok_or_else(|| {
            BridgeError::InvalidRequest("split control dispatch needs a client kernel".into())
        })?;
        let origin = source.unwrap_or(&self.current_trait_name).to_string();
        let entity_id = extract_entity_id(&payload);
        let begun = kernel.begin(&origin, entity_id.as_deref(), event, payload)?;
        self.process_response(event, Some(origin), begun.local.clone());
        Ok(begun)
    }

    /// Return a host-ask outcome to its authored trait and row address.
    pub fn begin_host_completion(
        &mut self,
        completion: &HostAskCompletion,
        event: &str,
        payload: Value,
    ) -> Result<BegunDispatch, BridgeError> {
        let kernel = self.client_kernel.clone().ok_or_else(|| {
            BridgeError::InvalidRequest("host completion needs a client kernel".into())
        })?;
        let begun = kernel.begin(
            &completion.trait_name,
            completion.entity_id.as_deref(),
            event,
            payload,
        )?;
        self.process_response(
            event,
            Some(completion.trait_name.clone()),
            begun.local.clone(),
        );
        Ok(begun)
    }

    pub fn finish_control(
        &mut self,
        begun: &BegunDispatch,
        result: Result<EventResponse, BridgeError>,
    ) {
        match result {
            Ok(response) => self.process_response(
                begun.event(),
                Some(begun.trait_name().to_string()),
                response,
            ),
            Err(error) => self.status_message = Some((format!("Error: {error}"), true)),
        }
    }

    /// What a host paints in `slot`: `main` holds the current page's writers only.
    pub fn slot_contents(&self, slot: &str) -> Vec<SlotContent> {
        if slot == "main" {
            return self.page_main_contents();
        }
        self.ui_slots.get(slot).cloned().unwrap_or_default()
    }

    /// Drain the emitted-event queue, driving each follow-up through the bridge until
    /// quiescent (or `max_rounds` is hit). Mirrors the desktop frame loop's per-frame
    /// `pending_events.drain(..)` pump, headlessly — so a trait that emits a load-complete
    /// event on INIT actually advances from its loading state to its loaded state (where
    /// the data table renders), instead of being frozen on the spinner. The round cap
    /// prevents a runaway emit cycle from spinning forever.
    pub fn settle(&mut self, max_rounds: usize) {
        for _ in 0..max_rounds {
            if self.pending_events.is_empty() {
                return;
            }
            for (event, origin_trait, payload) in std::mem::take(&mut self.pending_events) {
                self.drive_blocking(&event, origin_trait.as_deref(), payload);
            }
        }
    }

    /// Drive one event synchronously through the client kernel (preferred) or the
    /// legacy bridge, and process the response.
    pub fn drive_blocking(&mut self, event: &str, trait_name: Option<&str>, payload: Value) {
        if let Some(client_kernel) = self.client_kernel.clone() {
            // `ClientKernel::dispatch` requires an explicit trait — fall back to
            // the active trait, mirroring the bridge path's server-side default.
            let target_trait = trait_name
                .map(str::to_string)
                .unwrap_or_else(|| self.current_trait_name.clone());
            let entity_id = extract_entity_id(&payload);
            tracing::debug!(
                target: "almadar::client",
                event = %event, trait = %target_trait, entity_id = ?entity_id,
                "drive_blocking: client_kernel dispatch"
            );
            match client_kernel.dispatch(&target_trait, entity_id.as_deref(), event, payload) {
                Ok(response) => {
                    self.process_response(event, trait_name.map(|s| s.to_string()), response);
                    self.mount_entered_page();
                }
                Err(e) => {
                    tracing::error!(target: "almadar::client", event = %event, trait = %target_trait, error = %e, "drive_blocking: dispatch refused");
                    self.status_message = Some((format!("Error: {e}"), true));
                }
            }
            return;
        }

        let Some(bridge) = self.server_bridge.clone() else {
            tracing::debug!(target: "almadar::client", event = %event, "drive_blocking: offline (no bridge)");
            self.handle_offline_event(event);
            return;
        };
        let orbital_name = self.orbital_name();
        let entity_id = extract_entity_id(&payload);
        tracing::debug!(
            target: "almadar::client",
            orbital = %orbital_name,
            event = %event,
            trait = ?trait_name,
            entity_id = ?entity_id,
            "drive_blocking: dispatch"
        );
        if let Ok(response) = bridge.send_event_with_options(
            &orbital_name,
            event,
            entity_id.as_deref(),
            trait_name,
            payload,
        ) {
            tracing::debug!(
                target: "almadar::client",
                event = %event,
                success = response.success,
                client_effects = response.client_effects_by_trait.as_ref().map_or(0, |e| e.len()),
                "drive_blocking: response"
            );
            self.process_response(event, trait_name.map(|s| s.to_string()), response);
            tracing::debug!(
                target: "almadar::client",
                event = %event,
                state = %self.current_state,
                ui_slots = ?self.ui_slots.keys().collect::<Vec<_>>(),
                trait_content = ?self.trait_content.keys().collect::<Vec<_>>(),
                "drive_blocking: applied"
            );
        }
    }

    /// Report every trait as on screen. EXEC-TICK-4: a presence group with no rendered output is not off screen, and
    /// this host reads no viewport, so neither what it shows nor a trait that paints nothing is off screen (the web
    /// host's `on-screen` and `absent`). Call before each frame.
    pub fn report_presence(&self) {
        let Some(kernel) = &self.client_kernel else {
            return;
        };
        for orbital in &self.schema.orbitals {
            for reference in &orbital.traits {
                if let Some(name) = reference.trait_name() {
                    kernel.set_trait_on_screen(name, true);
                }
            }
        }
    }

    /// Whether the schema declares any tick: a host requests continuous repaint then, since the client is otherwise
    /// event-reactive and `set`-effect loops (`gameflowTick every 33ms`) would never advance.
    pub fn has_ticks(&self) -> bool {
        self.client_kernel
            .as_ref()
            .is_some_and(|kernel| kernel.tick_count() > 0)
    }

    /// One host frame of the kernel's tick clock through the client kernel ([`ClientKernel::frame`]): every due tick
    /// runs once and the responses are painted. Answers whether any tick ran, so the host repaints only when state may
    /// have advanced. A core without a client kernel runs no ticks.
    pub fn drive_ticks_blocking(&mut self) -> bool {
        let Some(kernel) = self.client_kernel.clone() else {
            return false;
        };
        self.report_presence();
        let now_ms = u64::try_from(self.ticks_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match kernel.frame(now_ms) {
            Ok(responses) => {
                let ran = !responses.is_empty();
                for response in responses {
                    self.process_response("frame", None, response);
                }
                ran
            }
            Err(error) => {
                tracing::error!(target: "almadar::client", %error, "frame failed");
                false
            }
        }
    }

    /// Run due ticks locally and paint their results before a worker settles server legs.
    pub fn begin_frame(&mut self) -> Result<Option<BegunFrame>, BridgeError> {
        let kernel = self.client_kernel.clone().ok_or_else(|| {
            BridgeError::InvalidRequest("split frame needs a client kernel".into())
        })?;
        self.report_presence();
        let now_ms = u64::try_from(self.ticks_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let Some(begun) = kernel.begin_frame(now_ms)? else {
            return Ok(None);
        };
        for response in begun.local() {
            self.process_response("frame", None, response.clone());
        }
        Ok(Some(begun))
    }

    pub fn finish_frame(&mut self, result: Result<Vec<EventResponse>, BridgeError>) {
        match result {
            Ok(responses) => {
                for response in responses {
                    self.process_response("frame", None, response);
                }
            }
            Err(error) => self.status_message = Some((format!("Error: {error}"), true)),
        }
    }

    /// Fold everything the live stream carried since the last call and paint each answer, in arrival order: a dispatch the
    /// host ran on its own (`ClientKernel::fold_host_dispatch`), and another client's persist, delivered to the listeners
    /// declared here (`ClientKernel::fold_peer_emit`). `true` when anything arrived, so the host repaints.
    pub fn drain_host_feed(&mut self) -> bool {
        use crate::client::http::FeedItem;
        let Some(kernel) = self.client_kernel.clone() else { return false };
        let items = kernel.drain_feed();
        for item in &items {
            match item {
                FeedItem::Dispatch(dispatch) if dispatch.response.success => {
                    let target = dispatch.request.target_trait.clone();
                    match kernel.fold_host_dispatch(dispatch) {
                        Ok(response) => self.process_response(&dispatch.request.event, target, response),
                        Err(error) => self.status_message = Some((format!("Error: {error}"), true)),
                    }
                }
                FeedItem::Dispatch(_) => {}
                FeedItem::Peer(emitted) => match kernel.fold_peer_emit(emitted) {
                    Ok(response) => self.process_response(&emitted.event, None, response),
                    Err(error) => self.status_message = Some((format!("Error: {error}"), true)),
                },
                FeedItem::Origin(emitted) => match kernel.fold_origin_emit(emitted) {
                    Ok(response) => self.process_response(&emitted.event, None, response),
                    Err(error) => self.status_message = Some((format!("Error: {error}"), true)),
                },
            }
        }
        !items.is_empty()
    }

    /// Drive and display `trait_name` (its orbital and page), clearing what was shown.
    pub fn set_active_trait(&mut self, trait_name: &str) {
        if let Some(idx) = self.orbital_index_of_trait(trait_name) {
            self.current_orbital_idx = idx;
        }
        self.current_trait_name = trait_name.to_string();
        self.show_page_of(trait_name);
        self.ui_slots.clear();
        self.trait_content.clear();
        self.trait_rendered_empty.clear();
    }

    /// Switch the active orbital (caller re-inits to repopulate).
    pub fn set_orbital(&mut self, idx: usize) {
        if let Some(orbital) = self.schema.orbitals.get(idx) {
            self.current_orbital_idx = idx;
            self.current_trait_name = orbital
                .traits
                .first()
                .and_then(|t| t.trait_name())
                .unwrap_or("Unknown")
                .to_string();
            self.ui_slots.clear();
            self.trait_content.clear();
            self.trait_rendered_empty.clear();
            self.current_page = initial_page(&self.schema, idx);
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

    /// The current page's trait names, or `None` when there is no page to scope by.
    pub fn page_traits(&self) -> Option<std::collections::HashSet<String>> {
        let page = self.current_page.as_deref()?;
        let def = pages_of(&self.schema, self.current_orbital_idx).find(|p| p.name == page)?;
        Some(
            def.traits
                .iter()
                .flatten()
                .filter_map(|t| t.trait_name().map(str::to_string))
                .collect(),
        )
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
            self.current_page = page;
        }
    }

    /// Move to the page whose path most specifically matches `path` across every orbital, with its route params merged under `params` (explicit wins,
    /// as the web router merges them); an unknown path keeps the page and says so.
    pub fn navigate_to(&mut self, path: &str, params: Option<&Value>) {
        if !self.load_lazy_route(path) {
            return;
        }
        let found = self.resolve_route(path);
        let Some((idx, page, mut route)) = found.or_else(|| self.not_found_target()) else {
            tracing::warn!(target: "almadar::client", path = %path, "navigate: no page matches");
            self.status_message = Some((format!("No page at {path}"), true));
            return;
        };
        if let Some(Value::Object(explicit)) = params {
            route.extend(explicit.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        // The web's page mount key: the same page with the same params continues the mount.
        if idx == self.current_orbital_idx && Some(&page) == self.current_page.as_ref() && route == self.route_params {
            return;
        }
        self.page_history.push(PageVisit {
            orbital_idx: self.current_orbital_idx,
            page: self.current_page.clone(),
            params: std::mem::take(&mut self.route_params),
        });
        self.set_route_locale(path);
        self.enter_page(idx, Some(page), route);
    }

    /// The page `path` opens and its route params (EXEC-ENDPOINT-3): the page the client kernel's circuit resolves, or,
    /// for a core with no client kernel, the page the same `route::best_path_match` ranks first; `None` when no page matches.
    fn resolve_route(&self, path: &str) -> Option<(usize, String, ValueMap)> {
        let routes = || (0..self.schema.orbitals.len()).flat_map(|idx| route_pages_of(&self.schema, idx).map(move |page| (idx, page)));
        let (idx, page) = match &self.client_kernel {
            Some(kernel) => {
                let circuit = kernel.page_circuit(path).ok().filter(|circuit| !circuit.not_found)?;
                let name = circuit.page?;
                routes().find(|(_, page)| page.name == name)?
            }
            None => {
                let best = orbital_core_base::route::best_path_match(path, routes().map(|(_, page)| page.path.as_str()))?;
                routes().find(|(_, page)| page.path == best)?
            }
        };
        orbital_core_base::route::route_params(&page.path, path).map(|params| (idx, page.name.clone(), params))
    }

    /// The viewer's locale follows the route, as the web's `LocaleRoot` does: the declared locale the path names, else
    /// the session's own when declared, else the first declared; a program that declares none keeps the kernel's default.
    fn set_route_locale(&self, path: &str) {
        let (Some(kernel), Some(locales)) = (&self.client_kernel, self.schema.locales.as_ref()) else {
            return;
        };
        if let Some(locale) = orbital_core_base::messages::viewer_locale_of_path(locales, path, kernel.effective_locale().as_deref()) {
            if let Err(error) = kernel.set_viewer_locale(Some(locale.to_string())) {
                tracing::warn!(target: "almadar::client", path = %path, "route locale refused: {error}");
            }
        }
    }

    /// The locale this client paints in (the kernel's effective one); `None` for a program that declares no locales.
    pub fn locale(&self) -> Option<String> {
        self.client_kernel.as_ref().and_then(|kernel| kernel.effective_locale())
    }

    /// The page declared `[notFound]` (the resolver guarantees at most one), searched orbital by orbital.
    fn not_found_target(&self) -> Option<(usize, String, ValueMap)> {
        (0..self.schema.orbitals.len()).find_map(|idx| {
            route_pages_of(&self.schema, idx)
                .find(|p| p.is_not_found == Some(true))
                .map(|p| (idx, p.name.clone(), ValueMap::default()))
        })
    }

    /// Return to the previous page and its params (`navigate-back`); with no history the page stays.
    pub fn navigate_back(&mut self) {
        let Some(visit) = self.page_history.pop() else {
            tracing::warn!(target: "almadar::client", "navigate-back: no previous page");
            self.status_message = Some(("No previous page".to_string(), true));
            return;
        };
        self.enter_page(visit.orbital_idx, visit.page, visit.params);
    }

    fn enter_page(&mut self, idx: usize, page: Option<String>, params: ValueMap) {
        if idx != self.current_orbital_idx {
            self.set_orbital(idx);
        }
        self.current_page = page;
        self.route_params = params;
        self.page_entered = true;
    }

    /// Minimal offline handling (no bridge): keep the circuit coherent without a server.
    pub fn handle_offline_event(&mut self, event: &str) {
        match event {
            "INIT" => self.ui_slots.clear(),
            "CANCEL" => {
                self.form_data.clear();
                self.editing_entity = None;
            }
            _ => {}
        }
    }

    /// The kernel's `canvasTheme`, when this core is driven by a [`ClientKernel`].
    pub fn canvas_theme(&self) -> Option<serde_json::Value> {
        self.client_kernel
            .as_ref()
            .map(|kernel| kernel.canvas_theme())
    }

    pub fn resolved_theme(&self) -> Option<orbital_core_base::theme::ResolvedTheme> {
        self.client_kernel
            .as_ref()
            .map(|kernel| kernel.resolved_theme())
    }

    pub fn set_theme_mode(&self, mode: orbital_core_base::theme::ThemeMode) {
        if let Some(kernel) = &self.client_kernel {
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
        now: web_time::Instant,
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
        now: web_time::Instant,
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
    pub fn awaiting_main_contents(&self, now: web_time::Instant) -> Vec<SlotContent> {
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
    pub fn trait_content_with_awaiting(&self, now: web_time::Instant) -> ValueMap {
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
    pub fn awaiting_slot_contents(&self, now: web_time::Instant) -> Vec<(String, SlotContent)> {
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
    pub fn awaiting_slot_content(&self, slot: &str, now: web_time::Instant) -> Option<SlotContent> {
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

    /// Process a server response into state/entities/slots. `req_trait` = the trait the
    /// event was fired for (`None` = the active trait). A background per-trait INIT for
    /// `@trait` indexing must not disturb the active trait's view, but still completes
    /// its closed circuit (re-queued emits).
    pub fn process_response(
        &mut self,
        event: &str,
        req_trait: Option<String>,
        response: EventResponse,
    ) {
        if !response.success {
            self.status_message = Some((
                response
                    .error
                    .unwrap_or_else(|| "Unknown error".to_string()),
                true,
            ));
            return;
        }

        let effective_trait = req_trait.unwrap_or_else(|| self.current_trait_name.clone());
        let active = self.current_trait_name.clone();

        for (entity_type, entities) in response.data.iter().flatten() {
            debug!(entity_type = %entity_type, count = entities.len(), "Caching entities");
            self.entities.insert(entity_type.clone(), entities.clone());
        }

        // The trait that produced each client effect: `clientEffectsByTrait` is the one spelling of source attribution.
        let paired: Vec<(String, ClientEffect)> = response
            .client_effects_by_trait
            .iter()
            .flatten()
            .map(|e| (e.trait_name.clone(), e.effect.clone()))
            .collect();

        // Every trait writes its own slots; an embedded trait never writes `main` (its host
        // splices it in via `@trait.X`).
        let embedded = self.embedded.clone();
        let is_main = |slot: &str| {
            orbital_core_base::slots::slot_role(slot) == orbital_core_base::slots::SlotRole::Main
        };
        let writes = |slot: &str, src: &str| !is_main(slot) || !embedded.contains(src);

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
        if let Some(new_state) = response.states.get(&active) {
            self.current_state = new_state.clone();
        }

        // Clear the non-`main` slots about to be re-rendered; `main` is per source (below).
        // A `null` config leaves the slot cleared (parse_pattern → None below).
        let to_clear: std::collections::HashSet<String> = paired
            .iter()
            .filter_map(|(src, effect)| match effect {
                ClientEffect::RenderUi { slot, .. } if writes(slot, src) && !is_main(slot) => {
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
                    .insert(slot.clone(), rejection.error.clone().unwrap_or_default());
            }
        }

        for (src, effect) in paired {
            let rendered = effect.render_ui_value();
            match effect {
                ClientEffect::RenderUi { slot, .. } => {
                    if !writes(&slot, &src) {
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

        // `emit` no longer appears in `clientEffects` (§156) — it surfaces as
        // `emittedEvents`, each carrying its own producing trait via `source.trait`, so
        // a cascade's follow-up re-dispatches to the trait that actually emitted it
        // (falling back to this response's trait only when unattributed).
        // A core on the client kernel queues none: the kernel delivered every emit its response carries (the emitter's
        // own arm and its listeners, a server answer's emits included), so a second dispatch would run them twice.
        let delivered = self.client_kernel.is_some();
        for emitted in response.emitted_events.into_iter().filter(|_| !delivered) {
            let origin = emitted
                .source
                .and_then(|s| s.r#trait)
                .unwrap_or_else(|| effective_trait.clone());
            self.pending_events.push((
                emitted.event,
                Some(origin),
                emitted.payload.unwrap_or(Value::Null),
            ));
        }

        if event == "INIT" {
            let failure = response.rejections.iter().flatten().find(|r| {
                r.code == crate::effects::response::TransitionRejectionCode::EffectFailed
            });
            if let Some(failure) = failure {
                self.mount_fault = Some(MountFault {
                    trait_name: failure
                        .trait_name
                        .clone()
                        .unwrap_or_else(|| self.mounting_traits.join(", ")),
                    message: failure
                        .error
                        .clone()
                        .unwrap_or_else(|| "effect-failed".to_string()),
                });
            }
        }

        self.status_message = None;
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
            ClientEffect::Navigate { path, params, .. } => {
                debug!(path = %path, "Navigate effect");
                self.navigate_to(path, params.as_ref());
            }
            ClientEffect::NavigateBack => {
                debug!("Navigate-back effect");
                self.navigate_back();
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

/// The route pages of orbital `idx`: an endpoint page (`http`, `stdio`, `boot`) is never navigated to.
fn route_pages_of(
    schema: &OrbitalSchema,
    idx: usize,
) -> impl Iterator<Item = &orbital_core_base::schema::types::PageDefinition> {
    pages_of(schema, idx).filter(|p| p.is_route())
}

/// The page the app opens on, as the web's `defaultPage`: the first route page marked initial, else the first route
/// page of the first orbital that declares one.
fn default_page(schema: &OrbitalSchema) -> Option<(usize, String)> {
    let routes = || (0..schema.orbitals.len()).flat_map(|idx| route_pages_of(schema, idx).map(move |p| (idx, p)));
    routes()
        .find(|(_, p)| p.is_initial == Some(true))
        .or_else(|| routes().next())
        .map(|(idx, p)| (idx, p.name.clone()))
}

/// The page an orbital opens on: the one marked initial, else its first.
fn initial_page(schema: &OrbitalSchema, idx: usize) -> Option<String> {
    let pages: Vec<_> = route_pages_of(schema, idx).collect();
    orbital_core_base::ir::types::initial_of(&pages, |p| p.is_initial == Some(true))
        .map(|p| p.name.clone())
}

/// The page a visit was on, for `navigate-back`.
#[derive(Debug, Clone)]
struct PageVisit {
    orbital_idx: usize,
    page: Option<String>,
    params: ValueMap,
}

/// `pattern` with each `:param` segment replaced by that param's value (the inverse of [`route_params`]); a param
/// with no value keeps its segment.
fn fill_route(pattern: &str, params: &ValueMap) -> String {
    pattern
        .split('/')
        .map(
            |segment| match segment.strip_prefix(':').and_then(|name| params.get(name)) {
                Some(Value::String(value)) => value.to_string(),
                Some(other) => other.to_string(),
                None => segment.to_string(),
            },
        )
        .collect::<Vec<_>>()
        .join("/")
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

/// Every trait some host embeds (orbital-core [`EmbedIndex`] over the schema's inline traits).
fn embedded_traits(schema: &OrbitalSchema) -> std::collections::HashSet<String> {
    use orbital_core_base::schema::types::TraitReference;
    let defs: HashMap<String, Arc<orbital_core_base::schema::types::TraitDefinition>> = schema
        .orbitals
        .iter()
        .flat_map(|orbital| orbital.traits.iter())
        .filter_map(|t| match t {
            TraitReference::Inline(def) => Some((def.name.clone(), Arc::clone(def))),
            _ => None,
        })
        .collect();
    let index = crate::embed_index::EmbedIndex::build(&defs);
    defs.into_keys()
        .filter(|name| !index.ancestors(name).is_empty())
        .collect()
}

#[cfg(test)]
mod tests;
