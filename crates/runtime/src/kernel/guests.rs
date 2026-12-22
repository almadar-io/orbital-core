//! Guest sessions (EXEC-CONC-7): `program/open` runs a program value as a guest kernel this kernel keeps, with its own
//! rows; `program/dispatch { guest }` and `program/inputs { guest }` reach it by its handle; `program/close` ends it.
//!
//! A guest is a server-role kernel over an in-memory entity source: its fetches and persists answer from its own rows.
//! Opened with `grants` (and any shared `arenas`), which the opener's kernel `spawn` grant and its own grants must cover,
//! its asks are answered by a host holding only those grants. The key decides the lane (EXEC-CONC-0a): the asking
//! dispatch parks on an unkeyed one until it lands (answered in the kernel for a guest without grants, through the
//! opener's host for one with them); a keyed dispatch answers as a completion event.
//! A guest with no host runs on its opener's scheduler, and only turns of the guest's own processes write its state.
use orbital_core_base::json_value::{from_json_str, from_json_value};
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::guest_hosting::GuestIntegrations;
use super::lazy::{LazyProgram, LazySource};
use super::process_drive::AskScope;
use super::viewer_dispatch::{DispatchName, DispatchStart, PostTo, ViewerDispatch, ViewerReply};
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
use std::collections::VecDeque;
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
    pub(crate) owner: super::dispatch_scope::ProcessId,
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
    /// What the guest's tick passes painted or failed with, taken one per viewer's poll.
    painted: Arc<orbital_core_base::sync::Mutex<VecDeque<Result<Value, String>>>>,
    /// Set while a tick pass waits in the guest's mailbox, unstarted.
    pass_queued: Arc<std::sync::atomic::AtomicBool>,
    /// The tags (`program/open { log }`, e.g. app and release) every JSON log line of the guest's work carries.
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    /// The snapshots `kernel/submit` sealed of this guest; they end with it.
    pub(crate) snapshots: Arc<super::guest_snapshots::Snapshots>,
    /// A client-role guest (`program/open { role: "client" }`): its dispatches answer the legs it plans.
    pub(crate) client: Option<ClientGuest>,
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
        self.settings.due_sink.set(sink);
    }

    pub(crate) fn due_sink(&self) -> Option<DueSink> {
        self.settings.due_sink.get()
    }
}

/// Whether a viewer's stream has ticked the guest within [`VIEWER_TICKS_FOR_MS`].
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
    fn held(&self, held: &mut orbital_core_base::held::HeldBytes) -> Result<(), serde_json::Error> {
        if let LazyFrom::Carried(programs) = &self.from {
            for (file, program) in programs {
                held.raw(file.capacity() as u64);
                held.serialized(program)?;
            }
        }
        for (file, program) in self.read.lock().iter() {
            held.raw(file.capacity() as u64);
            held.serialized(program)?;
        }
        Ok(())
    }
}

impl GuestSession {
    /// The lazy programs this guest carries or has read (EXEC-COST-2).
    pub(crate) fn held_lazy(&self, held: &mut orbital_core_base::held::HeldBytes) -> Result<(), serde_json::Error> {
        self.lazy.held(held)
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
    orbital_core_base::runs_on::client_program(program).map_err(|e| failure(format!("the guest's client program: {e}")))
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
pub(super) fn end_guest_process(name: &str, guest: &GuestSession, host: Option<Arc<dyn super::SessionPending>>) {
    guest.kernel.end_reply_waits(name);
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    guest.kernel.stop_clock();
    #[cfg(feature = "wire-drivers")]
    guest.kernel.tls.end_program(host);
    #[cfg(not(feature = "wire-drivers"))]
    drop(host);
}

/// The payload a `program/dispatch` into a guest gives.
fn program_payload(args: &[Value]) -> Result<Value, AgentPortFailure> {
    let given = orbital_core_base::agent_ports::dispatch_arguments(args.get(1)).map_err(failure)?;
    refuse_awaiting_sidecar(&given)?;
    Ok(given)
}

fn refuse_awaiting_sidecar(payload: &Value) -> Result<(), AgentPortFailure> {
    match super::awaiting_sidecar_refusal(payload) {
        Some(refusal) => Err(failure(format!("program/dispatch: {refusal}"))),
        None => Ok(()),
    }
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

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) struct SessionAsk<'a> {
    pub(crate) targets: &'a [String],
    pub(crate) event: &'a str,
    pub(crate) payload: &'a Value,
    pub(crate) row: Option<&'a str>,
    pub(crate) leg: Option<&'a Value>,
    pub(crate) reply: Option<&'a crate::resumable::GuestReply>,
}

/// Run `event` with `payload` to each of `targets` in the guest `session`, its asks answered in `scope`, and answer
/// `done` with what it moved, painted and emitted: the host side of a guest dispatch. No thread waits on it.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub(crate) fn run_session_later(
    session: &GuestSession,
    ask: SessionAsk<'_>,
    asked: &crate::kernel::Answering,
    scope: Arc<dyn AskScope>,
    done: super::guest_hosting::GuestLegDone,
) {
    let SessionAsk { targets, event, payload, row, leg, reply } = ask;
    // Run off the asking turn, the guest's work logs under its own tags.
    let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
    // A guest over its own rows resolves its grants against this process, placed by a message of the guest's own.
    #[cfg(feature = "std")]
    if session.source.is_some() {
        in_guest(&session.kernel, |turn| turn.kernel().set_os_anchors(orbital_core_base::os_grants::OsAnchors::of_process()));
    }
    if let Some(leg) = leg {
        return serve_leg_later(session, payload, leg, done);
    }
    let io = |message: String| crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Io, message);
    // The kernel's completion sink holds a reply wait and asks for the dispatch alone.
    if reply.is_some() {
        return done(Err(io("program/dispatch: a reply is waited for only on a call the kernel's completion sink holds".to_string())));
    }
    let seed_trait = targets.first().cloned().unwrap_or_default();
    if let Some(host) = &session.host {
        return HostedDispatch {
            session: session.clone(),
            host: Arc::clone(host),
            targets: targets.iter().cloned().collect(),
            row: row.map(str::to_string),
            event: event.to_string(),
            payload: payload.clone(),
            seed_trait,
            outcomes: Vec::new(),
        }
        .step(owed(done));
    }
    // A host's `program/dispatch` into a guest is the guest program's own step (EXEC-IDENTITY-3: it may name the
    // session it signs in); the opener's session is the host's, not one of the guest's.
    GuestRun {
        session: session.clone(),
        viewer: None,
        targets: GuestTargets::Named(targets.to_vec()),
        pending: VecDeque::new(),
        seed_trait,
        row: row.map(str::to_string),
        event: event.to_string(),
        payload: payload.clone(),
        locale: None,
        cost: false,
        ask: GuestAsk::Dispatch,
        request: None,
        now: None,
        outcomes: Vec::new(),
        admitted: None,
        host: Some(HostScope { answering: *asked, scope }),
    }
    .step(done)
}

/// [`run_session_later`] for a hosted guest: one target's dispatch, the next from its answer.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct HostedDispatch {
    session: GuestSession,
    host: Arc<dyn super::guest_hosting::GuestHost>,
    targets: VecDeque<String>,
    row: Option<String>,
    event: String,
    payload: Value,
    seed_trait: String,
    outcomes: Vec<(String, ProcessEventResult)>,
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl HostedDispatch {
    fn step(mut self, done: super::guest_hosting::GuestLegDone) {
        let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
        let Some(trait_name) = self.targets.pop_front() else {
            return done(moved_answer(&self.session, &self.outcomes, &self.seed_trait, &self.event).map_err(guest_failed));
        };
        let host = Arc::clone(&self.host);
        let (row, event, payload, viewer) = (self.row.clone(), self.event.clone(), self.payload.clone(), self.session.host_viewer.clone());
        let ran: super::guest_hosting::DispatchDone = Box::new(move |ran| match ran {
            Ok(ran) => {
                self.outcomes.extend(ran);
                self.step(done)
            }
            Err(e) => done(Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Io, format!("program/dispatch: {e}")))),
        });
        host.dispatch_later(super::guest_hosting::GuestDispatch { trait_name: &trait_name, row: row.as_deref(), event: &event, payload, viewer: viewer.as_ref(), cost: false, done: ran });
    }
}

/// What the dispatch of `event` into `session` moved, painted and emitted.
fn moved_answer(session: &GuestSession, outcomes: &[(String, ProcessEventResult)], seed_trait: &str, event: &str) -> Result<Value, AgentPortFailure> {
    let embedded = session.route.read().embedded.clone();
    let orbitals = painter_orbitals(&session.kernel, outcomes);
    guest_answer(&session.kernel, &orbitals, &embedded, Stepped { outcomes, seed_trait, event }, AnswerContext::default())
}

fn guest_failed(refused: AgentPortFailure) -> crate::effects::executor::SubstrateFailure {
    crate::effects::executor::SubstrateFailure { message: refused.error, errors: refused.errors }
}

/// A hosted guest no scheduler threads or host runner serve is served by its opener's scheduler, as a host-less one is
/// (EXEC-CONC-7): a queue of its own has no thread while the opener's thread waits on the guest.
fn serve_hosted_by_opener(guest: &Arc<RuntimeKernel>, opener: &RuntimeKernel, name: &str) -> Result<(), crate::kernel::KernelError> {
    let own = guest.owner_pool().guest_name.read().is_none() && guest.program_turn().here_program().is_some();
    match own {
        true => guest.serve_as_guest_of(opener, name),
        false => Ok(()),
    }
}

/// Run `work` as a message of the process that owns it: the client session `session`'s, else the program's (EXEC-CONC-7).
pub(super) fn in_owner(kernel: &Arc<RuntimeKernel>, session: Option<&str>, work: impl for<'k> FnOnce(&crate::kernel::Turn<'k>) + Send + 'static) {
    kernel.post_host_run(session, false, Box::new(work));
    // Posted from outside a turn (an I/O thread), a calling-thread queue has no other thread to run it; inside one this runs nothing.
    kernel.settle_host_work();
}

/// Run `work` as a message of the guest's program process (EXEC-CONC-7): what reads the guest's state to decide, and
/// every write of it, happens in such a turn, never in its opener's.
fn in_guest(guest: &Arc<RuntimeKernel>, work: impl for<'k> FnOnce(&crate::kernel::Turn<'k>) + Send + 'static) {
    in_owner(guest, None, work)
}

/// `done`, answered as unanswered if it is dropped uncalled, as a posted host run that never runs drops it.
pub(super) fn owed(done: super::guest_hosting::GuestLegDone) -> super::guest_hosting::GuestLegDone {
    let owed = Owed(Some(done));
    Box::new(move |answered| owed.answer(answered))
}

struct Owed(Option<super::guest_hosting::GuestLegDone>);

impl Owed {
    fn answer(mut self, answered: Result<Value, crate::effects::executor::SubstrateFailure>) {
        if let Some(done) = self.0.take() {
            done(answered);
        }
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            done(Err(crate::resumable::GuestWorkOnce::unanswered()));
        }
    }
}

/// One dispatch `start` begins in the guest `turn` steps, for the tab `viewer` (the program when none), posted to the
/// guest's process.
fn post_to_guest(
    turn: &crate::kernel::Turn<'_>,
    viewer: Option<&str>,
    target: Option<(&str, &str)>,
    start: DispatchStart,
    scope: Option<Arc<dyn AskScope>>,
    locale: Option<&str>,
) -> ViewerReply {
    let mut dispatch = ViewerDispatch::new(viewer.map(str::to_string), None, start).in_locale(locale);
    if let Some((trait_name, row)) = target {
        dispatch = dispatch.addressed_to(trait_name, row);
    }
    if let Some(scope) = scope {
        dispatch = dispatch.answered_by(scope);
    }
    turn.post_dispatch(dispatch, PostTo::Guest { calls_back: false })
}

/// A client-role guest's answer, its legs and what it awaits, before the fields every such answer carries.
#[cfg(feature = "std")]
type ClientParts = (Value, Vec<Value>, Vec<Value>);

/// What one `Trait.EVENT` dispatch into a client-role guest is answered from.
#[cfg(feature = "std")]
struct ClientStep {
    route: Arc<RwLock<GuestRoute>>,
    orbital: String,
    trait_name: String,
    event: String,
    /// The row the seed trait held before it ran.
    seed_row: Value,
}

#[cfg(feature = "std")]
fn client_topology(holds: bool) -> crate::client::bridge::HostTopology {
    use crate::client::bridge::HostTopology;
    if holds { HostTopology::HoldsCircuitState } else { HostTopology::CarriesCircuitState }
}

#[cfg(feature = "std")]
fn client_leg_record(kind: &str, orbital: &str, request: &crate::effects::response::EventRequest) -> Result<Value, AgentPortFailure> {
    Ok(Value::object(ValueMap::from_iter([
        ("kind".into(), Value::string(kind)),
        ("orbital".into(), Value::string(orbital)),
        ("request".into(), serialized("a leg's request", request)?),
    ])))
}

#[cfg(feature = "std")]
fn client_planned(embedded: &crate::embed::EmbeddedKernel, holds: bool, wire: &crate::embed::wire::DispatchWire) -> Result<(Vec<Value>, Vec<Value>), AgentPortFailure> {
    let topology = client_topology(holds);
    let kind = if wire.server_legs.is_empty() { "stateful" } else { "leg" };
    let plan = topology.dispatch_legs(wire);
    let legs = plan
        .legs
        .into_iter()
        .map(|posted| {
            let request = embedded.posted_leg(posted.leg, posted.keeps_state, topology);
            client_leg_record(kind, &posted.orbital, &request)
        })
        .collect::<Result<Vec<Value>, _>>()?;
    let awaiting = plan.awaiting.iter().map(|a| serialized("an awaited trait", a)).collect::<Result<Vec<Value>, _>>()?;
    Ok((legs, awaiting))
}

#[cfg(feature = "std")]
fn client_mount_answer(embedded: &crate::embed::EmbeddedKernel, holds: bool, wire: crate::embed::wire::MountWire) -> Result<ClientParts, AgentPortFailure> {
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
        Some(announced) => client_planned(embedded, holds, announced)?,
        None => (Vec::new(), Vec::new()),
    };
    for group in client_topology(holds).mount_legs(wire.legs.clone(), wire.stateful_legs.clone()) {
        for a in group.awaiting.iter() {
            awaiting.push(serialized("an awaited trait", a)?);
        }
        legs.push(client_leg_record("leg", &group.orbital, &group.leg)?);
    }
    for hop in &wire.hops {
        legs.push(client_leg_record("hop", &hop.orbital, &hop.leg)?);
    }
    let answer = Value::object(ValueMap::from_iter([("outcomes".into(), Value::array(outcomes))]));
    Ok((answer, legs, awaiting))
}

