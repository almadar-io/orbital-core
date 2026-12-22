//! Guest sessions (EXEC-CONC-7): `program/open` runs a program value as a guest kernel this kernel keeps, with its own
//! rows; `program/dispatch { guest }` and `program/inputs { guest }` reach it by its handle; `program/close` ends it.
//!
//! A guest is a server-role kernel over an in-memory entity source: its fetches and persists answer from its own rows.
//! Opened with `grants` (and any shared `arenas`), which the opener's kernel `spawn` grant and its own grants must cover,
//! its asks are answered by a host holding only those grants. The key decides the lane (EXEC-CONC-0a): an unkeyed dispatch
//! runs in the asking dispatch and answers in place (in the kernel for a guest without grants, through the opener's host
//! for one with them); a keyed dispatch runs on the guest's own lane, a host thread, and answers as a completion event.
use orbital_core_base::json_value::{from_json_str, from_json_value};
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::guest_hosting::GuestIntegrations;
use super::lazy::{LazyProgram, LazySource};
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
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::sync::RwLock;
use orbital_core_base::value::{Value, ValueMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// The guest handle `op`'s options record names (`{ guest }`), if any: `program/dispatch address payload options`,
/// `persist/read-named entity options`, `program/inputs options` and `program/self options`. A payload is never read for it.
pub(super) fn guest_option<'a>(op: &str, args: &'a [Value]) -> Option<&'a Value> {
    let options = match op {
        "program/dispatch" => args.get(2),
        "persist/read-named" => args.get(1),
        "store/sample" => args.first(),
        "program/inputs" | "program/self" | "program/tick" => args.first(),
        _ => None,
    };
    match options {
        Some(Value::Object(map)) => map.get("guest"),
        _ => None,
    }
}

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
    pub(crate) owner: super::dispatch_scope::ProcessKey,
    /// The opener's viewer runs the guest's `[client]` traits and mounts its pages; the guest answers its server legs.
    pub(crate) split: bool,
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
    /// The tags (`program/open { log }`, e.g. app and release) every JSON log line of the guest's work carries.
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    /// The snapshots `kernel/submit` sealed of this guest; they end with it.
    pub(crate) snapshots: Arc<super::guest_snapshots::Snapshots>,
    /// A client-role guest (`program/open { role: "client" }`): its dispatches answer the legs it plans.
    pub(crate) client: Option<ClientGuest>,
    /// The runner that serves a test-only served guest's owners (`program/open { serve: true }`), held for its life.
    served: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// The host viewer a hosted dispatch was made for: set on the per-dispatch copy of the session, never on the stored one,
    /// so it reaches that run alone (G-CROSS-939).
    host_viewer: Option<super::HostViewer>,
}

/// The kernel a browser host embeds (`EmbeddedKernel::new`), opened as a guest, and the topology of the host it posts to.
#[derive(Clone)]
pub(crate) struct ClientGuest {
    pub(crate) embedded: Arc<crate::embed::EmbeddedKernel>,
    /// The host holds the circuit state (`HostTopology::HoldsCircuitState`); otherwise each leg carries it.
    pub(crate) holds: bool,
}

/// How long after a viewer's last tick the host still leaves the ticking to the viewer.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
const VIEWER_TICKS_FOR_MS: u64 = 250;

/// Milliseconds on the kernel clock, for comparing a viewer's last tick with now; never zero, which marks no tick yet.
#[cfg(not(target_arch = "wasm32"))]
fn guest_ticks_now_ms() -> u64 {
    orbital_core_base::time_util::monotonic_ns() / 1_000_000 + 1
}

#[cfg(target_arch = "wasm32")]
fn guest_ticks_now_ms() -> u64 {
    u64::try_from(orbital_core_base::time_util::now_millis()).unwrap_or(0) + 1
}

/// What a guest kernel's due ticks moved, for the viewer's next pass to paint ([`RuntimeKernel::guest_tick_pass`]).
pub(crate) type DueSink = Arc<dyn Fn(&super::resumable::DispatchOutcomes) + Send + Sync>;

impl RuntimeKernel {
    /// `program/live { kind: "guest", guest }` for the host's stream: what the hosted guest `handle`'s own ticks and
    /// completions already ran on the scheduler since the last pass, drained and painted. Steps nothing itself.
    pub fn guest_live_pass(&self, handle: &str) -> Result<GuestTicks, String> {
        self.program_turn().guest_tick_pass(handle)
    }

    /// Where the outcomes of this kernel's due ticks go when no waiter hears them (set at guest open).
    pub(crate) fn set_due_sink(&self, sink: Option<DueSink>) {
        *self.settings.due_sink.write() = sink;
    }

    pub(crate) fn due_sink(&self) -> Option<DueSink> {
        self.settings.due_sink.read().clone()
    }
}

/// Whether a viewer's stream has ticked the guest within [`VIEWER_TICKS_FOR_MS`].
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn viewer_watching(viewer_ticked_ms: &std::sync::atomic::AtomicU64) -> bool {
    let last = viewer_ticked_ms.load(Ordering::Relaxed);
    last != 0 && guest_ticks_now_ms().saturating_sub(last) < VIEWER_TICKS_FOR_MS
}

/// A hosted guest's kernel keeps its own clock (G-CROSS-708, EXEC-CONC-7): at each instant its next declared tick
/// is due, the kernel finds the due ticks and hands them to the guest's host ([`super::guest_hosting::GuestHost::due`]).
/// What they move while a viewer's stream watches goes to the guest's outbox for that stream's next pass; unwatched, it
/// is dropped. The clock stops when the guest closes or is no longer open.
fn keep_guest_clock(
    guest: &Arc<RuntimeKernel>,
    guests: std::sync::Weak<RwLock<std::collections::HashMap<String, GuestSession>>>,
    handle: String,
    host: &Arc<dyn super::guest_hosting::GuestHost>,
    viewer_ticked_ms: Arc<std::sync::atomic::AtomicU64>,
    outbox: Arc<orbital_core_base::sync::Mutex<super::resumable::DispatchOutcomes>>,
) {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    {
        guest.set_due_sink(Some(Arc::new(move |outcomes: &super::resumable::DispatchOutcomes| {
            if viewer_watching(&viewer_ticked_ms) {
                outbox.lock().extend(outcomes.iter().cloned());
                crate::os_host::stream_pump::wake_streams();
            }
        })));
        let kernel = Arc::downgrade(guest);
        let host = Arc::downgrade(host);
        guest.keep_guest_clock(Arc::new(move |due| {
            let open = guests.upgrade().is_some_and(|open| open.read().contains_key(&handle));
            match (open, host.upgrade()) {
                (true, Some(host)) => host.due(due),
                _ => {
                    if let Some(kernel) = kernel.upgrade() {
                        kernel.stop_clock();
                    }
                }
            }
        }));
    }
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    drop((guest, guests, handle, host, viewer_ticked_ms, outbox));
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
impl RuntimeKernel {
    /// The earliest wake of any hosted guest's clock: the program's one host wake folds it into its own (no target
    /// threads, so no kept clock).
    pub fn guests_next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.guests.read().values().filter(|g| g.host.is_some()).filter_map(|g| g.kernel.next_wake_in_ms(now_ms)).min()
    }

    /// The guests' due ticks at one program wake: each hosted guest's tick pass runs, and what it moved waits in the
    /// guest's outbox for its viewer's next pass.
    pub fn guests_wake(&self) {
        let sessions: Vec<GuestSession> = self.guests.read().values().filter(|g| g.host.is_some()).cloned().collect();
        for session in sessions {
            let Some(host) = &session.host else { continue };
            match host.tick_pass() {
                Ok(moved) if viewer_watching(&session.viewer_ticked_ms) => session.outbox.lock().extend(moved),
                Ok(_) => {}
                Err(error) => tracing::error!("guest tick pass failed: {error}"),
            }
        }
    }
}

/// The programs client-role guests were opened with, by content hash: an open naming `{ digest }` resolves here, and a
/// hash not held is refused `program-not-held` so the opener sends the program whole (G-ORBITAL-CORE-083).
fn held_client_programs() -> &'static orbital_core_base::program_ref::HeldPrograms {
    orbital_core_base::program_ref::held_programs()
}

type OpenedProgram = (
    OrbitalSchema,
    Option<std::collections::HashMap<String, OrbitalSchema>>,
    Option<(String, bool)>,
);

/// A `program/open` program value: the resolved program, the lazy programs it carries (`lazyPrograms`) or the installed
/// behavior it names for them (`lazySource`).
fn parse_open_program(program: &Value) -> Result<OpenedProgram, AgentPortFailure> {
    use orbital_core_base::value_deserialize::from_value;
    let field = |name: &str| match program {
        Value::Object(fields) => fields.get(name).filter(|v| !matches!(v, Value::Null)),
        _ => None,
    };
    let carried = match field("lazyPrograms") {
        None => None,
        Some(carried) => Some(from_value::<std::collections::HashMap<String, OrbitalSchema>>(carried).map_err(|e| {
            failure(format!("program/open: `lazyPrograms` is a map of file to resolved program: {e}"))
        })?),
    };
    let lazy_behavior = match field("lazySource") {
        None => None,
        Some(source) => match source {
            Value::Object(source) => match source.get("behavior") {
                Some(Value::String(behavior)) => {
                    let split_pages = match source.get("splitPages") {
                        None => false,
                        Some(Value::Bool(split)) => *split,
                        Some(_) => return Err(failure("program/open: `lazySource.splitPages` is a boolean")),
                    };
                    Some((behavior.to_string(), split_pages))
                }
                _ => return Err(failure("program/open: `lazySource` names the installed behavior its lazy programs are read from: `{ behavior }`")),
            },
            _ => return Err(failure("program/open: `lazySource` names the installed behavior its lazy programs are read from: `{ behavior }`")),
        },
    };
    if carried.is_some() && lazy_behavior.is_some() {
        return Err(guest_refusal(
            orbital_core_base::os::OsErrorKind::Invalid,
            "program/open: a program carries its lazy programs (`lazyPrograms`) or names where they are read (`lazySource`), not both",
        ));
    }
    // Read straight from the value: a `serde_json` copy of a resolved program is ~10x the value (P-049).
    let bare = match program {
        Value::Object(fields) => {
            let mut fields = fields.clone();
            fields.shift_remove("lazyPrograms");
            fields.shift_remove("lazySource");
            Value::object(fields)
        }
        other => other.clone(),
    };
    let schema: OrbitalSchema = from_value(&bare).map_err(|e| failure(format!("program/open: the program is not a resolved program: {e}")))?;
    if schema.orbitals.is_empty() {
        return Err(failure("program/open: the program has no orbitals"));
    }
    Ok((schema, carried, lazy_behavior))
}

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

/// The os grants `program/open { grants }` passes: the record an os-grants value is, where an `fs` or `exec` entry that is a
/// record with an `anchor` is an anchored entry (`{ anchor: "exe" }`, `{ anchor: "cwd", glob, modes }`), read as a header's
/// anchored entry is and held to the opener's by the same `covers` check.
fn passed_grants(asked: Option<&Value>) -> Result<OsGrants, String> {
    let mut json = asked.map_or_else(|| serde_json::json!({}), value_to_json);
    if let Some(fields) = json.as_object_mut() {
        let mut anchored = serde_json::Map::new();
        for kind in ["fs", "exec"] {
            let Some(entries) = fields.get_mut(kind).and_then(serde_json::Value::as_array_mut) else {
                continue;
            };
            let (moved, kept): (Vec<_>, Vec<_>) = entries.drain(..).partition(|entry| entry.as_object().is_some_and(|record| record.contains_key("anchor")));
            *entries = kept;
            if !moved.is_empty() {
                anchored.insert(kind.to_string(), serde_json::Value::Array(moved));
            }
        }
        if !anchored.is_empty() {
            if let Some(held) = fields.get_mut("anchored").and_then(serde_json::Value::as_object_mut) {
                for (kind, moved) in anchored {
                    match held.get_mut(&kind).and_then(serde_json::Value::as_array_mut) {
                        Some(entries) => entries.extend(moved.as_array().cloned().unwrap_or_default()),
                        None => {
                            held.insert(kind, moved);
                        }
                    }
                }
            } else {
                fields.insert("anchored".to_string(), serde_json::Value::Object(anchored));
            }
        }
    }
    from_json_value(&json).map_err(|e| e.to_string())
}

fn withhold_grants(grants: &mut OsGrants, withhold: &[GuestWithhold]) {
    if withhold.contains(&GuestWithhold::Listen) {
        for net in grants.net.iter_mut() {
            net.kinds
                .retain(|kind| *kind != orbital_core_base::os_grants::NetKind::Listen);
        }
        grants.net.retain(|net| !net.kinds.is_empty());
    }
    if withhold.contains(&GuestWithhold::SelfSignal) {
        grants
            .sys
            .retain(|kind| *kind != orbital_core_base::os_grants::SysKind::SelfSignal);
    }
}

impl GuestPrepare {
    /// The one way a guest keeps its declared grants and egress unnarrowed: `declared`, live, under an opener holding
    /// `kernel: guest [declared]` (owner 2026-11-09).
    fn keeps_declared_whole(&self) -> bool {
        self.keep_declared && self.live && self.opener_held.as_ref().is_some_and(|held| held.kernel_allows(KernelKind::Declared, None))
    }

    fn apply(&self, schema: &mut OrbitalSchema) {
        if self.mock {
            unbind_stores(schema);
        }
        if self.apply_grants {
            self.apply_grants(schema);
        }
        if let (Some(held), false) = (&self.opener_egress, self.keeps_declared_whole()) {
            narrow_program_egress(schema, held);
        }
        if !self.withhold.is_empty() {
            if let Some(grants) = schema.os_grants.as_mut() {
                withhold_grants(grants, &self.withhold);
            }
            for orbital in schema.orbitals.iter_mut() {
                if let Some(grants) = orbital.os_grants.as_mut() {
                    withhold_grants(grants, &self.withhold);
                }
            }
        }
    }

    fn apply_grants(&self, schema: &mut OrbitalSchema) {
        // A guest holds the grants it was passed and, with `declared`, its own declared grants, each narrowed to the
        // opener's, whole when the opener holds `kernel: guest [declared]` and the guest is live: none when neither was
        // asked, even under a host.
        let passed = self.granted.as_ref().zip(self.opener_held.as_ref()).map(|(passed, held)| narrow(held, passed));
        match (self.keep_declared, &self.opener_held) {
            (true, Some(_)) if self.keeps_declared_whole() => {
                schema.os_grants = Some(union(&passed.unwrap_or_default(), &schema.os_grants.clone().unwrap_or_default()));
            }
            (true, Some(held)) => narrow_program_grants(schema, held, &passed.unwrap_or_default()),
            _ => {
                schema.os_grants = passed;
                schema
                    .orbitals
                    .iter_mut()
                    .for_each(|orbital| orbital.os_grants = None);
            }
        }
    }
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
    fn program(
        &self,
        file: &str,
    ) -> Result<OrbitalSchema, crate::effects::executor::SubstrateFailure> {
        if let Some(program) = self.read.lock().get(file) {
            return Ok(program.clone());
        }
        let carried_none = || {
            crate::agent_ports::guest_failure(
                orbital_core_base::os::OsErrorKind::NotFound,
                format!("the guest carries no lazy program `{file}`"),
            )
        };
        let mut program = match &self.from {
            LazyFrom::None => return Err(carried_none()),
            LazyFrom::Carried(programs) => programs.get(file).cloned().ok_or_else(carried_none)?,
            LazyFrom::Behavior(hosting, behavior, split_pages) => hosting.lazy_program(behavior, file, *split_pages)?,
            LazyFrom::Beside(hosting, program) => {
                let beside = match program.rsplit_once('/') {
                    Some((dir, _)) => format!("{dir}/{file}"),
                    None => file.to_string(),
                };
                hosting.read_program(&beside)?.0
            }
        };
        self.prepare.apply(&mut program);
        self.read.lock().insert(file.to_string(), program.clone());
        Ok(program)
    }
}

impl GuestLazy {
    fn held(&self, held: &mut orbital_core_base::held::HeldBytes) {
        if let LazyFrom::Carried(programs) = &self.from {
            for (file, program) in programs {
                held.raw(file.capacity() as u64);
                held.serialized(program);
            }
        }
        for (file, program) in self.read.lock().iter() {
            held.raw(file.capacity() as u64);
            held.serialized(program);
        }
    }
}

impl GuestSession {
    /// The lazy programs this guest carries or has read (EXEC-COST-2).
    pub(crate) fn held_lazy(&self, held: &mut orbital_core_base::held::HeldBytes) {
        self.lazy.held(held);
    }
}

/// The guest kernel's own lazy loads (EXEC-LOAD-2), read through its [`GuestLazy`].
struct GuestLazySource(Arc<GuestLazy>);

impl LazySource for GuestLazySource {
    fn read(&self, file: &str) -> Result<LazyProgram, String> {
        self.0
            .program(file)
            .map(|schema| LazyProgram { schema })
            .map_err(|failure| failure.message)
    }
}

/// The part of `program` a split guest's viewer runs: its `[client]` traits and pages.
fn client_program_of(program: &OrbitalSchema) -> Result<Value, AgentPortFailure> {
    let program = orbital_core_base::value_serialize::to_canonical_value(program)
        .map_err(|e| failure(format!("the guest's program does not serialize: {e}")))?;
    Ok(orbital_core_base::runs_on::client_program(program))
}

/// The compiled islands of the traits of `schema` the client program `client` carries (matched by trait name), each
/// island once; `Value::Null` when none is compiled yet.
pub(super) fn client_islands(schema: &OrbitalSchema, client: &Value) -> Result<Value, AgentPortFailure> {
    let carried: std::collections::HashSet<&str> = client
        .get("orbitals")
        .and_then(Value::as_boxed_list)
        .into_iter()
        .flatten()
        .flat_map(|orbital| orbital.get("traits").and_then(Value::as_boxed_list).unwrap_or_default())
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    let mut islands: Vec<orbital_core_base::ir::step::island::IslandSpec> = Vec::new();
    for (orbital, held) in schema.orbitals.iter().enumerate() {
        for (index, reference) in held.traits.iter().enumerate() {
            if !reference.trait_name().is_some_and(|name| carried.contains(name)) {
                continue;
            }
            for spec in orbital_core_eval::evaluator::islands::compiled_islands_of(schema, orbital, index) {
                if islands.iter().all(|kept| kept.key != spec.key) {
                    islands.push(spec);
                }
            }
        }
    }
    match islands.is_empty() {
        true => Ok(Value::Null),
        false => orbital_core_base::value_serialize::to_canonical_value(&islands)
            .map_err(|e| failure(format!("the guest's islands do not serialize: {e}"))),
    }
}

/// `client` with the orbitals of the resolved client-kernel `program` added (EXEC-ENDPOINT-3a): each keeps its program's
/// app-level grants as its own, its protocol pages stay behind (the browser mounts its traits from `dispatchKernel`), and
/// its named types join `client`'s. A trait or type name `client` already holds otherwise is refused.
fn with_client_kernel(client: &mut Value, program: &Value) -> Result<(), String> {
    let taken: std::collections::HashSet<String> = client
        .get("orbitals")
        .and_then(Value::as_boxed_list)
        .into_iter()
        .flatten()
        .flat_map(|orbital| orbital.get("traits").and_then(Value::as_boxed_list).map(<[Value]>::to_vec).unwrap_or_default())
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    let app_grants = program.get("osGrants").filter(|g| !matches!(g, Value::Null)).cloned();
    let mut joined = Vec::new();
    for orbital in program.get("orbitals").and_then(Value::as_boxed_list).map(<[Value]>::to_vec).unwrap_or_default() {
        let Value::Object(mut fields) = orbital else {
            return Err("an orbital is not a record".to_string());
        };
        for t in fields.get("traits").and_then(Value::as_boxed_list).map(<[Value]>::to_vec).unwrap_or_default() {
            if let Some(name) = t.get("name").and_then(Value::as_str) {
                if taken.contains(name) {
                    return Err(format!("trait {name} is already the program's"));
                }
            }
        }
        if let Some(app) = &app_grants {
            let mut grants: orbital_core_base::os_grants::OsGrants = orbital_core_base::json_value::from_json_value(&orbital_core_base::json_value::value_to_json(app)).map_err(|e| e.to_string())?;
            if let Some(own) = fields.get("osGrants").filter(|g| !matches!(g, Value::Null)) {
                let own: orbital_core_base::os_grants::OsGrants = orbital_core_base::json_value::from_json_value(&orbital_core_base::json_value::value_to_json(own)).map_err(|e| e.to_string())?;
                grants.union(&own);
            }
            fields.insert("osGrants".into(), orbital_core_base::value_serialize::to_canonical_value(&grants).map_err(|e| e.to_string())?);
        }
        if let Some(Value::Array(pages)) = fields.get("pages").cloned() {
            if let Some(items) = pages.as_boxed_or_empty() {
                let kept: Vec<Value> = items.iter().filter(|page| page.get("protocol").is_none()).cloned().collect();
                fields.insert("pages".into(), Value::array(kept));
            }
        }
        joined.push(Value::object(fields));
    }
    let Value::Object(root) = client else {
        return Err("the client program is not a record".to_string());
    };
    if let Some(Value::Object(types)) = program.get("types") {
        let mut held = match root.get("types") {
            Some(Value::Object(held)) => (**held).clone(),
            _ => ValueMap::default(),
        };
        for (name, shape) in types.iter() {
            match held.get(name.as_str()) {
                Some(existing) if existing != shape => return Err(format!("type {name} is already the program's, with another shape")),
                _ => {
                    held.insert(name.clone(), shape.clone());
                }
            }
        }
        root.insert("types".into(), Value::object(held));
    }
    let mut orbitals = match root.get("orbitals") {
        Some(Value::Array(orbitals)) => orbitals.as_boxed_or_empty().map(<[Value]>::to_vec).unwrap_or_default(),
        _ => Vec::new(),
    };
    orbitals.extend(joined);
    root.insert("orbitals".into(), Value::array(orbitals));
    Ok(())
}