#[cfg(feature = "std")]
fn client_dispatch_answer(
    embedded: &crate::embed::EmbeddedKernel,
    holds: bool,
    step: ClientStep,
    dispatch: crate::kernel::ClientDispatch,
) -> Result<ClientParts, AgentPortFailure> {
    let ran = dispatch.outcomes.clone();
    let wire = embedded.unflown_wire(&step.orbital, dispatch).map_err(|e| failure(format!("program/dispatch: {e}")))?;
    let (legs, awaiting) = client_planned(embedded, holds, &wire)?;
    let kernel = embedded.kernel();
    let orbitals = painter_orbitals(kernel, &ran);
    let embeds = step.route.read().embedded.clone();
    let mut answer = guest_answer(kernel, &orbitals, &embeds, Stepped { outcomes: &ran, seed_trait: &step.trait_name, event: &step.event }, AnswerContext::default())?;
    if let Value::Object(fields) = &mut answer {
        fields.insert("seedRow".into(), step.seed_row);
    }
    Ok((answer, legs, awaiting))
}

#[cfg(feature = "std")]
fn client_answer(embedded: &crate::embed::EmbeddedKernel, (mut answer, legs, awaiting): ClientParts) -> Result<Value, AgentPortFailure> {
    let turn = embedded.kernel().program_turn();
    if let Value::Object(fields) = &mut answer {
        fields.insert("states".into(), client_states(&turn)?);
        fields.insert("legs".into(), Value::array(legs));
        fields.insert("awaiting".into(), Value::array(awaiting));
        fields.insert("awaitingInit".into(), turn.awaiting_init_value());
    }
    Ok(answer)
}

/// The traits a guest dispatch goes to: those its address names, or, for a bare event, every trait whose current state
/// handles it.
enum GuestTargets {
    Named(Vec<String>),
    Handling,
}

/// What one dispatch into a guest delivers, and to whom.
struct GuestDelivery<'a> {
    targets: GuestTargets,
    event: &'a str,
    payload: Value,
    row: Option<String>,
    leg: Option<Value>,
}

/// The host answer a guest dispatch runs under, and the scope that answers its asks.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
struct HostScope {
    answering: crate::kernel::Answering,
    scope: Arc<dyn AskScope>,
}

/// One unkeyed dispatch into a guest with no host, run turn by turn on the guest's process: each step posts one dispatch
/// and goes on when it lands.
struct GuestRun {
    session: GuestSession,
    viewer: Option<Arc<str>>,
    targets: GuestTargets,
    /// The targets still to be dispatched to.
    pending: VecDeque<String>,
    seed_trait: String,
    row: Option<String>,
    event: String,
    payload: Value,
    locale: Option<String>,
    cost: bool,
    ask: GuestAsk,
    request: Option<crate::effects::response::EventRequest>,
    /// The asking step's stamp.
    now: Option<f64>,
    outcomes: Vec<(String, ProcessEventResult)>,
    admitted: Option<crate::kernel::RequestSession>,
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    host: Option<HostScope>,
}

impl GuestRun {
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn hosted(&self) -> bool {
        self.host.is_some()
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    fn hosted(&self) -> bool {
        false
    }

    fn step(self, done: super::guest_hosting::GuestLegDone) {
        self.then(Self::enter, owed(done));
    }

    /// `next` in a turn of the guest's program process.
    fn then(self, next: for<'k> fn(Self, &crate::kernel::Turn<'k>, super::guest_hosting::GuestLegDone), done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        in_guest(&guest, move |turn| {
            let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
            next(self, turn, done)
        });
    }

    fn enter(mut self, turn: &crate::kernel::Turn<'_>, done: super::guest_hosting::GuestLegDone) {
        let targets = match std::mem::replace(&mut self.targets, GuestTargets::Handling) {
            GuestTargets::Named(targets) => targets,
            GuestTargets::Handling => match turn.traits_handling(&self.event) {
                Ok(targets) => targets,
                Err(refused) => return done(Err(guest_failed(refused))),
            },
        };
        self.seed_trait = targets.first().cloned().unwrap_or_default();
        if let (GuestAsk::Request(page), Some(client)) = (&self.ask, self.viewer.as_deref()) {
            match guest_event_request(client, &targets, &self.event, &self.payload, self.row.as_deref(), page.clone()) {
                Ok(mut request) => {
                    request.locale = self.locale.clone();
                    self.request = Some(request);
                }
                Err(refused) => return done(Err(guest_failed(refused))),
            }
        }
        if matches!(self.ask, GuestAsk::End) && !targets.is_empty() {
            return done(Err(guest_failed(failure("program/dispatch: a session's end names no event: address it \"\""))));
        }
        // A mount of a session whose end was asked waits for that end, as a session's own end does.
        let ending = match (&self.ask, &self.request, self.viewer.as_deref()) {
            (GuestAsk::End, _, Some(client)) => Some(client.to_string()),
            (_, Some(request), Some(client)) if RuntimeKernel::request_mounts(request) && turn.kernel().session_lives.end_asked(client) => Some(client.to_string()),
            _ => None,
        };
        if matches!(self.ask, GuestAsk::Dispatch) {
            self.pending = targets.into();
        }
        match ending {
            Some(client) => {
                turn.kernel().bind_session_ends();
                turn.kernel().end_session_then(&client, Box::new(move |_| self.then(Self::admit, done)));
            }
            None => self.admit(turn, done),
        }
    }

    fn admit(self, turn: &crate::kernel::Turn<'_>, done: super::guest_hosting::GuestLegDone) {
        match self.request {
            Some(_) => self.post_admit(true, done),
            None => self.advance(turn, done),
        }
    }

    /// Admission is a message of the viewer's own process; an end asked since is parked on there while `may_park`, which
    /// an end that did not run clears.
    fn post_admit(mut self, may_park: bool, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let viewer = self.viewer.clone();
        in_owner(&guest, viewer.as_deref(), move |admitting| {
            let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
            let Some(request) = &self.request else {
                return self.then(Self::advance, done);
            };
            let ending = self.viewer.clone().filter(|client| may_park && RuntimeKernel::request_mounts(request) && admitting.kernel().session_lives.end_asked(client));
            if let Some(client) = ending {
                admitting.kernel().bind_session_ends();
                return admitting.kernel().end_session_then(&client, Box::new(move |ran| self.post_admit(ran, done)));
            }
            match admit_guest_request(admitting, request) {
                Ok(admitted) => {
                    self.admitted = Some(admitted);
                    self.then(Self::advance, done);
                }
                Err(refused) => done(Err(guest_failed(refused))),
            }
        });
    }

    /// Post the next dispatch this run owes, or answer when none is left.
    fn advance(mut self, turn: &crate::kernel::Turn<'_>, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let viewer = self.viewer.clone();
        let posting = turn.carrying(guest.host_turn(viewer.as_deref()));
        let _stamp = self.now.map(|now| posting.hold_stamp(now));
        if let Some(request) = self.request.take() {
            return self.post_request(turn, &posting, request, done);
        }
        let Some(trait_name) = self.pending.pop_front() else {
            return done(self.answer().map_err(guest_failed));
        };
        posting.take_key_refusal();
        let (start_trait, start_row, start_event, payload) = (trait_name.clone(), self.row.clone(), self.event.clone(), self.payload.clone());
        let start = DispatchStart::event(start_trait, start_event, move |turn, trait_name, event| turn.start_dispatch(&trait_name, start_row.as_deref(), &event, payload, None, None));
        let start = if self.cost { super::viewer_dispatch::measured_start(start) } else { start };
        let unscoped = |start: DispatchStart| post_to_guest(&posting, viewer.as_deref(), self.row.as_deref().map(|row| (trait_name.as_str(), row)), start, None, self.locale.as_deref());
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        let reply = match &self.host {
            Some(host) => post_to_guest(
                &turn.carrying(guest.program_turn()).answering(&host.answering),
                None,
                None,
                start,
                Some(Arc::clone(&host.scope)),
                None,
            ),
            None => unscoped(start),
        };
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        let reply = unscoped(start);
        reply.when_ready(move |ran| self.arrived(ran, done));
    }

    /// An admitted request run in its session as a host runs it: with the payload the host's request runs with
    /// (`request_payload`, EXEC-DIST-18), a mount through the route mount, anything else to its target.
    fn post_request(
        self,
        turn: &crate::kernel::Turn<'_>,
        posting: &crate::kernel::Turn<'_>,
        request: crate::effects::response::EventRequest,
        done: super::guest_hosting::GuestLegDone,
    ) {
        let payload = posting.request_payload(&request, self.payload.clone());
        posting.take_key_refusal();
        let reply = match (request.mount.as_ref(), request.target_trait.as_ref()) {
            (Some(seeds), _) if !seeds.is_empty() || request.route.is_some() => {
                let mount = super::viewer_dispatch::RouteMount {
                    route: request.route.clone(),
                    crumb: request.crumb.clone(),
                    seeds: seeds.clone(),
                    entity_id: None,
                    payload,
                    locale: request.locale.clone(),
                };
                self.session.kernel.post_route_mount(posting, mount, request.client_id.clone(), None, PostTo::Guest { calls_back: false })
            }
            (Some(_), _) | (None, None) => return self.advance(turn, done),
            (None, Some(target)) => {
                let (start_trait, start_row, start_event) = (target.clone(), request.entity_id.clone(), request.event.clone());
                let start = DispatchStart::event(start_trait, start_event, move |turn, trait_name, event| turn.start_dispatch(&trait_name, start_row.as_deref(), &event, payload, None, None));
                post_to_guest(
                    posting,
                    request.client_id.as_deref(),
                    request.entity_id.as_deref().map(|row| (target.as_str(), row)),
                    start,
                    None,
                    request.locale.as_deref(),
                )
            }
        };
        reply.when_ready(move |ran| self.arrived(ran, done));
    }

    /// A posted dispatch landed: the run goes on in a turn of its own. A refused keyed delivery also answers its reason
    /// as data (`errors`), apart from the envelope id its text names.
    fn arrived(mut self, ran: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        in_guest(&Arc::clone(&guest), move |turn| {
            let _log_tags = self.session.log_tags.clone().map(orbital_core_base::logging::log_tags);
            match ran {
                Ok(outcomes) => {
                    self.outcomes.extend(outcomes);
                    self.advance(turn, done);
                }
                Err(error) => done(Err(match self.hosted() {
                    true => crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Io, format!("program/dispatch: {error}")),
                    false => crate::effects::executor::SubstrateFailure {
                        message: format!("program/dispatch: {error}"),
                        errors: turn.carrying(guest.host_turn(self.viewer.as_deref())).take_key_refusal().into_iter().collect(),
                    },
                })),
            }
        });
    }

    fn answer(self) -> Result<Value, AgentPortFailure> {
        let mut answer = moved_answer(&self.session, &self.outcomes, &self.seed_trait, &self.event)?;
        if let Some(name) = self.viewer {
            let sessions = vec![Some(name); self.outcomes.len()];
            stamp_owners(&mut answer, &self.session.kernel.outcome_owners_in(&self.outcomes, Some(&sessions), &[0]), &sessions, true);
        }
        Ok(answer)
    }
}

/// One due firing of a guest's tick pass: the session it runs in, how it starts and the rows it reports.
struct Firing {
    trait_name: String,
    tick: String,
    session: Option<Arc<str>>,
    start: DispatchStart,
    rows: Vec<Value>,
}

/// One tick pass of a guest with no host, run turn by turn on the guest's process: each due tick is taken as it runs, so
/// an earlier tick's step can still change what a later one finds.
struct TickPass {
    session: GuestSession,
    viewer: Option<Arc<str>>,
    now_ms: u64,
    deadline_now: f64,
    now: Option<f64>,
    /// The ticks still to be taken; `None` until the pass has named them.
    names: Option<VecDeque<super::deadlines::DueName>>,
    due: VecDeque<super::deadlines::DueTick>,
    ran: Vec<Value>,
    outcomes: Vec<(String, ProcessEventResult)>,
    stepped_in: Vec<Option<Arc<str>>>,
    starts: Vec<usize>,
}

impl TickPass {
    fn step(self, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let done = owed(done);
        in_guest(&guest, move |turn| self.advance(turn, done));
    }

    fn advance(mut self, turn: &crate::kernel::Turn<'_>, done: super::guest_hosting::GuestLegDone) {
        let guest = Arc::clone(&self.session.kernel);
        let deadline_now = self.deadline_now;
        if self.names.is_none() {
            let names = guest.due_tick_names(self.now_ms, deadline_now, || crate::tick_clock::Calendar::at(deadline_now as i64), self.viewer.as_deref()).collect();
            self.names = Some(names);
        }
        let firing = loop {
            match self.due.pop_front() {
                Some(super::deadlines::DueTick::Interval { trait_name, tick, rows }) => {
                    let (start_trait, start_tick) = (trait_name.clone(), tick.clone());
                    let name = DispatchName::Tick { trait_name: start_trait.clone(), tick: start_tick.clone() };
                    let start = DispatchStart::new(name, move |turn| turn.start_dispatch_tick(&start_trait, None, &start_tick));
                    break Firing { trait_name, tick, session: self.viewer.clone(), start, rows: rows.into_iter().map(Value::string).collect() };
                }
                Some(super::deadlines::DueTick::Armed { trait_name, tick, events }) => {
                    let start_trait = trait_name.clone();
                    let name = DispatchName::Tick { trait_name: start_trait.clone(), tick: tick.clone() };
                    let start = DispatchStart::new(name, move |turn| turn.start_taken_events(&start_trait, events));
                    break Firing { trait_name, tick, session: None, start, rows: Vec::new() };
                }
                Some(super::deadlines::DueTick::Rows { trait_name, tick, session, rows }) => {
                    let reported = rows
                        .iter()
                        .map(|(_, row)| Value::string(if row == super::RUNTIME_SINGLETON { String::new() } else { row.clone() }))
                        .collect::<Vec<_>>();
                    let (start_trait, start_tick) = (trait_name.clone(), tick.clone());
                    let name = DispatchName::Tick { trait_name: start_trait.clone(), tick: start_tick.clone() };
                    let start = DispatchStart::new(name, move |turn| turn.start_tick_rows(&start_trait, &start_tick, &rows));
                    break Firing { trait_name, tick, session, start, rows: reported };
                }
                Some(super::deadlines::DueTick::Failed { trait_name, tick, message }) => guest.note_take_failed(&trait_name, &tick, &message),
                None => match self.names.as_mut().and_then(VecDeque::pop_front) {
                    Some(name) => self.due.extend(guest.take_due_tick(&name, deadline_now)),
                    None => return done(self.answer().map_err(guest_failed)),
                },
            }
        };
        let Firing { trait_name, tick, session, start, rows } = firing;
        let posting = turn.carrying(guest.host_turn(session.as_deref()));
        let _stamp = self.now.map(|now| posting.hold_stamp(now));
        let reply = post_to_guest(&posting, session.as_deref(), None, start, None, None);
        reply.when_ready(move |landed| {
            let guest = Arc::clone(&self.session.kernel);
            in_guest(&guest, move |turn| match ticked(landed, &trait_name, &tick) {
                Ok(moved) => {
                    self.starts.push(self.outcomes.len());
                    self.stepped_in.extend(std::iter::repeat_n(session.clone(), moved.len()));
                    self.outcomes.extend(moved);
                    self.ran.push(ran_row(trait_name, tick, rows, session.as_deref()));
                    self.advance(turn, done);
                }
                Err(refused) => done(Err(guest_failed(refused))),
            });
        });
    }