/// A guest unlinked from its opener ends as a process (EXEC-CONC-7): its reply waits, its clock, and the sockets it opened
/// and still holds, closed through `host`, the opener's kernel's host. Every path that drops a guest kernel calls this.
#[cfg_attr(not(feature = "wire-drivers"), allow(unused_variables))]
pub(super) fn end_guest_process(name: &str, guest: &GuestSession, host: Option<Arc<dyn super::SessionPending>>) {
    guest.kernel.end_reply_waits(name);
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    guest.kernel.stop_clock();
    #[cfg(feature = "wire-drivers")]
    guest.kernel.tls.end_program(host);
    #[cfg(not(feature = "wire-drivers"))]
    drop(host);
}

fn failure(message: impl Into<String>) -> AgentPortFailure {
    AgentPortFailure {
        error: message.into(),
        errors: Vec::new(),
    }
}

/// A guest refusal carrying its error kind, as the os and guest asks report one.
fn guest_refusal(
    kind: orbital_core_base::os::OsErrorKind,
    message: impl Into<String>,
) -> AgentPortFailure {
    let refused = crate::agent_ports::guest_failure(kind, message);
    AgentPortFailure {
        error: refused.message,
        errors: refused.errors,
    }
}

/// Run `event` with `payload` to each of `targets` in the guest `session`, its asks answered by `answer`, and answer what
/// it moved, painted and emitted: the host side of a guest dispatch.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn run_session(
    session: &GuestSession,
    targets: &[String],
    event: &str,
    payload: &Value,
    row: Option<&str>,
    leg: Option<&Value>,
    reply: Option<&crate::resumable::GuestReply>,
    asked: &crate::kernel::Answering,
    answer: &(dyn Fn(&crate::resumable::IoRequest) -> crate::resumable::IoAnswer + Sync),
) -> Result<Value, crate::effects::executor::SubstrateFailure> {
    // Run off the asking turn, the guest's work logs under its own tags as it does in place.
    let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
    if let Some(leg) = leg {
        return serve_leg(session, payload, leg).map_err(|refused| crate::effects::executor::SubstrateFailure {
            message: refused.error,
            errors: refused.errors,
        });
    }
    let io = |message: String| crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Io, message);
    // The kernel's completion sink holds a reply wait and asks for the dispatch alone.
    if reply.is_some() {
        return Err(io("program/dispatch: a reply is waited for only on a call the kernel's completion sink holds".to_string()));
    }
    let mut outcomes: Vec<(String, ProcessEventResult)> = Vec::new();
    for trait_name in targets {
        if let Some(host) = &session.host {
            outcomes.extend(
                host.dispatch(trait_name, row, event, payload.clone(), session.host_viewer.as_ref(), false)
                    .map_err(|e| io(format!("program/dispatch: {e}")))?,
            );
            continue;
        }
        // A host's `program/dispatch` into a guest is the guest program's own step (EXEC-IDENTITY-3: it may name the
        // session it signs in); the opener's session is the host's, not one of the guest's.
        let (start_trait, start_row, start_event, start_payload) = (trait_name.clone(), row.map(str::to_string), event.to_string(), payload.clone());
        let start: super::viewer_dispatch::DispatchStart =
            Box::new(move |turn| turn.start_dispatch(&start_trait, start_row.as_deref(), &start_event, start_payload, None, None));
        let ran = post_guest_start(&session.kernel, &session.kernel.program_turn().answering(asked), None, Some((trait_name.as_str(), event)), None, start, answer, None)
            .map_err(|e| io(format!("program/dispatch: {e}")))?;
        outcomes.extend(ran);
    }
    let seed_trait = targets.first().cloned().unwrap_or_default();
    let embedded = session.route.read().embedded.clone();
    let orbitals = painter_orbitals(&session.kernel, &outcomes);
    guest_answer(
        &session.kernel,
        &orbitals,
        None,
        None,
        &embedded,
        &outcomes,
        &seed_trait,
        event,
        None,
        &[],
    )
    .map_err(|refused| crate::effects::executor::SubstrateFailure { message: refused.error, errors: refused.errors })
}

/// The client session a `program/dispatch`, `program/tick` or `program/inputs` names in its options (EXEC-DIST-9):
/// absent, the program session.
pub(super) fn session_option(options: Option<&Value>, op: &str) -> Result<Option<String>, AgentPortFailure> {
    let Some(Value::Object(options)) = options else {
        return Ok(None);
    };
    match options.get("session") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) if !name.is_empty() => Ok(Some(name.to_string())),
        Some(_) => Err(failure(format!("{op}: session names a client session, as non-empty text"))),
    }
}

/// One route mount into the guest `kernel`, for the tab `client` (the program when none), begun as a host begins one:
/// posted to the guest's process, the host waiting on its one reply (EXEC-SEED-7).
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn post_guest_mount(
    kernel: &Arc<RuntimeKernel>,
    by: &crate::kernel::Turn<'_>,
    client: Option<&str>,
    route: Option<&str>,
    crumb: Option<&str>,
    seeds: &[MountSeed],
    payload: Value,
    locale: Option<&str>,
) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    use super::viewer_dispatch::{PostTo, RouteMount};
    let mount = RouteMount { route: route.map(str::to_string), crumb: crumb.map(str::to_string), seeds: seeds.to_vec(), entity_id: None, payload, locale: locale.map(str::to_string) };
    let to = PostTo::Guest { calls_back: false, program_only: false };
    let reply = kernel.post_route_mount(by, mount, client.map(str::to_string), None, to);
    super::scheduler::host_wait::await_served_entry(kernel, reply)
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn post_guest_mount(
    _kernel: &Arc<RuntimeKernel>,
    by: &crate::kernel::Turn<'_>,
    _client: Option<&str>,
    route: Option<&str>,
    crumb: Option<&str>,
    seeds: &[MountSeed],
    payload: Value,
    locale: Option<&str>,
) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    let _locale = locale.map(|locale| by.enter_locale(Some(locale))).transpose()?;
    by.dispatch_route_mount_crumbed(route, crumb, seeds, None, payload).map_err(Into::into)
}

/// One dispatch `start` begins in the guest `kernel`, for the tab `client` (the program when none), posted to the guest's
/// process as a host's request is. The host answers each ask the dispatch parks on with `answer`.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn post_guest_start(
    kernel: &Arc<RuntimeKernel>,
    by: &crate::kernel::Turn<'_>,
    client: Option<&str>,
    named: Option<(&str, &str)>,
    row: Option<&str>,
    start: super::viewer_dispatch::DispatchStart,
    answer: &(dyn Fn(&crate::resumable::IoRequest) -> crate::resumable::IoAnswer + Sync),
    locale: Option<&str>,
) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    use super::viewer_dispatch::{HostWait, PostTo, ViewerDispatch};
    kernel.answer_calls_by_host();
    let token = kernel
        .host_token()
        .ok_or_else(|| super::KernelError::Internal("a guest's kernel has no host runner to park a dispatch's host asks under".to_string()))?;
    let mut dispatch = ViewerDispatch::new(client.map(str::to_string), None, start).asked_by_host(token).in_locale(locale);
    if let Some((trait_name, event)) = named {
        dispatch = dispatch.naming(trait_name, event);
        if let Some(row) = row {
            dispatch = dispatch.addressed_to(trait_name, row);
        }
    }
    let reply = by.post_dispatch(dispatch, PostTo::Guest { calls_back: false, program_only: false });
    loop {
        match kernel.wait_posted(token, &reply, &[]) {
            HostWait::Replied => return reply.wait(),
            HostWait::Asking(asked) => {
                let requests = kernel.posted_requests(asked);
                let _off = super::scheduler::host_answer_scope();
                kernel.answer_posted(asked, crate::resumable::answer_batch(&requests, answer));
            }
            HostWait::Idle if reply.ready() => return reply.wait(),
            HostWait::Idle => {
                return Err(super::KernelError::SelfWait("the guest's dispatch can never be answered: nothing is runnable on its calling-thread scheduler, so its caller would wait on itself (EXEC-CONC-2)".to_string()).into());
            }
        }
    }
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn post_guest_start(
    kernel: &Arc<RuntimeKernel>,
    by: &crate::kernel::Turn<'_>,
    _client: Option<&str>,
    _named: Option<(&str, &str)>,
    _row: Option<&str>,
    start: super::viewer_dispatch::DispatchStart,
    answer: &(dyn Fn(&crate::resumable::IoRequest) -> crate::resumable::IoAnswer + Sync),
    locale: Option<&str>,
) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    let _locale = locale.map(|locale| by.enter_locale(Some(locale))).transpose()?;
    match start(by)? {
        crate::resumable::Progress::Done(done) => Ok(done),
        progress => crate::resumable::drive_concurrent(kernel, progress, answer),
    }
}

/// A guest with no host of its own answers the asks its steps park on as `kernel/step` does: its own rows answer its row
/// asks, and every other ask is unprovided so the step takes its failure route.
fn no_host(kernel: &RuntimeKernel) -> impl Fn(&crate::resumable::IoRequest) -> crate::resumable::IoAnswer + Sync + '_ {
    move |request| kernel.answer_hostless(request)
}

/// One dispatch into the guest `kernel` with no host of its own, for the tab `viewer` (the program when none), posted to
/// the guest's process and waited on; its asks are answered by [`no_host`].
fn post_guest_dispatch(
    kernel: &Arc<RuntimeKernel>,
    by: &crate::kernel::Turn<'_>,
    viewer: Option<&str>,
    trait_name: &str,
    row: Option<&str>,
    event: &str,
    payload: Value,
    locale: Option<&str>,
) -> Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError> {
    let (start_trait, start_row, start_event) = (trait_name.to_string(), row.map(str::to_string), event.to_string());
    let start: super::viewer_dispatch::DispatchStart =
        Box::new(move |turn| turn.start_dispatch(&start_trait, start_row.as_deref(), &start_event, payload, None, None));
    post_guest_start(kernel, by, viewer, Some((trait_name, event)), row, start, &no_host(kernel), locale)
}

/// The outcomes of one tick firing on a guest with no host, its asks answered by [`no_host`].
fn ticked(
    posted: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>,
    trait_name: &str,
    tick: &str,
) -> Result<crate::resumable::DispatchOutcomes, AgentPortFailure> {
    match posted {
        Ok(done) => Ok(done),
        Err(error) => Err(failure(format!("program/tick: tick {tick} of {trait_name}: {error}"))),
    }
}

/// One `ran` row of a guest tick pass: the tick, the rows it ran over and the session it ran in, when one.
pub(super) fn ran_row(trait_name: String, tick: String, rows: Vec<Value>, session: Option<&str>) -> Value {
    let mut row = ValueMap::from_iter([
        ("trait".to_string().into(), Value::string(trait_name)),
        ("tick".to_string().into(), Value::string(tick)),
        ("rows".to_string().into(), Value::array(rows)),
    ]);
    if let Some(session) = session {
        row.insert("session".into(), Value::string(session.to_string()));
    }
    Value::object(row)
}

/// Each outcome of a guest answer with its owner as the kernel decides it ([`RuntimeKernel::outcome_owners_in`]): its
/// crossing, and with `named` the session it stepped in and its owner id.
fn stamp_owners(answer: &mut Value, owners: &[super::owners::OutcomeOwner], sessions: &[Option<Arc<str>>], named: bool) {
    let Value::Object(fields) = answer else { return };
    let Some(moved) = fields.get_mut("outcomes").and_then(Value::as_list_mut).and_then(|list| list.as_boxed_mut()) else { return };
    for ((record, owner), session) in moved.iter_mut().zip(owners).zip(sessions) {
        let Value::Object(record) = record else { continue };
        record.insert("crossing".into(), Value::Bool(owner.crossing));
        if !named {
            continue;
        }
        if let Some(session) = session {
            record.insert("session".into(), Value::string(session.to_string()));
        }
        record.insert("ownerId".into(), Value::string(owner.id.clone()));
    }
}

/// `options.entityId` of a `program/dispatch` into a guest: the keyed row its delivery steps (EXEC-STEP-1a); absent or
/// empty, the target's default row.
fn guest_row(args: &[Value]) -> Result<Option<String>, AgentPortFailure> {
    let Some(Value::Object(options)) = args.get(2) else {
        return Ok(None);
    };
    match options.get("entityId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(row)) if row.is_empty() => Ok(None),
        Some(Value::String(row)) => Ok(Some(row.to_string())),
        Some(_) => Err(failure("program/dispatch: options.entityId names the guest row the delivery steps, as text")),
    }
}

/// What a `program/dispatch` into a guest with no host asks of its session beyond a dispatch in it (EXEC-DIST-9): a
/// client's `request` (with its `route` and `mount`), run as a host runs one, or the session's `end`.
enum GuestAsk {
    Dispatch,
    Request { route: Option<String>, crumb: Option<String>, mount: Option<Vec<MountSeed>> },
    End,
}

/// The `crumb` option of a route mount: the crumb of the navigate that opened the route, as text. Absent: none.
fn crumb_option(value: Option<&Value>, op: &str) -> Result<Option<String>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(crumb)) => Ok(Some(crumb.to_string())),
        Some(_) => Err(failure(format!("{op}: `crumb` is the navigate's crumb, as text"))),
    }
}

fn guest_ask(options: Option<&Value>, viewer: Option<&str>) -> Result<GuestAsk, AgentPortFailure> {
    let Some(Value::Object(options)) = options else {
        return Ok(GuestAsk::Dispatch);
    };
    let flag = |name: &str| match options.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(failure(format!("program/dispatch: `{name}` is true or false"))),
    };
    let (request, end) = (flag("request")?, flag("end")?);
    let route = match options.get("route") {
        None | Some(Value::Null) => None,
        Some(Value::String(route)) => Some(route.to_string()),
        Some(_) => return Err(failure("program/dispatch: a request's `route` is a path string")),
    };
    let mount = match options.get("mount") {
        None | Some(Value::Null) => None,
        Some(Value::Array(seeds)) => Some(
            seeds
                .view()
                .iter()
                .map(|seed| {
                    let named = |field: &str| seed.get(field).and_then(Value::as_str);
                    match (named("trait"), named("event").and_then(crate::effects::response::LifecycleEvent::parse)) {
                        (Some(trait_name), Some(event)) => Ok(MountSeed { r#trait: trait_name.to_string(), event }),
                        _ => Err(failure("program/dispatch: a request's `mount` is a list of { trait, event }, each event INIT, LOAD or $MOUNT")),
                    }
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(failure("program/dispatch: a request's `mount` is a list of { trait, event }")),
    };
    let crumb = crumb_option(options.get("crumb"), "program/dispatch")?;
    if (route.is_some() || mount.is_some() || crumb.is_some()) && !request {
        return Err(failure("program/dispatch: `route`, `crumb` and `mount` name a client request's page; they need `request: true`"));
    }
    if crumb.is_some() && route.is_none() {
        return Err(failure("program/dispatch: `crumb` is the crumb of the route a request opens; it needs `route`"));
    }
    match (request, end, viewer) {
        (false, false, _) => Ok(GuestAsk::Dispatch),
        (true, true, _) => Err(failure("program/dispatch: a request and a session's end are two calls")),
        (_, _, None) => Err(failure("program/dispatch: `request` and `end` act for a client session: name its `session`")),
        (true, false, Some(_)) => Ok(GuestAsk::Request { route, crumb, mount }),
        (false, true, Some(_)) => Ok(GuestAsk::End),
    }
}

/// The events request a host receives when `client` sends this one.
fn guest_event_request(
    client: &str,
    targets: &[String],
    event: &str,
    payload: &Value,
    row: Option<&str>,
    route: Option<String>,
    crumb: Option<String>,
    mount: Option<Vec<MountSeed>>,
) -> Result<crate::effects::response::EventRequest, AgentPortFailure> {
    let target_trait = match (targets, &mount) {
        ([target], None) => Some(target.clone()),
        ([], Some(_)) => None,
        _ => return Err(failure("program/dispatch: a request is `Trait.EVENT`, or the address \"\" with its `mount`")),
    };
    Ok(crate::effects::response::EventRequest {
        event: event.to_string(),
        payload: Some(payload.clone()),
        entity_id: row.map(str::to_string),
        target_trait,
        client_id: Some(client.to_string()),
        route,
        crumb,
        mount,
        ..Default::default()
    })
}

/// Admit `request` into its session as a host admits one (EXEC-DIST-19): a mount sets the session up or revives it and is
/// recorded in the mount ledger; any other request to a session this guest never set up, or that ended, is refused
/// `SESSION_ENDED`, its reason also given as data.
fn admit_guest_request(guest: &crate::kernel::Turn<'_>, request: &crate::effects::response::EventRequest) -> Result<impl Sized, AgentPortFailure> {
    let admitted = guest
        .admit_or_refuse(request.client_id.as_deref(), RuntimeKernel::request_mounts(request), false)
        .map_err(|refused| AgentPortFailure {
            error: format!("program/dispatch: {}: {}", refused.code, refused.message),
            errors: vec![record(vec![
                ("code", Value::string(refused.code)),
                ("status", Value::Int(i64::from(refused.status))),
                ("trait", Value::string(request.target_trait.clone().unwrap_or_default())),
                ("event", Value::string(request.event.clone())),
            ])],
        })?;
    let named = request.mount.iter().flatten().map(|seed| seed.r#trait.as_str()).chain(request.target_trait.as_deref()).next();
    if let Some(orbital) = named.and_then(|name| guest.orbital_of_trait(name)) {
        guest.record_request_mount(&orbital, request);
    }
    Ok(admitted)
}

/// Run an admitted request in its session as a host runs it: with the payload the host's request runs with
/// (`request_payload`, EXEC-DIST-18), a mount through the route mount, anything else to its target.
fn run_guest_request(
    kernel: &Arc<RuntimeKernel>,
    guest: &crate::kernel::Turn<'_>,
    request: &crate::effects::response::EventRequest,
    payload: Value,
) -> Result<Vec<(String, ProcessEventResult)>, AgentPortFailure> {
    let payload = guest.request_payload(request, payload);
    guest.take_key_refusal();
    let ran = match (&request.mount, &request.target_trait) {
        (Some(seeds), _) if !seeds.is_empty() || request.route.is_some() => {
            post_guest_mount(kernel, guest, request.client_id.as_deref(), request.route.as_deref(), request.crumb.as_deref(), seeds, payload, request.locale.as_deref()).map_err(|e| e.to_string())
        }
        (Some(_), _) | (None, None) => Ok(Vec::new()),
        (None, Some(target)) => {
            post_guest_dispatch(kernel, guest, request.client_id.as_deref(), target, request.entity_id.as_deref(), &request.event, payload, request.locale.as_deref()).map_err(|e| e.to_string())
        }
    };
    ran.map_err(|e| AgentPortFailure {
        error: format!("program/dispatch: {e}"),
        errors: guest.take_key_refusal().into_iter().collect(),
    })
}

/// A test-only served guest (`program/open { serve: true }`, P-058 parity): its owners are served in this process, the
/// mailboxes of its owner kernels run on its schedule's one-slot scheduler, picked by the one pick rule (the canonical schedule),
/// every point passing and recorded, and its asks answered from its own rows as a guest with no host answers them. The
/// answer is the runner, which the guest's session holds for its life.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn serve_guest(guest: &Arc<RuntimeKernel>) -> Result<Arc<dyn std::any::Any + Send + Sync>, AgentPortFailure> {
    use crate::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
    use crate::resumable::{BlockingHost, CallSite, DispatchError, DispatchOutcomes, IoRequest};
    let schedule = super::schedule::Schedule::new();
    schedule.pick_runnables();
    schedule.run_free();
    guest.follow_schedule(schedule, "program");
    let rows = Arc::clone(&guest.entity_source);
    let answer: Arc<CompletionAnswerer> = Arc::new(move |_: &_, request: &IoRequest| BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request));
    let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(Arc::clone(guest), answer, done));
    Arc::clone(&sink).attached();
    Ok(sink)
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn serve_guest(_guest: &Arc<RuntimeKernel>) -> Result<Arc<dyn std::any::Any + Send + Sync>, AgentPortFailure> {
    Err(failure("program/open: `serve` needs a host with threads to serve the guest's owners"))
}

/// One dispatch into a served guest, begun as a host's request thread begins one: sent to its
/// owner's mailbox (the viewer's session kernel, else the program's, or the keyed row's) and run there by the guest's
/// schedule; this thread waits for its result. A refused keyed delivery answers its reason as data, as in place.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
fn dispatch_served(
    guest: &Arc<RuntimeKernel>,
    viewer: Option<&str>,
    trait_name: &str,
    row: Option<&str>,
    event: &str,
    payload: Value,
    locale: Option<&str>,
    cost: bool,
) -> Result<Vec<(String, ProcessEventResult)>, AgentPortFailure> {
    let turn = guest.host_turn(viewer);
    let turn = if cost { turn.measured() } else { turn };
    turn.take_key_refusal();
    let (start_trait, start_row, start_event) = (trait_name.to_string(), row.map(str::to_string), event.to_string());
    let start: super::viewer_dispatch::DispatchStart =
        Box::new(move |turn| turn.start_dispatch(&start_trait, start_row.as_deref(), &start_event, payload, None, None));
    let mut dispatch = super::viewer_dispatch::ViewerDispatch::new(viewer.map(str::to_string), None, start).naming(trait_name, event).in_locale(locale);
    if let Some(row) = row {
        dispatch = dispatch.addressed_to(trait_name, row);
    }
    let ran = match turn.send_guest_dispatch(dispatch, false) {
        Ok(reply) => super::scheduler::host_wait::await_served_entry(guest, reply),
        Err(_) => Err(super::KernelError::Internal("a served guest's dispatch was answered back to run in place".to_string()).into()),
    };
    ran.map_err(|e| AgentPortFailure {
        error: format!("program/dispatch: {e}"),
        errors: guest.host_turn(viewer).take_key_refusal().into_iter().collect(),
    })
}

#[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
fn dispatch_served(
    _guest: &Arc<RuntimeKernel>,
    _viewer: Option<&str>,
    _trait_name: &str,
    _row: Option<&str>,
    _event: &str,
    _payload: Value,
    _locale: Option<&str>,
    _cost: bool,
) -> Result<Vec<(String, ProcessEventResult)>, AgentPortFailure> {
    Err(failure("program/dispatch: this host serves no guest's owners"))
}

/// `program/inputs { guest, schedule: true }`: the schedule a served guest ran, as `schedule: [{ mailbox, kind, what }]`,
/// one entry per mailbox message started, in order: the owner kernel's mailbox (`program`, `scheduler-<n>`), the
/// message's kind (`dispatch`, `deliver`, `tick`, `completion`, `call`, `continue`, `due-tick`, `tick-pass`,
/// `end-session`) and what it names (`<trait>:<event>`, a completion's `<kind>:<key>`, ...).
fn with_served_schedule(mut answer: Value, session: &GuestSession) -> Result<Value, AgentPortFailure> {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    let recorded = session.served.as_ref().and_then(|_| session.kernel.followed_schedule()).map(|schedule| schedule.passed_points());
    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    let recorded: Option<Vec<super::schedule::PassedPoint>> = session.served.as_ref().and(None);
    let Some(passed) = recorded else {
        return Err(failure("program/inputs: `schedule` reads the schedule a served guest ran; this guest was not opened with program/open { serve: true }"));
    };
    let points = passed
        .iter()
        .filter_map(|point| match &point.step {
            super::schedule::PointStep::Message { kind, what } => {
                let what = match what {
                    Some(what) => what.as_str(),
                    None => "",
                };
                Some(record(vec![("mailbox", Value::string(point.mailbox.as_str())), ("kind", Value::string(*kind)), ("what", Value::string(what))]))
            }
            super::schedule::PointStep::Named(_) => None,
        })
        .collect::<Vec<_>>();
    if let Value::Object(fields) = &mut answer {
        fields.insert("schedule".into(), Value::array(points));
    }
    Ok(answer)
}

/// `options.reply` of a `program/dispatch` into a guest: `{ match, timeoutMs, events? }` ([`super::reply_wait::dispatch_reply`]). Only a keyed call may wait: an unkeyed one would hold its caller's dispatch.
fn guest_reply(
    args: &[Value],
    payload: &Value,
    keyed: bool,
) -> Result<Option<crate::resumable::GuestReply>, AgentPortFailure> {
    let Some(Value::Object(options)) = args.get(2) else {
        return Ok(None);
    };
    let reply = match options.get("reply") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(reply)) => reply,
        Some(_) => {
            return Err(failure(
                "program/dispatch: options.reply is a record { match, timeoutMs, events? }",
            ))
        }
    };
    if !keyed {
        return Err(failure("program/dispatch: a reply is waited for only on a keyed call (give the call a key and routes)"));
    }
    crate::kernel::reply_wait::dispatch_reply(reply, payload).map(Some).map_err(failure)
}

/// `program/open`'s and `program/navigate`'s `rows`, `[{ entity, rows }]`: each row checked against its entity's declaration (EXEC-EVAL-10) and
/// written into the guest's store before its page mounts. An undeclared entity or a misfit row refuses the open.
fn seed_guest_rows(guest: &RuntimeKernel, rows: &Value, op: &str) -> Result<(), AgentPortFailure> {
    let Value::Array(sets) = rows else {
        return Err(failure(format!(
            "{op}: `rows` is a list of {{ entity, rows }}"
        )));
    };
    for set in sets.view().iter() {
        let entity = set
            .get("entity")
            .and_then(Value::as_str)
            .ok_or_else(|| failure(format!("{op}: each `rows` entry names its `entity`")))?;
        let Some(Value::Array(list)) = set.get("rows") else {
            return Err(failure(format!(
                "{op}: the `rows` of {entity} are a list of rows"
            )));
        };
        if !guest
            .program()
            .entity_definitions
            .contains_key(entity)
        {
            return Err(failure(format!(
                "{op}: `rows` names {entity}, which the program does not declare"
            )));
        }
        let list = guest.new_rows(entity, &list.view().to_vec());
        if let Some(misfit) = guest.rows_misfit(entity, list.iter()) {
            return Err(failure(format!(
                "{op}: a seeded row does not fit: {misfit}"
            )));
        }
        let mut ops = Vec::with_capacity(list.len());
        for row in list.iter() {
            row.get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| failure(format!("{op}: a seeded {entity} row has no string id")))?;
            ops.push(crate::row_query::RowWriteOp::Upsert { entity_type: entity.to_string(), data: row.clone() });
        }
        // A seed states each row whole, so it upserts: a host's `write` may only update an existing row.
        let batch = crate::row_query::RowWriteBatch { ops, on_failure: crate::row_query::RowWriteFailureMode::Stop };
        match guest.entity_source.write_batch(&batch) {
            Some(Ok(outcomes)) => {
                if let Some(bad) = outcomes.iter().find(|o| !matches!(o, crate::row_query::RowWriteOutcome::Created { .. } | crate::row_query::RowWriteOutcome::Updated { .. })) {
                    return Err(failure(format!("{op}: seeding {entity}: the store answered {bad:?}")));
                }
            }
            Some(Err(e)) => return Err(failure(format!("{op}: seeding {entity}: {e}"))),
            None => {
                for row in list.iter() {
                    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
                    let source = &guest.entity_source;
                    let seeded = match source.find(entity, id) {
                        Ok(Some(_)) => source.write(entity, id, row),
                        Ok(None) => source.create(entity, row),
                        Err(e) => Err(e),
                    };
                    seeded.map_err(|e| failure(format!("{op}: seeding {entity}: {e}")))?;
                }
            }
        }
        guest.rows.note_write(entity);
    }
    Ok(())
}

impl RuntimeKernel {
    /// Write `rows`, `[{ entity, rows }]`, into this kernel's store as `program/open { rows }` does a guest's: the one row writer, for a host that boots a program with rows.
    pub fn seed_rows_as_open(&self, rows: &Value) -> Result<(), String> {
        seed_guest_rows(self, rows, "seed").map_err(|failure| failure.error)
    }
}

/// A local guest's environment (EXEC-CONC-7): it runs with no host and no OS, so `os/getenv` reads the `env` it was opened
/// with (a name it was not given is unset) and `os/environ` lists those names; every other `os/` ask stays unanswered.
struct LocalGuestEnv(std::collections::BTreeMap<String, String>);

impl LocalGuestEnv {
    fn of(env: &[(String, Option<String>)]) -> Self {
        Self(
            env.iter()
                .filter_map(|(name, value)| Some((name.clone(), value.clone()?)))
                .collect(),
        )
    }
}

impl crate::resumable::DirectOs for LocalGuestEnv {
    fn ask(
        &self,
        request: crate::resumable::IoRequest,
        _site: Option<crate::resumable::CallSite>,
    ) -> Option<crate::resumable::IoAnswer> {
        use orbital_core_base::os::OsOp;
        let crate::resumable::IoRequest::Os { op, args, .. } = request else {
            return None;
        };
        let mut fields = ValueMap::default();
        match op {
            OsOp::Getenv => {
                let name = args.first().and_then(Value::as_str)?;
                if let Some(value) = self.0.get(name) {
                    fields.insert("value".into(), Value::string(value.clone()));
                }
            }
            OsOp::Environ => {
                fields.insert(
                    "names".into(),
                    Value::array(
                        self.0
                            .keys()
                            .cloned()
                            .map(Value::string)
                            .collect::<Vec<_>>(),
                    ),
                );
            }
            _ => return None,
        }
        Some(crate::resumable::IoAnswer::Os(Ok(
            Value::object(fields).into()
        )))
    }
}

/// A split guest's server leg, answered by its host as a served events request (EXEC-CONC-7). Only a split guest takes
/// one: its viewer's kernel runs its `[client]` traits, so the host answers it as a served program's server.
/// A leg carrying `inbound` is a hook delivery, which any hosted guest takes (EXEC-INBOUND-1).
fn serve_leg(
    session: &GuestSession,
    payload: &Value,
    leg: &Value,
) -> Result<Value, AgentPortFailure> {
    serve_leg_then(session, payload, leg, |host, options| host.request(payload, options).map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors }))
}

/// A split guest's events request served as [`serve_leg`] does, its dispatch posted and `done` called once it lands, so
/// no thread waits on it (EXEC-CONC-3); a leg answered without a dispatch (begin, finish, inbound) answers `done` at once.
pub(crate) fn serve_leg_later(session: &GuestSession, payload: &Value, leg: &Value, done: super::guest_hosting::GuestLegDone) {
    let waiting = std::cell::Cell::new(Some(done));
    let answered = serve_leg_then(session, payload, leg, |host, options| {
        if let Some(done) = waiting.take() {
            host.request_later(payload, options, done);
        }
        Ok(Value::Null)
    });
    if let Some(done) = waiting.take() {
        done(answered.map_err(|refused| crate::effects::executor::SubstrateFailure { message: refused.error, errors: refused.errors }));
    }
}

/// [`serve_leg`] with the events request itself answered by `request`.
fn serve_leg_then(
    session: &GuestSession,
    payload: &Value,
    leg: &Value,
    request: impl FnOnce(&dyn super::guest_hosting::GuestHost, &ValueMap) -> Result<Value, AgentPortFailure>,
) -> Result<Value, AgentPortFailure> {
    if let (Value::Object(ask), Some(host)) = (leg, &session.host) {
        if ask.contains_key("inbound") {
            return host.inbound(ask).map_err(|refused| AgentPortFailure {
                error: refused.message,
                errors: refused.errors,
            });
        }
    }
    let (Some(host), true) = (&session.host, session.split) else {
        return Err(guest_refusal(
            orbital_core_base::os::OsErrorKind::Invalid,
            "program/dispatch: an events request goes only to a guest opened with `split: true`",
        ));
    };
    let Value::Object(options) = leg else {
        return Err(failure(
            "program/dispatch: a wire leg's options are a record",
        ));
    };
    match options.get("lolo").and_then(Value::as_str) {
        Some("begin") => {
            let mut options = options.clone();
            options.shift_remove("lolo");
            return host.begin_leg(payload, &options).map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors });
        }
        Some("finish") => {
            let leg = options.get("leg").and_then(Value::as_str).ok_or_else(|| failure("program/dispatch: { lolo: \"finish\" } names the leg begin opened"))?;
            return host.finish_leg(leg).map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors });
        }
        Some("abandon") => return abandon_leg(host.as_ref(), options),
        Some("settle") => {
            let leg = options.get("leg").and_then(Value::as_str).ok_or_else(|| failure("program/dispatch: { lolo: \"settle\" } names the leg begin opened"))?;
            return host.settle_leg(leg).map_err(|e| failure(format!("program/dispatch: {e}")));
        }
        Some(other) => return Err(failure(format!("program/dispatch: lolo is \"begin\", \"finish\", \"settle\" or \"abandon\", not \"{other}\""))),
        None => {}
    }
    request(host.as_ref(), options)
}

/// `{ lolo: "abandon", leg, error }`: close a leg its `.lolo` kernel failed; answers `{ abandoned: true }`.
fn abandon_leg(host: &dyn crate::kernel::guest_hosting::GuestHost, options: &ValueMap) -> Result<Value, AgentPortFailure> {
    let leg = options.get("leg").and_then(Value::as_str).ok_or_else(|| failure("program/dispatch: { lolo: \"abandon\" } names the leg begin opened"))?;
    let error = options.get("error").and_then(Value::as_str).unwrap_or_default();
    host.abandon_leg(leg, error).map_err(|e| failure(format!("program/dispatch: {e}")))?;
    Ok(Value::object(ValueMap::from_iter([("abandoned".into(), Value::Bool(true))])))
}

fn serialized<T: serde::Serialize + ?Sized>(what: &str, value: &T) -> Result<Value, AgentPortFailure> {
    orbital_core_base::value_serialize::to_value(value).map_err(|e| failure(format!("{what} does not serialize: {e}")))
}

/// Every trait of a client-role guest's kernel and the state it is in now.
fn client_states(kernel: &crate::kernel::Turn<'_>) -> Value {
    let mut names: Vec<String> = kernel.program().trait_definitions.keys().cloned().collect();
    names.sort();
    Value::object(
        names
            .into_iter()
            .map(|name| {
                let state = kernel.current_state_name(&name, Some(crate::process_result::RUNTIME_SINGLETON));
                (name.into(), Value::string(state))
            })
            .collect::<ValueMap>(),
    )
}

/// The orbital declaring each trait that painted in `outcomes`: a paint names its orbital, so a host scopes the paint's
/// controls to the trait that drew them, as it scopes its own.
pub(super) fn painter_orbitals(
    kernel: &RuntimeKernel,
    outcomes: &[(String, ProcessEventResult)],
) -> std::collections::HashMap<String, String> {
    EventResponse::from_process_results(outcomes, "", "")
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|paint| {
            kernel
                .orbital_of_trait(&paint.trait_name)
                .map(|orbital| (paint.trait_name.clone(), orbital))
        })
        .collect()
}

/// What a guest's run answers: each trait's state, what it painted (with its trait's orbital), what it emitted and every
/// trait it moved.
/// The paints (`{ slot, trait, orbital, embedded, content }`) and navigations (`{ trait, path }`) a response's client
/// effects carry, as a guest answer reports them.
pub(super) fn paints_of(
    response: &EventResponse,
    orbitals: &std::collections::HashMap<String, String>,
    embedded: &std::collections::HashSet<String>,
) -> (Vec<Value>, Vec<Value>) {
    let record = |pairs: Vec<(&str, Value)>| {
        let mut fields = ValueMap::default();
        for (key, value) in pairs {
            fields.insert(key.into(), value);
        }
        Value::object(fields)
    };
    let rendered: Vec<Value> = response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|paint| match &paint.effect {
            ClientEffect::RenderUi { slot, config } => Some(record(vec![
                ("slot", Value::string(slot.to_string())),
                ("trait", Value::string(paint.trait_name.clone())),
                (
                    "orbital",
                    orbitals
                        .get(&paint.trait_name)
                        .map_or(Value::Null, |o| Value::string(o.clone())),
                ),
                (
                    "embedded",
                    Value::Bool(embedded.contains(&paint.trait_name)),
                ),
                ("content", config.clone().unwrap_or(Value::Null)),
            ])),
            _ => None,
        })
        .collect();
    let navigations: Vec<Value> = response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|step| match &step.effect {
            ClientEffect::Navigate { path, .. } => Some(record(vec![
                ("trait", Value::string(step.trait_name.clone())),
                ("path", Value::string(path.clone())),
            ])),
            _ => None,
        })
        .collect();
    (rendered, navigations)
}

/// A guest step's answer, its rows checked against their declarations as a client checks the rows of a served response
/// (G-ORBITAL-CORE-134): one program, one verdict on both paths.
fn guest_answer(
    kernel: &RuntimeKernel,
    orbitals: &std::collections::HashMap<String, String>,
    guest: Option<&str>,
    page: Option<(&[String], Option<&str>)>,
    embedded: &std::collections::HashSet<String>,
    outcomes: &[(String, ProcessEventResult)],
    seed_trait: &str,
    event: &str,
    access: Option<&super::page_circuit::PageAccessVerdict>,
    rerenders: &[super::Rerender],
) -> Result<Value, AgentPortFailure> {
    let response = EventResponse::from_process_results(outcomes, seed_trait, event);
    if let Some(misfit) = kernel.response_rows_misfit(&response) {
        return Err(failure(format!("the guest's step answers a row that does not fit its declaration: {misfit}")));
    }
    guest_answer_unchecked(kernel, orbitals, guest, page, embedded, outcomes, seed_trait, event, access, rerenders)
}

fn guest_answer_unchecked(
    kernel: &RuntimeKernel,
    orbitals: &std::collections::HashMap<String, String>,
    guest: Option<&str>,
    page: Option<(&[String], Option<&str>)>,
    embedded: &std::collections::HashSet<String>,
    outcomes: &[(String, ProcessEventResult)],
    seed_trait: &str,
    event: &str,
    access: Option<&super::page_circuit::PageAccessVerdict>,
    rerenders: &[super::Rerender],
) -> Result<Value, AgentPortFailure> {
    let mut response = EventResponse::from_process_results(outcomes, seed_trait, event);
    kernel.stamp_emitted_sources(&mut response);
    response.fold_rerenders(rerenders);
    let record = |pairs: Vec<(&str, Value)>| {
        let mut fields = ValueMap::default();
        for (key, value) in pairs {
            fields.insert(key.into(), value);
        }
        Value::object(fields)
    };
    let (rendered, navigations) = paints_of(&response, orbitals, embedded);
    let host_asks: Vec<Value> = response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|step| match &step.effect {
            ClientEffect::HostAsk {
                op,
                args,
                completion,
            } => Some(record(vec![
                ("trait", Value::string(step.trait_name.clone())),
                ("op", Value::string(op.clone())),
                (
                    "ask",
                    Value::string(orbital_core_base::host_ask::write(
                        op,
                        args,
                        completion.as_ref(),
                    )),
                ),
            ])),
            _ => None,
        })
        .collect();
    let emitted: Vec<Value> = response
        .emitted_events
        .iter()
        .map(|e| {
            let mut fields = vec![
                ("event", Value::string(e.event.clone())),
                ("payload", e.payload.clone().unwrap_or(Value::Null)),
            ];
            if e.external == Some(true) {
                fields.push(("external", Value::Bool(true)));
            }
            record(fields)
        })
        .collect();
    let owners = kernel.outcome_owners(outcomes);
    let moved: Vec<Value> = outcomes
        .iter()
        .zip(owners.iter())
        .map(|((trait_name, result), step)| {
            let mut fields = vec![
                ("trait", Value::string(trait_name.clone())),
                (
                    "event",
                    result
                        .event
                        .clone()
                        .map(Value::string)
                        .unwrap_or(Value::Null),
                ),
                ("from", Value::string(result.previous_state.clone())),
                ("to", Value::string(result.new_state.clone())),
                ("fired", Value::Bool(result.executed)),
                ("owner", Value::string(step.owner.as_str())),
                ("crossing", Value::Bool(step.crossing)),
            ];
            if let Some(cost) = result.cost {
                fields.push(("cost", cost_record(&cost, &result.notices)));
            }
            record(fields)
        })
        .collect();
    let mut states = ValueMap::default();
    for (name, state) in &response.states {
        states.insert(name.as_str().into(), Value::string(state.clone()));
    }
    let mut answer = vec![
        ("states", Value::object(states)),
        ("rendered", Value::array(rendered)),
        ("emitted", Value::array(emitted)),
        ("outcomes", Value::array(moved)),
    ];
    if !navigations.is_empty() {
        answer.push(("navigations", Value::array(navigations)));
    }
    if !host_asks.is_empty() {
        answer.push(("hostAsks", Value::array(host_asks)));
    }
    if let Some(guest) = guest {
        answer.push(("guest", Value::string(guest.to_string())));
    }
    if let Some((page, route)) = page {
        answer.push((
            "page",
            Value::array(
                page.iter()
                    .cloned()
                    .map(Value::string)
                    .collect::<Vec<Value>>(),
            ),
        ));
        if let Some(route) = route {
            answer.push(("route", Value::string(route.to_string())));
        }
    }
    if let Some(rejections) = response.rejections.as_ref().filter(|r| !r.is_empty()) {
        answer.push(("rejections", serialized("the step's rejections", rejections)?));
    }
    if let Some(access) = access {
        answer.push(("access", serialized("the page's access verdict", access)?));
    }
    Ok(record(answer))
}