    fn answer(self) -> Result<Value, AgentPortFailure> {
        let guest = &self.session.kernel;
        let embedded = self.session.route.read().embedded.clone();
        let orbitals = painter_orbitals(guest, &self.outcomes);
        let seed_trait = self.outcomes.first().map(|(t, _)| t.clone()).unwrap_or_default();
        let mut answer = guest_answer(guest, &orbitals, &embedded, Stepped { outcomes: &self.outcomes, seed_trait: &seed_trait, event: "" }, AnswerContext::default())?;
        stamp_owners(&mut answer, &guest.outcome_owners_in(&self.outcomes, Some(&self.stepped_in), &self.starts), &self.stepped_in, self.viewer.is_some());
        if let Value::Object(fields) = &mut answer {
            fields.insert("ran".into(), Value::array(self.ran));
        }
        Ok(answer)
    }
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

/// The outcomes of one tick firing on a guest with no host.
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
    Request(RequestPage),
    End,
}

/// The page a client request names.
#[derive(Clone)]
struct RequestPage {
    route: Option<String>,
    crumb: Option<String>,
    mount: Option<Vec<MountSeed>>,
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
    let flag = |name: &str| flag_option(options.get(name), "program/dispatch", name, failure).map(|flag| flag.unwrap_or(false));
    let (request, end) = (flag("request")?, flag("end")?);
    let route = route_option(options.get("route"), "program/dispatch: a request's")?;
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
    crumb_needs_route(crumb.as_deref(), route.as_deref(), "a request")?;
    match (request, end, viewer) {
        (false, false, _) => Ok(GuestAsk::Dispatch),
        (true, true, _) => Err(failure("program/dispatch: a request and a session's end are two calls")),
        (_, _, None) => Err(failure("program/dispatch: `request` and `end` act for a client session: name its `session`")),
        (true, false, Some(_)) => Ok(GuestAsk::Request(RequestPage { route, crumb, mount })),
        (false, true, Some(_)) => Ok(GuestAsk::End),
    }
}

/// A `route` option: the path, as text. Absent: none.
fn route_option(value: Option<&Value>, subject: &str) -> Result<Option<String>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(route)) => Ok(Some(route.to_string())),
        Some(_) => Err(route_refused(subject)),
    }
}

fn route_refused(subject: &str) -> AgentPortFailure {
    failure(format!("{subject} `route` is a path string"))
}

fn crumb_needs_route(crumb: Option<&str>, route: Option<&str>, opening: &str) -> Result<(), AgentPortFailure> {
    if crumb.is_some() && route.is_none() {
        return Err(failure(format!("program/dispatch: `crumb` is the crumb of the route {opening} opens; it needs `route`")));
    }
    Ok(())
}

/// A true-or-false option. Absent or null: none. `refuse` makes the failure the operation gives.
fn flag_option(value: Option<&Value>, op: &str, name: &str, refuse: fn(String) -> AgentPortFailure) -> Result<Option<bool>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(refuse(format!("{op}: `{name}` is true or false"))),
    }
}

/// The `drawSeed` option of `program/open`, in either role. Absent or null: none.
fn draw_seed_option(value: Option<&Value>) -> Result<Option<String>, AgentPortFailure> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(seed)) if !seed.is_empty() => Ok(Some(seed.to_string())),
        Some(_) => Err(invalid("program/open: `drawSeed` is non-empty text")),
    }
}

/// The `leg` a `.lolo` leg verb names.
fn leg_option<'a>(options: &'a ValueMap, verb: &str) -> Result<&'a str, AgentPortFailure> {
    options.get("leg").and_then(Value::as_str).ok_or_else(|| failure(format!("program/dispatch: {{ lolo: \"{verb}\" }} names the leg begin opened")))
}

/// `Orbital.Trait.EVENT`, `Trait.EVENT` or `EVENT` as `(trait, event)`; `None` when it is none of them.
fn parse_address(address: &str) -> Option<(Option<&str>, &str)> {
    let parts: Vec<&str> = address.split('.').collect();
    match parts.as_slice() {
        [_, trait_name, event] | [trait_name, event] => Some((Some(*trait_name), *event)),
        [event] => Some((None, *event)),
        _ => None,
    }
}

/// The address a `program/dispatch` into a guest with its own kernel names, parsed.
fn guest_address(args: &[Value]) -> Result<(Option<&str>, &str), AgentPortFailure> {
    let Some(Value::String(address)) = args.first() else {
        return Err(failure("program/dispatch: a guest address is `Orbital.Trait.EVENT` or `Trait.EVENT`"));
    };
    parse_address(address.as_str()).ok_or_else(|| {
        failure(format!("program/dispatch: '{}' is not `Orbital.Trait.EVENT`, `Trait.EVENT` or `EVENT`", address.as_str()))
    })
}

/// The handle text of a guest, as `program/open` answered it.
pub(super) fn guest_handle<'a>(handle: &'a Value, op: &str) -> Result<&'a str, AgentPortFailure> {
    let Value::String(name) = handle else {
        return Err(failure(format!("{op}: guest must be the handle program/open answered")));
    };
    Ok(name.as_str())
}

/// The `guest` an operation's options record names.
fn named_guest<'a>(options: &'a ValueMap, op: &str) -> Result<&'a Value, AgentPortFailure> {
    options.get("guest").ok_or_else(|| failure(format!("{op}: name the `guest` program/open answered")))
}