/// The client a guest's page is mounted under in the guest's own mount ledger (EXEC-TICK-6): the opener paints that page,
/// so its traits and the traits it embeds hold their ticks while it is the guest's page, and no others.
const GUEST_VIEWER: &str = "guest-viewer";

/// `page` (and every trait it embeds) is now the guest's viewed page: the ledger holds exactly those traits.
/// A guest opened with mocked integrations binds no store driver: every row it reads or writes is its own (EXEC-STORE-4).
/// A mocked guest keeps every row in its own store: its entities name no store, and the orbitals they named as their
/// stores are not opened, so a driver's knobs (its `env` host, its pool) ask nothing of a guest that holds no grant
/// (G-CROSS-1205).
fn unbind_stores(schema: &mut OrbitalSchema) {
    let mut drivers: std::collections::HashSet<String> = schema.store.take().into_iter().map(|s| s.to_string()).collect();
    for orbital in schema.orbitals.iter_mut() {
        for entity in std::iter::once(&mut orbital.entity)
            .chain(orbital.auxiliary_entities.iter_mut().flatten())
        {
            if let orbital_core_base::schema::types::EntityRef::Inline(def) = entity {
                drivers.extend(def.store.take());
            }
        }
    }
    schema.orbitals.retain(|orbital| !drivers.contains(&orbital.name));
}

fn view_page(guest: &RuntimeKernel, page: &[String], embedded: &std::collections::HashSet<String>) {
    guest.release_client(GUEST_VIEWER);
    let mut by_orbital: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for name in page.iter().chain(embedded.iter()) {
        if let Some(orbital) = guest.orbital_of_trait(name) {
            by_orbital.entry(orbital).or_default().push(name.clone());
        }
    }
    for (orbital, traits) in by_orbital {
        guest.mount_client(GUEST_VIEWER, &orbital, traits);
    }
}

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

/// The page `route` resolves to in `guest` (`page_circuit`: the `[initial]` or first route page for none).
fn routed_mounts(
    guest: &crate::kernel::Turn<'_>,
    route: Option<&str>,
    op: &str,
) -> Result<RoutedPage, AgentPortFailure> {
    let circuit = guest
        .page_circuit(None, route)
        .map_err(|e| failure(format!("{op}: {e}")))?;
    let denied = matches!(
        circuit.access,
        super::page_circuit::PageAccessVerdict::Denied { .. }
    );
    Ok(RoutedPage {
        route: if denied {
            None
        } else {
            circuit.page.as_ref().and(circuit.route)
        },
        access: circuit.access,
        mounts: circuit.mounts,
        embedded: circuit.embedded_by.into_iter().collect(),
    })
}

/// Who runs a guest's route mount (EXEC-SEED-7: its `$MOUNT` listeners run first): the guest's host, or, with none, the
/// guest's own kernel through its mailbox. The kernel's mount still waits in place on the calling-thread scheduler until a
/// host's own dispatch parks (G-CROSS-1270): a later answer there has no scheduler to run the guest's mount.
enum Mounter {
    Host(Arc<dyn super::guest_hosting::GuestHost>),
    Kernel(Arc<RuntimeKernel>),
}

impl Mounter {
    fn mount_later(&self, route: Option<&str>, crumb: Option<&str>, seeds: &[MountSeed], payload: Value, done: super::guest_hosting::MountDone) {
        match self {
            Mounter::Host(host) => host.mount_later(route, crumb, seeds, payload, done),
            Mounter::Kernel(kernel) => done(post_guest_mount(kernel, &kernel.program_turn(), None, route, crumb, seeds, payload, None).map_err(|e| e.to_string())),
        }
    }
}

/// The route mount's payload, with the seeds declared as mounted: the guest declares what it mounts, as a browser kernel
/// does, so a delivery to a page trait waits for its lifecycle event (EXEC-SEED-2).
fn mount_payload(guest: &crate::kernel::Turn<'_>, route: Option<&str>, seeds: &[MountSeed]) -> Value {
    let payload = route.map_or(Value::Null, |route| guest.route_mount_payload(route));
    guest.mount_traits(seeds.iter().map(|seed| seed.r#trait.clone()));
    payload
}

fn mount_failure(op: &str, route: Option<&str>, error: String) -> AgentPortFailure {
    failure(format!("{op}: mounting {}: {error}", route.unwrap_or_default()))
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
        seeds: Vec<MountSeed>,
        payload: Value,
        op: &'static str,
        then: AnswerMounted,
    },
}

impl Opened {
    /// With no guest host the guest's own kernel mounts and answers at once (it still waits in place, G-CROSS-1270), so
    /// no host is asked to run kernel work (pillar 3).
    fn answer_here(self) -> Result<Value, AgentPortFailure> {
        let landed: Arc<orbital_core_base::sync::Mutex<Option<Result<Value, crate::effects::executor::SubstrateFailure>>>> = Arc::default();
        let into = Arc::clone(&landed);
        self.start(Box::new(move |answered| *into.lock() = Some(answered)));
        let answered = landed.lock().take();
        answered
            .unwrap_or_else(|| Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, "the guest's own kernel did not answer its mount at once")))
            .map_err(|failed| AgentPortFailure { error: failed.message, errors: failed.errors })
    }

    /// The answer through `done`: the mount lands through its mounter's later form, and no thread waits on it.
    fn start(self, done: super::guest_hosting::GuestLegDone) {
        let substrate = |refused: AgentPortFailure| crate::effects::executor::SubstrateFailure { message: refused.error, errors: refused.errors };
        match self {
            Opened::Answer(answer) => done(Ok(answer)),
            Opened::Mounting { mounter, route, crumb, seeds, payload, op, then } => {
                let named = route.clone();
                mounter.mount_later(
                    route.as_deref(),
                    crumb.as_deref(),
                    &seeds,
                    payload,
                    Box::new(move |mounted| done(mounted.map_err(|e| mount_failure(op, named.as_deref(), e)).and_then(then).map_err(substrate))),
                );
            }
        }
    }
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
    seed_writer: Option<String>,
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
}

/// Which kind of guest `program/open` asked for.
enum GuestOpen {
    Client,
    Server(Box<GuestSpec>),
}

fn invalid(message: &str) -> AgentPortFailure {
    guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, message)
}

impl GuestSpec {
    /// `options` of `program/open program`, or the first refusal. `test_hosts` is whether this kernel may open a served guest.
    fn parse(program: &Value, options: Option<&ValueMap>, test_hosts: bool) -> Result<GuestOpen, AgentPortFailure> {
        let get = |name: &str| options.and_then(|o| o.get(name));
        let budget = match get("stepBudget") {
            None | Some(Value::Null) => None,
            Some(Value::Int(steps)) if *steps > 0 => Some(*steps as u64),
            Some(Value::Number(steps)) if *steps > 0.0 && steps.fract() == 0.0 => Some(*steps as u64),
            Some(_) => return Err(failure("program/open: `stepBudget` is a unit's step budget, a whole number above 0")),
        };
        let serve = match get("serve") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true)) if test_hosts => true,
            Some(Value::Bool(true)) => {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    "program/open: `serve` opens a test-only served guest, which only a replay kernel (program/step, as orb goldens runs it) may open",
                ))
            }
            Some(_) => return Err(failure("program/open: `serve` is true or false")),
        };
        match get("role") {
            None | Some(Value::Null) => {}
            Some(Value::String(role)) if role.as_str() == "server" => {}
            Some(Value::String(role)) if role.as_str() == "client" => return Ok(GuestOpen::Client),
            Some(_) => return Err(invalid("program/open: `role` is \"server\" or \"client\"")),
        }
        let path = match get("path") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) if matches!(program, Value::Null) => Some(path.to_string()),
            Some(Value::String(_)) => return Err(failure("program/open: name the program or its `path`, not both: the program is null when `path` is given")),
            Some(_) => return Err(failure("program/open: `path` is a file path")),
        };
        // `program: "declared"` gives the program port only to a guest whose own program grants declare `kernel: guest [program]`.
        let (give_program, program_if_declared) = match get("program") {
            None => (false, false),
            Some(Value::Bool(give)) => (*give, false),
            Some(Value::String(word)) if word.as_str() == "declared" => (false, true),
            Some(_) => return Err(invalid("program/open: `program` is true, false or \"declared\"")),
        };
        let split = match get("split") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(split)) => *split,
            Some(_) => return Err(invalid("program/open: `split` is true or false")),
        };
        let client = match get("client") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(client)) => *client,
            Some(_) => return Err(invalid("program/open: `client` is true or false")),
        };
        if !client && !split {
            return Err(invalid("program/open: `client: false` withholds a split guest's client program; it needs `split: true`"));
        }
        let mount = match get("mount") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(mount)) => *mount,
            Some(_) => return Err(invalid("program/open: `mount` is true or false")),
        };
        let log_tags = match get("log") {
            None | Some(Value::Null) => None,
            Some(Value::Object(tags)) if tags.values().all(|v| matches!(v, Value::String(_))) => Some(
                tags.iter()
                    .filter_map(|(key, value)| match value {
                        Value::String(text) => Some((key.to_string(), serde_json::Value::String(text.to_string()))),
                        _ => None,
                    })
                    .collect::<serde_json::Map<String, serde_json::Value>>(),
            ),
            Some(_) => return Err(invalid("program/open: `log` is a record of text values")),
        };
        let draw_seed = match get("drawSeed") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if !text.is_empty() => Some(text.to_string()),
            Some(_) => return Err(invalid("program/open: `drawSeed` is non-empty text")),
        };
        let lolo = match get("kernel") {
            None | Some(Value::Null) => false,
            Some(Value::String(kernel)) if kernel.as_str() == "native" => false,
            Some(Value::String(kernel)) if kernel.as_str() == "lolo" => true,
            Some(_) => return Err(invalid("program/open: `kernel` is \"native\" or \"lolo\"")),
        };
        let client_kernel = match get("clientKernel") {
            None | Some(Value::Null) => None,
            Some(named) if lolo => Some((
                orbital_core_base::json_value::from_json_value::<orbital_core_base::schema::DispatchKernel>(&orbital_core_base::json_value::value_to_json(named))
                    .map_err(|e| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, format!("program/open: `clientKernel` is {{ trait, mount, program? }}: {e}")))?,
                named.get("program").filter(|program| !matches!(program, Value::Null)).cloned(),
            )),
            Some(_) => return Err(invalid("program/open: `clientKernel` names the .lolo kernel a client program dispatches through; it needs kernel: \"lolo\"")),
        };
        let seed_writer = match get("seed") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) if !name.as_str().is_empty() => Some(name.to_string()),
            Some(_) => return Err(invalid("program/open: `seed` names the guest's seed-writer trait")),
        };
        let local = match get("local") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(local)) => *local,
            Some(_) => return Err(invalid("program/open: `local` is true or false")),
        };
        if local {
            let held = ["grants", "arenas", "declared", "split", "program", "cwd"]
                .into_iter()
                .filter(|name| get(name).is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false))))
                .collect::<Vec<_>>();
            if !held.is_empty() {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    format!("program/open: a `local` guest runs in this kernel with no host, so it takes no {}", held.join(", ")),
                ));
            }
        }
        let grants = get("grants").cloned();
        let arenas = get("arenas").cloned();
        let keep_declared = match get("declared") {
            None => false,
            Some(Value::Bool(keep)) => *keep,
            Some(_) => return Err(invalid("program/open: `declared` is true or false")),
        };
        let withhold_refusal = "program/open: `withhold` is a list of \"listen\" and \"self-signal\"";
        let withhold = match get("withhold") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(kinds)) => kinds
                .view()
                .iter()
                .map(|kind| match kind.as_ref() {
                    Value::String(word) if word.as_str() == "listen" => Ok(GuestWithhold::Listen),
                    Value::String(word) if word.as_str() == "self-signal" => Ok(GuestWithhold::SelfSignal),
                    _ => Err(invalid(withhold_refusal)),
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err(invalid(withhold_refusal)),
        };
        let integrations = match get("integrations") {
            None | Some(Value::Null) => GuestIntegrations::Live,
            Some(Value::String(word)) if word.as_str() == "live" => GuestIntegrations::Live,
            Some(Value::String(word)) if word.as_str() == "mock" => GuestIntegrations::Mock,
            Some(_) => return Err(invalid("program/open: `integrations` is \"live\" or \"mock\"")),
        };
        let cwd = match get("cwd") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) if integrations == GuestIntegrations::Live => Some(path.to_string()),
            Some(Value::String(_)) => return Err(failure("program/open: `cwd` is for a live guest; a mocked guest has no files of its own")),
            Some(_) => return Err(failure("program/open: `cwd` is a directory path")),
        };
        let env = match get("env") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Object(fields)) => fields
                .iter()
                .map(|(name, value)| match value {
                    Value::Null => Ok((name.to_string(), None)),
                    Value::String(text) => Ok((name.to_string(), Some(text.to_string()))),
                    _ => Err(failure("program/open: an `env` value is text, or null for unset")),
                })
                .collect::<Result<_, _>>()?,
            Some(_) => return Err(failure("program/open: `env` is a record of variable names")),
        };
        let route = match get("route") {
            None | Some(Value::Null) => None,
            Some(Value::String(route)) => Some(route.to_string()),
            Some(_) => return Err(failure("program/open: `route` is a path string")),
        };
        Ok(GuestOpen::Server(Box::new(Self {
            budget,
            serve,
            path,
            give_program,
            program_if_declared,
            split,
            client,
            mount,
            log_tags,
            draw_seed,
            lolo,
            client_kernel,
            seed_writer,
            local,
            grants,
            arenas,
            keep_declared,
            withhold,
            integrations,
            cwd,
            env,
            rows: get("rows").cloned(),
            route,
        })))
    }
}

impl RuntimeKernel {

    /// A copy of `value` for the guest `session`: data is rebuilt, an Arena handed over at `program/open` becomes the
    /// guest's handle for it, and any other sealed value (or a lambda) is refused.
    fn copy_into(&self, session: &GuestSession, value: &Value) -> Result<Value, AgentPortFailure> {
        match value {
            Value::Sealed(_) if value.is_sealed_as("Arena") => value
                .get("id")
                .and_then(Value::as_int)
                .and_then(|id| session.arenas.iter().find(|(held, _)| *held == id))
                .map(|(_, handle)| handle.clone())
                .ok_or_else(|| {
                    guest_refusal(
                        orbital_core_base::os::OsErrorKind::Invalid,
                        "program/dispatch: an Arena crosses to a guest only when program/open handed it over in `arenas`",
                    )
                }),
            Value::Sealed(_) | Value::Lambda(_) => Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Invalid,
                format!("program/dispatch: a {} cannot cross to a guest; only data and handed-over arenas can", value.type_name()),
            )),
            Value::Array(items) => match items.as_boxed_or_empty() {
                Some(boxed) => boxed
                    .iter()
                    .map(|item| self.copy_into(session, item))
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::array),
                None => Ok(value.clone()),
                },
            Value::Object(fields) => fields
                .iter()
                .map(|(key, item)| Ok((key.clone(), self.copy_into(session, item)?)))
                .collect::<Result<ValueMap, AgentPortFailure>>()
                .map(Value::object),
            other => Ok(other.clone()),
        }
    }

    /// `program/dispatch` into a client-role guest: `"Trait.EVENT" payload` runs as the browser host's dispatch and
    /// `"" payload { mount, route? }` as its mount batch. Either answers `{ states, outcomes, legs, awaiting }`: every
    /// trait's state, the steps that ran, and each request the host is posted, in order, as `{ kind, orbital, request }`:
    /// `leg` or the `stateful` leg as `HostTopology::dispatch_legs` selects them (a leg the topology does not keep shaped
    /// by `EmbeddedKernel::stateful_leg`), a mount's legs as `HostTopology::mount_legs` selects them after the legs of the
    /// browser's own route `$MOUNT`, then each `hop` (EXEC-DIST-2, EXEC-SEED-7). `awaitingInit` is the `_awaitingInit` the
    /// legs carry, and a dispatch's `seedRow` the row its seed held before it ran.
    #[cfg(feature = "std")]
    fn dispatch_client_guest(&self, session: &GuestSession, client: &ClientGuest, args: &[Value]) -> Result<Value, AgentPortFailure> {
        use crate::client::bridge::HostTopology;
        let topology = if client.holds { HostTopology::HoldsCircuitState } else { HostTopology::CarriesCircuitState };
        let embedded = &client.embedded;
        let option = |name: &str| match args.get(2) {
            Some(Value::Object(options)) => options.get(name).filter(|v| !matches!(v, Value::Null)).cloned(),
            _ => None,
        };
        let leg = |kind: &str, orbital: &str, request: &crate::effects::response::EventRequest| -> Result<Value, AgentPortFailure> {
            Ok(Value::object(ValueMap::from_iter([
                ("kind".into(), Value::string(kind)),
                ("orbital".into(), Value::string(orbital)),
                ("request".into(), serialized("a leg's request", request)?),
            ])))
        };
        let planned = |wire: &crate::embed::wire::DispatchWire| -> Result<(Vec<Value>, Vec<Value>), AgentPortFailure> {
            let kind = if wire.server_legs.is_empty() { "stateful" } else { "leg" };
            let plan = topology.dispatch_legs(wire);
            let legs = plan
                .legs
                .into_iter()
                .map(|posted| {
                    let request = embedded.posted_leg(posted.leg, posted.keeps_state, topology);
                    leg(kind, &posted.orbital, &request)
                })
                .collect::<Result<Vec<Value>, _>>()?;
            let awaiting = plan.awaiting.iter().map(|a| serialized("an awaited trait", a)).collect::<Result<Vec<Value>, _>>()?;
            Ok((legs, awaiting))
        };
        let given = orbital_core_base::agent_ports::dispatch_arguments(args.get(1)).map_err(failure)?;
        let payload = self.copy_into(session, &given)?;
        let kernel = embedded.kernel();
        let (mut answer, legs, awaiting) = match args.first() {
            Some(Value::String(address)) if address.is_empty() => {
                let mount = option("mount").ok_or_else(|| failure("program/dispatch: a client-role guest's \"\" dispatch is a mount: name `mount`, a list of { trait, event }"))?;
                let seeds: Vec<MountSeed> = from_json_value(&value_to_json(&mount))
                    .map_err(|e| failure(format!("program/dispatch: `mount` is a list of {{ trait, event }}: {e}")))?;
                let route = match option("route") {
                    None => None,
                    Some(Value::String(route)) => Some(route.to_string()),
                    Some(_) => return Err(failure("program/dispatch: `route` is a path string")),
                };
                let crumb = crumb_option(option("crumb").as_ref(), "program/dispatch")?;
                if crumb.is_some() && route.is_none() {
                    return Err(failure("program/dispatch: `crumb` is the crumb of the route a mount opens; it needs `route`"));
                }
                let wire = embedded
                    .dispatch_route_mount_crumbed(route.as_deref(), crumb.as_deref(), &seeds, None, payload)
                    .map_err(|e| failure(format!("program/dispatch: {e}")))?;
                if let Some(failed) = &wire.failed {
                    return Err(failure(format!("program/dispatch: the mount's seed {}.{} failed: {}", failed.trait_name, failed.event, failed.message)));
                }
                let outcomes = wire
                    .announced
                    .iter()
                    .chain(wire.seeds.iter())
                    .flat_map(|dispatched| dispatched.response.transitions.iter().flatten())
                    .map(|hop| {
                        Value::object(ValueMap::from_iter([
                            ("trait".into(), Value::string(hop.trait_name.as_str())),
                            ("event".into(), hop.event.as_deref().map_or(Value::Null, Value::string)),
                            ("from".into(), Value::string(hop.from.as_str())),
                            ("to".into(), Value::string(hop.to.as_str())),
                            ("fired".into(), Value::Bool(true)),
                            ("owner".into(), Value::string(hop.owner.as_str())),
                            ("crossing".into(), Value::Bool(hop.crossing)),
                        ]))
                    })
                    .collect::<Vec<Value>>();
                let (mut legs, mut awaiting) = match &wire.announced {
                    Some(announced) => planned(announced)?,
                    None => (Vec::new(), Vec::new()),
                };
                for group in topology.mount_legs(wire.legs.clone(), wire.stateful_legs.clone()) {
                    for a in group.awaiting.iter() {
                        awaiting.push(serialized("an awaited trait", a)?);
                    }
                    legs.push(leg("leg", &group.orbital, &group.leg)?);
                }
                for hop in &wire.hops {
                    legs.push(leg("hop", &hop.orbital, &hop.leg)?);
                }
                let answer = Value::object(ValueMap::from_iter([("outcomes".into(), Value::array(outcomes))]));
                (answer, legs, awaiting)
            }
            Some(Value::String(address)) => {
                let parts: Vec<&str> = address.as_str().split('.').collect();
                let (trait_name, event) = match parts.as_slice() {
                    [_, trait_name, event] | [trait_name, event] => (trait_name.to_string(), event.to_string()),
                    _ => return Err(failure(format!("program/dispatch: a client-role guest's address is `Trait.EVENT`, not '{}'", address.as_str()))),
                };
                let orbital = embedded.owning_orbital(&trait_name).map_err(|e| failure(format!("program/dispatch: {e}")))?;
                let seed_row = kernel.program_turn().snapshot_trait(&trait_name, None).entity;
                let dispatch = kernel.program_turn()
                    .dispatch_with_server_leg(&orbital, &trait_name, None, &event, payload, Some(embedded.client_id()))
                    .map_err(|e| failure(format!("program/dispatch: {e}")))?;
                let ran = dispatch.outcomes.clone();
                let wire = embedded.unflown_wire(&orbital, dispatch).map_err(|e| failure(format!("program/dispatch: {e}")))?;
                let (legs, awaiting) = planned(&wire)?;
                let orbitals = painter_orbitals(kernel, &ran);
                let embeds = session.route.read().embedded.clone();
                let mut answer = guest_answer(kernel, &orbitals, None, None, &embeds, &ran, &trait_name, &event, None, &[])?;
                if let Value::Object(fields) = &mut answer {
                    fields.insert("seedRow".into(), seed_row);
                }
                (answer, legs, awaiting)
            }
            _ => return Err(failure("program/dispatch: a client-role guest's address is `Trait.EVENT`, or \"\" for a mount")),
        };
        if let Value::Object(fields) = &mut answer {
            fields.insert("states".into(), client_states(&kernel.program_turn()));
            fields.insert("legs".into(), Value::array(legs));
            fields.insert("awaiting".into(), Value::array(awaiting));
            fields.insert("awaitingInit".into(), kernel.program_turn().awaiting_init_value());
        }
        Ok(answer)
    }

    #[cfg(not(feature = "std"))]
    fn dispatch_client_guest(&self, _: &GuestSession, _: &ClientGuest, _: &[Value]) -> Result<Value, AgentPortFailure> {
        Err(failure("program/dispatch: a client-role guest plans legs for a host topology, and this build carries no client host"))
    }

    /// The kernel the open guest `handle` runs on, for a host or test that sends it messages of its own.
    pub fn guest_kernel(&self, handle: &str) -> Option<Arc<RuntimeKernel>> {
        self.guests.read().get(handle).map(|session| Arc::clone(&session.kernel))
    }


}

impl crate::kernel::Turn<'_> {
    /// The opener may read this guest's declared values, and the guest has a host to read them from.
    fn declared_reader<'a>(
        &self,
        session: &'a GuestSession,
    ) -> Result<&'a Arc<dyn super::guest_hosting::GuestHost>, AgentPortFailure> {
        let held = self.may_spawn_guest("program/inputs")?;
        if !held.kernel_allows(KernelKind::Declared, None) {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                "program/inputs: reading a guest's environment, credentials or denials needs the grant kernel: { guest: [declared] }".to_string(),
            ));
        }
        session
            .host
            .as_ref()
            .ok_or_else(|| failure("program/inputs: this guest has no host to hold them"))
    }

    /// The guest `handle` names, or the failure naming it.
    pub(super) fn guest(&self, handle: &Value, op: &str) -> Result<GuestSession, AgentPortFailure> {
        let Value::String(name) = handle else {
            return Err(failure(format!(
                "{op}: guest must be the handle program/open answered"
            )));
        };
        let session = self
            .guests
            .read()
            .get(name.as_str())
            .cloned()
            .ok_or_else(|| {
                guest_refusal(
                    orbital_core_base::os::OsErrorKind::Closed,
                    format!("{op}: no open guest '{}' (it was never opened or is closed)", name.as_str()),
                )
            })?;
        let caller = self.thread_session();
        if caller.as_deref() != session.opener_session.as_deref() {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                format!("{op}: guest '{}' belongs to the session that opened it (EXEC-CONC-7)", name.as_str()),
            ));
        }
        Ok(session)
    }

    /// The grants the calling orbital holds, after checking they let it give a guest its own lane or host ports.
    fn may_spawn_guest(&self, op: &str) -> Result<OsGrants, AgentPortFailure> {
        let (asker, _) = self.caller_position();
        let held = self
            .program()
            .os_grants
            .for_orbital(asker.as_deref())
            .clone();
        if !held.kernel_allows(KernelKind::Spawn, None) {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                format!(
                    "{op}: no kernel guest grant covers it (asked from orbital {}, trait {})",
                    asker.as_deref().unwrap_or("none"),
                    self.caller_position().1
                ),
            ));
        }
        Ok(held)
    }

    /// `program/open program options`: register the program in a guest kernel, mount its boot traits and its routed page and answer
    /// `{ guest, states, rendered, emitted, outcomes }`.
    /// A guest with no host of its own has no clock of its own: its work runs on the asking step's stamp (EXEC-CONC-7).
    fn guest_now(&self, hosted: bool) -> Option<f64> {
        if hosted {
            return None;
        }
        *self.scratch().dispatch_now.read()
    }

    pub(super) fn open_guest(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let opener_clock = self.config.clock.clone();
        let program = args
            .first()
            .ok_or_else(|| failure("program/open: name the program to open"))?;
        let options = match args.get(1) {
            Some(Value::Object(options)) => Some(&**options),
            _ => None,
        };
        let spec = match GuestSpec::parse(program, options, self.config.test_hosts)? {
            GuestOpen::Client => return self.open_client_guest(program, options),
            GuestOpen::Server(spec) => *spec,
        };
        let GuestSpec {
            budget: asked_budget,
            serve,
            path,
            give_program,
            program_if_declared,
            split,
            client: give_client,
            mount,
            log_tags,
            draw_seed,
            lolo,
            client_kernel,
            seed_writer,
            local,
            grants: asked_grants,
            arenas: asked_arenas,
            keep_declared,
            withhold,
            integrations,
            cwd,
            env,
            rows,
            route,
        } = spec;
        let guest_step_budget = asked_budget.unwrap_or(self.config.step_budget);
        let asker_now = *self.scratch().dispatch_now.read();
        let _log_tags = log_tags.clone().map(orbital_core_base::logging::log_tags);
        let mut granted: Option<OsGrants> = None;
        let mut opener_held: Option<OsGrants> = None;
        if asked_grants.is_some() || asked_arenas.is_some() || keep_declared || give_program {
            let held = self.may_spawn_guest("program/open")?;
            if give_program && !held.kernel_allows(KernelKind::Program, None) {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    "program/open: `program` needs the grant kernel: { \"guest\": [spawn, program] }",
                ));
            }
            let guest = passed_grants(asked_grants.as_ref())
            .map_err(|e| {
                guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    format!("program/open: the guest's grants are not os grants: {e}"),
                )
            })?;
            let missing = open_refusals(&held, Some(&guest), &[]);
            if !missing.is_empty() {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    format!("program/open: the guest asks for grants the opening orbital does not hold: {}", missing.join(", ")),
                ));
            }
            if let Some(dir) = &cwd {
                let asked: OsGrants = from_json_value(&(serde_json::json!({
                    "fs": [{ "glob": format!("{dir}/**"), "modes": ["read", "write", "create", "remove"] }]
                })))
                .map_err(|e| failure(format!("program/open: `cwd` is not a grantable path: {e}")))?;
                covers(&held, &asked).map_err(|missing| {
                    guest_refusal(
                        orbital_core_base::os::OsErrorKind::Denied,
                        format!("program/open: the guest's `cwd` needs grants the opening orbital does not hold: {}", missing.join(", ")),
                    )
                })?;
            }
            granted = Some(guest);
            opener_held = Some(held);
        }
        if local && !env.is_empty() {
            opener_held = Some(self.may_spawn_guest("program/open")?);
        }
        let mut handed = Vec::new();
        match &asked_arenas {
            None => {}
            Some(Value::Array(arenas)) => {
                for arena in arenas.view().iter() {
                    let id = arena.get("id").and_then(Value::as_int);
                    match (arena.is_sealed_as("Arena"), id, self.shared_arena_for(&arena)) {
                        (true, Some(id), Some(shared)) => handed.push((id, shared)),
                        _ => {
                            return Err(guest_refusal(
                                orbital_core_base::os::OsErrorKind::Invalid,
                                "program/open: `arenas` holds only Arenas of shared arenas of the opener",
                            ))
                        }
                    }
                }
            }
            Some(_) => {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    "program/open: `arenas` is a list of shared Arenas",
                ))
            }
        }
        if !env.is_empty() {
            let held = opener_held.as_ref().ok_or_else(|| {
                failure("program/open: `env` needs the guest grant `declared` or `grants`")
            })?;
            if let Some((name, _)) = env.iter().find(|(name, _)| !open_refusals(held, None, &[name.as_str()]).is_empty()) {
                return Err(failure(format!(
                    "program/open: `env` names {name}, which the opener holds no grant for"
                )));
            }
        }
        let hosting = if local { None } else { self.guest_hosting() };
        if asked_budget.is_some() && hosting.is_some() {
            return Err(failure("program/open: `stepBudget` is for a guest that runs in this kernel; a hosted guest's budget is its host's"));
        }
        if serve && hosting.is_some() {
            return Err(failure("program/open: a served guest runs in this kernel; a hosted guest's owners are its host's"));
        }
        if split && hosting.is_none() {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Unsupported,
                "program/open: a split guest needs a host that offers guest hosting; this one runs guests in its own kernel",
            ));
        }
        let opener_egress = self.egress();
        let cost_meter = self.cost_meter();
        let guest_seq = Arc::clone(&self.guest_seq);
        let opener_session = self.thread_session().map(|session| session.to_string());
        let owner = self.guest_owner();
        let guests = Arc::clone(&self.guests);
        let lives = Arc::clone(&self.session_lives);
        let settler = self.settings.memory_settler.read().clone();
        let finish = move |mut schema: OrbitalSchema,
                           carried: Option<std::collections::HashMap<String, OrbitalSchema>>,
                           lazy_behavior: Option<(String, bool)>,
                           opened_from: Option<String>|
              -> Result<Opened, AgentPortFailure> {
            let declares_program = schema.os_grants.as_ref().is_some_and(|grants| grants.kernel_allows(KernelKind::Program, None));
            let give_program = give_program || (program_if_declared && declares_program);
            if program_if_declared && declares_program && !opener_held.as_ref().is_some_and(|held| held.kernel_allows(KernelKind::Program, None)) {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    "program/open: the guest declares `kernel: guest [program]`, which needs the opener's grant kernel: { \"guest\": [spawn, program] }",
                ));
            }
            let host = hosting
                .as_ref()
                .map(|hosting| hosting.open(integrations, cwd.as_deref(), &env, give_program));
            let own_stream_only = split && !give_client;
            if let Some(host) = host.as_ref().filter(|_| !own_stream_only) {
                host.report_completions();
            }
            if lolo {
                if let Some(host) = &host {
                    host.drive_by_lolo().map_err(|refused| guest_refusal(orbital_core_base::os::OsErrorKind::Unsupported, format!("program/open: {refused}")))?;
                }
            }
            let prepare = GuestPrepare {
                mock: integrations == GuestIntegrations::Mock,
                apply_grants: granted.is_some() || host.is_some(),
                keep_declared,
                live: integrations == GuestIntegrations::Live,
                opener_held: opener_held.clone(),
                opener_egress: Some(opener_egress.clone()),
                granted: granted.clone(),
                withhold,
            };
            prepare.apply(&mut schema);
            let from = match (carried, lazy_behavior, &hosting) {
            (Some(programs), _, _) => LazyFrom::Carried(programs),
            (None, Some((behavior, split_pages)), Some(hosting)) => LazyFrom::Behavior(Arc::clone(hosting), behavior, split_pages),
            (None, Some((behavior, _)), None) => {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Unsupported,
                    format!("program/open: `lazySource` names `{behavior}`, but this host offers no guest hosting to read its lazy programs"),
                ))
            }
            (None, None, Some(hosting)) if opened_from.is_some() && schema.lazy_pages.as_ref().is_some_and(|pages| !pages.is_empty()) => {
                LazyFrom::Beside(Arc::clone(hosting), opened_from.unwrap_or_default())
            }
            (None, None, _) => LazyFrom::None,
        };
            let has_lazy = !matches!(from, LazyFrom::None);
            let lazy = Arc::new(GuestLazy {
                from,
                prepare,
                read: orbital_core_base::sync::Mutex::new(Default::default()),
            });
            let (guest, source) = match &host {
                Some(host) => (host.kernel(), None),
                None => {
                    let source = Arc::new(InMemoryEntityCache::new());
                    let guest = RuntimeKernel::new(
                        RuntimeEnvironment::Server,
                        source.clone(),
                        KernelConfig {
                            runtime_rows_in_kernel: true,
                            step_budget: guest_step_budget,
                            clock: opener_clock.clone(),
                            ..KernelConfig::default()
                        },
                    );
                    guest.set_cost_meter(cost_meter);
                    guest.io.set_no_port_host();
                    if local && !env.is_empty() {
                        guest.set_direct_os(Some(Arc::new(LocalGuestEnv::of(&env))));
                    }
                    (guest, Some(source))
                }
            };
            guest.settings.ends_with_opener.store(true, std::sync::atomic::Ordering::Relaxed);
            guest.set_runs_client_traits(!split);
            if lolo {
                guest.hold_mail_for_opener();
            }
            guest.set_log_tags(log_tags.clone());
            if let Some(seed) = &draw_seed {
                guest.seed_draws(seed);
            }
            let client = match split && give_client {
                false => None,
                true => {
                    let mut client = client_program_of(&schema)?;
                    if let Some((kernel, program)) = &client_kernel {
                        if let Some(program) = program {
                            with_client_kernel(&mut client, program).map_err(|e| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, format!("program/open: `clientKernel.program`: {e}")))?;
                        }
                        if let Value::Object(fields) = &mut client {
                            let kernel = orbital_core_base::value_serialize::to_canonical_value(kernel)
                                .map_err(|e| failure(format!("program/open: `clientKernel` does not serialize: {e}")))?;
                            fields.insert("dispatchKernel".into(), kernel);
                        }
                    }
                    Some(client)
                }
            };
            let client_islands = client.as_ref().map(|client| client_islands(&schema, client)).transpose()?;
            if has_lazy {
                guest.set_lazy_source(Arc::new(GuestLazySource(Arc::clone(&lazy))));
            }
            match &host {
                Some(host) => host
                    .register(schema)
                    .map_err(|e| failure(format!("program/open: {e}")))?,
                None => guest
                    .register_schema(schema)
                    .map_err(|e| failure(format!("program/open: {e}")))?,
            }
            if let Some(name) = seed_writer {
                if !guest.program().trait_definitions.contains_key(&name) {
                    return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    format!("program/open: `seed` names `{name}`, which is not a trait of the program"),
                ));
                }
                guest.set_seed_writer(Some(name));
            }
            if let Some(rows) = &rows {
                seed_guest_rows(&guest, rows, "program/open")?;
            }
            let mut arenas = Vec::with_capacity(handed.len());
            for (id, shared) in handed {
                let handle = guest
                    .adopt_shared_arena(shared)
                    .map_err(|e| guest_refusal(e.kind, e.message))?;
                arenas.push((id, handle));
            }
            let mut seeds = guest.program_turn().boot_mounts(ProtocolSide::Server);
            let RoutedPage {
                route: resolved,
                mounts: routed,
                embedded,
                access,
            } = routed_mounts(&guest.program_turn(), route.as_deref(), "program/open")?;
            let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
            if !split {
                for seed in routed {
                    if !seeds.iter().any(|held| held.r#trait == seed.r#trait) {
                        seeds.push(seed);
                    }
                }
            }
            let served = if serve { Some(serve_guest(&guest)?) } else { None };
            let (stamp, later, outcomes) = {
                let opening = guest.program_turn();
                let stamp = match (host.is_none(), asker_now) {
                    (true, Some(now)) => Some(opening.hold_stamp(now)),
                    _ => None,
                };
                let mounter = match &host {
                    Some(host) => Mounter::Host(Arc::clone(host)),
                    None => Mounter::Kernel(Arc::clone(&guest)),
                };
                match mount {
                    true => (stamp, Some((mounter, mount_payload(&opening, resolved.as_deref(), &seeds))), Vec::new()),
                    false => (stamp, None, Vec::new()),
                }
            };
            let (later_route, later_seeds) = (resolved.clone(), seeds.clone());
            let answer_mounted = move |outcomes: crate::resumable::DispatchOutcomes| -> Result<Value, AgentPortFailure> {
            let _stamp = stamp;
            if !split {
                view_page(&guest, &page, &embedded);
            }
            let orbitals = painter_orbitals(&guest, &outcomes);
            let handle = format!("guest-{}", guest_seq.fetch_add(1, Ordering::SeqCst) + 1);
            let mounted = seeds.iter().map(|s| s.r#trait.clone()).collect();
            let opened_kernel = guest.clone();
            let session = GuestSession {
                kernel: guest,
                source,
                host,
                grants: granted,
                opener_session,
                owner: owner.clone(),
                split,
                own_stream_only,
                lazy,
                arenas,
                route: Arc::new(RwLock::new(GuestRoute {
                    embedded: embedded.clone(),
                    mounted,
                })),
                viewer_ticked_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            outbox: Arc::default(),
                snapshots: Arc::default(),
                log_tags: log_tags.clone(),
                client: None,
                served,
                host_viewer: None,
            };
            // Every hosted guest's kernel keeps its own clock, split or not: no viewer pass runs its ticks.
            let ticker = match &session.host {
                Some(host) => Some((Arc::clone(host), Arc::clone(&session.viewer_ticked_ms), Arc::clone(&session.outbox))),
                _ => None,
            };
            lives.link_guest(&session.owner, &handle);
            guests.write().insert(handle.clone(), session);
            if let Some((host, viewer_ticked_ms, outbox)) = ticker {
                keep_guest_clock(&opened_kernel, Arc::downgrade(&guests), handle.clone(), &host, viewer_ticked_ms, outbox);
            }
            let seed_trait = seeds.first().map(|s| s.r#trait.clone()).unwrap_or_default();
            let mut answer = guest_answer(
                &opened_kernel,
                &orbitals,
                Some(&handle),
                Some((&page, resolved.as_deref())),
                &embedded,
                &outcomes,
                &seed_trait,
                "INIT",
                Some(&access),
                &[],
            )?;
            if let (Some(client), Value::Object(fields)) = (client, &mut answer) {
                let document = orbital_core_base::intern::scope(|| orbital_core_base::value_deserialize::from_value::<OrbitalSchema>(&client))
                    .map_err(|e| failure(format!("program/open: the client program: {e}")))?;
                let digest = orbital_core_base::program_ref::ProgramDigest::of(&document).map_err(|e| failure(format!("program/open: {e}")))?;
                fields.insert("clientDigest".into(), Value::string(digest.to_hex()));
                if let Some(islands) = client_islands.filter(|islands| !matches!(islands, Value::Null)) {
                    fields.insert("islands".into(), islands);
                }
                fields.insert("client".into(), client);
            }
            if let (true, Value::Object(fields)) = (split, &mut answer) {
                let mut runs: Vec<String> = opened_kernel.browser_run_traits().into_iter().collect();
                runs.sort();
                fields.insert("browserRuns".into(), Value::array(runs.into_iter().map(Value::string).collect::<Vec<_>>()));
            }
            if let (false, Value::Object(fields)) = (mount, &mut answer) {
                let unmounted = seeds
                    .iter()
                    .map(|seed| {
                        Value::object(ValueMap::from_iter([
                            ("trait".to_string().into(), Value::string(seed.r#trait.clone())),
                            ("event".to_string().into(), Value::string(seed.event.as_str())),
                        ]))
                    })
                    .collect::<Vec<_>>();
                fields.insert("seeds".into(), Value::array(unmounted));
                fields.insert("route".into(), resolved.clone().map_or(Value::Null, Value::string));
            }
            if let Some(settle) = settler {
                settle();
            }
            Ok(answer)
            };
            match later {
                Some((mounter, payload)) => Ok(Opened::Mounting {
                    mounter,
                    route: later_route,
                    crumb: None,
                    seeds: later_seeds,
                    payload,
                    op: "program/open",
                    then: Box::new(answer_mounted),
                }),
                None => answer_mounted(outcomes).map(Opened::Answer),
            }
        };
        match path {
            None if self.guest_hosting().is_none() => {
                let (schema, carried, lazy_behavior) = parse_open_program(program)?;
                finish(schema, carried, lazy_behavior, None)?.answer_here()
            }
            None => {
                let (schema, carried, lazy_behavior) = parse_open_program(program)?;
                let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| match finish(schema, carried, lazy_behavior, None) {
                    Ok(opened) => opened.start(done),
                    Err(refused) => done(Err(crate::effects::executor::SubstrateFailure { message: refused.error, errors: refused.errors })),
                }));
                self.step_io()
                    .guest_work("program/open", work, args.to_vec())
                    .map(|answer| answer.unwrap_or(Value::Null))
                    .map_err(|refused| AgentPortFailure {
                        error: refused.message,
                        errors: refused.errors,
                    })
            }
            Some(path) => {
                let hosting = self.guest_hosting().ok_or_else(|| guest_refusal(
                    orbital_core_base::os::OsErrorKind::Unsupported,
                    "program/open: `path` needs a host that offers guest hosting to read the program",
                ))?;
                let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
                    let opened = hosting.read_program(&path).and_then(|(schema, lazy)| {
                        let carried = (!lazy.is_empty()).then_some(lazy);
                        finish(schema, carried, None, Some(path))
                            .map_err(|refused| crate::effects::executor::SubstrateFailure { message: refused.error, errors: refused.errors })
                    });
                    match opened {
                        Ok(opened) => opened.start(done),
                        Err(failed) => done(Err(failed)),
                    }
                }));
                self.step_io()
                    .guest_work("program/open", work, args.to_vec())
                    .map(|answer| answer.unwrap_or(Value::Null))
                    .map_err(|refused| AgentPortFailure {
                        error: refused.message,
                        errors: refused.errors,
                    })
            }
        }
    }

    /// `program/open program { role: "client", topology?, route?, drawSeed?, clientId? }`: the program opened as the kernel
    /// a browser host embeds (`EmbeddedKernel::new`), posting to a host that carries the circuit state (`topology:
    /// "carries"`, the default) or holds it (`"holds"`). Nothing mounts: the answer names the seeds and route a host mounts
    /// with `program/dispatch "" {} { guest, mount, route }`, and `framesProtocol`, the frame protocol its legs declare.
    fn open_client_guest(&self, program: &Value, options: Option<&ValueMap>) -> Result<Value, AgentPortFailure> {
        const TAKEN: [&str; 6] = ["role", "topology", "route", "mount", "drawSeed", "clientId"];
        let invalid = |message: String| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, message);
        if let Some(name) = options.into_iter().flat_map(|o| o.keys()).find(|name| !TAKEN.contains(&name.as_str())) {
            return Err(invalid(format!(
                "program/open: a client-role guest is the kernel a browser host embeds, so it takes no `{}`",
                name.as_str()
            )));
        }
        let option = |name: &str| options.and_then(|o| o.get(name)).filter(|v| !matches!(v, Value::Null));
        let holds = match option("topology") {
            None => false,
            Some(Value::String(topology)) if topology.as_str() == "carries" => false,
            Some(Value::String(topology)) if topology.as_str() == "holds" => true,
            Some(_) => return Err(invalid("program/open: `topology` is \"carries\" or \"holds\"".to_string())),
        };
        if !matches!(option("mount"), None | Some(Value::Bool(false))) {
            return Err(invalid(
                "program/open: a client-role guest mounts with program/dispatch \"\" {} { guest, mount, route }; open it with mount false".to_string(),
            ));
        }
        let route = match option("route") {
            None => None,
            Some(Value::String(route)) => Some(route.to_string()),
            Some(_) => return Err(failure("program/open: `route` is a path string")),
        };
        let client_id = match option("clientId") {
            None => "client".to_string(),
            Some(Value::String(id)) if !id.is_empty() => id.to_string(),
            Some(_) => return Err(invalid("program/open: `clientId` is non-empty text".to_string())),
        };
        let held_form = match program {
            Value::Object(fields) if fields.len() == 1 => fields.get("digest"),
            _ => None,
        };
        let schema = if let Some(digest) = held_form {
            use orbital_core_base::program_ref::{ProgramDigest, ProgramRef};
            let digest = match digest {
                Value::String(text) => ProgramDigest::from_hex(text.as_str()),
                _ => None,
            }
            .ok_or_else(|| invalid("program/open: `digest` is the 64-digit lowercase hex hash of a program".to_string()))?;
            let held = ProgramRef::Held(digest).resolve(held_client_programs()).map_err(|e| invalid(e.to_string()))?;
            (*held).clone()
        } else {
            let (schema, carried, lazy) = parse_open_program(program)?;
            if carried.is_some() || lazy.is_some() {
                return Err(invalid("program/open: a client-role guest opens one resolved program, with no lazy programs".to_string()));
            }
            held_client_programs().hold(Arc::new(schema.clone())).map_err(|e| failure(format!("program/open: {e}")))?;
            schema
        };
        let embedded = Arc::new(crate::embed::EmbeddedKernel::new(schema, client_id).map_err(|e| failure(format!("program/open: {e}")))?);
        let kernel = embedded.kernel_arc();
        match option("drawSeed") {
            None => {}
            Some(Value::String(seed)) if !seed.is_empty() => kernel.seed_draws(seed.as_str()),
            Some(_) => return Err(invalid("program/open: `drawSeed` is non-empty text".to_string())),
        }
        let mut seeds = embedded.boot_mounts(ProtocolSide::Client);
        let RoutedPage { route: resolved, mounts: routed, embedded: embeds, access } = routed_mounts(&kernel.program_turn(), route.as_deref(), "program/open")?;
        let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
        for seed in routed {
            if !seeds.iter().any(|held| held.r#trait == seed.r#trait) {
                seeds.push(seed);
            }
        }
        let handle = format!("guest-{}", self.guest_seq.fetch_add(1, Ordering::SeqCst) + 1);
        let session = GuestSession {
            kernel: Arc::clone(&kernel),
            source: Some(Arc::clone(embedded.entities())),
            host: None,
            grants: None,
            opener_session: self.thread_session().map(|session| session.to_string()),
            owner: self.guest_owner(),
            split: false,
            own_stream_only: false,
            lazy: Arc::new(GuestLazy {
                from: LazyFrom::None,
                prepare: GuestPrepare {
                    mock: false,
                    apply_grants: false,
                    keep_declared: false,
                    live: false,
                    opener_held: None,
                    opener_egress: None,
                    granted: None,
                    withhold: Vec::new(),
                },
                read: orbital_core_base::sync::Mutex::new(Default::default()),
            }),
            arenas: Vec::new(),
            route: Arc::new(RwLock::new(GuestRoute {
                embedded: embeds.clone(),
                mounted: seeds.iter().map(|seed| seed.r#trait.clone()).collect(),
            })),
            viewer_ticked_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            outbox: Arc::default(),
            snapshots: Arc::default(),
            log_tags: None,
            client: Some(ClientGuest { embedded, holds }),
            served: None,
            host_viewer: None,
        };
        self.session_lives.link_guest(&session.owner, &handle);
        self.guests.write().insert(handle.clone(), session);
        let mut answer = guest_answer(
            &kernel,
            &std::collections::HashMap::new(),
            Some(&handle),
            Some((&page, resolved.as_deref())),
            &embeds,
            &[],
            "",
            "INIT",
            Some(&access),
            &[],
        )?;
        if let Value::Object(fields) = &mut answer {
            let seeds = seeds
                .iter()
                .map(|seed| {
                    Value::object(ValueMap::from_iter([
                        ("trait".to_string().into(), Value::string(seed.r#trait.clone())),
                        ("event".to_string().into(), Value::string(seed.event.as_str())),
                    ]))
                })
                .collect::<Vec<_>>();
            fields.insert("role".into(), Value::string("client"));
            fields.insert("states".into(), client_states(&kernel.program_turn()));
            fields.insert("seeds".into(), Value::array(seeds));
            fields.insert("route".into(), resolved.map_or(Value::Null, Value::string));
            fields.insert("framesProtocol".into(), Value::Int(i64::from(crate::kernel::FRAMES_PROTOCOL_LOG)));
        }
        Ok(answer)
    }

    /// `program/lazy { guest, file }`: the client program of the lazy program the split guest carries under `file`, for
    /// its viewer's kernel to load when a route first needs it (EXEC-CONC-7, EXEC-LOAD-2).
    pub(super) fn lazy_guest_page(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let Some(Value::Object(options)) = args.first() else {
            return Err(failure("program/lazy: name `{ guest, file }`"));
        };
        let handle = options
            .get("guest")
            .ok_or_else(|| failure("program/lazy: name the `guest` program/open answered"))?;
        let Some(Value::String(file)) = options.get("file") else {
            return Err(failure("program/lazy: `file` is the lazy page's file"));
        };
        let session = self.guest(handle, "program/lazy")?;
        if !session.split {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Invalid,
                "program/lazy: the guest is not split, so its viewer loads no page",
            ));
        }
        let child = session
            .lazy
            .program(file.as_str())
            .map_err(|refused| AgentPortFailure {
                error: format!("program/lazy: {}", refused.message),
                errors: refused.errors,
            })?;
        let program = client_program_of(&child)?;
        let islands = client_islands(&child, &program)?;
        let mut answer = orbital_core_base::value::ValueMap::from_iter([
            ("file".into(), Value::String(file.as_str().into())),
            ("program".into(), program),
        ]);
        if !matches!(islands, Value::Null) {
            answer.insert("islands".into(), islands);
        }
        Ok(Value::object(answer))
    }

    /// `program/navigate { guest, route, rows?, remount?, crumb? }` (`crumb`: the navigate's crumb, delivered in `$MOUNT`): load the lazy page `route` names, seed its `rows`, mount the
    /// traits of the route the guest has not mounted yet (every trait of it with `remount: true`) and answer as
    /// `program/open` does.
    pub(super) fn navigate_guest(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let Some(Value::Object(options)) = args.first() else {
            return Err(failure("program/navigate: name `{ guest, route }`"));
        };
        let handle = options
            .get("guest")
            .ok_or_else(|| failure("program/navigate: name the `guest` program/open answered"))?;
        let Some(Value::String(route)) = options.get("route") else {
            return Err(failure("program/navigate: `route` is a path string"));
        };
        let session = self.guest(handle, "program/navigate")?;
        let guest = &session.kernel;
        guest
            .ensure_route_loaded(route.as_str())
            .map_err(|e| failure(format!("program/navigate: {e}")))?;
        if let Some(rows) = options
            .get("rows")
            .filter(|rows| !matches!(rows, Value::Null))
        {
            seed_guest_rows(guest, rows, "program/navigate")?;
        }
        let remount = matches!(options.get("remount"), Some(Value::Bool(true)));
        let mount = match options.get("mount") {
            None | Some(Value::Null) => true,
            Some(Value::Bool(mount)) => *mount,
            Some(_) => return Err(failure("program/navigate: `mount` is true or false")),
        };
        let crumb = crumb_option(options.get("crumb"), "program/navigate")?;
        if remount {
            // A remount enters the page afresh: each of its mounted traits starts again from its initial state with no
            // frame, so its lifecycle event is the one it handles there.
            let traits = guest.program_turn()
                .page_circuit(None, Some(route.as_str()))
                .map_err(|e| failure(format!("program/navigate: {e}")))?
                .traits;
            let held = session.route.read();
            for name in traits.iter().filter(|name| held.mounted.contains(*name)) {
                let initial = guest
                    .program()
                    .trait_definitions
                    .get(name)
                    .and_then(|def| {
                        let states = &def.state_machine.states;
                        states
                            .iter()
                            .find(|s| s.is_initial == Some(true))
                            .or_else(|| states.first())
                            .map(|s| s.name.to_string())
                    });
                if let Some(state) = initial {
                    guest.program_turn().restore_trait(
                        name,
                        None,
                        super::TraitSnapshot {
                            state,
                            entity: Value::Null,
                        },
                    );
                }
            }
        }
        let RoutedPage {
            route: resolved,
            mounts: routed,
            embedded,
            access,
        } = routed_mounts(&guest.program_turn(), Some(route.as_str()), "program/navigate")?;
        if matches!(
            access,
            super::page_circuit::PageAccessVerdict::Denied { .. }
        ) {
            let name = match handle {
                Value::String(name) => Some(name.as_str()),
                _ => None,
            };
            return guest_answer(
                guest,
                &std::collections::HashMap::new(),
                name,
                Some((&[], None)),
                &embedded,
                &[],
                "",
                "INIT",
                Some(&access),
                &[],
            );
        }
        let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
        let fresh: Vec<MountSeed> = {
            let held = session.route.read();
            routed
                .into_iter()
                .filter(|seed| remount || !held.mounted.contains(&seed.r#trait))
                .collect()
        };
        let now = self.guest_now(session.host.is_some());
        let hosted = session.host.clone();
        let (session, handle, crumb) = (session.clone(), handle.clone(), crumb);
        let (mounting, mount_route, mount_crumb, mount_seeds_of) = (Arc::clone(&session.kernel), resolved.clone(), crumb.clone(), fresh.clone());
        let session_kernel = Arc::clone(&mounting);
        let stamp = mount.then(|| now.map(|now| mounting.program_turn().hold_stamp(now))).flatten();
        let answer_mounted = move |outcomes: crate::resumable::DispatchOutcomes| -> Result<Value, AgentPortFailure> {
            let _stamp = stamp;
            let guest = &session.kernel;
            view_page(guest, &page, &embedded);
            let orbitals = painter_orbitals(guest, &outcomes);
            {
                let mut held = session.route.write();
                held.mounted.extend(fresh.iter().map(|s| s.r#trait.clone()));
                held.embedded = embedded.clone();
            }
            let seed_trait = fresh.first().map(|s| s.r#trait.clone()).unwrap_or_default();
            let name = match &handle {
                Value::String(name) => Some(name.as_str()),
                _ => None,
            };
            let mut answer = guest_answer(
                guest,
                &orbitals,
                name,
                Some((&page, resolved.as_deref())),
                &embedded,
                &outcomes,
                &seed_trait,
                "INIT",
                Some(&access),
                &[],
            )?;
            if let (false, Value::Object(fields)) = (mount, &mut answer) {
                let unmounted = fresh
                    .iter()
                    .map(|seed| {
                        Value::object(ValueMap::from_iter([
                            ("trait".to_string().into(), Value::string(seed.r#trait.clone())),
                            ("event".to_string().into(), Value::string(seed.event.as_str())),
                        ]))
                    })
                    .collect::<Vec<_>>();
                fields.insert("seeds".into(), Value::array(unmounted));
            }
            Ok(answer)
        };
        if !mount {
            return answer_mounted(Vec::new());
        }
        let navigation = move |mounter: Mounter| {
            let payload = mount_payload(&mounting.program_turn(), mount_route.as_deref(), &mount_seeds_of);
            Opened::Mounting { mounter, route: mount_route, crumb: mount_crumb, seeds: mount_seeds_of, payload, op: "program/navigate", then: Box::new(answer_mounted) }
        };
        let Some(host) = hosted else {
            return navigation(Mounter::Kernel(Arc::clone(&session_kernel))).answer_here();
        };
        // A guest's mount is guest work the opener's turn parks on (EXEC-CONC-2, EXEC-CONC-14), as program/open's
        // is: the whole answer is the work's, so a resumed step reads it from the journal. It answers when the mount lands,
        // and no thread waits on it (G-ORBITAL-CORE-366).
        let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| navigation(Mounter::Host(host)).start(done)));
        self.step_io()
            .guest_work_at("program/navigate", work, args.to_vec(), None, None)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors })
    }

    /// The kernel the guest `handle` runs on; `None` once it has ended.
    pub fn guest_kernel(&self, handle: &str) -> Option<Arc<RuntimeKernel>> {
        self.guests.read().get(handle).map(|guest| Arc::clone(&guest.kernel))
    }

    /// `program/live { kind: "guest", guest }`, polled by the host's stream: one tick pass of the hosted guest `handle`,
    /// with what its deferred completions moved, painted and emitted since the last pass (EXEC-DIST-14, EXEC-CONC-7). A guest without a host of its own has no clock to tick on and is refused.
    pub(crate) fn guest_tick_pass(&self, handle: &str) -> Result<GuestTicks, String> {
        let Some(session) = self.guests.read().get(handle).cloned() else {
            return Ok(GuestTicks::Closed);
        };
        if session.own_stream_only {
            return Err(format!(
                "program/live: guest {handle} was opened with `client: false`, so its viewers follow its own stream (`clientId`) and it keeps nothing for `kind: \"guest\"`"
            ));
        }
        let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
        session.viewer_ticked_ms.store(guest_ticks_now_ms(), std::sync::atomic::Ordering::Relaxed);
        // A stream keeps its session alive, so the guest's own must end for a closed tab's session to be freed.
        if session
            .opener_session
            .as_deref()
            .is_some_and(|opener| self.session_lives.streams_dropped(opener))
        {
            return Ok(GuestTicks::Closed);
        }
        let Some(host) = &session.host else {
            return Err(format!(
                "program/live: guest {handle} runs in this kernel with no host of its own, so nothing ticks it"
            ));
        };
        let moved = host.tick_pass()?;
        let mut outcomes = std::mem::take(&mut *session.outbox.lock());
        outcomes.extend(moved);
        let dispatches = host.take_host_dispatches();
        let runs = host.take_parked_runs();
        if outcomes.is_empty() && dispatches.is_empty() && runs.is_empty() {
            return Ok(GuestTicks::Idle);
        }
        let embedded = session.route.read().embedded.clone();
        let orbitals = painter_orbitals(&session.kernel, &outcomes);
        let seed_trait = outcomes.first().map(|(t, _)| t.clone()).unwrap_or_default();
        // A tick that changed a field an earlier paint reads repaints it: the guest stands in for the browser
        // (EXEC-ENDPOINT-3a), so its kernel resolves those paints (owner 2026-11-12, G-ORBITAL-CORE-148).
        let rerenders = session.kernel.host_turn(session.opener_session.as_deref()).rerender_stale();
        let mut answer = guest_answer(
            &session.kernel,
            &orbitals,
            Some(handle),
            None,
            &embedded,
            &outcomes,
            &seed_trait,
            "",
            None,
            &rerenders,
        )
        .map_err(|refused| refused.error)?;
        if let Value::Object(fields) = &mut answer {
            fields.insert("dispatches".into(), Value::Array(dispatches.into()));
            if !runs.is_empty() {
                fields.insert("runs".into(), Value::Array(runs.into()));
            }
        }
        // The opener reacts to an item; a pass that painted and emitted nothing (a paused clock accumulating) is no item.
        let empty = |field: &str| {
            answer
                .get(field)
                .and_then(Value::as_list)
                .is_none_or(|items| items.is_empty())
        };
        if empty("rendered") && empty("emitted") && empty("hostAsks") && empty("dispatches") && empty("runs") {
            return Ok(GuestTicks::Idle);
        }
        Ok(GuestTicks::Painted(answer))
    }

    /// The process a guest opened by the running step belongs to: the viewer session's, else the keyed row's, else the program.
    fn guest_owner(&self) -> super::dispatch_scope::ProcessKey {
        use super::dispatch_scope::{table_key, ProcessKey};
        let session = self.thread_session();
        if session.is_some() {
            return table_key(session.as_deref()).map_or(ProcessKey::Program, |key| ProcessKey::from(&key));
        }
        let site = self.scratch().step_site.read().clone();
        let frame = self.scratch().step_frame.read().clone();
        match (site, frame) {
            (Some((trait_name, _)), Some(row)) => match self.row_process(&trait_name, &row) {
                Some(row_key @ ProcessKey::Row(..)) => row_key,
                _ => ProcessKey::Program,
            },
            _ => ProcessKey::Program,
        }
    }

    /// `program/close guest`: end the guest; `{ closed: true }`.
    pub(super) fn close_guest(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let handle = args
            .first()
            .ok_or_else(|| failure("program/close: name the guest to close"))?;
        let opened = self.guest(handle, "program/close")?;
        if let Value::String(name) = handle {
            self.session_lives.unlink_guest(&opened.owner, name.as_str());
            let closed = self.guests.write().remove(name.as_str());
            if let Some(closed) = &closed {
                #[cfg(feature = "wire-drivers")]
                let host = self.tls.host_handle();
                #[cfg(not(feature = "wire-drivers"))]
                let host = None;
                end_guest_process(name.as_str(), closed, host);
            }
            drop(closed);
        }
        self.settle_memory();
        let mut answer = ValueMap::default();
        answer.insert("closed".into(), Value::Bool(true));
        Ok(Value::object(answer))
    }

    /// `program/dispatch address payload { guest }`: dispatch the addressed event into the guest as its client would. The
    /// key decides the lane (EXEC-CONC-0a): unkeyed, it runs in the asking dispatch and answers what it moved, painted and
    /// emitted (in this kernel for a guest without grants, through the host for one with them; a hosted
    /// guest's is a host ask a scheduler turn parks on, answered the same); keyed, the host runs it
    /// on the guest's own lane and the answer arrives as the call site's completion event.
    pub(super) fn dispatch_guest(
        &self,
        args: &[Value],
        handle: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let session = self.guest(handle, "program/dispatch")?;
        if let Some(client) = &session.client {
            return self.dispatch_client_guest(&session, client, args);
        }
        if let Some(Value::Object(options)) = args.get(2) {
            if options.contains_key("grants") {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    "program/dispatch: a guest's grants are given once, at program/open",
                ));
            }
        }
        let guest = &session.kernel;
        if let Some(Value::Object(form)) = args.first() {
            if form.contains_key("ask") {
                return self.answer_guest_ask(&session, handle, form, args);
            }
            if form.contains_key("inbound") {
                let ask = orbital_core_base::agent_ports::inbound_ask(form).map_err(failure)?;
                if ask.contains_key("clientId") && self.thread_session().is_some() {
                    return Err(failure(
                        "program/dispatch: only a program-session step names the session an inbound delivery runs as (not-program-session)",
                    ));
                }
                return self.run_in_guest(
                    &session,
                    handle,
                    Vec::new(),
                    "",
                    Value::Null,
                    None,
                    Some(Value::object(ask)),
                    args,
                );
            }
        }
        // A `.lolo` leg's begin and finish name the leg or held completion they open or answer, not an address.
        // An option given as null is not given: a native leg says `lolo: null`.
        let lolo_leg = match args.get(2) {
            Some(Value::Object(options)) if options.get("lolo").is_some_and(|lolo| !matches!(lolo, Value::Null)) => Some(options),
            _ => None,
        };
        if let Some(options) = lolo_leg {
            if options.contains_key("session") {
                return Err(failure("program/dispatch: a leg names its client (clientId), not a session"));
            }
            if options.get("plain").and_then(Value::as_bool) == Some(true) {
                return self.plain_leg(&session, args, options);
            }
            let mut leg = options.clone();
            leg.shift_remove("guest");
            let given = orbital_core_base::agent_ports::dispatch_arguments(args.get(1)).map_err(failure)?;
            let payload = self.copy_into(&session, &given)?;
            return self.serve_leg_parked(&session, payload, Value::object(leg), args);
        }
        let Some(Value::String(address)) = args.first() else {
            return Err(failure(
                "program/dispatch: a guest address is `Orbital.Trait.EVENT` or `Trait.EVENT`",
            ));
        };
        let parts: Vec<&str> = address.as_str().split('.').collect();
        let (targets, event): (Vec<String>, &str) = match parts.as_slice() {
            [_, trait_name, event] | [trait_name, event] => (vec![trait_name.to_string()], *event),
            // A bare event goes to every guest trait whose current state handles it, as a bridged event did.
            [event] => (guest.program_turn().traits_handling(event), *event),
            _ => {
                return Err(failure(format!(
                    "program/dispatch: '{}' is not `Orbital.Trait.EVENT`, `Trait.EVENT` or `EVENT`",
                    address.as_str()
                )))
            }
        };
        let given =
            orbital_core_base::agent_ports::dispatch_arguments(args.get(1)).map_err(failure)?;
        let payload = self.copy_into(&session, &given)?;
        let leg = match args.get(2) {
            // An events request names its orbital, as a served program/dispatch request does; `wire` picks its shape.
            Some(Value::Object(options)) if options.contains_key("orbital") => {
                let mut leg = options.clone();
                leg.shift_remove("guest");
                Some(Value::object(leg))
            }
            _ => None,
        };
        let row = guest_row(args)?;
        self.run_in_guest(&session, handle, targets, event, payload, row, leg, args)
    }

    /// A plain guest dispatch run by a `.lolo` kernel: `lolo: "begin"` opens it as a leg on the guest's host for the
    /// address's targets, `lolo: "finish", leg` answers what its steps did as the plain dispatch answers.
    fn plain_leg(&self, session: &GuestSession, args: &[Value], options: &ValueMap) -> Result<Value, AgentPortFailure> {
        let Some(host) = &session.host else {
            return Err(failure("program/dispatch: a plain .lolo leg runs on a guest with a host of its own"));
        };
        match options.get("lolo").and_then(Value::as_str) {
            Some("begin") => {
                let Some(Value::String(address)) = args.first() else {
                    return Err(failure("program/dispatch: a guest address is `Orbital.Trait.EVENT` or `Trait.EVENT`"));
                };
                let parts: Vec<&str> = address.as_str().split('.').collect();
                let (targets, event): (Vec<String>, &str) = match parts.as_slice() {
                    [_, trait_name, event] | [trait_name, event] => (vec![trait_name.to_string()], *event),
                    [event] => (session.kernel.program_turn().traits_handling(event), *event),
                    _ => return Err(failure(format!("program/dispatch: '{}' is not `Orbital.Trait.EVENT`, `Trait.EVENT` or `EVENT`", address.as_str()))),
                };
                let given = orbital_core_base::agent_ports::dispatch_arguments(args.get(1)).map_err(failure)?;
                let payload = self.copy_into(session, &given)?;
                host.begin_plain(&targets, event, payload, guest_row(args)?.as_deref()).map_err(failure)
            }
            Some("finish") => {
                let leg = options.get("leg").and_then(Value::as_str).ok_or_else(|| failure("program/dispatch: { lolo: \"finish\" } names the leg begin opened"))?;
                let (outcomes, seed_trait, event) = host.finish_plain(leg).map_err(failure)?;
                let embedded = session.route.read().embedded.clone();
                let orbitals = painter_orbitals(&session.kernel, &outcomes);
                guest_answer(&session.kernel, &orbitals, None, None, &embedded, &outcomes, &seed_trait, &event, None, &[])
            }
            Some("abandon") => abandon_leg(host.as_ref(), options),
            other => Err(failure(format!("program/dispatch: a plain leg's lolo is \"begin\", \"finish\" or \"abandon\", not {other:?}"))),
        }
    }

    /// `program/dispatch { ask, answer | refuse } { guest }`: return a host's answer to a client ask the guest made, as a
    /// browser host returns it (EXEC-DIST-13): the ask's success or failure route fires on the trait that asked.
    /// `refuse` is an opener with no viewer to ask: the failure route fires with kind `unavailable`.
    fn answer_guest_ask(
        &self,
        session: &GuestSession,
        handle: &Value,
        form: &ValueMap,
        args: &[Value],
    ) -> Result<Value, AgentPortFailure> {
        use orbital_core_base::host_ask::{answer, route, RelayedAnswer, RelayedAsk};
        let text = |name: &str| form.get(name).and_then(Value::as_str);
        let ask: RelayedAsk = text("ask")
            .ok_or_else(|| failure("program/dispatch: ask is the text a guest answer carried"))
            .and_then(|t| {
                from_json_str(t).map_err(|e| {
                    failure(format!(
                        "program/dispatch: the ask is not one a guest wrote: {e}"
                    ))
                })
            })?;
        let outcome = match (text("answer"), text("refuse")) {
            (Some(given), None) => answer(given)
                .map_err(failure)?
                .refuse_unprovided(|op| crate::resumable::unprovided_message(op)),
            (None, Some(reason)) => RelayedAnswer::Refused {
                error: reason.to_string(),
                kind: "unavailable".to_string(),
            },
            _ => {
                return Err(failure(
                    "program/dispatch: an ask is returned with exactly one of answer or refuse",
                ))
            }
        };
        let row = ask
            .completion
            .as_ref()
            .and_then(|c| c.entity_id.clone())
            .filter(|row| !row.is_empty());
        let Some((event, payload)) = route(&ask, &outcome) else {
            return guest_answer(
                &session.kernel,
                &std::collections::HashMap::new(),
                None,
                None,
                &session.route.read().embedded.clone(),
                &[],
                "",
                "",
                None,
                &[],
            );
        };
        let target = ask.completion.map(|c| c.trait_name).unwrap_or_default();
        let payload = self.copy_into(session, &payload)?;
        self.run_in_guest(session, handle, vec![target], &event, payload, row, None, args)
    }

    /// A leg answered in the asking dispatch is guest work the opener's turn parks on (EXEC-CONC-2), answered once the guest's
    /// dispatch lands with no thread waiting on it (G-ORBITAL-CORE-366): the guest's own waits
    /// (a mount lineage, a child's reply) run where the host answers the ask, never on the opener's scheduler thread.
    fn serve_leg_parked(&self, session: &GuestSession, payload: Value, leg: Value, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let session = session.clone();
        let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| serve_leg_later(&session, &payload, &leg, done)));
        self.step_io()
            .guest_work_at("program/dispatch", work, args.to_vec(), None, None)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure {
                error: refused.message,
                errors: refused.errors,
            })
    }

    /// Dispatch `event` to `targets` in the guest as its client would, on the lane the call's key decides.
    fn run_in_guest(
        &self,
        session: &GuestSession,
        handle: &Value,
        targets: Vec<String>,
        event: &str,
        payload: Value,
        row: Option<String>,
        leg: Option<Value>,
        args: &[Value],
    ) -> Result<Value, AgentPortFailure> {
        let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
        let carried;
        let session = if session.host.is_some() {
            carried = GuestSession { host_viewer: self.host_viewer(), ..session.clone() };
            &carried
        } else {
            session
        };
        let guest = &session.kernel;
        let keyed = self.step_io().keyed_call();
        let reply = guest_reply(args, &payload, keyed)?;
        let viewer = session_option(args.get(2), "program/dispatch")?;
        if viewer.is_some() && (keyed || session.grants.is_some() || session.host.is_some() || leg.is_some()) {
            return Err(failure(
                "program/dispatch: session names the client session an unkeyed dispatch into a guest with no host runs in",
            ));
        }
        let parks = !keyed && session.host.is_some() && viewer.is_none() && leg.is_none();
        if keyed || parks || session.grants.is_some() {
            if keyed {
                self.may_spawn_guest("program/dispatch")?;
            }
            let Value::String(name) = handle else {
                return Err(failure(
                    "program/dispatch: guest must be the handle program/open answered",
                ));
            };
            let grants = session.grants.clone().unwrap_or_default();
            return self
                .step_io()
                .guest(
                    name.to_string(),
                    crate::resumable::GuestKernel(Some(session.clone())),
                    targets,
                    event.to_string(),
                    payload,
                    row,
                    grants,
                    leg,
                    reply,
                    args.to_vec(),
                )
                .map(|answer| answer.unwrap_or(Value::Null))
                .map_err(|refused| AgentPortFailure {
                    error: refused.message,
                    errors: refused.errors,
                });
        }
        if let Some(leg) = leg {
            return self.serve_leg_parked(session, payload, leg, args);
        }
        let cost = match args.get(2) {
            Some(Value::Object(options)) => match options.get("cost") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(cost)) => *cost,
                Some(_) => return Err(failure("program/dispatch: options.cost must be a boolean")),
            },
            _ => false,
        };
        let asked = guest_ask(args.get(2), viewer.as_deref())?;
        // EXEC-SEED-1: a step the viewer's session asks of a guest reads the locale the viewer's run carries, when the guest declares it.
        let viewer_locale = self.stamp_locale().filter(|locale| viewer.is_some() && guest.locale_refusal(Some(locale)).is_none());
        let request = match (&asked, viewer.as_deref()) {
            (GuestAsk::Request { route, crumb, mount }, Some(client)) => {
                let mut request = guest_event_request(client, &targets, event, &payload, row.as_deref(), route.clone(), crumb.clone(), mount.clone())?;
                request.locale = viewer_locale.clone();
                Some(request)
            }
            _ => None,
        };
        let admitting = match viewer.as_deref() {
            Some(client) => guest.host_turn(Some(client)),
            None => guest.program_turn(),
        };
        let _admitted = match &request {
            Some(request) => Some(admit_guest_request(&admitting, request)?),
            None => None,
        };
        if let (GuestAsk::End, Some(client)) = (&asked, viewer.as_deref()) {
            if !targets.is_empty() {
                return Err(failure("program/dispatch: a session's end names no event: address it \"\""));
            }
            guest.free_session(client);
        }
        let turn = self.carrying(guest.host_turn(viewer.as_deref()));
        let turn = if cost { turn.measured() } else { turn };
        let _stamp = self.guest_now(session.host.is_some()).map(|now| turn.hold_stamp(now));
        let mut outcomes: Vec<(String, ProcessEventResult)> = Vec::new();
        if let Some(request) = &request {
            outcomes.extend(run_guest_request(guest, &turn, request, payload.clone())?);
        }
        for trait_name in targets.iter().filter(|_| matches!(asked, GuestAsk::Dispatch)) {
            let ran = match &session.host {
                Some(host) => host
                    .dispatch(trait_name, row.as_deref(), event, payload.clone(), session.host_viewer.as_ref(), cost)
                    .map_err(|e| failure(format!("program/dispatch: {e}")))?,
                None if session.served.is_some() => dispatch_served(guest, viewer.as_deref(), trait_name, row.as_deref(), event, payload.clone(), viewer_locale.as_deref(), cost)?,
                // A refused keyed delivery also answers its reason as data (`errors`), apart from the envelope id its text names.
                None => {
                    turn.take_key_refusal();
                    post_guest_dispatch(guest, &turn, viewer.as_deref(), trait_name, row.as_deref(), event, payload.clone(), viewer_locale.as_deref()).map_err(|e| AgentPortFailure {
                        error: format!("program/dispatch: {e}"),
                        errors: turn.take_key_refusal().into_iter().collect(),
                    })?
                }
            };
            outcomes.extend(ran);
        }
        let seed_trait = targets.first().cloned().unwrap_or_default();
        let embedded = session.route.read().embedded.clone();
        let orbitals = painter_orbitals(guest, &outcomes);
        let mut answer = guest_answer(
            &session.kernel,
            &orbitals,
            None,
            None,
            &embedded,
            &outcomes,
            &seed_trait,
            event,
            None,
            &[],
        )?;
        if let Some(name) = viewer.as_deref() {
            let stepped_in: Arc<str> = Arc::from(name);
            let sessions = vec![Some(stepped_in); outcomes.len()];
            stamp_owners(&mut answer, &session.kernel.outcome_owners_in(&outcomes, Some(&sessions), &[0]), &sessions, true);
        }
        Ok(answer)
    }

    /// `program/tick { guest }`: one tick pass of a guest with no host of its own, on the asking step's clock: each tick
    /// its clock finds due and its kernel runs ([`RuntimeKernel::tick_runs`]) runs over its rows as a host's tick does,
    /// its asks failing in place. The first pass only starts the clock, as a host's does. A hosted guest's ticks are
    /// its host's (`program/live { kind: "guest" }`), so it is refused. With `session` the pass runs in that client
    /// session (an interval tick of a session trait steps that session's instance); a deadline tick's due rows fire each
    /// in the session that armed it (EXEC-TICK-9), and each `ran` row names the session it ran in when it has one.
    pub(super) fn tick_guest(&self, args: &[Value], handle: &Value) -> Result<Value, AgentPortFailure> {
        let session = self.guest(handle, "program/tick")?;
        if session.host.is_some() {
            return Err(failure(
                "program/tick: a hosted guest is ticked by its host (program/live { kind: \"guest\" }); { guest } ticks a guest with no host of its own",
            ));
        }
        let viewer: Option<Arc<str>> = session_option(args.first(), "program/tick")?.map(Arc::from);
        let now_ms = (*self.scratch().dispatch_now.read()).unwrap_or_else(|| self.clock_now()).max(0.0) as u64;
        let guest = &session.kernel;
        let deadline_now = self.stamp_now();
        let held = guest.host_turn(viewer.as_deref());
        let _stamp = self.guest_now(false).map(|now| held.hold_stamp(now));
        let names: Vec<_> = guest.due_tick_names(now_ms, deadline_now, || crate::tick_clock::Calendar::at(deadline_now as i64), viewer.as_deref()).collect();
        let mut ran = Vec::new();
        let mut outcomes: Vec<(String, ProcessEventResult)> = Vec::new();
        let mut stepped_in: Vec<Option<Arc<str>>> = Vec::new();
        let mut starts: Vec<usize> = Vec::new();
        // Each due tick is taken as it runs, so an earlier tick's step can still change what a later one finds.
        for name in names {
            for tick_due in guest.take_due_tick(&name, deadline_now) {
            match tick_due {
                super::deadlines::DueTick::Interval { trait_name, tick, rows } => {
                    let (start_trait, start_tick) = (trait_name.clone(), tick.clone());
                    let start: super::viewer_dispatch::DispatchStart = Box::new(move |turn| turn.start_dispatch_tick(&start_trait, None, &start_tick));
                    let event = orbital_core_base::bus_event::tick_event_key(&tick);
                    let done = ticked(post_guest_start(guest, &self.carrying(guest.host_turn(viewer.as_deref())), viewer.as_deref(), Some((trait_name.as_str(), event.as_str())), None, start, &no_host(guest), None), &trait_name, &tick)?;
                    starts.push(outcomes.len());
                    stepped_in.extend(std::iter::repeat_n(viewer.clone(), done.len()));
                    outcomes.extend(done);
                    ran.push(ran_row(trait_name, tick, rows.into_iter().map(Value::string).collect(), viewer.as_deref()));
                }
                super::deadlines::DueTick::Armed { trait_name, tick, events } => {
                    let start_trait = trait_name.clone();
                    let start: super::viewer_dispatch::DispatchStart = Box::new(move |turn| turn.start_taken_events(&start_trait, events));
                    let event = orbital_core_base::bus_event::tick_event_key(&tick);
                    let done = ticked(post_guest_start(guest, &self.carrying(guest.host_turn(None)), None, Some((trait_name.as_str(), event.as_str())), None, start, &no_host(guest), None), &trait_name, &tick)?;
                    starts.push(outcomes.len());
                    stepped_in.extend(std::iter::repeat_n(None, done.len()));
                    outcomes.extend(done);
                    ran.push(ran_row(trait_name, tick, Vec::new(), None));
                }
                super::deadlines::DueTick::Rows { trait_name, tick, session: armed, rows } => {
                    let done = {
                        let (start_trait, start_tick, start_rows) = (trait_name.clone(), tick.clone(), rows.clone());
                        let start: super::viewer_dispatch::DispatchStart = Box::new(move |turn| turn.start_tick_rows(&start_trait, &start_tick, &start_rows));
                        let event = orbital_core_base::bus_event::tick_event_key(&tick);
                        ticked(post_guest_start(guest, &self.carrying(guest.host_turn(armed.as_deref())), armed.as_deref(), Some((trait_name.as_str(), event.as_str())), None, start, &no_host(guest), None), &trait_name, &tick)?
                    };
                    starts.push(outcomes.len());
                    stepped_in.extend(std::iter::repeat_n(armed.clone(), done.len()));
                    outcomes.extend(done);
                    let rows = rows
                        .into_iter()
                        .map(|(_, row)| Value::string(if row == super::RUNTIME_SINGLETON { String::new() } else { row }))
                        .collect::<Vec<_>>();
                    ran.push(ran_row(trait_name, tick, rows, armed.as_deref()));
                }
                super::deadlines::DueTick::Failed { trait_name, tick, message } => guest.note_take_failed(&trait_name, &tick, &message),
            }
            }
        }
        let embedded = session.route.read().embedded.clone();
        let orbitals = painter_orbitals(guest, &outcomes);
        let seed_trait = outcomes.first().map(|(t, _)| t.clone()).unwrap_or_default();
        let mut answer = guest_answer(guest, &orbitals, None, None, &embedded, &outcomes, &seed_trait, "", None, &[])?;
        stamp_owners(&mut answer, &guest.outcome_owners_in(&outcomes, Some(&stepped_in), &starts), &stepped_in, viewer.is_some());
        if let Value::Object(fields) = &mut answer {
            fields.insert("ran".into(), Value::array(ran));
        }
        Ok(answer)
    }

    /// The registered traits whose current state handles `event`, in name order.
    fn traits_handling(&self, event: &str) -> Vec<String> {
        let definitions: Vec<(
            String,
            Arc<orbital_core_base::schema::types::TraitDefinition>,
        )> = self
            .program()
            .trait_definitions
            .iter()
            .map(|(name, def)| (name.clone(), Arc::clone(def)))
            .collect();
        let mut out: Vec<String> = definitions
            .into_iter()
            .filter(|(name, def)| {
                let state = self.current_state_name(name, Some(super::RUNTIME_SINGLETON));
                def.state_machine
                    .transitions
                    .iter()
                    .any(|t| t.event == event && t.from.matches(&state))
            })
            .map(|(name, _)| name)
            .collect();
        out.sort();
        out
    }

    /// `program/self { mounted: true, guest }`: the guest's mounted orbital, answered by the guest's own kernel from the
    /// page its route mount opened (EXEC-DIST-15).
    pub(super) fn mounted_of_guest(&self, handle: &Value) -> Result<Value, AgentPortFailure> {
        let guest = self.guest(handle, "program/self")?.kernel;
        guest.program_turn().mounted_tree().map_err(AgentPortFailure::plain)
    }

    /// `program/self { guest }`: the program the guest was opened from, as its kernel registered it, so an opener reads
    /// it by handle instead of holding a copy.
    pub(super) fn program_of_guest(&self, handle: &Value) -> Result<Value, AgentPortFailure> {
        let programs = self.guest(handle, "program/self")?.kernel.registered_programs();
        match programs.as_slice() {
            [program] => orbital_core_base::value_serialize::to_value(program.as_ref())
                .map_err(|e| e.to_string())
                .map_err(|e| AgentPortFailure::plain(format!("program/self: the guest's program does not serialize: {e}"))),
            other => Err(AgentPortFailure::plain(format!("program/self: the guest holds {} programs, not one", other.len()))),
        }
    }

    /// `program/inputs { guest, … }`: the guest's own inputs and runtime reads.
    pub(super) fn inputs_of_guest(
        &self,
        args: &[Value],
        handle: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let session = self.guest(handle, "program/inputs")?;
        let guest = session.kernel.clone();
        let asked = |key: &str| match args.first() {
            Some(Value::Object(map)) => map
                .get(key)
                .filter(|value| !matches!(value, Value::Null))
                .cloned(),
            _ => None,
        };
        let (environment, credentials, denials) =
            (asked("environment"), asked("credentials"), asked("denials"));
        let schedule = asked("schedule");
        let own: Vec<Value> = args
            .iter()
            .enumerate()
            .map(|(at, arg)| match arg {
                Value::Object(map) if at == 0 => {
                    let mut rest = map.clone();
                    rest.shift_remove("guest");
                    rest.shift_remove("environment");
                    rest.shift_remove("credentials");
                    rest.shift_remove("denials");
                    rest.shift_remove("schedule");
                    Value::Object(rest)
                }
                other => other.clone(),
            })
            .collect();
        let (own, viewer) = super::agent_ports::inputs_session(&own)?;
        let reflection = orbital_core_base::agent_ports::plan_inputs(
            &own,
            &guest.external_inputs(),
            &guest.readable_entities(),
            None,
            "",
        )?;
        let mut answer = {
            match viewer.as_deref() {
                Some(name) => guest.host_turn(Some(name)),
                None => guest.program_turn(),
            }
            .with_runtime_reads(reflection, &own)?
        };
        if let Some(asked) = environment {
            answer = self.with_guest_environment(answer, &session, &asked)?;
        }
        if let Some(asked) = credentials {
            answer = self.with_guest_credentials(answer, &session, &asked)?;
        }
        match denials {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => answer = self.with_guest_denials(answer, &session)?,
            Some(_) => return Err(failure("program/inputs: `denials` is true or false")),
        }
        match schedule {
            None | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => answer = with_served_schedule(answer, &session)?,
            Some(_) => return Err(failure("program/inputs: `schedule` is true or false")),
        }
        Ok(answer)
    }

    /// `answer` with the credentials the guest's program names: each masked, or the value of the one named.
    fn with_guest_credentials(
        &self,
        answer: Value,
        session: &GuestSession,
        asked: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let host = self.declared_reader(session)?;
        let mut declared = std::collections::BTreeSet::new();
        let mut computed = std::collections::BTreeSet::new();
        for schema in session.kernel.program().schemas.values() {
            for orbital in &schema.orbitals {
                for reference in &orbital.traits {
                    let orbital_core_base::schema::types::TraitReference::Inline(definition) =
                        reference
                    else {
                        computed.insert(format!(
                            "{}.{}",
                            orbital.name,
                            reference.trait_name().unwrap_or_default()
                        ));
                        continue;
                    };
                    let value = serde_json::to_value(definition)
                        .map_err(|error| failure(format!("program/inputs: {error}")))?;
                    let (named, slots) =
                        orbital_core_base::secrets::declared_credentials_in(&value);
                    declared.extend(named);
                    computed.extend(
                        slots
                            .into_iter()
                            .map(|slot| format!("{}.{}", orbital.name, slot)),
                    );
                }
            }
        }
        let credentials = match asked {
            Value::Bool(true) => Value::array(
                declared
                    .iter()
                    .map(|name| masked_entry(name, host.credential_of(name)))
                    .collect::<Vec<Value>>(),
            ),
            Value::String(name) if declared.contains(name.as_str()) => record(vec![
                ("name", Value::string(name.to_string())),
                (
                    "value",
                    host.credential_of(name).map_or(Value::Null, Value::string),
                ),
            ]),
            Value::String(name) => {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    format!(
                        "program/inputs: the guest's program does not name the credential {}",
                        name.as_str()
                    ),
                ))
            }
            _ => {
                return Err(failure(
                    "program/inputs: `credentials` is true or a credential's name",
                ))
            }
        };
        let mut fields = fields_of(answer);
        fields.insert("credentials".into(), credentials);
        fields.insert(
            "computedCredentials".into(),
            Value::array(
                computed
                    .into_iter()
                    .map(Value::string)
                    .collect::<Vec<Value>>(),
            ),
        );
        Ok(Value::object(fields))
    }

    /// `answer` with every `denied` answer the guest was given, the ones its program handled included.
    fn with_guest_denials(
        &self,
        answer: Value,
        session: &GuestSession,
    ) -> Result<Value, AgentPortFailure> {
        let host = self.declared_reader(session)?;
        let mut merged = session.kernel.grants.denials.entries();
        for (message, count) in host.deferred_denials() {
            match merged.iter_mut().find(|(seen, _)| *seen == message) {
                Some((_, total)) => *total += count,
                None => merged.push((message, count)),
            }
        }
        let denials = merged
            .into_iter()
            .map(|(message, count)| {
                record(vec![
                    ("message", Value::string(message)),
                    ("count", Value::Number(count as f64)),
                ])
            })
            .collect::<Vec<Value>>();
        let mut fields = fields_of(answer);
        fields.insert("denials".into(), Value::array(denials));
        Ok(Value::object(fields))
    }

    /// `answer` with what the guest really holds (`grants`) and its environment: every declared variable masked, or the
    /// value of the one named. Only an opener holding `kernel: { guest: [declared] }` may read it.
    fn with_guest_environment(
        &self,
        answer: Value,
        session: &GuestSession,
        asked: &Value,
    ) -> Result<Value, AgentPortFailure> {
        let host = self.declared_reader(session)?;
        let declared = session.kernel.program().os_grants.declared();
        let environment =
            match asked {
                Value::Bool(true) => Value::array(
                    declared
                        .env
                        .iter()
                        .map(|name| masked_entry(name, host.environment_of(name)))
                        .collect::<Vec<Value>>(),
                ),
                Value::String(name) if declared.env.iter().any(|n| n.as_str() == name.as_str()) => {
                    record(vec![
                        ("name", Value::string(name.to_string())),
                        (
                            "value",
                            host.environment_of(name).map_or(Value::Null, Value::string),
                        ),
                    ])
                }
                Value::String(name) => return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Denied,
                    format!(
                        "program/inputs: the guest does not declare the environment variable {}",
                        name.as_str()
                    ),
                )),
                _ => {
                    return Err(failure(
                        "program/inputs: `environment` is true or a variable's name",
                    ))
                }
            };
        let grants = serialized("the guest's grants", &declared)?;
        let mut fields = fields_of(answer);
        fields.insert("environment".into(), environment);
        fields.insert("grants".into(), grants);
        Ok(Value::object(fields))
    }
}