/// The events request a host receives when `client` sends this one.
fn guest_event_request(
    client: &str,
    targets: &[String],
    event: &str,
    payload: &Value,
    row: Option<&str>,
    page: RequestPage,
) -> Result<crate::effects::response::EventRequest, AgentPortFailure> {
    let RequestPage { route, crumb, mount } = page;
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
fn admit_guest_request(guest: &crate::kernel::Turn<'_>, request: &crate::effects::response::EventRequest) -> Result<crate::kernel::RequestSession, AgentPortFailure> {
    let admitted = guest
        .admit_or_refuse(request.client_id.as_deref(), RuntimeKernel::request_mounts(request), false)
        .map_err(|refused| AgentPortFailure {
            error: format!("program/dispatch: {}: {}", refused.code, refused.message),
            errors: vec![Value::record([
                ("code", Value::string(refused.code)),
                ("status", Value::Int(i64::from(refused.status))),
                ("trait", Value::string(request.target_trait.clone().unwrap_or_default())),
                ("event", Value::string(request.event.clone())),
            ])],
        })?;
    let named = request.mount.iter().flatten().map(|seed| seed.r#trait.as_str()).chain(request.target_trait.as_deref()).next();
    if let Some(orbital) = named.and_then(|name| guest.kernel().orbital_of_trait(name)) {
        guest.kernel().record_request_mount(&orbital, request);
    }
    Ok(admitted)
}

/// `program/inputs { guest, schedule: true }`: the schedule a served guest ran, as `schedule: [{ mailbox, kind, what, process }]`,
/// one entry per mailbox message started, in order: the owner kernel's mailbox (`program`, `scheduler-<n>`), the
/// message's kind (`dispatch`, `deliver`, `tick`, `completion`, `call`, `continue`, `due-tick`, `tick-pass`,
/// `end-session`), what it names (`<trait>:<event>`, a completion's `<kind>:<key>`, ...) and the process that ran it
/// (`program`, `session:<id>`, `<trait>#<row>`, as the recorded schedule spells it).
fn with_served_schedule(mut answer: Value, session: &GuestSession) -> Result<Value, AgentPortFailure> {
    let Some(passed) = session.kernel.owner_pool().record.passed() else {
        return Err(failure("program/inputs: `schedule` reads the schedule a served guest ran; this guest was not opened with program/open { serve: true }"));
    };
    let points = passed
        .iter()
        .filter_map(|point| match &point.step {
            super::schedule::PointStep::Message { kind, what, process } => {
                let what = match what {
                    Some(what) => what.as_str(),
                    None => "",
                };
                Some(Value::record([("mailbox", Value::string(point.mailbox.as_str())), ("kind", Value::string(*kind)), ("what", Value::string(what)), ("process", Value::string(process.as_str()))]))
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
/// No thread waits on the leg (EXEC-CONC-3).
pub(crate) fn serve_leg_later(session: &GuestSession, payload: &Value, leg: &Value, done: super::guest_hosting::GuestLegDone) {
    let done = owed(done);
    if let (Value::Object(ask), Some(host)) = (leg, &session.host) {
        if ask.contains_key("inbound") {
            return host.inbound_later(ask, done);
        }
    }
    let (Some(host), true) = (&session.host, session.split) else {
        return done(Err(guest_failed(guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, "program/dispatch: an events request goes only to a guest opened with `split: true`"))));
    };
    let Value::Object(options) = leg else {
        return done(Err(guest_failed(failure("program/dispatch: a wire leg's options are a record"))));
    };
    match options.get("lolo").and_then(Value::as_str) {
        None => host.request_later(payload, options, done),
        Some("begin") => {
            let mut options = options.clone();
            options.shift_remove("lolo");
            host.begin_leg_later(payload, &options, done)
        }
        Some("settle") => match leg_option(options, "settle") {
            Ok(leg) => host.settle_leg_later(leg, Box::new(move |settled| done(settled.map_err(|e| guest_failed(failure(format!("program/dispatch: {e}"))))))),
            Err(refused) => done(Err(guest_failed(refused))),
        },
        Some(verb) => done(serve_leg_now(host.as_ref(), options, verb).map_err(guest_failed)),
    }
}

/// The `.lolo` leg verbs answered where they are asked.
fn serve_leg_now(host: &dyn super::guest_hosting::GuestHost, options: &ValueMap, verb: &str) -> Result<Value, AgentPortFailure> {
    match verb {
        "finish" => {
            let leg = leg_option(options, "finish")?;
            host.finish_leg(leg).map_err(|refused| AgentPortFailure { error: refused.message, errors: refused.errors })
        }
        "abandon" => abandon_leg(host, options),
        other => Err(failure(format!("program/dispatch: lolo is \"begin\", \"finish\", \"settle\" or \"abandon\", not \"{other}\""))),
    }
}

/// `{ lolo: "abandon", leg, error }`: close a leg its `.lolo` kernel failed; answers `{ abandoned: true }`.
fn abandon_leg(host: &dyn crate::kernel::guest_hosting::GuestHost, options: &ValueMap) -> Result<Value, AgentPortFailure> {
    let leg = leg_option(options, "abandon")?;
    let error = options.get("error").and_then(Value::as_str).unwrap_or_default();
    host.abandon_leg(leg, error).map_err(|e| failure(format!("program/dispatch: {e}")))?;
    Ok(Value::object(ValueMap::from_iter([("abandoned".into(), Value::Bool(true))])))
}

fn serialized<T: serde::Serialize + ?Sized>(what: &str, value: &T) -> Result<Value, AgentPortFailure> {
    orbital_core_base::value_serialize::to_value(value).map_err(|e| failure(format!("{what} does not serialize: {e}")))
}

/// Every trait of a client-role guest's kernel and the state it is in now.
fn client_states(kernel: &crate::kernel::Turn<'_>) -> Result<Value, AgentPortFailure> {
    let mut names: Vec<String> = kernel.kernel().program().trait_definitions.keys().cloned().collect();
    names.sort();
    let states = names
        .into_iter()
        .map(|name| {
            let state = kernel
                .current_state_of(&name, Some(crate::process_result::RUNTIME_SINGLETON))
                .ok_or_else(|| failure(format!("trait {name} has no initial state")))?;
            Ok((name.into(), Value::string(state)))
        })
        .collect::<Result<ValueMap, AgentPortFailure>>()?;
    Ok(Value::object(states))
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
    let rendered: Vec<Value> = response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|paint| match &paint.effect {
            ClientEffect::RenderUi { slot, config } => Some(Value::record([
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
            ClientEffect::Navigate { path, .. } => Some(Value::record([
                ("trait", Value::string(step.trait_name.clone())),
                ("path", Value::string(path.clone())),
            ])),
            _ => None,
        })
        .collect();
    (rendered, navigations)
}

/// What ran in a guest: its outcomes, and the seed trait and event they answer.
struct Stepped<'a> {
    outcomes: &'a [(String, ProcessEventResult)],
    seed_trait: &'a str,
    event: &'a str,
}

/// What a guest answer says beyond its step; the default says nothing more.
#[derive(Default)]
struct AnswerContext<'a> {
    guest: Option<&'a str>,
    page: Option<(&'a [String], Option<&'a str>)>,
    access: Option<&'a super::page_circuit::PageAccessVerdict>,
    rerenders: &'a [super::Rerender],
}

/// A guest step's answer, its rows checked against their declarations as a client checks the rows of a served response
/// (G-ORBITAL-CORE-134): one program, one verdict on both paths.
fn guest_answer(
    kernel: &RuntimeKernel,
    orbitals: &std::collections::HashMap<String, String>,
    embedded: &std::collections::HashSet<String>,
    stepped: Stepped<'_>,
    context: AnswerContext<'_>,
) -> Result<Value, AgentPortFailure> {
    let response = EventResponse::from_process_results(stepped.outcomes, stepped.seed_trait, stepped.event);
    if let Some(misfit) = kernel.response_rows_misfit(&response) {
        return Err(failure(format!("the guest's step answers a row that does not fit its declaration: {misfit}")));
    }
    guest_answer_unchecked(kernel, orbitals, embedded, stepped, context)
}

fn guest_answer_unchecked(
    kernel: &RuntimeKernel,
    orbitals: &std::collections::HashMap<String, String>,
    embedded: &std::collections::HashSet<String>,
    stepped: Stepped<'_>,
    context: AnswerContext<'_>,
) -> Result<Value, AgentPortFailure> {
    let Stepped { outcomes, seed_trait, event } = stepped;
    let AnswerContext { guest, page, access, rerenders } = context;
    let mut response = EventResponse::from_process_results(outcomes, seed_trait, event);
    kernel.stamp_emitted_sources(&mut response);
    response.fold_rerenders(rerenders);
    let (rendered, navigations) = paints_of(&response, orbitals, embedded);
    let host_asks = host_ask_rows(&response);
    let emitted = emitted_rows(&response);
    let moved = outcome_rows(kernel, outcomes);
    let mut states = ValueMap::default();
    for (name, state) in &response.states {
        states.insert(name.as_str().into(), Value::string(state.clone()));
    }
    let mut answer = ValueMap::from_iter([
        ("states".into(), Value::object(states)),
        ("rendered".into(), Value::array(rendered)),
        ("emitted".into(), Value::array(emitted)),
        ("outcomes".into(), Value::array(moved)),
    ]);
    if !navigations.is_empty() {
        answer.insert("navigations".into(), Value::array(navigations));
    }
    if !host_asks.is_empty() {
        answer.insert("hostAsks".into(), Value::array(host_asks));
    }
    if let Some(guest) = guest {
        answer.insert("guest".into(), Value::string(guest.to_string()));
    }
    if let Some((page, route)) = page {
        answer.insert(
            "page".into(),
            Value::array(
                page.iter()
                    .cloned()
                    .map(Value::string)
                    .collect::<Vec<Value>>(),
            ),
        );
        if let Some(route) = route {
            answer.insert("route".into(), Value::string(route.to_string()));
        }
    }
    if let Some(rejections) = response.rejections.as_ref().filter(|r| !r.is_empty()) {
        answer.insert("rejections".into(), serialized("the step's rejections", rejections)?);
    }
    if let Some(access) = access {
        answer.insert("access".into(), serialized("the page's access verdict", access)?);
    }
    Ok(Value::object(answer))
}

fn host_ask_rows(response: &EventResponse) -> Vec<Value> {
    response
        .client_effects_by_trait
        .iter()
        .flatten()
        .filter_map(|step| match &step.effect {
            ClientEffect::HostAsk {
                op,
                args,
                completion,
            } => Some(Value::record([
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
        .collect()
}

fn emitted_rows(response: &EventResponse) -> Vec<Value> {
    response
        .emitted_events
        .iter()
        .map(|e| {
            let mut fields = ValueMap::from_iter([
                ("event".into(), Value::string(e.event.clone())),
                ("payload".into(), e.payload.clone().unwrap_or(Value::Null)),
            ]);
            if e.external == Some(true) {
                fields.insert("external".into(), Value::Bool(true));
            }
            Value::object(fields)
        })
        .collect()
}

fn outcome_rows(kernel: &RuntimeKernel, outcomes: &[(String, ProcessEventResult)]) -> Vec<Value> {
    let owners = kernel.outcome_owners(outcomes);
    outcomes
        .iter()
        .zip(owners.iter())
        .map(|((trait_name, result), step)| {
            let mut fields = ValueMap::from_iter([
                ("trait".into(), Value::string(trait_name.clone())),
                (
                    "event".into(),
                    result
                        .event
                        .clone()
                        .map(Value::string)
                        .unwrap_or(Value::Null),
                ),
                ("from".into(), Value::string(result.previous_state.clone())),
                ("to".into(), Value::string(result.new_state.clone())),
                ("fired".into(), Value::Bool(result.executed)),
                ("owner".into(), Value::string(step.owner.as_str())),
                ("crossing".into(), Value::Bool(step.crossing)),
            ]);
            if let Some(cost) = result.cost {
                fields.insert("cost".into(), cost_record(&cost, &result.notices));
            }
            Value::object(fields)
        })
        .collect()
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
        for entity in orbital.entity_refs_mut() {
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

/// The one unstarted tick pass of a guest: dropped as the pass starts, or with a message that never runs.
struct PassQueued(Arc<std::sync::atomic::AtomicBool>);

impl Drop for PassQueued {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// One tick pass of a hosted guest, run in the guest's own turn: what it painted, `Null` when it painted nothing.
fn paint_pass(session: &GuestSession, host: &dyn super::guest_hosting::GuestHost, handle: &str) -> Result<Value, String> {
    let moved = host.tick_pass()?;
    let mut outcomes = std::mem::take(&mut *session.outbox.lock());
    outcomes.extend(moved);
    let dispatches = host.take_host_dispatches();
    let runs = host.take_parked_runs();
    if outcomes.is_empty() && dispatches.is_empty() && runs.is_empty() {
        return Ok(Value::Null);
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
        &embedded,
        Stepped { outcomes: &outcomes, seed_trait: &seed_trait, event: "" },
        AnswerContext { guest: Some(handle), rerenders: &rerenders, ..Default::default() },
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
        return Ok(Value::Null);
    }
    Ok(answer)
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
/// guest's own kernel through its mailbox.
enum Mounter {
    Host(Arc<dyn super::guest_hosting::GuestHost>),
    Kernel(Arc<RuntimeKernel>),
}

impl Mounter {
    fn mount_later(&self, route: Option<&str>, crumb: Option<&str>, seeds: &[MountSeed], payload: Value, done: super::guest_hosting::MountDone) {
        match self {
            Mounter::Host(host) => {
                let guest = host.kernel();
                host.mount_later(route, crumb, seeds, payload, Box::new(move |mounted| in_guest(&guest, move |_| done(mounted))));
            }
            Mounter::Kernel(kernel) => {
                let mount = super::viewer_dispatch::RouteMount { route: route.map(str::to_string), crumb: crumb.map(str::to_string), seeds: seeds.to_vec(), entity_id: None, payload, locale: None };
                let guest = Arc::clone(kernel);
                kernel
                    .post_route_mount(&kernel.program_turn(), mount, None, None, PostTo::Guest { calls_back: false })
                    .when_ready(move |mounted| in_guest(&guest, move |_| done(mounted.map_err(|e| e.to_string()))));
            }
        }
    }
}

/// The route mount's payload, with the seeds declared as mounted: the guest declares what it mounts, as a browser kernel
/// does, so a delivery to a page trait waits for its lifecycle event (EXEC-SEED-2).
fn mount_payload(guest: &crate::kernel::Turn<'_>, route: Option<&str>, seeds: &[MountSeed]) -> Value {
    let payload = route.map_or(Value::Null, |route| guest.kernel().route_mount_payload(route));
    guest.mount_traits(seeds.iter().map(|seed| seed.r#trait.clone()));
    payload
}

fn mount_failure(op: &str, route: Option<&str>, error: String) -> AgentPortFailure {
    failure(format!("{op}: mounting {}: {error}", route.unwrap_or_default()))
}

/// The `seeds` of an answer whose page was not mounted.
fn seed_rows(seeds: &[MountSeed]) -> Vec<Value> {
    seeds
        .iter()
        .map(|seed| {
            Value::object(ValueMap::from_iter([
                ("trait".to_string().into(), Value::string(seed.r#trait.clone())),
                ("event".to_string().into(), Value::string(seed.event.as_str())),
            ]))
        })
        .collect()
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

/// One `program/navigate`: what it was asked, for the work that prepares the page and mounts it.
struct Navigation {
    session: GuestSession,
    handle: String,
    route: String,
    rows: Option<Value>,
    remount: bool,
    mount: bool,
    crumb: Option<String>,
    now: Option<f64>,
}

/// A remount enters the page afresh: each of its mounted traits starts again from its initial state with no
/// frame, so its lifecycle event is the one it handles there.
fn restart_mounted_traits(session: &GuestSession, route: &str) -> Result<(), AgentPortFailure> {
    let guest = &session.kernel;
    let traits = guest.program_turn()
        .page_circuit(None, Some(route))
        .map_err(|e| failure(format!("program/navigate: {e}")))?
        .traits;
    let held = session.route.read();
    for name in traits.iter().filter(|name| held.mounted.contains(*name)) {
        let state = guest
            .get_initial_state(name)
            .ok_or_else(|| failure(format!("program/navigate: trait {name} has no initial state")))?;
        guest.program_turn().restore_trait(
            name,
            None,
            super::TraitSnapshot {
                state,
                entity: Value::Null,
            },
        );
    }
    Ok(())
}

impl Navigation {
    fn start(self, mounter: Mounter, done: super::guest_hosting::GuestLegDone) {
        match self.opened(mounter) {
            Ok(opened) => opened.start(done),
            Err(refused) => done(Err(guest_failed(refused))),
        }
    }

    fn opened(self, mounter: Mounter) -> Result<Opened, AgentPortFailure> {
        let Navigation { session, handle, route, rows, remount, mount, crumb, now } = self;
        let guest = &session.kernel;
        guest
            .ensure_route_loaded(&route)
            .map_err(|e| failure(format!("program/navigate: {e}")))?;
        if let Some(rows) = &rows {
            seed_guest_rows(guest, rows, "program/navigate")?;
        }
        if remount {
            restart_mounted_traits(&session, &route)?;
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
            return guest_answer(
                guest,
                &std::collections::HashMap::new(),
                &embedded,
                Stepped { outcomes: &[], seed_trait: "", event: "INIT" },
                AnswerContext { guest: Some(&handle), page: Some((&[], None)), access: Some(&access), ..Default::default() },
            )
            .map(Opened::Answer);
        }
        let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
        let fresh: Vec<MountSeed> = {
            let held = session.route.read();
            routed
                .into_iter()
                .filter(|seed| remount || !held.mounted.contains(&seed.r#trait))
                .collect()
        };
        let (mounting, mount_route, mount_seeds_of) = (Arc::clone(&session.kernel), resolved.clone(), fresh.clone());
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
            let mut answer = guest_answer(
                guest,
                &orbitals,
                &embedded,
                Stepped { outcomes: &outcomes, seed_trait: &seed_trait, event: "INIT" },
                AnswerContext { guest: Some(&handle), page: Some((&page, resolved.as_deref())), access: Some(&access), ..Default::default() },
            )?;
            if let (false, Value::Object(fields)) = (mount, &mut answer) {
                let unmounted = seed_rows(&fresh);
                fields.insert("seeds".into(), Value::array(unmounted));
            }
            Ok(answer)
        };
        if !mount {
            return answer_mounted(Vec::new()).map(Opened::Answer);
        }
        let payload = mount_payload(&mounting.program_turn(), mount_route.as_deref(), &mount_seeds_of);
        Ok(Opened::Mounting { mounter, route: mount_route, crumb, seeds: mount_seeds_of, payload, op: "program/navigate", then: Box::new(answer_mounted) })
    }
}

impl Opened {
    /// The answer through `done`: the mount lands through its mounter's later form, and no thread waits on it.
    fn start(self, done: super::guest_hosting::GuestLegDone) {
        match self {
            Opened::Answer(answer) => done(Ok(answer)),
            Opened::Mounting { mounter, route, crumb, seeds, payload, op, then } => {
                let named = route.clone();
                let done = owed(done);
                mounter.mount_later(
                    route.as_deref(),
                    crumb.as_deref(),
                    &seeds,
                    payload,
                    Box::new(move |mounted| done(mounted.map_err(|e| mount_failure(op, named.as_deref(), e)).and_then(then).map_err(guest_failed))),
                );
            }
        }
    }
}

/// The part of an open that reads and writes the guest.
type OpenBody = Box<dyn FnOnce() -> Result<Opened, AgentPortFailure> + Send>;

fn open_in_guest(guest: &Arc<RuntimeKernel>, body: OpenBody, done: super::guest_hosting::GuestLegDone) {
    let done = owed(done);
    in_guest(guest, move |_| match body() {
        Ok(opened) => opened.start(done),
        Err(refused) => done(Err(guest_failed(refused))),
    });
}

/// What `program/open` asked of a client-role guest.
struct ClientOpen {
    holds: bool,
    route: Option<String>,
    client_id: String,
}

impl ClientOpen {
    fn parse(options: Option<&ValueMap>) -> Result<Self, AgentPortFailure> {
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
        let route = route_option(option("route"), "program/open:")?;
        let client_id = match option("clientId") {
            None => "client".to_string(),
            Some(Value::String(id)) if !id.is_empty() => id.to_string(),
            Some(_) => return Err(invalid("program/open: `clientId` is non-empty text".to_string())),
        };
        Ok(Self { holds, route, client_id })
    }
}

/// The program a client-role guest opens: one resolved program, given whole or as the digest of a held one.
fn client_guest_schema(program: &Value) -> Result<OrbitalSchema, AgentPortFailure> {
    let invalid = |message: String| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, message);
    let held_form = match program {
        Value::Object(fields) if fields.len() == 1 => fields.get("digest"),
        _ => None,
    };
    Ok(if let Some(digest) = held_form {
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
    })
}

fn client_guest_session(
    embedded: Arc<crate::embed::EmbeddedKernel>,
    kernel: &Arc<RuntimeKernel>,
    holds: bool,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    embeds: &std::collections::HashSet<String>,
    seeds: &[MountSeed],
) -> GuestSession {
    GuestSession {
        kernel: Arc::clone(kernel),
        source: Some(Arc::clone(embedded.entities())),
        host: None,
        grants: None,
        opener_session,
        owner,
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
        painted: Arc::default(),
        pass_queued: Arc::default(),
        snapshots: Arc::default(),
        log_tags: None,
        client: Some(ClientGuest { embedded, holds }),
        host_viewer: None,
    }
}

fn add_client_role_fields(fields: &mut ValueMap, turn: &crate::kernel::Turn<'_>, seeds: &[MountSeed], resolved: Option<String>) -> Result<(), AgentPortFailure> {
    let seeds = seed_rows(seeds);
    fields.insert("role".into(), Value::string("client"));
    fields.insert("states".into(), client_states(turn)?);
    fields.insert("seeds".into(), Value::array(seeds));
    fields.insert("route".into(), resolved.map_or(Value::Null, Value::string));
    fields.insert("framesProtocol".into(), Value::Int(i64::from(crate::kernel::FRAMES_PROTOCOL_LOG)));
    Ok(())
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

fn serve_option(value: Option<&Value>, test_hosts: bool) -> Result<bool, AgentPortFailure> {
    let serve = match value {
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
    Ok(serve)
}

fn log_option(value: Option<&Value>) -> Result<Option<serde_json::Map<String, serde_json::Value>>, AgentPortFailure> {
    let log_tags = match value {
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
    Ok(log_tags)
}

fn client_kernel_option(value: Option<&Value>, lolo: bool) -> Result<Option<(orbital_core_base::schema::DispatchKernel, Option<Value>)>, AgentPortFailure> {
    let client_kernel = match value {
        None | Some(Value::Null) => None,
        Some(named) if lolo => Some((
            orbital_core_base::json_value::from_json_value::<orbital_core_base::schema::DispatchKernel>(&orbital_core_base::json_value::value_to_json(named))
                .map_err(|e| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, format!("program/open: `clientKernel` is {{ trait, mount, program? }}: {e}")))?,
            named.get("program").filter(|program| !matches!(program, Value::Null)).cloned(),
        )),
        Some(_) => return Err(invalid("program/open: `clientKernel` names the .lolo kernel a client program dispatches through; it needs kernel: \"lolo\"")),
    };
    Ok(client_kernel)
}

fn withhold_option(value: Option<&Value>) -> Result<Vec<GuestWithhold>, AgentPortFailure> {
    let withhold_refusal = "program/open: `withhold` is a list of \"listen\" and \"self-signal\"";
    let withhold = match value {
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
    Ok(withhold)
}

fn env_option(value: Option<&Value>) -> Result<Vec<(String, Option<String>)>, AgentPortFailure> {
    let env = match value {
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
    Ok(env)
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
        let serve = serve_option(get("serve"), test_hosts)?;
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
        let flag = |name: &str| flag_option(get(name), "program/open", name, |m| invalid(&m));
        let split = flag("split")?.unwrap_or(false);
        let client = flag("client")?.unwrap_or(true);
        if !client && !split {
            return Err(invalid("program/open: `client: false` withholds a split guest's client program; it needs `split: true`"));
        }
        let mount = flag("mount")?.unwrap_or(true);
        let log_tags = log_option(get("log"))?;
        let draw_seed = draw_seed_option(get("drawSeed"))?;
        let lolo = match get("kernel") {
            None | Some(Value::Null) => false,
            Some(Value::String(kernel)) if kernel.as_str() == "native" => false,
            Some(Value::String(kernel)) if kernel.as_str() == "lolo" => true,
            Some(_) => return Err(invalid("program/open: `kernel` is \"native\" or \"lolo\"")),
        };
        let client_kernel = client_kernel_option(get("clientKernel"), lolo)?;
        let seed_writer = match get("seed") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) if !name.as_str().is_empty() => Some(name.to_string()),
            Some(_) => return Err(invalid("program/open: `seed` names the guest's seed-writer trait")),
        };
        let local = flag("local")?.unwrap_or(false);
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
        let withhold = withhold_option(get("withhold"))?;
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
        let env = env_option(get("env"))?;
        let route = route_option(get("route"), "program/open:")?;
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
    /// legs carry, and a dispatch's `seedRow` the row its seed held before it ran. The work
    /// answers once the guest's own messages have run: the asking turn parks on it (EXEC-CONC-7).
    #[cfg(feature = "std")]
    fn client_guest_work(&self, session: &GuestSession, client: &ClientGuest, args: &[Value]) -> Result<crate::resumable::GuestWorkLaterFn, AgentPortFailure> {
        let option = |name: &str| match args.get(2) {
            Some(Value::Object(options)) => options.get(name).filter(|v| !matches!(v, Value::Null)).cloned(),
            _ => None,
        };
        let embedded = Arc::clone(&client.embedded);
        let holds = client.holds;
        let given = program_payload(args)?;
        let payload = self.copy_into(session, &given)?;
        match args.first() {
            Some(Value::String(address)) if address.is_empty() => {
                let mount = option("mount").ok_or_else(|| failure("program/dispatch: a client-role guest's \"\" dispatch is a mount: name `mount`, a list of { trait, event }"))?;
                let seeds: Vec<MountSeed> = from_json_value(&value_to_json(&mount))
                    .map_err(|e| failure(format!("program/dispatch: `mount` is a list of {{ trait, event }}: {e}")))?;
                let route = route_option(option("route").as_ref(), "program/dispatch:")?;
                let crumb = crumb_option(option("crumb").as_ref(), "program/dispatch")?;
                crumb_needs_route(crumb.as_deref(), route.as_deref(), "a mount")?;
                Ok(Box::new(move |done| {
                    let done = owed(done);
                    let planning = Arc::clone(&embedded);
                    embedded.dispatch_route_mount_later(
                        route.as_deref(),
                        crumb.as_deref(),
                        &seeds,
                        None,
                        payload,
                        Box::new(move |wire| {
                            let answered = wire
                                .map_err(|e| failure(format!("program/dispatch: {e}")))
                                .and_then(|wire| client_mount_answer(&planning, holds, wire))
                                .and_then(|parts| client_answer(&planning, parts));
                            done(answered.map_err(guest_failed))
                        }),
                    );
                }))
            }
            Some(Value::String(address)) => {
                let Some((Some(trait_name), event)) = parse_address(address.as_str()) else {
                    return Err(failure(format!("program/dispatch: a client-role guest's address is `Trait.EVENT`, not '{}'", address.as_str())));
                };
                let (trait_name, event) = (trait_name.to_string(), event.to_string());
                let orbital = embedded.owning_orbital(&trait_name).map_err(|e| failure(format!("program/dispatch: {e}")))?;
                let route = Arc::clone(&session.route);
                Ok(Box::new(move |done| {
                    let done = owed(done);
                    in_guest(&embedded.kernel_arc(), move |turn| {
                        let seed_row = turn.snapshot_trait(&trait_name, None).entity;
                        let step = ClientStep { route, orbital: orbital.clone(), trait_name: trait_name.clone(), event: event.clone(), seed_row };
                        let planning = Arc::clone(&embedded);
                        embedded.kernel_arc().dispatch_with_server_leg_later(
                            super::ClientFire { orbital: &orbital, trait_name: &trait_name, entity_id: None, event: &event, payload, client_id: Some(embedded.client_id()) },
                            Box::new(move |dispatch| {
                                let answered = dispatch
                                    .map_err(|e| failure(format!("program/dispatch: {e}")))
                                    .and_then(|dispatch| client_dispatch_answer(&planning, holds, step, dispatch))
                                    .and_then(|parts| client_answer(&planning, parts));
                                done(answered.map_err(guest_failed))
                            }),
                        );
                    });
                }))
            }
            _ => Err(failure("program/dispatch: a client-role guest's address is `Trait.EVENT`, or \"\" for a mount")),
        }
    }

    #[cfg(not(feature = "std"))]
    fn client_guest_work(&self, _: &GuestSession, _: &ClientGuest, _: &[Value]) -> Result<crate::resumable::GuestWorkLaterFn, AgentPortFailure> {
        Err(failure("program/dispatch: a client-role guest plans legs for a host topology, and this build carries no client host"))
    }

    /// The kernel the open guest `handle` runs on, for a host or test that sends it messages of its own.
    pub fn guest_kernel(&self, handle: &str) -> Option<Arc<RuntimeKernel>> {
        self.guests.read().get(handle).map(|session| Arc::clone(&session.kernel))
    }


}

type HandedArenas = Vec<(i64, Arc<super::mem_table::SharedArena>)>;

/// An `env` entry needs grants of the opener that cover its name.
fn check_open_env(env: &[(String, Option<String>)], opener_held: Option<&OsGrants>) -> Result<(), AgentPortFailure> {
    if env.is_empty() {
        return Ok(());
    }
    let held = opener_held.ok_or_else(|| {
        failure("program/open: `env` needs the guest grant `declared` or `grants`")
    })?;
    if let Some((name, _)) = env.iter().find(|(name, _)| !open_refusals(held, None, &[name.as_str()]).is_empty()) {
        return Err(failure(format!(
            "program/open: `env` names {name}, which the opener holds no grant for"
        )));
    }
    Ok(())
}

/// The options that need a guest in this kernel, or a host of its own.
fn check_guest_hosting(hosted: bool, budgeted: bool, serve: bool, split: bool) -> Result<(), AgentPortFailure> {
    if budgeted && hosted {
        return Err(failure("program/open: `stepBudget` is for a guest that runs in this kernel; a hosted guest's budget is its host's"));
    }
    if serve && hosted {
        return Err(failure("program/open: a served guest runs in this kernel; a hosted guest's owners are its host's"));
    }
    if split && !hosted {
        return Err(guest_refusal(
            orbital_core_base::os::OsErrorKind::Unsupported,
            "program/open: a split guest needs a host that offers guest hosting; this one runs guests in its own kernel",
        ));
    }
    Ok(())
}

/// Whether the guest gets the program port: asked outright, or declared by its program and held by its opener.
fn gets_program_port(schema: &OrbitalSchema, give_program: bool, program_if_declared: bool, opener_held: Option<&OsGrants>) -> Result<bool, AgentPortFailure> {
    let declares_program = schema.os_grants.as_ref().is_some_and(|grants| grants.kernel_allows(KernelKind::Program, None));
    if program_if_declared && declares_program && !opener_held.is_some_and(|held| held.kernel_allows(KernelKind::Program, None)) {
        return Err(guest_refusal(
            orbital_core_base::os::OsErrorKind::Denied,
            "program/open: the guest declares `kernel: guest [program]`, which needs the opener's grant kernel: { \"guest\": [spawn, program] }",
        ));
    }
    Ok(give_program || (program_if_declared && declares_program))
}

/// Where the opened guest reads its lazy programs.
fn lazy_from(
    schema: &OrbitalSchema,
    carried: Option<std::collections::HashMap<String, OrbitalSchema>>,
    lazy_behavior: Option<(String, bool)>,
    opened_from: Option<String>,
    hosting: Option<&Arc<dyn super::guest_hosting::GuestHosting>>,
) -> Result<LazyFrom, AgentPortFailure> {
    Ok(match (carried, lazy_behavior, hosting) {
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
    })
}

/// The client program a split guest's viewer runs, with the `.lolo` kernel it dispatches through when one was named.
fn split_client_program(schema: &OrbitalSchema, client_kernel: Option<&(orbital_core_base::schema::DispatchKernel, Option<Value>)>) -> Result<Value, AgentPortFailure> {
    let mut client = client_program_of(schema)?;
    if let Some((kernel, program)) = client_kernel {
        if let Some(program) = program {
            with_client_kernel(&mut client, program).map_err(|e| guest_refusal(orbital_core_base::os::OsErrorKind::Invalid, format!("program/open: `clientKernel.program`: {e}")))?;
        }
        if let Value::Object(fields) = &mut client {
            let kernel = orbital_core_base::value_serialize::to_canonical_value(kernel)
                .map_err(|e| failure(format!("program/open: `clientKernel` does not serialize: {e}")))?;
            fields.insert("dispatchKernel".into(), kernel);
        }
    }
    Ok(client)
}

/// What `program/open` took from its options and its opener, to make the guest's kernel once the program is read.
struct GuestBuild {
    hosting: Option<Arc<dyn super::guest_hosting::GuestHosting>>,
    integrations: GuestIntegrations,
    cwd: Option<String>,
    env: Vec<(String, Option<String>)>,
    give_program: bool,
    program_if_declared: bool,
    split: bool,
    give_client: bool,
    lolo: bool,
    keep_declared: bool,
    withhold: Vec<GuestWithhold>,
    granted: Option<OsGrants>,
    opener_held: Option<OsGrants>,
    opener_egress: Vec<String>,
    guest_seq: Arc<std::sync::atomic::AtomicU64>,
    opener: Arc<RuntimeKernel>,
    step_budget: u64,
    opener_clock: Option<crate::config::DispatchClock>,
    serve: bool,
    cost_meter: Option<Arc<dyn orbital_core_base::cost::CostMeter>>,
    local: bool,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    draw_seed: Option<String>,
    client_kernel: Option<(orbital_core_base::schema::DispatchKernel, Option<Value>)>,
    seed_writer: Option<String>,
    rows: Option<Value>,
    handed: HandedArenas,
    route: Option<String>,
    mount: bool,
    asker_now: Option<f64>,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    guests: Arc<RwLock<std::collections::HashMap<String, GuestSession>>>,
    lives: Arc<super::session_life::SessionLives>,
    settler: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// A guest's kernel, with the rows it holds when the opener's kernel runs it.
type GuestKernelRows = (Arc<RuntimeKernel>, Option<Arc<InMemoryEntityCache>>);

impl GuestBuild {
    /// The guest's kernel with `schema` registered, and the rest of the open to run as its message.
    fn build(
        self,
        mut schema: OrbitalSchema,
        carried: Option<std::collections::HashMap<String, OrbitalSchema>>,
        lazy_behavior: Option<(String, bool)>,
        opened_from: Option<String>,
    ) -> Result<(Arc<RuntimeKernel>, OpenBody), AgentPortFailure> {
        let _log_tags = self.log_tags.clone().map(orbital_core_base::logging::log_tags);
        let give_program = gets_program_port(&schema, self.give_program, self.program_if_declared, self.opener_held.as_ref())?;
        let host = self.open_host(give_program)?;
        let prepare = GuestPrepare {
            mock: self.integrations == GuestIntegrations::Mock,
            apply_grants: self.granted.is_some() || host.is_some(),
            keep_declared: self.keep_declared,
            live: self.integrations == GuestIntegrations::Live,
            opener_held: self.opener_held.clone(),
            opener_egress: Some(self.opener_egress.clone()),
            granted: self.granted.clone(),
            withhold: self.withhold.clone(),
        };
        prepare.apply(&mut schema);
        let from = lazy_from(&schema, carried, lazy_behavior, opened_from, self.hosting.as_ref())?;
        let has_lazy = !matches!(from, LazyFrom::None);
        let lazy = Arc::new(GuestLazy {
            from,
            prepare,
            read: orbital_core_base::sync::Mutex::new(Default::default()),
        });
        let handle = format!("guest-{}", self.guest_seq.fetch_add(1, Ordering::SeqCst) + 1);
        let (guest, source) = self.guest_kernel_for(host.as_ref(), &handle)?;
        let client = match self.split && self.give_client {
            false => None,
            true => Some(split_client_program(&schema, self.client_kernel.as_ref())?),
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
        let opening_guest = Arc::clone(&guest);
        let boot = GuestBoot {
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted: self.granted,
            split: self.split,
            own_stream_only: self.split && !self.give_client,
            log_tags: self.log_tags,
            seed_writer: self.seed_writer,
            rows: self.rows,
            handed: self.handed,
            route: self.route,
            mount: self.mount,
            asker_now: self.asker_now,
            opener_session: self.opener_session,
            owner: self.owner,
            guests: self.guests,
            lives: self.lives,
            settler: self.settler,
        };
        // The guest's kernel may be live already (a host's), so the rest of the open is a message of its process.
        Ok((opening_guest, Box::new(move || boot.run())))
    }

    /// The host a hosted guest runs under, set to report its completions and to be driven as asked.
    fn open_host(&self, give_program: bool) -> Result<Option<Arc<dyn super::guest_hosting::GuestHost>>, AgentPortFailure> {
        let host = self
            .hosting
            .as_ref()
            .map(|hosting| hosting.open(self.integrations, self.cwd.as_deref(), &self.env, give_program));
        let own_stream_only = self.split && !self.give_client;
        if let Some(host) = host.as_ref().filter(|_| !own_stream_only) {
            host.report_completions();
        }
        if self.lolo {
            if let Some(host) = &host {
                host.drive_by_lolo().map_err(|refused| guest_refusal(orbital_core_base::os::OsErrorKind::Unsupported, format!("program/open: {refused}")))?;
            }
        }
        Ok(host)
    }

    /// The host's kernel, or one of this kernel's own over in-memory rows, settled as `handle`'s.
    fn guest_kernel_for(&self, host: Option<&Arc<dyn super::guest_hosting::GuestHost>>, handle: &str) -> Result<GuestKernelRows, AgentPortFailure> {
        let (guest, source) = match host {
            Some(host) => {
                let guest = host.kernel();
                serve_hosted_by_opener(&guest, &self.opener, handle).map_err(|e| failure(format!("program/open: {e}")))?;
                (guest, None)
            }
            None => {
                let source = Arc::new(InMemoryEntityCache::new());
                let guest = RuntimeKernel::new(
                    RuntimeEnvironment::Server,
                    source.clone(),
                    KernelConfig {
                        runtime_rows_in_kernel: true,
                        step_budget: self.step_budget,
                        clock: self.opener_clock.clone(),
                        ..KernelConfig::default()
                    },
                );
                guest.serve_as_guest_of(&self.opener, handle).map_err(|e| failure(format!("program/open: {e}")))?;
                if self.serve {
                    guest.owner_pool().record.turn_on();
                }
                guest.set_cost_meter(self.cost_meter.clone());
                guest.io.set_no_port_host();
                if self.local && !self.env.is_empty() {
                    guest.set_direct_os(Some(Arc::new(LocalGuestEnv::of(&self.env))));
                }
                (guest, Some(source))
            }
        };
        guest.settings.ends_with_opener.store(true, std::sync::atomic::Ordering::Relaxed);
        guest.set_runs_client_traits(!self.split);
        if self.lolo {
            guest.hold_mail_for_opener();
        }
        guest.set_log_tags(self.log_tags.clone());
        if let Some(seed) = &self.draw_seed {
            guest.seed_draws(seed);
        }
        Ok((guest, source))
    }
}

/// A registered guest still to be seeded, mounted and listed: the part of its open that runs as its own message.
struct GuestBoot {
    handle: String,
    guest: Arc<RuntimeKernel>,
    source: Option<Arc<InMemoryEntityCache>>,
    host: Option<Arc<dyn super::guest_hosting::GuestHost>>,
    lazy: Arc<GuestLazy>,
    client: Option<Value>,
    client_islands: Option<Value>,
    granted: Option<OsGrants>,
    split: bool,
    own_stream_only: bool,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    seed_writer: Option<String>,
    rows: Option<Value>,
    handed: HandedArenas,
    route: Option<String>,
    mount: bool,
    asker_now: Option<f64>,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    guests: Arc<RwLock<std::collections::HashMap<String, GuestSession>>>,
    lives: Arc<super::session_life::SessionLives>,
    settler: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Names the seed writer, stores the asked rows and takes the handed arenas, before anything mounts.
fn seed_opened_guest(guest: &RuntimeKernel, seed_writer: Option<String>, rows: Option<&Value>, handed: HandedArenas) -> Result<Vec<(i64, Value)>, AgentPortFailure> {
    if let Some(name) = seed_writer {
        if !guest.program().trait_definitions.contains_key(&name) {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Invalid,
                format!("program/open: `seed` names `{name}`, which is not a trait of the program"),
            ));
        }
        guest.set_seed_writer(Some(name));
    }
    if let Some(rows) = rows {
        seed_guest_rows(guest, rows, "program/open")?;
    }
    let mut arenas = Vec::with_capacity(handed.len());
    for (id, shared) in handed {
        let handle = guest
            .adopt_shared_arena(shared)
            .map_err(|e| guest_refusal(e.kind, e.message))?;
        arenas.push((id, handle));
    }
    Ok(arenas)
}

impl GuestBoot {
    fn run(self) -> Result<Opened, AgentPortFailure> {
        let Self {
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted,
            split,
            own_stream_only,
            log_tags,
            seed_writer,
            rows,
            handed,
            route,
            mount,
            asker_now,
            opener_session,
            owner,
            guests,
            lives,
            settler,
        } = self;
        let _log_tags = log_tags.clone().map(orbital_core_base::logging::log_tags);
        let arenas = seed_opened_guest(&guest, seed_writer, rows.as_ref(), handed)?;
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
        let (stamp, later) = {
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
                true => (stamp, Some((mounter, mount_payload(&opening, resolved.as_deref(), &seeds)))),
                false => (stamp, None),
            }
        };
        let (later_route, later_seeds) = (resolved.clone(), seeds.clone());
        let opened = OpenedGuest {
            stamp,
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted,
            split,
            own_stream_only,
            log_tags,
            mount,
            opener_session,
            owner,
            guests,
            lives,
            settler,
            arenas,
            seeds,
            page,
            resolved,
            embedded,
            access,
        };
        match later {
            Some((mounter, payload)) => Ok(Opened::Mounting {
                mounter,
                route: later_route,
                crumb: None,
                seeds: later_seeds,
                payload,
                op: "program/open",
                then: Box::new(move |outcomes| opened.answer(outcomes)),
            }),
            None => opened.answer(Vec::new()).map(Opened::Answer),
        }
    }
}

/// A guest whose mount has been planned: listed and answered once it has run.
struct OpenedGuest {
    stamp: Option<super::dispatch_scope::DispatchStamp>,
    handle: String,
    guest: Arc<RuntimeKernel>,
    source: Option<Arc<InMemoryEntityCache>>,
    host: Option<Arc<dyn super::guest_hosting::GuestHost>>,
    lazy: Arc<GuestLazy>,
    client: Option<Value>,
    client_islands: Option<Value>,
    granted: Option<OsGrants>,
    split: bool,
    own_stream_only: bool,
    log_tags: Option<serde_json::Map<String, serde_json::Value>>,
    mount: bool,
    opener_session: Option<String>,
    owner: super::dispatch_scope::ProcessId,
    guests: Arc<RwLock<std::collections::HashMap<String, GuestSession>>>,
    lives: Arc<super::session_life::SessionLives>,
    settler: Option<Arc<dyn Fn() + Send + Sync>>,
    arenas: Vec<(i64, Value)>,
    seeds: Vec<MountSeed>,
    page: Vec<String>,
    resolved: Option<String>,
    embedded: std::collections::HashSet<String>,
    access: super::page_circuit::PageAccessVerdict,
}

impl OpenedGuest {
    fn answer(self, outcomes: crate::resumable::DispatchOutcomes) -> Result<Value, AgentPortFailure> {
        let Self {
            stamp,
            handle,
            guest,
            source,
            host,
            lazy,
            client,
            client_islands,
            granted,
            split,
            own_stream_only,
            log_tags,
            mount,
            opener_session,
            owner,
            guests,
            lives,
            settler,
            arenas,
            seeds,
            page,
            resolved,
            embedded,
            access,
        } = self;
        let _stamp = stamp;
        if !split {
            view_page(&guest, &page, &embedded);
        }
        let orbitals = painter_orbitals(&guest, &outcomes);
        let mounted = seeds.iter().map(|s| s.r#trait.clone()).collect();
        let opened_kernel = guest.clone();
        let session = GuestSession {
            kernel: guest,
            source,
            host,
            grants: granted,
            opener_session,
            owner,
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
            painted: Arc::default(),
            pass_queued: Arc::default(),
            snapshots: Arc::default(),
            log_tags,
            client: None,
            host_viewer: None,
        };
        list_opened_guest(&guests, &lives, &handle, session, &opened_kernel);
        let seed_trait = seeds.first().map(|s| s.r#trait.clone()).unwrap_or_default();
        let mut answer = guest_answer(
            &opened_kernel,
            &orbitals,
            &embedded,
            Stepped { outcomes: &outcomes, seed_trait: &seed_trait, event: "INIT" },
            AnswerContext { guest: Some(&handle), page: Some((&page, resolved.as_deref())), access: Some(&access), ..Default::default() },
        )?;
        if let Value::Object(fields) = &mut answer {
            add_opened_fields(fields, &opened_kernel, client.map(|client| (client, client_islands)), split, (!mount).then_some((seeds.as_slice(), resolved)))?;
        }
        if let Some(settle) = settler {
            settle();
        }
        Ok(answer)
    }
}

/// The fields a guest's open answers beyond its step: its client program, the traits a split client runs, and unmounted seeds.
fn add_opened_fields(
    fields: &mut ValueMap,
    guest: &RuntimeKernel,
    client: Option<(Value, Option<Value>)>,
    split: bool,
    unmounted: Option<(&[MountSeed], Option<String>)>,
) -> Result<(), AgentPortFailure> {
    if let Some((client, client_islands)) = client {
        add_client_fields(fields, client, client_islands)?;
    }
    if split {
        let mut runs: Vec<String> = guest.browser_run_traits().into_iter().collect();
        runs.sort();
        fields.insert("browserRuns".into(), Value::array(runs.into_iter().map(Value::string).collect::<Vec<_>>()));
    }
    if let Some((seeds, route)) = unmounted {
        fields.insert("seeds".into(), Value::array(seed_rows(seeds)));
        fields.insert("route".into(), route.map_or(Value::Null, Value::string));
    }
    Ok(())
}

/// Links the guest to its owner, lists it under `handle` and starts a hosted guest's clock.
fn list_opened_guest(
    guests: &Arc<RwLock<std::collections::HashMap<String, GuestSession>>>,
    lives: &super::session_life::SessionLives,
    handle: &str,
    session: GuestSession,
    kernel: &Arc<RuntimeKernel>,
) {
    // Every hosted guest's kernel keeps its own clock, split or not: no viewer pass runs its ticks.
    let ticker = match &session.host {
        Some(host) => Some((Arc::clone(host), Arc::clone(&session.viewer_ticked_ms), Arc::clone(&session.outbox))),
        _ => None,
    };
    lives.link_guest(&session.owner, handle);
    guests.write().insert(handle.to_string(), session);
    if let Some((host, viewer_ticked_ms, outbox)) = ticker {
        keep_guest_clock(kernel, Arc::downgrade(guests), handle.to_string(), &host, viewer_ticked_ms, outbox);
    }
}

/// The client program a split guest's viewer loads, its digest and its compiled islands.
fn add_client_fields(fields: &mut ValueMap, client: Value, client_islands: Option<Value>) -> Result<(), AgentPortFailure> {
    let document = orbital_core_base::intern::scope(|| orbital_core_base::value_deserialize::from_value::<OrbitalSchema>(&client))
        .map_err(|e| failure(format!("program/open: the client program: {e}")))?;
    let digest = orbital_core_base::program_ref::ProgramDigest::of(&document).map_err(|e| failure(format!("program/open: {e}")))?;
    fields.insert("clientDigest".into(), Value::string(digest.to_hex()));
    if let Some(islands) = client_islands.filter(|islands| !matches!(islands, Value::Null)) {
        fields.insert("islands".into(), islands);
    }
    fields.insert("client".into(), client);
    Ok(())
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
        let name = guest_handle(handle, op)?;
        let session = self
            .kernel().guests
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| {
                guest_refusal(
                    orbital_core_base::os::OsErrorKind::Closed,
                    format!("{op}: no open guest '{name}' (it was never opened or is closed)"),
                )
            })?;
        let caller = self.thread_session();
        if caller.as_deref() != session.opener_session.as_deref() {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                format!("{op}: guest '{name}' belongs to the session that opened it (EXEC-CONC-7)"),
            ));
        }
        Ok(session)
    }

    /// The grants the calling orbital holds, after checking they let it give a guest its own lane or host ports.
    fn may_spawn_guest(&self, op: &str) -> Result<OsGrants, AgentPortFailure> {
        let (asker, _) = self.caller_position();
        let held = self
            .kernel().program()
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
        let opener_clock = self.kernel().config.clock.clone();
        let program = args
            .first()
            .ok_or_else(|| failure("program/open: name the program to open"))?;
        let options = match args.get(1) {
            Some(Value::Object(options)) => Some(&**options),
            _ => None,
        };
        let spec = match GuestSpec::parse(program, options, self.kernel().config.test_hosts)? {
            GuestOpen::Client => return self.open_client_guest(args, program, options),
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
        let step_budget = asked_budget.unwrap_or(self.kernel().config.step_budget);
        let asker_now = *self.scratch().dispatch_now.read();
        let _log_tags = log_tags.clone().map(orbital_core_base::logging::log_tags);
        let asks_grants = asked_grants.is_some() || asked_arenas.is_some() || keep_declared || give_program;
        let (granted, mut opener_held) = match asks_grants {
            true => self.open_grants(asked_grants.as_ref(), cwd.as_deref(), give_program)?,
            false => (None, None),
        };
        if local && !env.is_empty() {
            opener_held = Some(self.may_spawn_guest("program/open")?);
        }
        let handed = self.handed_arenas(asked_arenas.as_ref())?;
        check_open_env(&env, opener_held.as_ref())?;
        let hosting = if local { None } else { self.kernel().guest_hosting() };
        check_guest_hosting(hosting.is_some(), asked_budget.is_some(), serve, split)?;
        let opener_egress = self.kernel().egress();
        let cost_meter = self.kernel().cost_meter();
        let guest_seq = Arc::clone(&self.kernel().guest_seq);
        let opener_session = self.thread_session().map(|session| session.to_string());
        let owner = self.guest_owner();
        let guests = Arc::clone(&self.kernel().guests);
        let lives = Arc::clone(&self.kernel().session_lives);
        let settler = self.kernel().settings.memory_settler.get();
        let opener = self
            .kernel().self_ref
            .read()
            .clone()
            .and_then(|own| own.upgrade())
            .ok_or_else(|| failure("program/open: this kernel has ended"))?;
        let hostless = hosting.is_none();
        let build = GuestBuild {
            hosting,
            integrations,
            cwd,
            env,
            give_program,
            program_if_declared,
            split,
            give_client,
            lolo,
            keep_declared,
            withhold,
            granted,
            opener_held,
            opener_egress,
            guest_seq,
            opener,
            step_budget,
            opener_clock,
            serve,
            cost_meter,
            local,
            log_tags,
            draw_seed,
            client_kernel,
            seed_writer,
            rows,
            handed,
            route,
            mount,
            asker_now,
            opener_session,
            owner,
            guests,
            lives,
            settler,
        };
        let work = self.open_work(path, program, build)?;
        // A host-less guest runs on this kernel's scheduler, so its open is answered within the asking dispatch.
        if hostless {
            return self.guest_work("program/open", args, work);
        }
        self.step_io()
            .guest_work("program/open", crate::resumable::GuestWorkOnce::later(work), args.to_vec())
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure {
                error: refused.message,
                errors: refused.errors,
            })
    }

    /// The work that builds the guest from its program, or reads it at `path` first, and opens it.
    fn open_work(&self, path: Option<String>, program: &Value, build: GuestBuild) -> Result<crate::resumable::GuestWorkLaterFn, AgentPortFailure> {
        Ok(match path {
            None => {
                let (schema, carried, lazy_behavior) = parse_open_program(program)?;
                Box::new(move |done| match build.build(schema, carried, lazy_behavior, None) {
                    Ok((guest, body)) => open_in_guest(&guest, body, done),
                    Err(refused) => done(Err(guest_failed(refused))),
                })
            }
            Some(path) => {
                let hosting = self.kernel().guest_hosting().ok_or_else(|| guest_refusal(
                    orbital_core_base::os::OsErrorKind::Unsupported,
                    "program/open: `path` needs a host that offers guest hosting to read the program",
                ))?;
                Box::new(move |done| {
                    let opened = hosting.read_program(&path).and_then(|(schema, lazy)| {
                        let carried = (!lazy.is_empty()).then_some(lazy);
                        build.build(schema, carried, None, Some(path)).map_err(guest_failed)
                    });
                    match opened {
                        Ok((guest, body)) => open_in_guest(&guest, body, done),
                        Err(failed) => done(Err(failed)),
                    }
                })
            }
        })
    }

    /// The grants an open passes its guest and those its opener holds, once the opener's own cover what was asked.
    fn open_grants(&self, asked: Option<&Value>, cwd: Option<&str>, give_program: bool) -> Result<(Option<OsGrants>, Option<OsGrants>), AgentPortFailure> {
        let held = self.may_spawn_guest("program/open")?;
        if give_program && !held.kernel_allows(KernelKind::Program, None) {
            return Err(guest_refusal(
                orbital_core_base::os::OsErrorKind::Denied,
                "program/open: `program` needs the grant kernel: { \"guest\": [spawn, program] }",
            ));
        }
        let guest = passed_grants(asked)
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
        if let Some(dir) = cwd {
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
        Ok((Some(guest), Some(held)))
    }

    /// The opener's shared arenas `program/open { arenas }` hands over, each with the opener's id for it.
    fn handed_arenas(&self, asked: Option<&Value>) -> Result<HandedArenas, AgentPortFailure> {
        let mut handed = Vec::new();
        match asked {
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
        Ok(handed)
    }

    /// Unkeyed guest work the asking turn parks on (EXEC-CONC-2): `work` only posts, and answers once what it posted
    /// lands, with no thread waiting on it.
    fn guest_work(&self, op: &'static str, args: &[Value], work: crate::resumable::GuestWorkLaterFn) -> Result<Value, AgentPortFailure> {
        self.step_io()
            .guest_work_at(op, crate::resumable::GuestWorkOnce::later(work), args.to_vec(), None, None)
            .map(|answer| answer.unwrap_or(Value::Null))
            .map_err(|refused| AgentPortFailure {
                error: refused.message,
                errors: refused.errors,
            })
    }

    /// `program/open program { role: "client", topology?, route?, drawSeed?, clientId? }`: the program opened as the kernel
    /// a browser host embeds (`EmbeddedKernel::new`), posting to a host that carries the circuit state (`topology:
    /// "carries"`, the default) or holds it (`"holds"`). Nothing mounts: the answer names the seeds and route a host mounts
    /// with `program/dispatch "" {} { guest, mount, route }`, and `framesProtocol`, the frame protocol its legs declare.
    fn open_client_guest(&self, args: &[Value], program: &Value, options: Option<&ValueMap>) -> Result<Value, AgentPortFailure> {
        let ClientOpen { holds, route, client_id } = ClientOpen::parse(options)?;
        let schema = client_guest_schema(program)?;
        let draw_seed = draw_seed_option(options.and_then(|o| o.get("drawSeed")).filter(|v| !matches!(v, Value::Null)))?;
        let guest_seq = Arc::clone(&self.kernel().guest_seq);
        let guests = Arc::clone(&self.kernel().guests);
        let lives = Arc::clone(&self.kernel().session_lives);
        let opener_session = self.thread_session().map(|session| session.to_string());
        let owner = self.guest_owner();
        let opener = self
            .kernel().self_ref
            .read()
            .clone()
            .and_then(|own| own.upgrade())
            .ok_or_else(|| failure("program/open: this kernel has ended"))?;
        let work: crate::resumable::GuestWorkLaterFn = Box::new(move |done| {
            let done = owed(done);
            let handle = format!("guest-{}", guest_seq.fetch_add(1, Ordering::SeqCst) + 1);
            let made = crate::embed::EmbeddedKernel::new(schema, client_id)
                .map_err(|e| failure(format!("program/open: {e}")))
                .and_then(|embedded| {
                    embedded.kernel_arc().serve_as_guest_of(&opener, &handle).map_err(|e| failure(format!("program/open: {e}")))?;
                    Ok(Arc::new(embedded))
                });
            let embedded = match made {
                Ok(embedded) => embedded,
                Err(refused) => return done(Err(guest_failed(refused))),
            };
            let kernel = embedded.kernel_arc();
            if let Some(seed) = &draw_seed {
                kernel.seed_draws(seed);
            }
            in_guest(&Arc::clone(&kernel), move |turn| {
                let opened = (move || -> Result<Value, AgentPortFailure> {
                    let mut seeds = turn.boot_mounts(ProtocolSide::Client);
                    let RoutedPage { route: resolved, mounts: routed, embedded: embeds, access } = routed_mounts(turn, route.as_deref(), "program/open")?;
                    let page: Vec<String> = routed.iter().map(|seed| seed.r#trait.clone()).collect();
                    for seed in routed {
                        if !seeds.iter().any(|held| held.r#trait == seed.r#trait) {
                            seeds.push(seed);
                        }
                    }
                    let session = client_guest_session(embedded, &kernel, holds, opener_session, owner, &embeds, &seeds);
                    lives.link_guest(&session.owner, &handle);
                    guests.write().insert(handle.clone(), session);
                    let mut answer = guest_answer(
                        &kernel,
                        &std::collections::HashMap::new(),
                        &embeds,
                        Stepped { outcomes: &[], seed_trait: "", event: "INIT" },
                        AnswerContext { guest: Some(&handle), page: Some((&page, resolved.as_deref())), access: Some(&access), ..Default::default() },
                    )?;
                    if let Value::Object(fields) = &mut answer {
                        add_client_role_fields(fields, turn, &seeds, resolved)?;
                    }
                    Ok(answer)
                })();
                done(opened.map_err(guest_failed));
            });
        });
        self.guest_work("program/open", args, work)
    }

    /// `program/lazy { guest, file }`: the client program of the lazy program the split guest carries under `file`, for
    /// its viewer's kernel to load when a route first needs it (EXEC-CONC-7, EXEC-LOAD-2).
    pub(super) fn lazy_guest_page(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let Some(Value::Object(options)) = args.first() else {
            return Err(failure("program/lazy: name `{ guest, file }`"));
        };
        let handle = named_guest(options, "program/lazy")?;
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
        let handle = named_guest(options, "program/navigate")?;
        let route = route_option(options.get("route"), "program/navigate:")?.ok_or_else(|| route_refused("program/navigate:"))?;
        let session = self.guest(handle, "program/navigate")?;
        let rows = options.get("rows").filter(|rows| !matches!(rows, Value::Null)).cloned();
        let remount = matches!(options.get("remount"), Some(Value::Bool(true)));
        let mount = flag_option(options.get("mount"), "program/navigate", "mount", failure)?.unwrap_or(true);
        let crumb = crumb_option(options.get("crumb"), "program/navigate")?;
        let name = guest_handle(handle, "program/navigate")?;
        let hosted = session.host.clone();
        let navigation = Navigation {
            now: self.guest_now(hosted.is_some()),
            handle: name.to_string(),
            route,
            session,
            rows,
            remount,
            mount,
            crumb,
        };
        // Everything that reads or writes the guest is the work's, so a resumed step reads the answer from the journal and
        // repeats none of it (EXEC-CONC-2, EXEC-CONC-14).
        let work: crate::resumable::GuestWorkLaterFn = match hosted {
            Some(host) => Box::new(move |done| {
                let guest = Arc::clone(&navigation.session.kernel);
                let done = owed(done);
                in_guest(&guest, move |_| navigation.start(Mounter::Host(host), done));
            }),
            None => Box::new(move |done| {
                let guest = Arc::clone(&navigation.session.kernel);
                let done = owed(done);
                in_guest(&Arc::clone(&guest), move |_| navigation.start(Mounter::Kernel(guest), done));
            }),
        };
        self.guest_work("program/navigate", args, work)
    }

    /// The kernel the guest `handle` runs on; `None` once it has ended.
    pub fn guest_kernel(&self, handle: &str) -> Option<Arc<RuntimeKernel>> {
        self.kernel().guests.read().get(handle).map(|guest| Arc::clone(&guest.kernel))
    }

    /// `program/live { kind: "guest", guest }`, polled by the host's stream: what an earlier pass of the hosted guest
    /// `handle` painted, and a new pass sent to the guest, which wakes the streams once it has something (EXEC-DIST-14,
    /// EXEC-CONC-7). A guest without a host of its own has no clock to tick on and is refused.
    pub(crate) fn guest_tick_pass(&self, handle: &str) -> Result<GuestTicks, String> {
        let Some(session) = self.kernel().guests.read().get(handle).cloned() else {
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
            .is_some_and(|opener| self.kernel().session_lives.streams_dropped(opener))
        {
            return Ok(GuestTicks::Closed);
        }
        let Some(host) = &session.host else {
            return Err(format!(
                "program/live: guest {handle} runs in this kernel with no host of its own, so nothing ticks it"
            ));
        };
        let ready = session.painted.lock().pop_front();
        // A pass runs what is due when it starts, so one not yet started serves every later poll (EXEC-CONC-16).
        if !session.pass_queued.swap(true, Ordering::AcqRel) {
            let queued = PassQueued(Arc::clone(&session.pass_queued));
            let painted = Arc::clone(&session.painted);
            let done = owed(Box::new(move |answered| {
                let item = match answered {
                    Ok(Value::Null) => return,
                    Ok(answer) => Ok(answer),
                    Err(refused) => Err(refused.message),
                };
                painted.lock().push_back(item);
                #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
                crate::os_host::stream_pump::wake_streams();
            }));
            let (guest, host, handle) = (Arc::clone(&session.kernel), Arc::clone(host), handle.to_string());
            let viewer = session.opener_session.clone();
            in_owner(&guest, viewer.as_deref(), move |_| {
                drop(queued);
                let _log_tags = session.log_tags.clone().map(orbital_core_base::logging::log_tags);
                done(paint_pass(&session, host.as_ref(), &handle).map_err(|refused| guest_failed(failure(refused))));
            });
        }
        match ready {
            Some(item) => item.map(GuestTicks::Painted),
            None => Ok(GuestTicks::Idle),
        }
    }

    /// The process a guest opened by the running step belongs to: the viewer session's, else the keyed row's, else the program.
    fn guest_owner(&self) -> super::dispatch_scope::ProcessId {
        use super::dispatch_scope::{table_key, ProcessId};
        let session = self.thread_session();
        if session.is_some() {
            return table_key(session.as_deref()).map_or(ProcessId::Program, |key| ProcessId::from(&key));
        }
        let site = self.scratch().step_site.read().clone();
        let frame = self.scratch().step_frame.read().clone();
        match (site, frame) {
            (Some((trait_name, _)), Some(row)) => match self.row_process(&trait_name, &row) {
                Some(row_key @ ProcessId::Row(..)) => row_key,
                _ => ProcessId::Program,
            },
            _ => ProcessId::Program,
        }
    }

    /// `program/close guest`: end the guest; `{ closed: true }`.
    pub(super) fn close_guest(&self, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let handle = args
            .first()
            .ok_or_else(|| failure("program/close: name the guest to close"))?;
        let opened = self.guest(handle, "program/close")?;
        if let Value::String(name) = handle {
            self.kernel().session_lives.unlink_guest(&opened.owner, name.as_str());
            let closed = self.kernel().guests.write().remove(name.as_str());
            if let Some(closed) = &closed {
                #[cfg(feature = "wire-drivers")]
                let host = self.kernel().tls.host_handle();
                #[cfg(not(feature = "wire-drivers"))]
                let host = None;
                end_guest_process(name.as_str(), closed, host);
            }
            drop(closed);
        }
        self.kernel().settle_memory();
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
            let work = self.kernel().client_guest_work(&session, client, args)?;
            return self.guest_work("program/dispatch", args, work);
        }
        if let Some(Value::Object(options)) = args.get(2) {
            if options.contains_key("grants") {
                return Err(guest_refusal(
                    orbital_core_base::os::OsErrorKind::Invalid,
                    "program/dispatch: a guest's grants are given once, at program/open",
                ));
            }
        }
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
                let delivery = GuestDelivery { targets: GuestTargets::Named(Vec::new()), event: "", payload: Value::Null, row: None, leg: Some(Value::object(ask)) };
                return self.run_in_guest(&session, handle, delivery, args);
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
            let given = program_payload(args)?;
            let payload = self.kernel().copy_into(&session, &given)?;
            return self.serve_leg_parked(&session, payload, Value::object(leg), args);
        }
        let (named, event) = guest_address(args)?;
        // A bare event goes to every guest trait whose current state handles it, as a bridged event did.
        let targets = match named {
            Some(trait_name) => GuestTargets::Named(vec![trait_name.to_string()]),
            None => GuestTargets::Handling,
        };
        let given =
            program_payload(args)?;
        let payload = self.kernel().copy_into(&session, &given)?;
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
        self.run_in_guest(&session, handle, GuestDelivery { targets, event, payload, row, leg }, args)
    }

    /// A plain guest dispatch run by a `.lolo` kernel: `lolo: "begin"` opens it as a leg on the guest's host for the
    /// address's targets, `lolo: "finish", leg` answers what its steps did as the plain dispatch answers.
    fn plain_leg(&self, session: &GuestSession, args: &[Value], options: &ValueMap) -> Result<Value, AgentPortFailure> {
        let Some(host) = &session.host else {
            return Err(failure("program/dispatch: a plain .lolo leg runs on a guest with a host of its own"));
        };
        match options.get("lolo").and_then(Value::as_str) {
            Some("begin") => {
                let (named, event) = guest_address(args)?;
                let named = named.map(|trait_name| vec![trait_name.to_string()]);
                let given = program_payload(args)?;
                let payload = self.kernel().copy_into(session, &given)?;
                let row = guest_row(args)?;
                let (host, guest, event) = (Arc::clone(host), Arc::clone(&session.kernel), event.to_string());
                self.guest_work(
                    "program/dispatch",
                    args,
                    Box::new(move |done| {
                        let done = owed(done);
                        in_guest(&guest, move |turn| {
                            match named.map_or_else(|| turn.traits_handling(&event), Ok) {
                                Ok(targets) => done(host.begin_plain(&targets, &event, payload, row.as_deref())),
                                Err(refused) => done(Err(guest_failed(refused))),
                            }
                        });
                    }),
                )
            }
            Some("finish") => {
                let leg = leg_option(options, "finish")?;
                let (outcomes, seed_trait, event) = host.finish_plain(leg).map_err(failure)?;
                let embedded = session.route.read().embedded.clone();
                let orbitals = painter_orbitals(&session.kernel, &outcomes);
                guest_answer(&session.kernel, &orbitals, &embedded, Stepped { outcomes: &outcomes, seed_trait: &seed_trait, event: &event }, AnswerContext::default())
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
                .refuse_unprovided(crate::resumable::unprovided_message),
            (None, Some(reason)) => RelayedAnswer::Refused {
                error: reason.to_string(),
                kind: orbital_core_base::failure::FailureKind::Unavailable.as_str().to_string(),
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
                &session.route.read().embedded.clone(),
                Stepped { outcomes: &[], seed_trait: "", event: "" },
                AnswerContext::default(),
            );
        };
        let target = ask.completion.map(|c| c.trait_name).unwrap_or_default();
        let payload = self.kernel().copy_into(session, &payload)?;
        refuse_awaiting_sidecar(&payload)?;
        self.run_in_guest(session, handle, GuestDelivery { targets: GuestTargets::Named(vec![target]), event: &event, payload, row, leg: None }, args)
    }

    /// A leg answered in the asking dispatch is guest work the opener's turn parks on (EXEC-CONC-2), answered once the guest's
    /// dispatch lands with no thread waiting on it (G-ORBITAL-CORE-366): the guest's own waits
    /// (a mount lineage, a child's reply) run where the host answers the ask, never on the opener's scheduler thread.
    fn serve_leg_parked(&self, session: &GuestSession, payload: Value, leg: Value, args: &[Value]) -> Result<Value, AgentPortFailure> {
        let session = session.clone();
        self.guest_work("program/dispatch", args, Box::new(move |done| serve_leg_later(&session, &payload, &leg, done)))
    }

    /// Dispatch `event` to `targets` in the guest as its client would, on the lane the call's key decides.
    fn run_in_guest(
        &self,
        session: &GuestSession,
        handle: &Value,
        delivery: GuestDelivery<'_>,
        args: &[Value],
    ) -> Result<Value, AgentPortFailure> {
        let GuestDelivery { targets, event, payload, row, leg } = delivery;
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
            let name = guest_handle(handle, "program/dispatch")?;
            let grants = session.grants.clone().unwrap_or_default();
            let targets = match targets {
                GuestTargets::Named(targets) => targets,
                GuestTargets::Handling => self.handling_in_guest(guest, event, args)?,
            };
            return self
                .step_io()
                .guest(crate::resumable::GuestDispatch { guest: name.to_string(), kernel: crate::resumable::GuestKernel(Some(session.clone())), targets, event: event.to_string(), payload, row, grants, leg, reply, call: args.to_vec() })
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
        // Every dispatch into a hosted guest left above (parked, keyed, a leg, or refused for its session).
        let run = GuestRun {
            session: session.clone(),
            viewer: viewer.map(Arc::from),
            targets,
            pending: VecDeque::new(),
            seed_trait: String::new(),
            row,
            event: event.to_string(),
            payload,
            locale: viewer_locale,
            cost,
            ask: asked,
            request: None,
            now: self.guest_now(false),
            outcomes: Vec::new(),
            admitted: None,
            #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
            host: None,
        };
        self.guest_work("program/dispatch", args, Box::new(move |done| run.step(done)))
    }

    /// `program/tick { guest }`: one tick pass of a guest with no host of its own, on the asking step's clock: each tick
    /// its clock finds due and its kernel runs ([`RuntimeKernel::tick_runs`]) runs over its rows as a host's tick does,
    /// its asks unprovided. The first pass only starts the clock, as a host's does. A hosted guest's ticks are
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
        let now_ms = (*self.scratch().dispatch_now.read()).unwrap_or_else(|| self.kernel().clock_now()).max(0.0) as u64;
        let pass = TickPass {
            viewer,
            now_ms,
            deadline_now: self.stamp_now(),
            now: self.guest_now(false),
            names: None,
            due: VecDeque::new(),
            ran: Vec::new(),
            outcomes: Vec::new(),
            stepped_in: Vec::new(),
            starts: Vec::new(),
            session,
        };
        self.guest_work("program/tick", args, Box::new(move |done| pass.step(done)))
    }

    /// `traits_handling` of `event` as `guest`'s own turn reads it; the asking turn parks on it.
    fn handling_in_guest(&self, guest: &Arc<RuntimeKernel>, event: &str, args: &[Value]) -> Result<Vec<String>, AgentPortFailure> {
        let (guest, event) = (Arc::clone(guest), event.to_string());
        let answered = self.guest_work(
            "program/dispatch",
            args,
            Box::new(move |done| {
                let done = owed(done);
                in_guest(&guest, move |turn| {
                    let handling = turn.traits_handling(&event);
                    done(handling.map(|names| Value::array(names.into_iter().map(Value::string).collect::<Vec<_>>())).map_err(guest_failed))
                });
            }),
        )?;
        let unnamed = || failure("program/dispatch: the guest answered no list of traits");
        let Value::Array(names) = answered else {
            return Err(unnamed());
        };
        let names = names.view().iter().map(|name| name.as_str().map(str::to_string).ok_or_else(unnamed)).collect();
        names
    }

    /// The registered traits whose current state handles `event`, in name order.
    fn traits_handling(&self, event: &str) -> Result<Vec<String>, AgentPortFailure> {
        let definitions: Vec<(
            String,
            Arc<orbital_core_base::schema::types::TraitDefinition>,
        )> = self
            .kernel().program()
            .trait_definitions
            .iter()
            .map(|(name, def)| (name.clone(), Arc::clone(def)))
            .collect();
        let mut out = Vec::new();
        for (name, def) in definitions {
            let state = self
                .current_state_of(&name, Some(super::RUNTIME_SINGLETON))
                .ok_or_else(|| failure(format!("trait {name} has no initial state")))?;
            if def.state_machine.transitions.iter().any(|t| t.event == event && t.from.matches(&state)) {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    /// `program/self { mounted: true, guest }`: the guest's mounted orbital, answered by the guest's own kernel from the
    /// page its route mount opened (EXEC-DIST-15).
    pub(super) fn mounted_of_guest(&self, handle: &Value) -> Result<Value, AgentPortFailure> {
        let guest = self.guest(handle, "program/self")?.kernel;
        self.guest_work(
            "program/self",
            std::slice::from_ref(handle),
            Box::new(move |done| {
                let done = owed(done);
                in_guest(&guest, move |turn| done(turn.mounted_tree().map_err(|refused| guest_failed(AgentPortFailure::plain(refused)))));
            }),
        )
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
        // What is read of the guest's processes is read in the owning process's turn, the asking turn parked on it; the
        // program's facts, its host's and the scheduler's record are not theirs.
        let reads = orbital_core_base::agent_ports::inputs_reads(&own).map_err(AgentPortFailure::plain)?;
        let mut answer = if reads == Default::default() {
            reflection
        } else {
            self.guest_work(
                "program/inputs",
                args,
                Box::new(move |done| {
                    let done = owed(done);
                    in_owner(&guest, viewer.as_deref(), move |turn| done(turn.with_runtime_reads(reflection, &own).map_err(guest_failed)));
                }),
            )?
        };
        if let Some(asked) = environment {
            answer = self.with_guest_environment(answer, &session, &asked)?;
        }
        if let Some(asked) = credentials {
            answer = self.with_guest_credentials(answer, &session, &asked)?;
        }
        if flag_option(denials.as_ref(), "program/inputs", "denials", failure)? == Some(true) {
            answer = self.with_guest_denials(answer, &session)?;
        }
        if flag_option(schedule.as_ref(), "program/inputs", "schedule", failure)? == Some(true) {
            answer = with_served_schedule(answer, &session)?;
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
        let read = |name: &str| {
            host.credential_of(name)
                .map_err(|error| failure(format!("program/inputs: reading the credential {name}: {error}")))
        };
        let credentials = match asked {
            Value::Bool(true) => Value::array(
                declared
                    .iter()
                    .map(|name| Ok(masked_entry(name, read(name)?)))
                    .collect::<Result<Vec<Value>, AgentPortFailure>>()?,
            ),
            Value::String(name) if declared.contains(name.as_str()) => Value::record([
                ("name", Value::string(name.to_string())),
                (
                    "value",
                    read(name)?.map_or(Value::Null, Value::string),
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
                Value::record([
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
                    Value::record([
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

/// `{ name, set, tail }`: whether `value` is held and, past 8 characters, its last 4.
fn masked_entry(name: &str, value: Option<String>) -> Value {
    let tail: String = match &value {
        Some(text) if text.chars().count() > 8 => {
            text.chars().skip(text.chars().count() - 4).collect()
        }
        _ => String::new(),
    };
    Value::record([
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
            owner: super::dispatch_scope::ProcessId::Program,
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
            painted: Arc::default(),
            pass_queued: Arc::default(),
            snapshots: Arc::default(),
            client: None,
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

#[cfg(test)]
mod hosted_guest_serving_tests {
    use super::{in_guest, in_owner, serve_hosted_by_opener, KernelConfig, RuntimeEnvironment, RuntimeKernel};
    use crate::entity_source::InMemoryEntityCache;
    use std::sync::mpsc::{channel, Receiver};
    use std::sync::Arc;
    use std::time::Duration;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::default())
    }

    /// A turn of the opener posts work to the guest; the host's one drain of the opener's scheduler follows.
    fn drained_opener(joined: bool) -> Receiver<()> {
        let (opener, guest) = (kernel(), kernel());
        if joined {
            serve_hosted_by_opener(&guest, &opener, "guest-1").expect("the opener shares its queue");
        }
        let (ran, heard) = channel();
        let (drained, over) = channel();
        let held = Arc::clone(&guest);
        std::thread::spawn(move || {
            in_owner(&opener, None, move |_| in_guest(&held, move |_| ran.send(()).expect("the test listens")));
            drained.send(guest)
        });
        let _guest = over.recv_timeout(Duration::from_secs(5)).expect("the drain did not end");
        heard
    }

    #[test]
    fn a_host_drain_awaiting_a_hosted_guests_landing_runs_that_guests_turns() {
        assert!(drained_opener(true).try_recv().is_ok(), "the opener's drain never ran the guest's turn");
    }

    #[test]
    fn control_a_guest_on_a_queue_of_its_own_is_not_run_by_its_openers_drain() {
        assert!(drained_opener(false).try_recv().is_err());
    }
}

#[cfg(test)]
mod coalesced_pass_tests {
    use super::{GuestSession, KernelConfig, MountSeed, OrbitalSchema, RuntimeEnvironment, RuntimeKernel, Value, ValueMap};
    use crate::agent_ports::guest_failure;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::guest_hosting::{GuestDispatch, GuestHost, GuestLegDone, GuestStepLater, MountDone, SettleDone};
    use crate::kernel::owners::ProcCommand;
    use crate::kernel::process::ProcessId;
    use orbital_core_base::os::OsErrorKind;
    use orbital_core_base::session_key::SessionKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct PassHost {
        kernel: Arc<RuntimeKernel>,
        passes: Arc<AtomicUsize>,
    }

    fn unsupported() -> crate::effects::executor::SubstrateFailure {
        guest_failure(OsErrorKind::Unsupported, "a pass-counting host")
    }

    impl GuestHost for PassHost {
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.kernel)
        }
        fn environment_of(&self, _: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, _: OrbitalSchema) -> Result<(), String> {
            Ok(())
        }
        fn mount_later(&self, _: Option<&str>, _: Option<&str>, _: &[MountSeed], _: Value, done: MountDone) {
            done(Ok(Default::default()))
        }
        fn dispatch_later(&self, ask: GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &ValueMap, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn inbound_later(&self, _: &ValueMap, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn step_later(&self, ask: GuestStepLater<'_>) {
            (ask.done)(Err("a pass-counting host".to_string()))
        }
        fn begin_leg_later(&self, _: &Value, _: &ValueMap, done: GuestLegDone) {
            done(Err(unsupported()))
        }
        fn settle_leg_later(&self, _: &str, done: SettleDone) {
            done(Err("a pass-counting host".to_string()))
        }
        fn tick_pass(&self) -> Result<crate::resumable::DispatchOutcomes, String> {
            self.passes.fetch_add(1, Ordering::SeqCst);
            Ok(Default::default())
        }
    }

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::default())
    }

    /// An opener with "guest-1" opened by the session "ana", whose passes run in the guest's "ana" process.
    fn opened() -> (Arc<RuntimeKernel>, Arc<RuntimeKernel>, Arc<AtomicUsize>) {
        let (opener, guest) = (kernel(), kernel());
        guest.serve_here();
        let passes = Arc::new(AtomicUsize::new(0));
        let mut session = GuestSession::fresh(Arc::clone(&guest), Arc::new(InMemoryEntityCache::new()), None);
        session.opener_session = Some("ana".to_string());
        session.host = Some(Arc::new(PassHost { kernel: Arc::clone(&guest), passes: Arc::clone(&passes) }));
        opener.guests.write().insert("guest-1".to_string(), session);
        let ana = ProcessId::from(&SessionKey::viewer("ana").expect("a viewer"));
        guest.records.write_states_with(&ana, |_| {});
        (opener, guest, passes)
    }

    fn poll(opener: &Arc<RuntimeKernel>) {
        opener.guest_live_pass("guest-1").expect("the guest is polled");
    }

    fn ana() -> ProcessId {
        ProcessId::viewer("ana")
    }

    #[test]
    fn a_second_live_poll_while_a_pass_is_queued_posts_no_second_pass() {
        let (opener, guest, passes) = opened();
        guest.proc_command(&ProcCommand::Hold { id: ana() }, &ProcessId::Program).expect("held");
        poll(&opener);
        poll(&opener);
        assert_eq!(passes.load(Ordering::SeqCst), 0, "a held process ran a pass");
        guest.proc_command(&ProcCommand::Release { id: ana() }, &ProcessId::Program).expect("released");
        guest.settle_host_work();
        assert_eq!(passes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn control_a_poll_after_the_pass_ran_posts_one() {
        let (opener, _guest, passes) = opened();
        poll(&opener);
        poll(&opener);
        assert_eq!(passes.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod awaiting_sidecar_tests {
    use super::{program_payload, KernelConfig, RuntimeEnvironment, RuntimeKernel, Value};
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::json_value::from_json_value;
    use std::sync::Arc;

    fn args(sidecar: serde_json::Value) -> Vec<Value> {
        let value = |json: serde_json::Value| from_json_value::<Value>(&json).expect("a value");
        vec![value(serde_json::json!("T.GO")), value(serde_json::json!({ "_awaitingInit": sidecar })), value(serde_json::json!({ "guest": "guest-1" }))]
    }

    #[test]
    fn a_guest_dispatch_whose_awaiting_sidecar_is_malformed_fails_and_is_not_run() {
        let kernel = || RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::default());
        let (opener, guest) = (kernel(), kernel());
        let session = super::GuestSession::fresh(guest, Arc::new(InMemoryEntityCache::new()), None);
        opener.guests.write().insert("guest-1".to_string(), session);
        for sidecar in [serde_json::json!("T"), serde_json::json!(["T", 1])] {
            let args = args(sidecar);
            let handle = from_json_value::<Value>(&serde_json::json!("guest-1")).expect("a handle");
            let refused = opener.program_turn().dispatch_guest(&args, &handle).expect_err("a malformed sidecar fails the dispatch");
            assert_eq!(refused.error, "program/dispatch: `_awaitingInit` is a list of trait names");
        }
    }

    #[test]
    fn control_a_guest_dispatch_whose_awaiting_sidecar_lists_trait_names_is_taken() {
        let payload = program_payload(&args(serde_json::json!(["T"]))).expect("a client's mount");
        assert!(payload.get_path("_awaitingInit").is_some());
    }
}

#[cfg(test)]
mod remount_initial_state_tests {
    use super::{GuestSession, KernelConfig, Mounter, Navigation, Opened, RuntimeEnvironment, RuntimeKernel};
    use crate::entity_source::InMemoryEntityCache;
    use orbital_core_base::json_value::from_json_value;
    use std::sync::Arc;

    /// A program of one page whose one mounted trait declares `state`.
    fn program(state: serde_json::Value) -> orbital_core_base::schema::types::OrbitalSchema {
        from_json_value(&serde_json::json!({ "name": "g", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "stateMachine": { "states": [state], "transitions": [] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "T" }] }]
        }] }))
        .expect("schema")
    }

    /// `program/navigate { remount }` of [`program`]'s page: the failure it answers.
    fn remounted(state: serde_json::Value) -> (Option<String>, Option<String>) {
        let guest = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::default());
        guest.register_schema(program(state)).expect("registered");
        let initial = guest.get_initial_state("T");
        let session = GuestSession::fresh(Arc::clone(&guest), Arc::new(InMemoryEntityCache::new()), None);
        session.route.write().mounted.insert("T".to_string());
        let navigation = Navigation {
            session,
            handle: "guest-1".to_string(),
            route: "/".to_string(),
            rows: None,
            remount: true,
            mount: false,
            crumb: None,
            now: None,
        };
        let refused = match navigation.opened(Mounter::Kernel(guest)) {
            Ok(Opened::Answer(_) | Opened::Mounting { .. }) => None,
            Err(failure) => Some(failure.error),
        };
        (initial, refused)
    }

    #[test]
    fn a_program_whose_trait_marks_no_initial_state_is_refused_at_load() {
        let guest = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::default());
        let refused = guest.register_schema(program(serde_json::json!({ "name": "idle" })));
        assert!(
            matches!(&refused, Err(crate::kernel::KernelError::LoadRefused(refusal)) if refusal.findings.iter().any(|finding| finding.code == "ORB_LOAD_NO_INITIAL_STATE")),
            "{refused:?}"
        );
    }

    #[test]
    fn control_a_remount_of_a_trait_with_an_initial_state_navigates() {
        let (initial, refused) = remounted(serde_json::json!({ "name": "idle", "isInitial": true }));
        assert_eq!(initial.as_deref(), Some("idle"));
        assert_eq!(refused, None);
    }
}