fn fields_of(answer: Value) -> ValueMap {
    match answer {
        Value::Object(map) => (*map).clone(),
        _ => ValueMap::default(),
    }
}

fn record(pairs: Vec<(&str, Value)>) -> Value {
    let mut fields = ValueMap::default();
    for (key, value) in pairs {
        fields.insert(key.into(), value);
    }
    Value::object(fields)
}

/// `{ name, set, tail }`: whether `value` is held and, past 8 characters, its last 4.
fn masked_entry(name: &str, value: Option<String>) -> Value {
    let tail: String = match &value {
        Some(text) if text.chars().count() > 8 => {
            text.chars().skip(text.chars().count() - 4).collect()
        }
        _ => String::new(),
    };
    record(vec![
        ("name", Value::string(name.to_string())),
        ("set", Value::Bool(value.is_some())),
        ("tail", Value::string(tail)),
    ])
}

impl GuestSession {
    /// The traits the guest's page embeds, as its answers report them (`embedded` on each paint).
    pub(super) fn embedded_traits(&self) -> std::collections::HashSet<String> {
        self.route.read().embedded.clone()
    }
}

#[cfg(test)]
impl GuestSession {
    /// A session over `kernel` and its rows `source`, answered under `grants`, with no arenas handed over.
    pub(crate) fn fresh(
        kernel: Arc<RuntimeKernel>,
        source: Arc<InMemoryEntityCache>,
        grants: Option<OsGrants>,
    ) -> Self {
        Self {
            kernel,
            source: Some(source),
            host: None,
            host_viewer: None,
            own_stream_only: false,
            grants,
            log_tags: None,
            opener_session: None,
            owner: super::dispatch_scope::ProcessKey::Program,
            split: false,
            arenas: Vec::new(),
            route: Arc::default(),
            lazy: Arc::new(GuestLazy {
                from: LazyFrom::None,
                prepare: GuestPrepare {
                    mock: false,
                    apply_grants: false,
                    keep_declared: false,
                    live: false,
                    opener_held: None,
                    opener_egress: None,
                    granted: None,
                    withhold: Vec::new(),
                },
                read: orbital_core_base::sync::Mutex::new(Default::default()),
            }),
            viewer_ticked_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            outbox: Arc::default(),
            snapshots: Arc::default(),
            client: None,
            served: None,
        }
    }
}

/// A step's cost as a guest answer carries it (EXEC-COST-1).
fn cost_record(cost: &orbital_core_base::cost::StepCost, notices: &[String]) -> Value {
    let mut fields = ValueMap::default();
    fields.insert("startNs".into(), Value::Number(cost.start_ns as f64));
    fields.insert("ns".into(), Value::Number(cost.ns as f64));
    if let Some(allocs) = cost.allocs {
        fields.insert("allocs".into(), Value::Number(allocs as f64));
    }
    if let Some(bytes) = cost.alloc_bytes {
        fields.insert("allocBytes".into(), Value::Number(bytes as f64));
    }
    if !notices.is_empty() {
        fields.insert("notices".into(), Value::array(notices.iter().cloned().map(Value::string).collect::<Vec<Value>>()));
    }
    Value::object(fields)
}

#[cfg(test)]
mod withhold_tests {
    use super::{passed_grants, withhold_grants, GuestWithhold};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::os_grants::OsGrants;
    use serde_json::json;

    fn grants(j: serde_json::Value) -> OsGrants {
        from_json_value(&j).expect("os grants")
    }

    #[test]
    fn withholding_listen_drops_only_the_listen_kind_and_keeps_other_net_targets() {
        let mut held = grants(
            json!({ "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }, { "target": "api.example:443", "kinds": ["tcp"] }, { "target": "127.0.0.1:8080", "kinds": ["tcp", "listen"] }], "sys": ["self-signal"] }),
        );
        withhold_grants(&mut held, &[GuestWithhold::Listen]);
        assert_eq!(
            held,
            grants(
                json!({ "net": [{ "target": "api.example:443", "kinds": ["tcp"] }, { "target": "127.0.0.1:8080", "kinds": ["tcp"] }], "sys": ["self-signal"] })
            )
        );
    }

    #[test]
    fn withholding_self_signal_drops_only_that_sys_kind() {
        let mut held = grants(
            json!({ "sys": ["self-signal", "cpu"], "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }] }),
        );
        withhold_grants(&mut held, &[GuestWithhold::SelfSignal]);
        assert_eq!(
            held,
            grants(
                json!({ "sys": ["cpu"], "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }] })
            )
        );
    }

    #[test]
    fn control_withholding_nothing_keeps_every_grant() {
        let before = grants(
            json!({ "sys": ["self-signal"], "net": [{ "target": "0.0.0.0:*", "kinds": ["listen"] }] }),
        );
        let mut held = before.clone();
        withhold_grants(&mut held, &[]);
        assert_eq!(held, before);
    }
    #[test]
    fn an_anchored_exec_entry_in_a_passed_record_is_read_as_a_headers_anchored_entry() {
        let passed = passed_grants(Some(&from_json_value::<super::Value>(&json!({ "exec": ["rm", { "anchor": "exe" }] })).unwrap())).unwrap();
        assert_eq!(passed, grants(json!({ "exec": ["rm"], "anchored": { "exec": [{ "anchor": "exe" }] } })));
    }

    #[test]
    fn a_passed_anchored_entry_the_opener_does_not_hold_is_not_covered() {
        let held = grants(json!({ "anchored": { "exec": [{ "anchor": "exe" }] } }));
        let wanted = grants(json!({ "anchored": { "exec": [{ "anchor": "cwd", "path": "bin/tool" }] } }));
        assert!(orbital_core_base::os_grants::covers(&held, &wanted).is_err());
        assert!(orbital_core_base::os_grants::covers(&held, &grants(json!({ "anchored": { "exec": [{ "anchor": "exe" }] } }))).is_ok());
    }

    #[test]
    fn control_a_plain_command_named_exe_stays_a_command() {
        let passed = passed_grants(Some(&from_json_value::<super::Value>(&json!({ "exec": ["exe"] })).unwrap())).unwrap();
        assert_eq!(passed, grants(json!({ "exec": ["exe"] })));
    }
}

#[cfg(test)]
mod mock_store_tests {
    use super::GuestPrepare;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::OrbitalSchema;
    use serde_json::json;

    /// A program whose rows are bound to a `Rows` driver orbital whose `host` knob reads `env STORE_ADDRESS`.
    fn store_bound(entity_level: bool) -> OrbitalSchema {
        let driver_config = json!({ "host": { "type": "string", "default": { "$env": "STORE_ADDRESS" } } });
        let mut diary = json!({
            "name": "Diary",
            "entity": { "name": "Note", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Notes", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
        });
        let mut program = json!({
            "name": "Guest",
            "orbitals": [
                diary.clone(),
                {
                    "name": "Rows",
                    "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun", "config": driver_config, "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
                }
            ]
        });
        if entity_level {
            diary["entity"]["store"] = json!("Rows");
            program["orbitals"][0] = diary;
        } else {
            program["store"] = json!("Rows");
        }
        from_json_value(&program).unwrap()
    }

    fn prepare(mock: bool) -> GuestPrepare {
        GuestPrepare { mock, apply_grants: true, keep_declared: false, live: !mock, opener_held: None, opener_egress: None, granted: None, withhold: Vec::new() }
    }

    fn env_findings(schema: &OrbitalSchema) -> Vec<String> {
        orbital_core_base::os_grants::config_env_findings(schema).into_iter().map(|f| format!("{} {}", f.code, f.variable)).collect()
    }

    /// G-CROSS-1205: a mocked guest keeps every row in its own store, so the orbitals its rows were bound to are not
    /// opened, and their env knobs need no grant the guest never holds.
    #[test]
    fn a_mocked_guest_opens_without_its_store_driver_orbitals_so_their_env_knobs_need_no_grant() {
        for entity_level in [false, true] {
            let mut schema = store_bound(entity_level);
            prepare(true).apply(&mut schema);
            assert!(schema.orbitals.iter().all(|o| o.name != "Rows"), "entity-level {entity_level}: the driver orbital is gone");
            assert!(schema.orbitals.iter().any(|o| o.name == "Diary"), "entity-level {entity_level}: the app's own orbital stays");
            assert_eq!(env_findings(&schema), Vec::<String>::new(), "entity-level {entity_level}");
        }
    }

    #[test]
    fn control_a_live_guest_keeps_its_store_driver_and_its_env_knob_still_needs_the_grant() {
        let mut schema = store_bound(false);
        prepare(false).apply(&mut schema);
        assert!(schema.orbitals.iter().any(|o| o.name == "Rows"));
        assert_eq!(env_findings(&schema), vec!["ORB_CONFIG_ENV_UNGRANTED STORE_ADDRESS".to_string()]);
    }
}

#[cfg(test)]
mod seed_rows_tests {
    use super::seed_guest_rows;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use crate::row_query::{RowWriteBatch, RowWriteOutcome};
    use super::{KernelConfig, RuntimeEnvironment, RuntimeKernel};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::value::Value;
    use std::sync::Arc;

    /// A server host's rows: `write` updates an existing row only (`PersistenceEntitySource`), a batch is the store's.
    struct UpdateOnly(InMemoryEntityCache);

    impl EntitySource for UpdateOnly {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
            self.0.find(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            if self.0.find(entity_type, id)?.is_none() {
                return Err(format!("Entity not found: {entity_type}:{id}"));
            }
            self.0.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn clear(&self) {
            self.0.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.0.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.0.list(entity_type)
        }
        fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
            self.0.write_batch(batch)
        }
    }

    fn guest_over(source: Arc<dyn EntitySource>) -> Arc<RuntimeKernel> {
        let guest = RuntimeKernel::new(RuntimeEnvironment::Server, source, KernelConfig::default());
        let schema = from_json_value(&serde_json::json!({ "name": "g", "typeContractVersion": 1, "orbitals": [{
            "name": "Notes",
            "entity": { "name": "DiaryNote", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] },
            "traits": [], "pages": []
        }] }))
        .expect("schema");
        guest.register_schema(schema).expect("registered");
        guest
    }

    fn rows() -> Value {
        from_json_value(&serde_json::json!([{ "entity": "DiaryNote", "rows": [{ "id": "n1", "text": "Seeded note" }] }])).unwrap()
    }

    /// The same store answering no batches: the seed creates what is missing and writes what is there.
    struct NoBatches(UpdateOnly);

    impl EntitySource for NoBatches {
        fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
            self.0.read(entity_type, id)
        }
        fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
            self.0.find(entity_type, id)
        }
        fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
            self.0.write(entity_type, id, data)
        }
        fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
            self.0.create(entity_type, data)
        }
        fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
            self.0.delete(entity_type, id)
        }
        fn clear(&self) {
            self.0.clear()
        }
        fn count(&self) -> Result<usize, String> {
            self.0.count()
        }
        fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
            self.0.list(entity_type)
        }
    }

    #[test]
    fn a_guest_seeded_into_a_store_with_no_batches_creates_then_writes() {
        let store = Arc::new(NoBatches(UpdateOnly(InMemoryEntityCache::new())));
        let guest = guest_over(store.clone());
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "a missing row is created");
        assert_eq!(store.read("DiaryNote", "n1").expect("stored").get("text").and_then(Value::as_str), Some("Seeded note"));
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "a present row is written");
    }

    #[test]
    fn a_guest_seeded_into_a_store_whose_write_only_updates_gets_its_new_rows() {
        let store = Arc::new(UpdateOnly(InMemoryEntityCache::new()));
        let guest = guest_over(store.clone());
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "a new seeded row is created");
        let row = store.read("DiaryNote", "n1").expect("the seeded row is stored");
        assert_eq!(row.get("text").and_then(Value::as_str), Some("Seeded note"));
        assert!(seed_guest_rows(&guest, &rows(), "program/open").is_ok(), "seeding the same row again replaces it");
    }
}

#[cfg(test)]
mod lazy_source_tests {
    use super::{parse_open_program, GuestLazy, GuestPrepare, LazyFrom};
    use crate::kernel::guest_hosting::{GuestHost, GuestHosting, GuestIntegrations};
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::OrbitalSchema;
    use orbital_core_base::sync::Mutex;
    use orbital_core_base::value::Value;
    use serde_json::json;
    use std::sync::Arc;

    struct AskedHosting(Mutex<Vec<bool>>);

    impl GuestHosting for AskedHosting {
        fn open(&self, _: GuestIntegrations, _: Option<&str>, _: &[(String, Option<String>)], _: bool) -> Arc<dyn GuestHost> {
            unreachable!("a lazy read opens no guest")
        }

        fn lazy_program(&self, _: &str, _: &str, split_pages: bool) -> Result<OrbitalSchema, crate::effects::executor::SubstrateFailure> {
            self.0.lock().push(split_pages);
            Ok(from_json_value(&json!({ "name": "Late", "orbitals": [] })).expect("program"))
        }
    }

    fn asked_for(source: serde_json::Value) -> Vec<bool> {
        let home = json!({ "name": "Home", "entity": { "name": "HomeState", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] });
        let value: Value = from_json_value(&json!({ "name": "Site", "orbitals": [home], "lazySource": source })).expect("value");
        let (_, _, behavior) = parse_open_program(&value).expect("parses");
        let (behavior, split_pages) = behavior.expect("names a behavior");
        let hosting = Arc::new(AskedHosting(Mutex::new(Vec::new())));
        let lazy = GuestLazy {
            from: LazyFrom::Behavior(hosting.clone(), behavior, split_pages),
            prepare: GuestPrepare { mock: false, apply_grants: false, keep_declared: false, live: true, opener_held: None, opener_egress: None, granted: None, withhold: Vec::new() },
            read: Mutex::new(std::collections::HashMap::new()),
        };
        lazy.program("lazy/Late.orb").expect("reads");
        let asked = hosting.0.lock().clone();
        asked
    }

    #[test]
    fn a_split_lazy_source_reads_its_pages_split() {
        assert_eq!(asked_for(json!({ "behavior": "pkg/site", "splitPages": true })), vec![true]);
    }

    #[test]
    fn control_a_lazy_source_without_split_pages_reads_its_pages_whole() {
        assert_eq!(asked_for(json!({ "behavior": "pkg/site" })), vec![false]);
    }
}
