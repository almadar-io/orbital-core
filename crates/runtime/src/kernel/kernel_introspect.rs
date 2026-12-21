//! The kernel's view of its own step (EXEC-METAL-5/6): the pending worklist, the step's frame and stamp that a pure
//! `kernel/*` read answers, and the `queue-front` and `queue-back` commands' directives a step stages and the cascade applies after it.

use super::*;
use orbital_core_base::os::OsOp;
use orbital_core_base::os_grants::{ClockKind, KernelKind, OsRequirement, ProcKind, SchedKind};
use orbital_core_eval::evaluator::context::KernelIntrospect;
use super::owners::{ClockCommand, ProcCommand, ProcFailure, SchedCommand};

#[derive(Debug, Clone)]
struct WorklistEntry {
    event: String,
    trait_name: String,
    orbital: String,
}

/// Where the running step stands, recorded when it begins and only while a loaded program declares a `kernel` grant.
#[derive(Debug, Default)]
pub(super) struct Position {
    trait_name: String,
    state: String,
    event: String,
    entity_id: String,
    orbital: Option<String>,
    now: f64,
    dispatch: u64,
    step: u64,
    worklist: Option<Arc<Vec<WorklistEntry>>>,
}

/// What every step's `kernel/*` reads share: the kernel's port, program, guests and step reader. Each run's [`Position`] is
/// held by its own scratch and read through a [`StepKernel`].
pub(super) struct KernelState {
    io: Arc<IoPort>,
    /// The registered program: its os grants answer each read, and a declared `kernel` grant turns the reads on.
    program: super::program_snapshot::ProgramSlot,
    /// The kernel's open guests, which `kernel/step` steps (EXEC-METAL-7).
    guests: std::sync::Weak<RwLock<HashMap<String, super::guests::GuestSession>>>,
    /// The kernel this is the step reader of, which `kernel/step "self"` steps; set once the kernel is shared.
    owner: std::sync::OnceLock<std::sync::Weak<RuntimeKernel>>,
    /// The outcomes of the steps a `.lolo` kernel took with `kernel/step "self"` in the client dispatch it runs now: the
    /// client dispatch's own collector, which the message running the `.lolo` kernel's step reaches from its own scratch.
    pub(super) client_run: orbital_core_base::sync::Mutex<Option<Vec<(String, ProcessEventResult)>>>,
    /// The scratch of every unit a turn of this kernel steps now, one entry per unit entered; the introspection counts
    /// sum each scratch once.
    live: orbital_core_base::sync::Mutex<Vec<Arc<super::run_scratch::RunScratch>>>,
    /// What each dry isolated run puts back when it ends, by dispatch.
    pub(super) step_restores: orbital_core_base::sync::Mutex<HashMap<u64, StepRestore>>,
}

/// What a dry step's trait held before the step was framed.
pub(super) struct StepRestore {
    trait_name: String,
    row: Option<String>,
    held: TraitSnapshot,
    unmounted: bool,
}

impl std::fmt::Debug for KernelState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KernelState").finish_non_exhaustive()
    }
}

/// What a pure `kernel/*` read sees in one step: the shared kernel state and the scratch of the run the step belongs to.
pub(super) struct StepKernel {
    state: Arc<KernelState>,
    scratch: Arc<super::run_scratch::RunScratch>,
    /// The asking step's port: a hosted guest's step is a host ask through it, which a scheduler turn parks on
    /// (G-ORBITAL-SHELL-RUST-090).
    asking: Option<crate::resumable::IoPort>,
    /// The mailbox message the step runs in.
    mailbox: Option<StepMailbox>,
}

/// The message a step runs in: the record itself for a read that ends with its message, or the pool and process it names
/// for a read the step's port keeps, which must not hold the record past the message.
enum StepMailbox {
    Message(Arc<super::owners::MailboxTurn>),
    Named { pool: u64, process: super::process::ProcessId },
}

impl StepMailbox {
    fn process_in(&self, pool: u64) -> Option<super::process::ProcessId> {
        match self {
            StepMailbox::Message(mailbox) => (mailbox.pool == pool).then(|| mailbox.process.clone()),
            StepMailbox::Named { pool: own, process } => (*own == pool).then(|| process.clone()),
        }
    }
}

impl std::fmt::Debug for StepKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StepKernel").finish_non_exhaustive()
    }
}

impl std::ops::Deref for StepKernel {
    type Target = KernelState;

    fn deref(&self) -> &KernelState {
        &self.state
    }
}

impl KernelState {
    pub(super) fn new(
        io: Arc<IoPort>,
        program: super::program_snapshot::ProgramSlot,
        guests: std::sync::Weak<RwLock<HashMap<String, super::guests::GuestSession>>>,
    ) -> Self {
        Self { io, program, guests, owner: std::sync::OnceLock::new(), client_run: orbital_core_base::sync::Mutex::new(None), live: orbital_core_base::sync::Mutex::new(Vec::new()), step_restores: Default::default() }
    }

    pub(super) fn set_owner(&self, owner: std::sync::Weak<RuntimeKernel>) {
        let _ = self.owner.set(owner);
    }

    /// A registered program declares a `kernel` grant: each step records the position its reads answer from.
    pub(super) fn enabled(&self) -> bool {
        self.program.read().kernel_grants
    }

    fn grants(&self) -> Arc<OsGrantTable> {
        Arc::clone(&self.program.read().os_grants)
    }

    fn enter_scratch(&self, scratch: &Arc<super::run_scratch::RunScratch>) {
        self.live.lock().push(Arc::clone(scratch));
    }

    fn leave_scratch(&self, scratch: &Arc<super::run_scratch::RunScratch>) {
        let mut live = self.live.lock();
        if let Some(at) = live.iter().rposition(|held| Arc::ptr_eq(held, scratch)) {
            live.swap_remove(at);
        }
    }

    /// The scratch of every unit stepping now, each once.
    fn live_scratches(&self) -> Vec<Arc<super::run_scratch::RunScratch>> {
        let live = self.live.lock();
        let mut alive: Vec<Arc<super::run_scratch::RunScratch>> = Vec::with_capacity(live.len());
        for held in live.iter() {
            if !alive.iter().any(|seen| Arc::ptr_eq(seen, held)) {
                alive.push(Arc::clone(held));
            }
        }
        alive
    }
}

impl StepKernel {
    /// The kernel a proc read or command names: the asking kernel (no guest, or "self") or the guest's own (EXEC-CONC-7).
    fn proc_kernel_of(&self, op: &str, guest: Option<&str>) -> Result<Arc<RuntimeKernel>, String> {
        match guest {
            None | Some("self") => self.owner.get().and_then(std::sync::Weak::upgrade).ok_or_else(|| format!("{op}: this kernel is not shared")),
            Some(handle) => {
                let session = self
                    .guests
                    .upgrade()
                    .and_then(|open| open.read().get(handle).cloned())
                    .ok_or_else(|| format!("{op}: no open guest '{handle}' (it was never opened or is closed)"))?;
                Ok(Arc::clone(&session.kernel))
            }
        }
    }

    /// The asking kernel and the process the running step belongs to.
    fn proc_actor(&self, op: &str) -> Result<(Arc<RuntimeKernel>, super::process::ProcessId), String> {
        let kernel = self.proc_kernel_of(op, None)?;
        let (trait_name, row) = self.position(|position| (position.trait_name.clone(), position.entity_id.clone()));
        let row = if row.is_empty() { crate::process_result::RUNTIME_SINGLETON } else { row.as_str() };
        let id = self.mailbox.as_ref().and_then(|mailbox| mailbox.process_in(kernel.owners.id())).unwrap_or_else(|| kernel.owner_of_site(&trait_name, row));
        Ok((kernel, id))
    }

    fn position<R>(&self, read: impl FnOnce(&Position) -> R) -> R {
        let position = self.scratch.position.read();
        read(&position)
    }

    pub(super) fn note(&self, write: impl FnOnce(&mut Position)) {
        write(&mut self.scratch.position.write());
    }

}

/// Keep `held` the holds a submit list has taken and not yet given back.
fn track_holds(held: &mut Vec<(Arc<RuntimeKernel>, super::process::ProcessId)>, kernel: &Arc<RuntimeKernel>, command: &ProcCommand) {
    match command {
        ProcCommand::Hold { id } => held.push((Arc::clone(kernel), id.clone())),
        ProcCommand::Release { id } => {
            if let Some(took) = held.iter().position(|(owner, taken)| Arc::ptr_eq(owner, kernel) && taken == id) {
                held.swap_remove(took);
            }
        }
        _ => {}
    }
}

/// A failed submit list gives back the holds it took.
fn give_back_holds(held: Vec<(Arc<RuntimeKernel>, super::process::ProcessId)>, asker: &super::process::ProcessId) {
    for (kernel, id) in held {
        kernel.proc_command(&ProcCommand::Release { id }, asker).ok();
    }
}

fn read_need() -> OsRequirement {
    OsRequirement::Kernel { kind: KernelKind::Read, operator: None }
}

fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect::<ValueMap>())
}

fn count(value: u64) -> Value {
    Value::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

impl KernelIntrospect for StepKernel {
    fn may_read(&self) -> bool {
        self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &read_need()))
    }

    fn worklist(&self) -> Value {
        let worklist = self.position(|position| position.worklist.clone());
        Value::Array(
            worklist
                .iter()
                .flat_map(|entries| entries.iter())
                .map(|entry| {
                    record([
                        ("event", Value::string(entry.event.as_str())),
                        ("trait", Value::string(entry.trait_name.as_str())),
                        ("orbital", Value::string(entry.orbital.as_str())),
                    ])
                })
                .collect::<Vec<Value>>()
                .into(),
        )
    }

    fn frame(&self) -> Value {
        self.position(|position| {
            record([
                ("trait", Value::string(position.trait_name.as_str())),
                ("state", Value::string(position.state.as_str())),
                ("event", Value::string(position.event.as_str())),
                ("entityId", Value::string(position.entity_id.as_str())),
            ])
        })
    }

    fn stamp(&self) -> Value {
        self.position(|position| {
            record([
                ("now", Value::Int(position.now as i64)),
                ("dispatch", count(position.dispatch)),
                ("step", count(position.step)),
                ("journal", count(self.io.claimed_prefix() as u64)),
            ])
        })
    }

    fn may_proc_read(&self) -> bool {
        let need = OsRequirement::Proc { kind: ProcKind::Read };
        self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))
    }

    fn proc_self(&self) -> Result<Value, String> {
        let (kernel, id) = self.proc_actor("proc/self")?;
        kernel.process_rows().into_iter().find(|entry| entry.id == id.spelled()).map(ProcRow::value).ok_or_else(|| format!("proc/self: no process {}", id.spelled()))
    }

    fn proc_table(&self, guest: Option<&str>, kinds: &[String]) -> Result<Value, String> {
        let kernel = self.proc_kernel_of("proc/table", guest)?;
        let rows = kernel.process_rows().into_iter().filter(|entry| kinds.is_empty() || kinds.iter().any(|kind| kind == entry.kind));
        Ok(Value::Array(rows.map(ProcRow::value).collect::<Vec<Value>>().into()))
    }

    fn may_sched_read(&self) -> bool {
        let need = OsRequirement::Sched { kind: SchedKind::Read };
        self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))
    }

    fn sched_slots(&self, guest: Option<&str>) -> Result<Value, String> {
        self.proc_kernel_of("sched/slots", guest)?;
        let rows = super::scheduler::slot_rows().into_iter().map(|slot| {
            record([("slot", count(slot.slot as u64)), ("queued", count(slot.queued as u64)), ("sleeping", Value::Bool(slot.sleeping))])
        });
        Ok(Value::Array(rows.collect::<Vec<Value>>().into()))
    }

    fn sched_queues(&self, guest: Option<&str>) -> Result<Value, String> {
        Ok(self.proc_kernel_of("sched/queues", guest)?.sched_queue_rows())
    }

    fn sched_recorded(&self) -> Result<Value, String> {
        let kernel = self.proc_kernel_of("sched/recorded", None)?;
        let json = serde_json::to_value(kernel.recorded_schedule()).map_err(|error| format!("sched/recorded: {error}"))?;
        orbital_core_base::json_value::from_json_value::<Value>(&json).map_err(|_| "sched/recorded: the recorded schedule is not a value".to_string())
    }

    fn sched_units(&self, guest: Option<&str>) -> Result<Value, String> {
        self.proc_kernel_of("sched/units", guest)?;
        Ok(record([("perTurn", count(super::scheduler::UNITS_PER_TURN as u64)), ("left", super::scheduler::units_left().map_or(Value::Null, |left| count(left as u64)))]))
    }

    fn may_clock_read(&self) -> bool {
        let need = OsRequirement::Clock { kind: ClockKind::Read };
        self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))
    }

    fn clock_next(&self, guest: Option<&str>) -> Result<Value, String> {
        let rows = self.proc_kernel_of("clock/next", guest)?.clock_rows()?;
        Ok(match rows.first() {
            Some(row) => record([("at", Value::Int(row.at as i64)), ("key", Value::string(row.key.as_str()))]),
            None => record([("at", Value::Null), ("key", Value::Null)]),
        })
    }

    fn clock_table(&self, guest: Option<&str>) -> Result<Value, String> {
        let rows = self.proc_kernel_of("clock/table", guest)?.clock_rows()?;
        Ok(Value::array(
            rows.iter()
                .map(|row| {
                    let rows = Value::array(row.rows.iter().map(|id| Value::string(id.as_str())).collect::<Vec<Value>>());
                    let base = [("key", Value::string(row.key.as_str())), ("at", Value::Int(row.at as i64)), ("trait", Value::string(row.trait_name.as_str())), ("kind", Value::string(row.kind)), ("tick", Value::string(row.tick.as_str())), ("rows", rows)];
                    match &row.session {
                        Some(session) => {
                            let [a, b, c, d, e, f] = base;
                            record([a, b, c, d, e, f, ("session", Value::string(session.as_str()))])
                        }
                        None => record(base),
                    }
                })
                .collect::<Vec<Value>>(),
        ))
    }

    fn may_apply(&self, operator: &str) -> bool {
        let need = OsRequirement::Kernel { kind: KernelKind::Call, operator: Some(operator.to_string()) };
        self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))
    }

    fn step(&self, guest: &Value, request: &Value) -> Result<Value, String> {
        let want = match wanted(request) {
            Ok(want) => want,
            Err(failure) => return Ok(refused_step(request, failure)),
        };
        Ok(narrowed(self.answer_step(guest, request, false)?, want.as_deref()))
    }

    fn guards(&self, guest: &Value, request: &Value) -> Result<Value, String> {
        if request.get("want").is_some() {
            return Ok(narrowed(refused_step(request, "kernel/guards: `want` is kernel/step's".to_string()), Some(GUARDS_ANSWER)));
        }
        Ok(narrowed(self.answer_step(guest, request, true)?, Some(GUARDS_ANSWER)))
    }

    fn index(&self, guest: &Value, options: &Value) -> Result<Value, String> {
        const OP: &str = "kernel/index";
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{OP}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        let Value::String(handle) = guest else {
            return Err(format!("{OP}: guest must be the handle program/open answered"));
        };
        let want = index_want(options)?;
        let kernel = if handle.as_str() == "self" {
            self.owner
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| format!("{OP}: \"self\" names the kernel the read runs on, and this one is not shared"))?
        } else {
            let session = self
                .guests
                .upgrade()
                .and_then(|open| open.read().get(handle.as_str()).cloned())
                .ok_or_else(|| format!("{OP}: no open guest '{}' (it was never opened or is closed)", handle.as_str()))?;
            Arc::clone(&session.kernel)
        };
        Ok(kernel.program_index(&want))
    }
}

/// One process of a kernel's table as `proc/table` and `proc/self` answer it.
pub(super) struct ProcRow {
    id: String,
    kind: &'static str,
    mailbox: usize,
    held: bool,
    asking: bool,
    arrival: u64,
    rank: u8,
}

impl ProcRow {
    fn of(id: &super::process::ProcessId, mailbox: usize, held: bool, asking: bool, arrival: u64, rank: u8) -> Self {
        let kind = match id {
            super::process::ProcessId::Program => "program",
            super::process::ProcessId::Session(_) => "session",
            super::process::ProcessId::Row(..) => "row",
            super::process::ProcessId::StoreCall(_) => "store-call",
        };
        ProcRow { id: id.spelled(), kind, mailbox, held, asking, arrival, rank }
    }

    fn value(self) -> Value {
        record([
            ("id", Value::string(self.id.as_str())),
            ("kind", Value::string(self.kind)),
            ("mailbox", count(self.mailbox as u64)),
            ("held", Value::Bool(self.held)),
            ("asking", Value::Bool(self.asking)),
            ("arrival", count(self.arrival)),
            ("rank", count(self.rank as u64)),
        ])
    }
}

impl RuntimeKernel {
    /// Every process this kernel holds, sorted by id: the program, each process with state, and each with a mailbox.
    pub(super) fn process_rows(&self) -> Vec<ProcRow> {
        use super::process::{ProcessId, ProcessKey};
        let mut rows = std::collections::BTreeMap::new();
        let mut add = |id: ProcessId, mailbox: usize, held: bool, asking: bool, arrival: u64, rank: u8| {
            let row = ProcRow::of(&id, mailbox, held, asking, arrival, rank);
            rows.insert(row.id.clone(), row);
        };
        add(ProcessId::Program, 0, false, false, 0, 1);
        self.records.each(|key, _| {
            let id = match key {
                ProcessKey::Program => ProcessId::Program,
                ProcessKey::Session(viewer) => ProcessId::Session(viewer.as_str().to_string()),
                ProcessKey::Row(owner, row) => ProcessId::Row(owner.to_string(), row.to_string()),
                ProcessKey::Frame(key) => ProcessId::StoreCall(key.to_string()),
            };
            add(id, 0, false, false, 0, 1);
        });
        for (id, mailbox, held, asking, arrival, rank) in self.mailboxes() {
            add(id, mailbox, held, asking, arrival, rank);
        }
        rows.into_values().collect()
    }
}

/// The fields `kernel/index` answers.
const INDEX_FIELDS: &[&str] = &["orbitals", "initial", "shares", "transitions", "routes", "mounts", "hosts", "owners", "browser"];

/// The fields a `kernel/index` read answers when it names none: the per-trait lookups, as before.
const INDEX_DEFAULT: &[&str] = &["orbitals", "initial", "shares"];

/// The `want` of a `kernel/index` read: the fields asked for, every field when it names none.
fn index_want(options: &Value) -> Result<Vec<String>, String> {
    let all = || INDEX_DEFAULT.iter().map(|name| name.to_string()).collect::<Vec<_>>();
    let fields = match options {
        Value::Null => return Ok(all()),
        other => other.as_object().ok_or_else(|| "kernel/index: the options are a record { want? }".to_string())?,
    };
    if let Some(key) = fields.keys().find(|key| key.as_str() != "want") {
        return Err(format!("kernel/index: the options name `{}`, which it does not take", key.as_str()));
    }
    match fields.get("want") {
        None | Some(Value::Null) => Ok(all()),
        Some(want) => {
            let names = want
                .as_list()
                .and_then(|items| items.iter().map(|item| item.as_str().map(str::to_string)).collect::<Option<Vec<String>>>())
                .ok_or_else(|| "kernel/index: `want` must be a list of text".to_string())?;
            match names.iter().find(|name| !INDEX_FIELDS.contains(&name.as_str())) {
                Some(unknown) => Err(format!("kernel/index: `want` names `{unknown}`, which the index does not answer")),
                None => Ok(names),
            }
        }
    }
}

impl RuntimeKernel {
    /// The program tables the loader already holds, as `kernel/index` answers them: trait -> orbital, trait -> initial
    /// state name ("" when it declares none), and trait -> `$shared::<Entity>` key with the entity's intrinsic fields for
    /// each trait bound to a `[shared]` entity.
    pub(super) fn program_index(&self, want: &[String]) -> Value {
        let program = self.program();
        let mut orbitals = ValueMap::default();
        let mut initial = ValueMap::default();
        let mut shares = ValueMap::default();
        for (orbital, traits) in self.orbital_trait_names() {
            for name in traits {
                orbitals.insert(name.as_str().into(), Value::string(orbital.as_str()));
                let Some(def) = program.trait_definitions.get(&name) else { continue };
                let start = def.state_machine.states.iter().find(|state| state.is_initial == Some(true)).map_or("", |state| state.name.as_ref());
                initial.insert(name.as_str().into(), Value::string(start));
                let shared = def.linked_entity.as_deref().and_then(|linked| program.entity_definitions.get(linked).filter(|entity| entity.shared).map(|entity| (linked, entity)));
                if let Some((linked, entity)) = shared {
                    let intrinsic = crate::entity_access::intrinsic_field_names(entity).into_iter().map(Value::string).collect::<Vec<Value>>();
                    shares.insert(name.as_str().into(), record([("key", Value::string(format!("$shared::{linked}"))), ("intrinsic", Value::array(intrinsic))]));
                }
            }
        }
        let mut answer = ValueMap::default();
        for name in want {
            let value = match name.as_str() {
                "orbitals" => Value::object(orbitals.clone()),
                "initial" => Value::object(initial.clone()),
                "shares" => Value::object(shares.clone()),
                "transitions" => self.index_transitions(),
                "routes" => self.index_routes(),
                "mounts" => self.index_mounts(),
                "hosts" => self.index_hosts(),
                "owners" => self.index_owners(),
                "browser" => self.index_browser(),
                _ => continue,
            };
            answer.insert(name.as_str().into(), value);
        }
        Value::object(answer)
    }
}

impl StepKernel {
    /// The answer of `kernel/step`, or with `guards_only` of `kernel/guards`: the arm selection alone, no effect run.
    fn answer_step(&self, guest: &Value, request: &Value, guards_only: bool) -> Result<Value, String> {
        let prepared = match self.prepared_as(guest, request, false, guards_only) {
            Ok(prepared) => prepared,
            Err(failure) => return Ok(refused_step(request, failure)),
        };
        let Some(io) = self.asking.as_ref().filter(|_| prepared.hosted) else {
            return Ok(prepared.now().unwrap_or_else(|failure| refused_step(request, failure)));
        };
        // The step answers when its host has run it, holding no thread while it runs (G-ORBITAL-CORE-366).
        let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
            prepared.start(Box::new(move |answer| {
                done(answer.map_err(|failure| crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, failure)))
            }))
        }));
        Ok(match io.guest_work_at("kernel/step", work, vec![guest.clone(), request.clone()], None, None) {
            Ok(answer) => answer.unwrap_or(Value::Null),
            Err(failure) => refused_step(request, failure.message),
        })
    }

    /// A `snapshot`, `restore` or `drop-snapshot` command of `kernel/submit`, checked in the asking step and run in list order.
    fn sealing(&self, command: &str, guest: &Value, body: &Value) -> Result<Box<dyn FnOnce() -> Result<Value, String> + Send>, String> {
        let op = format!("kernel/submit: {command}");
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{op}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        let Value::String(handle) = guest else {
            return Err(format!("{op}: guest must be the handle program/open answered"));
        };
        if handle.as_str() == "self" {
            return Err(format!("{op}: invalid: a kernel does not seal its own state; name an opened guest"));
        }
        let session = self
            .guests
            .upgrade()
            .and_then(|open| open.read().get(handle.as_str()).cloned())
            .ok_or_else(|| format!("{op}: no open guest '{}' (it was never opened or is closed)", handle.as_str()))?;
        let source = match (&session.source, &session.host) {
            (Some(source), None) => Arc::clone(source),
            _ => return Err(format!("{op}: invalid: this guest's rows live in its host's store, not in memory; it cannot be sealed")),
        };
        let named = |body: &Value| match body.get("snapshot") {
            Some(Value::String(id)) => Ok(id.to_string()),
            _ => Err(format!("{op}: takes {{ snapshot: <the handle snapshot answered> }}")),
        };
        let (kernel, snapshots) = (Arc::clone(&session.kernel), Arc::clone(&session.snapshots));
        match command {
            "snapshot" => {
                if !matches!(body, Value::Bool(true)) {
                    return Err(format!("{op}: is written {{ snapshot: true }}"));
                }
                Ok(Box::new(move || {
                    let sealed = kernel.seal(source.copy_rows());
                    Ok(record([("snapshot", Value::string(snapshots.keep(sealed)))]))
                }))
            }
            "restore" => {
                let id = named(body)?;
                Ok(Box::new(move || {
                    let sealed = snapshots.get(&id).ok_or_else(|| format!("{op}: no snapshot '{id}' of this guest (it was never taken, was dropped, or is another guest's)"))?;
                    source.restore_rows(&sealed.rows);
                    kernel.unseal(&sealed);
                    Ok(Value::object(ValueMap::default()))
                }))
            }
            _ => {
                let id = named(body)?;
                Ok(Box::new(move || {
                    if snapshots.drop_one(&id) {
                        Ok(Value::object(ValueMap::default()))
                    } else {
                        Err(format!("{op}: no snapshot '{id}' of this guest (it was never taken, was dropped, or is another guest's)"))
                    }
                }))
            }
        }
    }

    /// A `mount` command of `kernel/submit`: records the page `route` resolves to as the guest's session page, in the
    /// named `session` or the guest's program session, as a route mount does, with no deliveries (the .lolo kernel steps the seeds).
    fn mounting(&self, guest: &Value, body: &Value) -> Result<Box<dyn FnOnce() -> Result<Value, String> + Send>, String> {
        let op = "kernel/submit: mount";
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{op}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        let Value::String(handle) = guest else {
            return Err(format!("{op}: guest must be the handle program/open answered"));
        };
        if handle.as_str() == "self" {
            return Err(format!("{op}: invalid: a kernel's own page is its host's; name an opened guest"));
        }
        let route = match body.get("route") {
            Some(Value::String(route)) => route.to_string(),
            _ => return Err(format!("{op}: takes {{ route: <the route text>, session?: <client session> }}")),
        };
        let session = match body.get("session") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) if !name.is_empty() => Some(name.to_string()),
            Some(_) => return Err(format!("{op}: `session` names a client session, as non-empty text")),
        };
        let opened = self
            .guests
            .upgrade()
            .and_then(|open| open.read().get(handle.as_str()).cloned())
            .ok_or_else(|| format!("{op}: no open guest '{}' (it was never opened or is closed)", handle.as_str()))?;
        let kernel = Arc::clone(&opened.kernel);
        Ok(Box::new(move || {
            let turn = match session.as_deref() {
                Some(name) => kernel.host_turn(Some(name)),
                None => kernel.program_turn(),
            };
            turn.record_route_page(&route).map_err(|error| format!("{op}: {error}"))?;
            Ok(Value::object(ValueMap::default()))
        }))
    }

    /// `kernel/submit hold-mail`: posted mail of the named kernel ("self" or an opened guest) waits for its `.lolo` kernel
    /// to take it, as a guest opened `kernel: "lolo"` does.
    fn holding_mail(&self, guest: &Value, body: &Value) -> Result<Box<dyn FnOnce() -> Result<Value, String> + Send>, String> {
        let op = "kernel/submit: hold-mail";
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{op}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        if !matches!(body, Value::Bool(true)) {
            return Err(format!("{op}: takes true"));
        }
        let kernel = match guest {
            Value::String(handle) if handle.as_str() == "self" => self
                .owner
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| format!("{op}: \"self\" names the kernel the step runs on, and this one is not shared"))?,
            Value::String(handle) => self
                .guests
                .upgrade()
                .and_then(|open| open.read().get(handle.as_str()).cloned())
                .map(|opened| Arc::clone(&opened.kernel))
                .ok_or_else(|| format!("{op}: no open guest '{}' (it was never opened or is closed)", handle.as_str()))?,
            _ => return Err(format!("{op}: guest must be \"self\" or the handle program/open answered")),
        };
        Ok(Box::new(move || {
            kernel.hold_mail_for_opener();
            Ok(Value::object(ValueMap::default()))
        }))
    }

    fn prepared(&self, guest: &Value, request: &Value, committing: bool) -> Result<PreparedStep, String> {
        self.prepared_as(guest, request, committing, false)
    }

    /// A step read and checked in the asking step, where its grant and position are, ready to run where it is or, for a
    /// guest's commit, wherever the host runs it.
    fn prepared_as(&self, guest: &Value, request: &Value, committing: bool, guards_only: bool) -> Result<PreparedStep, String> {
        let op = if committing { "kernel/commit" } else if guards_only { "kernel/guards" } else { "kernel/step" };
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{op}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        let Value::String(handle) = guest else {
            return Err(format!("{op}: guest must be the handle program/open answered"));
        };
        // "self" names the kernel the step runs on: a client kernel's .lolo kernel stepping its own traits inside the
        // client dispatch it runs, each step committed (EXEC-METAL-7).
        let stepping_self = handle.as_str() == "self";
        if stepping_self && !committing {
            return Err(format!("{op}: a step of \"self\" always commits; step it with kernel/commit"));
        }
        let (step_kernel, step_host, embedded): (Arc<RuntimeKernel>, Option<Arc<dyn super::guest_hosting::GuestHost>>, _) = if stepping_self {
            let owner = self
                .owner
                .get()
                .and_then(std::sync::Weak::upgrade)
                .ok_or_else(|| format!("{op}: \"self\" names the kernel the step runs on, and this one is not shared"))?;
            let host: Arc<dyn super::guest_hosting::GuestHost> = Arc::new(SelfHost(Arc::downgrade(&owner)));
            (owner, Some(host), Default::default())
        } else {
            let session = self
                .guests
                .upgrade()
                .and_then(|open| open.read().get(handle.as_str()).cloned())
                .ok_or_else(|| format!("{op}: no open guest '{}' (it was never opened or is closed)", handle.as_str()))?;
            (Arc::clone(&session.kernel), session.host.clone(), session.embedded_traits())
        };
        use orbital_core_base::operator_options::{KernelSubmitCommit, KernelStepRequest, OptionError};
        let read = if committing {
            KernelSubmitCommit::read(Some(request))
        } else {
            KernelStepRequest::read(Some(request)).map(|dry| {
                let KernelStepRequest { r#trait, from, event, payload, entity, entity_id, now, entry, delivery, mount, emitter, tick, facts, want: _ } = dry;
                KernelSubmitCommit { r#trait, from, event, payload, entity, entity_id, now, entry, delivery, mount, emitter, tick, facts, leg: None, run: None, session: None, request: None, route: None }
            })
        };
        let request = read.map_err(|error| match &error {
            OptionError::Unknown { field, .. } if !committing && KernelSubmitCommit::FIELDS.contains(&field.as_str()) => {
                format!("{op}: `{field}` is kernel/commit's, as a dry step never keeps a step; step it with kernel/commit")
            }
            _ => error.to_string(),
        })?;
        let delivery = match &request.delivery {
            None => None,
            Some(named) => Some(
                named
                    .get("at")
                    .and_then(Value::as_number)
                    .filter(|at| *at >= 0.0 && at.fract() == 0.0)
                    .map(|at| at as usize)
                    .ok_or_else(|| format!("{op}: the request's `delivery.at` must be the listen's position, a whole number"))?,
            ),
        };
        let leg = match &request.leg {
            None => None,
            Some(leg) if step_host.is_some() && !stepping_self => Some(leg.clone()),
            Some(_) => return Err(format!("{op}: a leg is a hosted split guest's; this guest has no host")),
        };
        let held_run = match &request.run {
            None => None,
            Some(run) if leg.is_some() => Some(run.clone()),
            Some(_) => return Err(format!("{op}: a held completion's `run` is stepped inside the leg settle handed it to; name `leg`")),
        };
        // EXEC-DIST-9: the step runs in that client session, as a guest dispatch naming it does (G-ORBITAL-CORE-266).
        let session = match &request.session {
            None => None,
            Some(name) if name.is_empty() => {
                return Err(format!("{op}: the request's `session` names a client session, as non-empty text"))
            }
            Some(_) if stepping_self || step_host.is_some() => {
                return Err(format!("{op}: `session` names the client session a step runs in on a guest with no host"))
            }
            Some(name) => Some(name.clone()),
        };
        let requested = match (request.request, &request.route) {
            (None | Some(false), None) => None,
            (Some(true), None) if session.is_some() => Some(None),
            (Some(true), Some(route)) if session.is_some() => Some(Some(route.clone())),
            (Some(true), _) if session.is_none() => {
                return Err(format!("{op}: `request` steps a client session's request; name its `session`"))
            }
            _ => return Err(format!("{op}: a request's step is `request: true`, with the `route` its mount opens when it names one")),
        };
        let commit = committing;
        let trait_name = request.r#trait.clone();
        let from = match (&leg, &request.from) {
            (_, Some(from)) => Some(from.clone()),
            (Some(_), None) => None,
            (None, None) if stepping_self => None,
            (None, None) => return Err(format!("{op}: the request's `from` must be a string")),
        };
        let tick = match &request.tick {
            None => None,
            Some(name) if delivery.is_none() => Some(name.clone()),
            Some(_) => return Err(format!("{op}: a tick is not a delivery; name `tick` or `delivery`, not both")),
        };
        if guards_only && (tick.is_some() || step_host.is_some()) {
            return Err(format!("{op}: a tick has no arms and a hosted guest's steps are its host's; step it with kernel/step"));
        }
        let event = match (delivery, &tick, &request.event) {
            (Some(_), _, event) | (None, Some(_), event) => event.clone().unwrap_or_default(),
            (None, None, Some(event)) => event.clone(),
            (None, None, None) => return Err(format!("{op}: the request's `event` must be a string")),
        };
        let entry = match request.entry {
            None => false,
            Some(flag) if !flag || delivery.is_none() => flag,
            Some(_) => return Err(format!("{op}: a delivery is not an entry; `entry` names a dispatch's own event")),
        };
        let facts = request.facts.unwrap_or(false);
        let mount = match &request.mount {
            None => None,
            Some(_) if delivery.is_none() => return Err(format!("{op}: `mount` names the route a `$MOUNT` delivery announces; it needs `delivery`")),
            Some(named) => Some((
                named.get("route").and_then(Value::as_str).map(str::to_string).ok_or_else(|| format!("{op}: the request's `mount.route` must be a string"))?,
                match named.get("crumb") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(crumb)) => Some(crumb.to_string()),
                    Some(_) => return Err(format!("{op}: the request's `mount.crumb` must be a string")),
                },
            )),
        };
        let emitter = match &request.emitter {
            None => None,
            Some(name) if delivery.is_some() => Some(name.clone()),
            Some(_) => return Err(format!("{op}: `emitter` names the trait a delivery's emit came from; it needs `delivery`")),
        };
        let entity_id = request.entity_id.clone();
        let now = match request.now {
            None => self.position(|position| position.now),
            Some(now) => now,
        };
        let payload = request.payload.clone().unwrap_or(Value::Null);
        let entity = request.entity.clone();
        let entered = step_kernel.host_turn(session.as_deref());
        // A client request's lifecycle step runs with the payload the host's request runs with (EXEC-DIST-18): the params
        // of the `route` its mount opens, which the session keeps; with none, those of the page the session opened.
        let payload = match &requested {
            Some(route) => {
                if let Some(route) = route {
                    entered.record_route_page(route)?;
                }
                let asked = crate::effects::response::EventRequest {
                    event: event.clone(),
                    target_trait: Some(trait_name.clone()),
                    client_id: session.clone(),
                    route: route.clone(),
                    ..Default::default()
                };
                entered.request_payload(&asked, payload)
            }
            None => payload,
        };
        drop(entered);
        let kernel = step_kernel;
        let hosted_guest = step_host.is_some() && !stepping_self;
        let host = step_host;
        let in_leg_host = host.clone();
        let held = held_run.clone();
        let later = committing && !stepping_self && host.is_none();
        let run = move |done: Option<StepDone>| -> Option<Result<Value, String>> {
            // A step of "self" is the asking process's own work inside its own turn (EXEC-METAL-7): it runs on that turn,
            // never as a message to the mailbox the turn holds. A hosted guest's step is posted by its host as the
            // guest's message; any other kernel's step is that kernel's message.
            let posted_by_host = stepping_self || host.is_some();
            let hosted_later = host.is_some() && !stepping_self;
            let step = move |process: &crate::kernel::Turn<'_>, later: Option<(Arc<RuntimeKernel>, Arc<orbital_core_base::sync::Mutex<Option<StepDone>>>)>| -> Result<_, KernelError> {
                let _session = session.as_deref().map(|name| process.enter_session(name));
                let from = match from {
                    Some(from) => from,
                    None => process.current_state_name(&trait_name, entity_id.as_deref()),
                };
                let input = IsolatedStep {
                    contained: host.is_none(),
                    own: stepping_self,
                    host: host.clone(),
                    embedded,
                    delivery,
                    entry,
                    facts,
                    mount,
                    tick: tick.as_deref(),
                    guards_only,
                    emitter: emitter.as_deref(),
                    leg: leg.as_deref(),
                    held: held.as_deref(),
                    commit,
                    trait_name: &trait_name,
                    entity_id: entity_id.as_deref(),
                    from: &from,
                    event: &event,
                    payload,
                    entity,
                    now,
                    session: session.as_deref(),
                    later,
                };
                Ok(process.step_isolated(input))
            };
            let settled = |sent: Result<Result<Value, String>, KernelError>| sent.map_err(|error| error.to_string()).and_then(|answer| answer);
            match done {
                // A commit into a guest kernel is the guest's message, answered when it has run (G-ORBITAL-CORE-366).
                Some(done) if !posted_by_host => {
                    kernel.program_turn().run_entry_later(move |process| step(process, None), move |sent| done(settled(sent)));
                    None
                }
                // A hosted guest's step is handed to its host's later form; its answer comes when the step's message lands.
                Some(done) if hosted_later => {
                    let slot = Arc::new(orbital_core_base::sync::Mutex::new(Some(done)));
                    let answered = settled(step(&kernel.program_turn(), Some((Arc::clone(&kernel), Arc::clone(&slot)))));
                    let unhanded = slot.lock().take();
                    if let Some(done) = unhanded {
                        done(answered);
                    }
                    None
                }
                Some(done) => {
                    done(settled(step(&kernel.program_turn(), None)));
                    None
                }
                None if posted_by_host => Some(settled(step(&kernel.program_turn(), None))),
                None => Some(settled(kernel.program_turn().run_entry(move |process| step(process, None)))),
            }
        };
        let in_leg = request.leg.clone();
        let unanswered = || Err("the step ended without an answer".to_string());
        let run = move |done: Option<StepDone>| -> Option<Result<Value, String>> {
            let tagged = move |answer: Result<Value, String>| answer.map_err(|error| format!("{op}: {error}"));
            match (in_leg_host, in_leg.as_deref(), held_run.as_deref(), done) {
                (Some(host), Some(leg), Some(held), done) => finish(tagged(host.in_leg_run(leg, held, Box::new(move || run(None).unwrap_or_else(unanswered)))), done),
                (Some(host), Some(leg), None, done) => finish(tagged(host.in_leg(leg, Box::new(move || run(None).unwrap_or_else(unanswered)))), done),
                (_, _, _, Some(done)) => run(Some(Box::new(move |answer| done(tagged(answer))))),
                (_, _, _, None) => run(None).map(tagged),
            }
        };
        Ok(PreparedStep { guest: committing && !stepping_self, hosted: hosted_guest, later, run: Box::new(run) })
    }
}

/// A `kernel/step` or a `kernel/submit` commit read and checked in the asking step.
pub(super) struct PreparedStep {
    /// A commit into an opened guest: its run may wait on the guest's own owners, so a keyed, routed call is handed to
    /// the host to run off the asking dispatch (G-ORBITAL-CORE-371).
    guest: bool,
    /// A step of a guest its host runs: its run waits on the host's reply.
    hosted: bool,
    /// A commit into a guest kernel no host runs: it can answer through a callback, holding no thread (G-ORBITAL-CORE-366).
    later: bool,
    run: Box<dyn FnOnce(Option<StepDone>) -> Option<Result<Value, String>> + Send>,
}

/// One command of a `kernel/submit`, read and checked in the asking step.
enum SubmitItem {
    Commit(Result<PreparedStep, String>),
    Queue(Result<(), String>),
    /// A snapshot, restore or drop of the guest's sealed state, run in list order.
    Seal(Result<Box<dyn FnOnce() -> Result<Value, String> + Send>, String>),
}

/// What is left of a `kernel/submit` and what it has answered.
struct SubmitChain {
    rest: std::collections::VecDeque<SubmitItem>,
    answers: Vec<Value>,
}

enum SubmitAdvance {
    Done(Value),
    Waiting(PreparedStep, SubmitChain),
}

/// The index `kernel/submit` answered as failed, `total` when none failed.
fn failed_at(answer: &Value, total: usize) -> usize {
    answer.get("failed").and_then(Value::as_number).map(|at| at as usize).unwrap_or(total)
}

impl SubmitChain {
    fn push_step(&mut self, step: Value) {
        self.answers.push(record([("step", step)]));
    }

    fn fail(mut self, message: String) -> SubmitAdvance {
        let at = self.answers.len();
        self.answers.push(record([("failure", Value::string(message))]));
        self.answers.extend(self.rest.iter().map(|_| Value::string("skipped".to_string())));
        SubmitAdvance::Done(record([("answers", Value::array(self.answers)), ("failed", count(at as u64))]))
    }

    /// Run the commands until one answers later or the list ends.
    fn advance(mut self) -> SubmitAdvance {
        while let Some(item) = self.rest.pop_front() {
            match item {
                SubmitItem::Queue(Ok(())) => self.answers.push(Value::object(ValueMap::default())),
                SubmitItem::Queue(Err(message)) | SubmitItem::Commit(Err(message)) | SubmitItem::Seal(Err(message)) => return self.fail(message),
                SubmitItem::Seal(Ok(run)) => match run() {
                    Ok(answer) => self.answers.push(answer),
                    Err(message) => return self.fail(message),
                },
                SubmitItem::Commit(Ok(prepared)) if prepared.later => return SubmitAdvance::Waiting(prepared, self),
                SubmitItem::Commit(Ok(prepared)) => match prepared.now() {
                    Ok(step) => self.push_step(step),
                    Err(message) => return self.fail(message),
                },
            }
        }
        SubmitAdvance::Done(record([("answers", Value::array(self.answers)), ("failed", Value::Null)]))
    }

    fn drive(self, done: crate::kernel::guest_hosting::GuestLegDone) {
        match self.advance() {
            SubmitAdvance::Done(answer) => done(Ok(answer)),
            SubmitAdvance::Waiting(prepared, chain) => prepared.start(Box::new(move |answer| {
                let next = match answer {
                    Ok(step) => {
                        let mut chain = chain;
                        chain.push_step(step);
                        chain.drive(done);
                        return;
                    }
                    Err(message) => chain.fail(message),
                };
                if let SubmitAdvance::Done(answer) = next {
                    done(Ok(answer));
                }
            })),
        }
    }
}

/// Where a step that answers later is answered.
type StepDone = Box<dyn FnOnce(Result<Value, String>) + Send>;

/// An answer made in place, handed to `done` when the step was asked to answer later.
fn finish(answer: Result<Value, String>, done: Option<StepDone>) -> Option<Result<Value, String>> {
    match done {
        Some(done) => {
            done(answer);
            None
        }
        None => Some(answer),
    }
}

impl PreparedStep {
    /// Run the step and wait for its answer.
    fn now(self) -> Result<Value, String> {
        (self.run)(None).unwrap_or_else(|| Err("the step ended without an answer".to_string()))
    }

    /// Start the step, answering through `done`.
    fn start(self, done: StepDone) {
        let _ = (self.run)(Some(done));
    }
}

/// The kernel a step runs on, as the host of its own `kernel/step "self"`: each step runs isolated on it, committed,
/// and joins the client dispatch its `.lolo` kernel is running.
struct SelfHost(std::sync::Weak<RuntimeKernel>);

impl SelfHost {
    fn owner(&self) -> Result<Arc<RuntimeKernel>, String> {
        self.0.upgrade().ok_or_else(|| "the kernel has ended".to_string())
    }
}

impl super::guest_hosting::GuestHost for SelfHost {
    fn kernel(&self) -> Arc<RuntimeKernel> {
        self.0.upgrade().expect("a step of \"self\" runs while its kernel lives")
    }
    fn environment_of(&self, _: &str) -> Option<String> {
        None
    }
    fn credential_of(&self, _: &str) -> Option<String> {
        None
    }
    fn deferred_denials(&self) -> Vec<(String, u64)> {
        Vec::new()
    }
    fn register(&self, _: OrbitalSchema) -> Result<(), String> {
        Err("a kernel stepping itself registers nothing".to_string())
    }
    fn mount(&self, _: Option<&str>, _: Option<&str>, _: &[crate::effects::MountSeed], _: Value) -> Result<crate::resumable::DispatchOutcomes, String> {
        Err("a kernel stepping itself mounts nothing".to_string())
    }
    fn dispatch(&self, _: &str, _: Option<&str>, _: &str, _: Value, _: Option<&super::HostViewer>, _: bool) -> Result<crate::resumable::DispatchOutcomes, String> {
        Err("a kernel stepping itself runs no whole dispatch".to_string())
    }
    fn request(&self, _: &Value, _: &orbital_core_base::value::ValueMap) -> Result<Value, crate::effects::executor::SubstrateFailure> {
        Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "a kernel stepping itself takes no events request"))
    }
    fn tick_pass(&self) -> Result<crate::resumable::DispatchOutcomes, String> {
        Ok(Vec::new())
    }
    fn step(&self, trait_name: &str, row: Option<&str>, event: &str, payload: Value, tick: Option<&str>, _leg: Option<&str>, _held: Option<&str>, frame: Option<super::guest_hosting::IsolatedFrame>) -> Result<crate::resumable::DispatchOutcomes, String> {
        self.owner()?.program_turn().step_self_run(trait_name, row, event, payload, tick, frame)
    }
}

/// One `kernel/step` request, read from its record.
pub(super) struct IsolatedStep<'a> {
    /// The step is of `"self"`: the kernel's own, inside the client dispatch its `.lolo` kernel runs, so it runs in place.
    own: bool,
    /// The guest has no host: its own rows answer its fetches and persists and every other ask fails in place, as a
    /// native dispatch into it does, so a step may run anything. A hosted guest's asks reach its host and are refused.
    contained: bool,
    /// The host of a hosted guest: it runs the step, I/O included (`GuestHost::step`).
    host: Option<Arc<dyn super::guest_hosting::GuestHost>>,
    /// The traits the guest's page embeds: each paint says whether its trait is one.
    embedded: std::collections::HashSet<String>,
    /// The position of the listen of `trait_name` this step is a delivery through: its `when`, `per` and `with` run on
    /// the raw `payload` first, and its trigger is the event fired.
    delivery: Option<usize>,
    /// The step is a dispatch's own event entering the kernel: its payload is checked against the event the trait
    /// declares first, as a dispatch's entry does (EXEC-EVAL-10), and a misfit runs nothing.
    entry: bool,
    /// The answer also reports what a client's leg planner decides from (`facts: true`), as this kernel computed it.
    facts: bool,
    /// The delivery is a route mount's `$MOUNT` (EXEC-SEED-7): its payload is the announcement of this route (and crumb),
    /// built by the guest as a native route mount builds it, in place of `payload`.
    mount: Option<(String, Option<String>)>,
    /// The tick of `trait_name` this step runs (its `appliesTo`, `afterEntryMs` and guard judged as a tick pass judges
    /// them, no payload), in place of an event.
    tick: Option<&'a str>,
    /// Only the arm selection runs: the answer is `kernel/guards`', and no effect runs.
    guards_only: bool,
    /// The open server leg this step commits into (`program/dispatch { lolo: "begin" }`): the step runs in the leg's
    /// session, its writes stay and its outcome joins the leg's.
    leg: Option<&'a str>,
    /// The held completion of the leg this step runs as (`run`, which settle handed it).
    held: Option<&'a str>,
    /// The step's writes and moves stay (`commit: true`, or a `leg`): nothing is restored after it.
    commit: bool,
    /// The trait whose emit this delivery carries: a refused `per` key is answered to it as `DELIVERY_REJECTED`, as a
    /// native delivery's is, or refuses the dispatch when it declares no listener for it.
    emitter: Option<&'a str>,
    trait_name: &'a str,
    entity_id: Option<&'a str>,
    from: &'a str,
    event: &'a str,
    payload: Value,
    /// The row the step reads; absent, the trait's (or keyed row's) row before any frame: declared defaults, then its
    /// stored row, as a native step reads a trait nothing has touched.
    entity: Option<Value>,
    now: f64,
    /// The session the step runs in, re-entered where a hosted guest's step lands.
    session: Option<&'a str>,
    /// For a hosted guest's step asked to answer later: the kernel it ends on and where its answer goes, taken when the
    /// step is handed to its host's later form (G-ORBITAL-CORE-366).
    later: Option<(Arc<RuntimeKernel>, Arc<orbital_core_base::sync::Mutex<Option<StepDone>>>)>,
}

/// What a step's answer is built from once its run has landed: owned, so a hosted guest's step can finish where its host
/// answers it.
struct IsolatedTail {
    hosted: bool,
    trait_name: String,
    event: String,
    row: String,
    entity_id: Option<String>,
    keyed: Option<String>,
    commit: bool,
    facts: bool,
    emitter: Option<String>,
    embedded: std::collections::HashSet<String>,
    trait_def: Arc<TraitDefinition>,
    before_slot: Arc<orbital_core_base::sync::Mutex<Option<Value>>>,
    program: bool,
    identity: Option<Arc<super::identity_session::RunIdentity>>,
    session: Option<String>,
}

/// The result of `trait_name` among a hosted guest's step outcomes.
fn hosted_step_of(outcomes: Result<crate::resumable::DispatchOutcomes, String>, trait_name: &str) -> Result<ProcessEventResult, Fault> {
    outcomes
        .and_then(|outcomes| {
            outcomes
                .into_iter()
                .find(|(name, _)| name == trait_name)
                .map(|(_, result)| result)
                .ok_or_else(|| format!("the host ran no step of {trait_name}"))
        })
        .map_err(|error| Fault::Kernel(KernelError::Internal(error)))
}

/// The effects a step may run as data; every other effect with a host or a side effect is an ask.
const STEP_EFFECTS: [&str; 7] = ["emit", "set", "render-ui", "navigate", "navigate-back", "log", "notify"];


/// The asks in `expr`, in walk order: each call whose head the operator table gives a host or a side effect and that
/// is not a step effect.
fn asks_in(expr: &SExpression, out: &mut Vec<String>) {
    match expr {
        SExpression::Array(items) => {
            if let Some(head) = items.first().and_then(SExpression::as_str) {
                let asks = !STEP_EFFECTS.contains(&head)
                    && matches!(
                        orbital_core_base::language::registry::lookup_operator(head),
                        Ok(Some(declared)) if declared.has_side_effects || declared.host.is_some()
                    );
                if asks && !out.iter().any(|seen| seen == head) {
                    out.push(head.to_string());
                }
            }
            for item in items.iter() {
                asks_in(item, out);
            }
        }
        SExpression::Object(fields) => {
            for value in fields.values() {
                asks_in(value, out);
            }
        }
        _ => {}
    }
}

impl RuntimeKernel {

}

impl crate::kernel::Turn<'_> {
    /// Set `trait_name` up as `frame` says: what a dry step restores when it ends. A guest with no host
    /// (`contained`) keeps a committed step in this kernel, so its keyed row is made on first use.
    pub(super) fn frame_isolated_step(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        frame: super::guest_hosting::IsolatedFrame,
        contained: bool,
    ) -> Result<Option<StepRestore>, Fault> {
        if frame.enter {
            self.start_from_initial(&[trait_name.to_string()]);
        }
        let held = self.snapshot_trait(trait_name, entity_id);
        let unmounted = held.state.is_empty();
        let held = if unmounted {
            TraitSnapshot { state: self.get_initial_state(trait_name).unwrap_or_default(), entity: held.entity }
        } else {
            held
        };
        let row = entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        let before = match frame.entity {
            Some(entity) => entity,
            None if frame.keep => {
                // As a native delivery makes it.
                if contained && self.is_keyed_row(trait_name, row) && self.keyed_instance_missing(trait_name, row) {
                    self.create_keyed_row(trait_name, row)?;
                }
                self.step_frame(trait_name, row).to_value()
            }
            None => {
                if row != crate::process_result::RUNTIME_SINGLETON {
                    self.create_keyed_row(trait_name, row)?;
                }
                let entity_type = self.program().trait_definitions.get(trait_name).and_then(|d| d.linked_entity.clone());
                self.unframed_trait_entity(trait_name, entity_type.as_deref().unwrap_or(trait_name), row).to_value()
            }
        };
        *frame.before.lock() = Some(before.clone());
        if frame.keep {
            return Ok(None);
        }
        self.restore_trait(trait_name, entity_id, TraitSnapshot { state: frame.from, entity: before });
        self.with_render_viewer(|viewer| self.renders.forget_traits(viewer, [trait_name]));
        Ok(Some(StepRestore { trait_name: trait_name.to_string(), row: entity_id.map(str::to_string), held, unmounted }))
    }

    pub(super) fn restore_isolated_step(&self, restore: StepRestore) {
        let StepRestore { trait_name, row, held, unmounted } = restore;
        self.restore_trait(&trait_name, row.as_deref(), held);
        if unmounted {
            self.remove_instance(&trait_name, row.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON));
        }
        self.with_render_viewer(|viewer| self.renders.forget_traits(viewer, [trait_name.as_str()]));
    }

    /// `kernel/step` on this (guest) kernel: the trait set to `from` and `entity`, one `event` processed with no cascade,
    /// then the trait restored and its renders dropped, so the guest holds nothing a step left. A transition whose
    /// `from --event-->` arms hold an ask is refused before anything runs.
    pub(super) fn step_isolated(&self, mut input: IsolatedStep<'_>) -> Result<Value, String> {
        let trait_def = self
            .program()
            .trait_definitions
            .get(input.trait_name)
            .cloned()
            .ok_or_else(|| format!("the guest has no trait \"{}\"", input.trait_name))?;
        // The row enters as native dispatch's intake renders it: declared instants in the `.mmmZ` form.
        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(input.trait_name);
        if let Some(canonical) = input.entity.as_ref().and_then(|row| super::row_intake::RowCheck { program: &self.program() }.canonical_row(entity_type, row)) {
            input.entity = Some(canonical);
        }
        if let Some((route, crumb)) = input.mount.take() {
            match self.route_mount_announcement(&route, crumb.as_deref()).map_err(|error| error.to_string())? {
                Some((_, announced)) => input.payload = announced,
                None => return Ok(not_delivered(&input, None)),
            }
        }
        let mut keyed: Option<String> = None;
        let mut delivery_view: Option<DispatchView> = None;
        let trigger: String;
        if let Some(at) = input.delivery {
            let listen = trait_def
                .listens
                .as_ref()
                .and_then(|all| all.get(at).cloned())
                .ok_or_else(|| format!("trait \"{}\" has no listen at position {at}", input.trait_name))?;
            trigger = listen.triggers.as_ref().unwrap_or(&listen.event).to_string();
            let passes = |guard: &SExpression| -> Result<bool, String> {
                let viewer = self.session_user().map_err(|fault| fault.into_kernel().to_string())?;
                // EXEC-EVAL-13: a listen's guard and its `per` key are units on the step budget, as the native cascade runs them.
                let _steps = self.enter_unit_steps(input.trait_name, &trigger, input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON));
                Ok(self.listen_guard_passes(guard, input.trait_name, input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON), &input.payload, input.from, input.now, &viewer, &DispatchView::default()))
            };
            if let Some(expr) = &listen.key {
                let user = self.session_user().map_err(|fault| fault.into_kernel().to_string())?;
                let key = ListenKey { expr: Arc::new(expr.clone()), emitter: String::new() };
                let key_steps = self.enter_unit_steps(input.trait_name, &trigger, input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON));
                match self.resolve_listen_key(&key, input.trait_name, &input.payload, user) {
                    Ok(row) => {
                        drop(key_steps);
                        match input.entity_id {
                        None => return Ok(key_required(&input, &row)),
                        Some(named) if named != row => {
                            return Err(format!("the delivery's per key names row \"{row}\", not the row \"{named}\" the request names"))
                        }
                        Some(_) => keyed = Some(row),
                        }
                    }
                    Err(reason) => {
                        let blocked = match &listen.guard {
                            Some(guard) => {
                                let viewer = self.session_user().map_err(|fault| fault.into_kernel().to_string())?;
                                let initial = self.get_initial_state(input.trait_name).unwrap_or_default();
                                !self.listen_guard_passes(guard, input.trait_name, input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON), &input.payload, &initial, input.now, &viewer, &DispatchView::default())
                            }
                            None => false,
                        };
                        if blocked {
                            return Ok(not_delivered(&input, None));
                        }
                        let Some(emitter) = input.emitter else {
                            return Ok(not_delivered(&input, Some(reason)));
                        };
                        let refused = self.refuse_key_of(input.trait_name, &trigger, emitter, &reason, &mut Vec::new());
                        let refusal = self.take_key_refusal();
                        return Ok(match refused {
                            Err(failure) => {
                                let mut answer = rejected(&input, failure.to_string());
                                if let (Some(refusal), Value::Object(fields)) = (refusal, &mut answer) {
                                    fields.insert("refusal".into(), refusal);
                                }
                                answer
                            }
                            Ok(payload) => {
                                let mut answer = not_delivered(&input, Some(reason));
                                if let Value::Object(fields) = &mut answer {
                                    fields.insert("deliveryRejected".into(), payload);
                                }
                                answer
                            }
                        });
                    }
                }
            }
            if let Some(guard) = &listen.guard {
                if !passes(guard)? {
                    let mut answer = not_delivered(&input, None);
                    if let (Some(row), Value::Object(fields)) = (keyed.as_deref(), &mut answer) {
                        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(input.trait_name);
                        let held = match &input.entity {
                            Some(entity) => SharedEntity::from_value(entity.clone()),
                            None => self.unframed_trait_entity(input.trait_name, entity_type, row),
                        };
                        fields.insert("quiet".into(), Value::Bool(self.row_quiet(&trait_def, entity_type, row, input.from, &held)));
                    }
                    return Ok(answer);
                }
            }
            let source = input.emitter.map(|emitter| self.emit_source(emitter)).unwrap_or_default();
            delivery_view = Some(DispatchView {
                event: Arc::new(crate::effects::response::delivery_record_value(&listen.event, &input.payload, &source)),
                ..DispatchView::default()
            });
            if let Some(mapping) = listen.payload_mapping.as_ref() {
                let mut ctx = BindingContextBuilder::new().payload(input.payload.clone()).build();
                self.meter(&mut ctx);
                input.payload = super::envelope::mapped_listen_payload(&Evaluator::new(), &ctx, Some(mapping), &input.payload);
            }
        } else {
            trigger = input.event.to_string();
        }
        let event = trigger.as_str();
        if input.entry {
            let mut payload = std::mem::take(&mut input.payload);
            let checked = self.require_payload([(input.trait_name, event)], &mut payload);
            input.payload = payload;
            match checked {
                Ok(()) => {}
                Err(KernelError::PayloadInvalid(message)) => return Ok(rejected(&input, message)),
                Err(other) => return Err(other.to_string()),
            }
        }
        let entity_id = keyed.as_deref().or(input.entity_id);
        let mut asks = Vec::new();
        for arm in trait_def
            .state_machine
            .transitions
            .iter()
            .filter(|t| input.tick.is_none() && t.event == event && t.from.states().contains(&input.from))
        {
            if input.contained {
                continue;
            }
            for effect in arm.effects.iter().flatten() {
                asks_in(effect, &mut asks);
            }
        }
        for declared in trait_def.ticks.iter().flatten().filter(|t| Some(t.name.as_str()) == input.tick) {
            if input.contained {
                continue;
            }
            for effect in &declared.effects {
                asks_in(effect, &mut asks);
            }
        }
        if !asks.is_empty() && input.host.is_none() && !input.guards_only {
            return Ok(record([
                ("fired", Value::Bool(false)),
                ("from", Value::string(input.from)),
                ("to", Value::string(input.from)),
                ("arm", Value::Null),
                ("entity", input.entity.unwrap_or(Value::Null)),
                ("emits", Value::array(Vec::<Value>::new())),
                ("effects", Value::array(Vec::<Value>::new())),
                ("guards", Value::array(Vec::<Value>::new())),
                ("failure", Value::Null),
                ("refused", Value::string("io")),
                ("asks", Value::array(asks.into_iter().map(Value::string).collect::<Vec<Value>>())),
                ("delivered", Value::Bool(true)),
                ("key", keyed.as_deref().map_or(Value::Null, Value::string)),
                ("keyRefused", Value::Null),
                ("keyRequired", Value::Bool(false)),
                ("rejected", Value::Null),
            ]));
        }
        if !input.own && self.inside_unit() {
            return Err("a guest step nested inside a run of this kernel is refused: a crossing is a message to its process, never a step in place".to_string());
        }
        let commit = input.commit;
        let frame = super::guest_hosting::IsolatedFrame {
            from: input.from.to_string(),
            entity: input.entity.take(),
            keep: commit,
            // EXEC-SEED-8: a mount's lifecycle seed enters its trait from the top, as `mount_traits` starts it natively.
            enter: commit
                && input.entry
                && !input.own
                && entity_id.is_none()
                && crate::effects::response::LifecycleEvent::parse(event).is_some(),
            before: Default::default(),
        };
        let before_slot = Arc::clone(&frame.before);
        // A hosted guest's frame goes with the step into the guest's own message; with no host this turn is that message.
        let (hosted_frame, restore) = if input.host.is_some() {
            (Some(frame), None)
        } else {
            (None, self.frame_isolated_step(input.trait_name, entity_id, frame, true).map_err(|fault| fault.into_kernel().to_string())?)
        };
        *self.scratch().dispatch_now.write() = Some(input.now);
        self.scratch().queue_directives.write().clear();
        self.scratch().isolated_directives.write().clear();
        let row = entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        // EXEC-FIELD-4: the step is this kernel's, so whether it is the program acting and who it steps as are this
        // kernel's own, never those of the run that asked for it on this thread.
        let program = match input.tick {
            Some(_) => self.thread_session().is_none(),
            None => {
                let (acting, continues) = self.program_session_step(input.trait_name);
                acting || continues
            }
        };
        let _program_step = self.enter_program_step(program);
        let identity = self
            .run_identity()
            .is_none()
            .then(|| self.starting_identity(self.thread_asker().as_ref().or(self.thread_session().as_ref())));
        let _identity = identity.clone().map(|identity| self.enter_run_identity(identity));
        let _kernel_answers = input.host.is_none().then(|| self.kernel().answer_contained_now_in(self.scratch()));
        let tail = IsolatedTail {
            hosted: input.host.is_some(),
            trait_name: input.trait_name.to_string(),
            event: event.to_string(),
            row: row.to_string(),
            entity_id: entity_id.map(str::to_string),
            keyed: keyed.clone(),
            commit,
            facts: input.facts,
            emitter: input.emitter.map(str::to_string),
            embedded: std::mem::take(&mut input.embedded),
            trait_def: Arc::clone(&trait_def),
            before_slot,
            program,
            identity,
            session: input.session.map(str::to_string),
        };
        let stepped_row = if input.tick.is_some() { Some(row) } else { entity_id };
        if let (Some(host), Some((kernel, slot))) = (&input.host, &input.later) {
            if let Some(done) = slot.lock().take() {
                let kernel = Arc::clone(kernel);
                host.step_later(input.trait_name, stepped_row, event, input.payload, input.tick, hosted_frame, Box::new(move |outcomes| {
                    let turn = kernel.program_turn();
                    let _session = tail.session.clone().map(|name| turn.enter_session(&name));
                    let _program_step = turn.enter_program_step(tail.program);
                    let _identity = tail.identity.clone().map(|identity| turn.enter_run_identity(identity));
                    let ran = hosted_step_of(outcomes, &tail.trait_name);
                    done(turn.finish_isolated(tail, ran, None));
                }));
                return Ok(Value::Null);
            }
        }
        *self.scratch().guards_only.write() = input.guards_only;
        let ran = match (&input.host, input.tick) {
            (Some(host), tick) => {
                let _host_answers = self.answer_now_in(self.scratch(), Arc::new(|_: &crate::resumable::IoRequest| None));
                hosted_step_of(host.step(input.trait_name, stepped_row, event, input.payload, tick, input.leg, input.held, hosted_frame), input.trait_name)
            }
            (None, tick) => {
                let payload = Arc::new(input.payload);
                self.replay_hostless(input.trait_name, entity_id, commit, || match tick {
                    Some(tick) => self.process_tick_in_dispatch(input.trait_name, row, row, tick),
                    None => self.process_event_in_dispatch(input.trait_name, entity_id, event, Arc::clone(&payload), delivery_view.as_ref(), false),
                })
            }
        };
        drop(_kernel_answers);
        *self.scratch().guards_only.write() = false;
        self.finish_isolated(tail, ran, restore)
    }

    /// The step of a guest with no host, run as a resumable step: a row ask bound to a store driver parks, the guest's own
    /// driver answers it in place ([`RuntimeKernel::answer_store_ask_here`]), and the step replays from its frame with the
    /// answer journaled (EXEC-STORE-4). A dry step (`commit` false) leaves the driver's traits as it found them.
    fn replay_hostless(
        &self,
        trait_name: &str,
        entity_id: Option<&str>,
        commit: bool,
        mut run: impl FnMut() -> Result<ProcessEventResult, Fault>,
    ) -> Result<ProcessEventResult, Fault> {
        let base = self.snapshot_trait(trait_name, entity_id);
        // A trait with no instance yet replays from its initial state, never from where the suspended run moved it.
        let base = if base.state.is_empty() { TraitSnapshot { state: self.get_initial_state(trait_name).unwrap_or_default(), entity: base.entity } } else { base };
        let mut journal = Vec::new();
        let mut reads = Default::default();
        let mut held: Vec<StepRestore> = Vec::new();
        let ran = loop {
            let asker = crate::resumable::Asker::new(self.asking_session()).in_context(self.thread_context());
            let (result, mut end) = self.kernel().io.run_step_as(journal, reads, asker, |io| {
                let _step = self.enter_in_step(io.step_handle().cloned());
                run()
            });
            let leftover = self.scratch().suspended_commit.write().take();
            let suspended = !end.pending.is_empty() || !end.store_asks.is_empty();
            if let (Some(unreached), false) = (&leftover, suspended) {
                self.return_unmoved(unreached);
            }
            if let Some(diverged) = end.diverged.take() {
                break Err(Fault::Kernel(KernelError::Internal(diverged.to_string())));
            }
            if !suspended {
                break result;
            }
            if result.is_ok() {
                break Err(Fault::Kernel(KernelError::Internal("a step committed while it awaited an ask".to_string())));
            }
            journal = std::mem::take(&mut end.journal);
            reads = end.reads;
            let several = end.store_asks.len() > 1;
            for ask in end.store_asks {
                if !commit {
                    held.extend(self.hold_driver_traits(&ask.driver));
                }
                let answer = self.answer_store_ask_here(&ask);
                journal.push(crate::resumable::Exchange::new(ask.request, answer).answered_ahead(several));
            }
            for request in end.pending {
                let answer = self.kernel().answer_hostless(&request);
                journal.push(crate::resumable::Exchange::new(request, answer));
            }
            self.restore_trait(trait_name, entity_id, base.clone());
        };
        for restore in held.into_iter().rev() {
            self.restore_isolated_step(restore);
        }
        ran
    }

    /// The traits of the store driver orbital `driver` as they stand, to be put back when a dry step ends.
    fn hold_driver_traits(&self, driver: &str) -> Vec<StepRestore> {
        let names: Vec<String> = {
            let program = self.program();
            program
                .trait_homes
                .iter()
                .filter(|(_, (schema, at))| program.schemas.get(schema).and_then(|s| s.orbitals.get(*at)).is_some_and(|o| o.name == driver))
                .map(|(name, _)| name.clone())
                .collect()
        };
        names
            .into_iter()
            .map(|trait_name| {
                let held = self.snapshot_trait(&trait_name, None);
                let unmounted = held.state.is_empty();
                let held = if unmounted { TraitSnapshot { state: self.get_initial_state(&trait_name).unwrap_or_default(), entity: held.entity } } else { held };
                StepRestore { trait_name, row: None, held, unmounted }
            })
            .collect()
    }

    /// A step's answer, built from its run once it has landed: framed, settled, its emits, repaints and paints.
    fn finish_isolated(&self, tail: IsolatedTail, ran: Result<ProcessEventResult, Fault>, restore: Option<StepRestore>) -> Result<Value, String> {
        let IsolatedTail { hosted, trait_name, event, row, entity_id, keyed, commit, facts, emitter, embedded, trait_def, before_slot, .. } = tail;
        let (trait_name, event, row, entity_id) = (trait_name.as_str(), event.as_str(), row.as_str(), entity_id.as_deref());
        let framed = (!hosted && ran.is_ok()).then(|| self.step_frame(trait_name, row));
        self.settle_mem(commit && ran.is_ok());
        self.settle_gpu(commit && ran.is_ok());
        // A committed step ends the dispatch the .lolo kernel runs for that row, so its deadlines are read again here, by the
        // one function a native dispatch's end uses (EXEC-TICK-9).
        if let (true, false, Ok(result)) = (commit, hosted, &ran) {
            if result.executed {
                self.rearm_deadlines(&vec![(trait_name.to_string(), result.clone())]);
            }
        }
        *self.scratch().dispatch_now.write() = None;
        let mut directed = self.take_queue_directives();
        directed.extend(std::mem::take(&mut *self.scratch().isolated_directives.write()));
        if let Some(restore) = restore {
            self.restore_isolated_step(restore);
        }
        let mut result = ran.map_err(|fault| fault.into_kernel().to_string())?;
        self.canonical_emits(trait_name, Some(&mut result));
        let before = before_slot.lock().take().ok_or_else(|| "the host ran the step without framing it".to_string())?;
        let residence = facts
            .then(|| orbital_core_base::runs_on::Residence::of_entities(self.program().entity_definitions.values()).with_operator_sites(Arc::clone(&self.program().operator_sites)));
        let mut answer = step_answer(&result, keyed.as_deref(), before, residence.as_ref());
        if let (Some(framed), Value::Object(fields)) = (framed, &mut answer) {
            fields.insert("entity".into(), result.entity_data.merged(&framed).to_value());
        }
        if let (true, Value::Object(fields)) = (facts, &mut answer) {
            fields.insert("owesHost".into(), Value::Bool(self.step_owes_host(trait_name, &result)));
            fields.insert("entryBefore".into(), result.entry.as_ref().map_or(Value::Null, |entry| entry.entity_before.to_value()));
            fields.insert("payload".into(), Value::clone(&result.payload));
            fields.insert("trait".into(), Value::string(trait_name));
            fields.insert("event".into(), Value::string(event));
            fields.insert("emitter".into(), emitter.as_deref().map_or(Value::Null, Value::string));
            fields.insert("viewerGuarded".into(), Value::Bool(self.guards_read_viewer(trait_name, event)));
        }
        let repainted = self.step_repaints(trait_name, row, &result, commit)?;
        if let Value::Object(fields) = &mut answer {
            let repaints = repainted.iter().map(|(child, ran)| {
                record([
                    ("trait", Value::string(child.as_str())),
                    ("event", ran.event.as_deref().map_or(Value::Null, Value::string)),
                    ("from", Value::string(ran.previous_state.as_str())),
                    ("to", Value::string(ran.new_state.as_str())),
                    ("fired", Value::Bool(ran.executed)),
                    ("callsite", ran.callsite_payload.clone().unwrap_or(Value::Null)),
                ])
            });
            fields.insert("repaints".into(), Value::array(repaints.collect::<Vec<Value>>()));
        }
        let ran: Vec<(String, ProcessEventResult)> = std::iter::once((trait_name.to_string(), result.clone())).chain(repainted).collect();
        let response = crate::effects::response::EventResponse::from_process_results(&ran, trait_name, event);
        let (rendered, navigations) = super::guests::paints_of(&response, &super::guests::painter_orbitals(self.kernel(), &ran), &embedded);
        if let Value::Object(fields) = &mut answer {
            let seen = |emit: &Value| -> Value {
                let Value::Object(emit) = emit else { return emit.clone() };
                let mut shown = emit.get("payload").cloned();
                if let Some(Value::String(event)) = emit.get("event") {
                    self.redact_sealed_payload(trait_name, event.as_str(), &mut shown);
                }
                let mut emit = (**emit).clone();
                emit.insert("seen".into(), shown.unwrap_or(Value::Null));
                Value::object(emit)
            };
            if let Some(Value::Array(emits)) = fields.get("emits") {
                let emits = emits.view().iter().map(|emit| seen(&emit)).collect::<Vec<Value>>();
                fields.insert("emits".into(), Value::array(emits));
            }
            let queue = directed.into_iter().map(|(event, front)| record([("event", Value::string(event)), ("front", Value::Bool(front))]));
            fields.insert("queue".into(), Value::array(queue.collect::<Vec<Value>>()));
            fields.insert("rendered".into(), Value::array(rendered));
            fields.insert("navigations".into(), Value::array(navigations));
        }
        if let (Some(row), Value::Object(fields)) = (entity_id.filter(|row| self.is_keyed_row(trait_name, row)), &mut answer) {
            let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
            fields.insert("quiet".into(), Value::Bool(self.row_quiet(&trait_def, entity_type, row, &result.new_state, &result.entity_data)));
        }
        if let (Some(message), Value::Object(fields)) = (self.emit_rejection(trait_name, Some(&result)), &mut answer) {
            fields.insert("rejected".into(), Value::string(message));
        }
        Ok(answer)
    }

    /// The call-site repaints a step's composition calls for (EXEC-RENDER-8), run on this guest as a native dispatch
    /// runs them right after the step; a step that is not kept leaves every child it repainted as it was.
    fn step_repaints(&self, trait_name: &str, row: &str, result: &ProcessEventResult, commit: bool) -> Result<crate::resumable::DispatchOutcomes, String> {
        let capture_children = Arc::clone(&self.program().capture_children);
        if !result.executed || !capture_children.contains_key(trait_name) {
            return Ok(Vec::new());
        }
        let mut reached: Vec<String> = Vec::new();
        let mut walk = vec![trait_name.to_string()];
        while let Some(name) = walk.pop() {
            for child in capture_children.get(&name).cloned().unwrap_or_default() {
                if !reached.contains(&child) {
                    reached.push(child.clone());
                    walk.push(child);
                }
            }
        }
        let entity_id = (row != crate::process_result::RUNTIME_SINGLETON).then_some(row);
        let held: Vec<(String, TraitSnapshot, Option<Value>)> = if commit {
            Vec::new()
        } else {
            reached
                .iter()
                .map(|child| {
                    let composed = self.composed_of(child);
                    (child.clone(), self.snapshot_trait(child, entity_id), composed)
                })
                .collect()
        };
        let walked = self.repaint_walk(row, trait_name, result).map_err(|fault| fault.into_kernel().to_string());
        for (child, mut snapshot, composed) in held {
            let unmounted = snapshot.state.is_empty();
            if unmounted {
                snapshot.state = self.get_initial_state(&child).unwrap_or_default();
            }
            self.restore_trait(&child, entity_id, snapshot);
            if unmounted {
                self.remove_instance(&child, row);
            }
            self.set_composed(&child, composed);
            self.with_render_viewer(|viewer| self.renders.forget_traits(viewer, [child.as_str()]));
        }
        walked
    }
}

/// The answer of a keyed delivery that named no row: its `per` key, for the caller to step that row (EXEC-STEP-1a).
/// The answer of an entry whose payload does not fit its declared event: nothing ran, and `rejected` carries the
/// refusal a native dispatch answers.
fn rejected(input: &IsolatedStep<'_>, message: String) -> Value {
    let mut answer = not_delivered(input, None);
    if let Value::Object(fields) = &mut answer {
        fields.insert("rejected".into(), Value::string(message));
    }
    answer
}

/// The answer of a `kernel/step` that could not run (G-STD-446): nothing ran, and `failure` carries the reason.
/// The answer fields `kernel/guards` keeps of a step's.
const GUARDS_ANSWER: &[&str] = &["arm", "guards", "failure"];

/// The fields of a step's answer a `want` may name.
const STEP_ANSWER_FIELDS: &[&str] = &[
    "fired", "from", "to", "arm", "before", "entity", "emits", "effects", "guards", "failure", "refused", "asks", "delivered", "key", "keyRefused", "keyRequired",
    "rejected", "deliveryRejected", "quiet", "rendered", "navigations", "queue", "repaints", "owesHost", "entryBefore", "payload", "trait", "event", "emitter", "viewerGuarded",
    "refusal",
];

/// The `want` of a `kernel/step` request: the answer fields it asks for, `None` when it names none.
fn wanted(request: &Value) -> Result<Option<Vec<String>>, String> {
    let names = match request.get("want") {
        None | Some(Value::Null) => return Ok(None),
        Some(want) => want
            .as_list()
            .and_then(|items| items.iter().map(|item| item.as_str().map(str::to_string)).collect::<Option<Vec<String>>>())
            .ok_or_else(|| "kernel/step: `want` must be a list of text".to_string())?,
    };
    match names.iter().find(|name| !STEP_ANSWER_FIELDS.contains(&name.as_str())) {
        Some(unknown) => Err(format!("kernel/step: `want` names `{unknown}`, which a step does not answer")),
        None => Ok(Some(names)),
    }
}

/// `answer` holding only the fields `want` names, in the order it names them; a field the step did not answer is absent.
fn narrowed<N: AsRef<str>>(answer: Value, want: Option<&[N]>) -> Value {
    let (Some(want), Value::Object(fields)) = (want, &answer) else { return answer };
    Value::object(want.iter().filter_map(|name| fields.get(name.as_ref()).map(|value| (name.as_ref().into(), value.clone()))).collect::<ValueMap>())
}

fn refused_step(request: &Value, failure: String) -> Value {
    let from = request.get("from").and_then(Value::as_str).map_or(Value::Null, Value::string);
    record([
        ("fired", Value::Bool(false)),
        ("delivered", Value::Bool(false)),
        ("from", from.clone()),
        ("to", from),
        ("arm", Value::Null),
        ("entity", request.get("entity").cloned().unwrap_or(Value::Null)),
        ("emits", Value::array(Vec::<Value>::new())),
        ("effects", Value::array(Vec::<Value>::new())),
        ("guards", Value::array(Vec::<Value>::new())),
        ("failure", Value::string(failure)),
        ("refused", Value::Null),
        ("asks", Value::array(Vec::<Value>::new())),
        ("key", Value::Null),
        ("keyRefused", Value::Null),
        ("keyRequired", Value::Bool(false)),
        ("rejected", Value::Null),
    ])
}

fn key_required(input: &IsolatedStep<'_>, row: &str) -> Value {
    let mut answer = not_delivered(input, None);
    if let Value::Object(fields) = &mut answer {
        fields.insert("key".into(), Value::string(row));
        fields.insert("keyRequired".into(), Value::Bool(true));
    }
    answer
}

/// The answer of a delivery its listen held back: by its `when` guard (`refused` none) or by a `per` key that did not name
/// a row (`refused` the reason). Nothing ran.
fn not_delivered(input: &IsolatedStep<'_>, key_refused: Option<String>) -> Value {
    record([
        ("fired", Value::Bool(false)),
        ("delivered", Value::Bool(false)),
        ("from", Value::string(input.from)),
        ("to", Value::string(input.from)),
        ("arm", Value::Null),
        ("entity", input.entity.clone().unwrap_or(Value::Null)),
        ("emits", Value::array(Vec::<Value>::new())),
        ("effects", Value::array(Vec::<Value>::new())),
        ("guards", Value::array(Vec::<Value>::new())),
        ("failure", Value::Null),
        ("refused", Value::Null),
        ("asks", Value::array(Vec::<Value>::new())),
        ("key", Value::Null),
        ("keyRefused", key_refused.map_or(Value::Null, Value::string)),
        ("keyRequired", Value::Bool(false)),
        ("rejected", Value::Null),
    ])
}

fn step_answer(
    result: &ProcessEventResult,
    key: Option<&str>,
    before: Value,
    facts: Option<&orbital_core_base::runs_on::Residence>,
) -> Value {
    let emits = result
        .effect_results
        .iter()
        .filter(|ran| !ran.is_failed())
        .filter_map(|ran| match &ran.effect {
            Effect::Emit { event, payload } => Some(with_outcome(
                record([
                    ("event", Value::string(event.as_str())),
                    ("payload", payload.clone()),
                    ("completion", Value::Bool(ran.completion)),
                ]),
                ran,
                facts,
            )),
            _ => None,
        })
        .collect::<Vec<Value>>();
    let effects = result
        .effect_results
        .iter()
        .filter_map(|ran| match &ran.effect {
            Effect::Emit { .. } | Effect::Set { .. } => None,
            Effect::RenderUi { slot, content } => Some(record([
                ("type", Value::string("render-ui")),
                ("slot", Value::string(slot.as_str())),
                ("content", content.clone()),
            ])),
            other => serde_json::to_value(other)
                .ok()
                .and_then(|json| orbital_core_base::json_value::from_json_value::<Value>(&json).ok()),
        }
        .map(|entry| with_outcome(entry, ran, facts)))
        .collect::<Vec<Value>>();
    let guards = result
        .guards
        .iter()
        .map(|tried| record([("arm", count(tried.arm as u64)), ("passed", Value::Bool(tried.guard.passed))]))
        .collect::<Vec<Value>>();
    record([
        ("fired", Value::Bool(result.executed)),
        ("from", Value::string(result.previous_state.as_str())),
        ("to", Value::string(result.new_state.as_str())),
        ("arm", result.fired_arm.map_or(Value::Null, |arm| count(arm as u64))),
        ("before", before),
        ("entity", result.entity_data.to_value()),
        ("emits", Value::array(emits)),
        ("effects", Value::array(effects)),
        ("guards", Value::array(guards)),
        ("failure", result.failure.as_deref().map_or(Value::Null, Value::string)),
        ("refused", Value::Null),
        ("asks", Value::array(Vec::<Value>::new())),
        ("delivered", Value::Bool(true)),
        ("key", key.map_or(Value::Null, Value::string)),
        ("keyRefused", Value::Null),
        ("keyRequired", Value::Bool(false)),
        ("rejected", Value::Null),
    ])
}

/// An effect's entry with what became of it (`facts: true`): ran, skipped, delegated, asked or failed; a delegated one
/// also says where its leg runs and whether it touches browser-stored rows (`LegTouch::of_effect`, EXEC-DIST-6).
fn with_outcome(mut entry: Value, ran: &EffectResult, facts: Option<&orbital_core_base::runs_on::Residence>) -> Value {
    let Some(residence) = facts else { return entry };
    if let Value::Object(fields) = &mut entry {
        let outcome = match &ran.outcome {
            EffectOutcome::Executed => "ran",
            EffectOutcome::NoOp(_) => "skipped",
            EffectOutcome::Delegated(_) => "delegated",
            EffectOutcome::HostAsked => "asked",
            EffectOutcome::Failed => "failed",
        };
        fields.insert("outcome".into(), Value::string(outcome));
        if matches!(ran.outcome, EffectOutcome::Delegated(_)) {
            let touch = orbital_core_base::runs_on::LegTouch::of_effect(&ran.effect, residence);
            fields.insert("residence".into(), Value::string(if touch.server_work { "server" } else { "browser" }));
            fields.insert("browserRows".into(), Value::Bool(touch.browser_rows));
        }
    }
    entry
}

/// `queue` with every item whose event is `event` moved to the front (or back), keeping their relative order.
fn moved(queue: VecDeque<CascadeItem>, event: &str, front: bool) -> VecDeque<CascadeItem> {
    let (moving, rest): (VecDeque<CascadeItem>, VecDeque<CascadeItem>) = queue.into_iter().partition(|item| item.event == event);
    let (first, second) = if front { (moving, rest) } else { (rest, moving) };
    first.into_iter().chain(second).collect()
}

impl crate::kernel::Turn<'_> {
    /// What this turn's pure `kernel/*` reads see: the shared kernel state over its own run's scratch.
    pub(super) fn step_kernel(&self) -> StepKernel {
        StepKernel { state: Arc::clone(&self.introspect), scratch: self.scratch(), asking: None, mailbox: self.mailbox().cloned().map(StepMailbox::Message) }
    }

    /// [`Self::step_kernel`] as a step's `kernel/*` operators read it: it asks through the step's own port.
    pub(super) fn step_kernel_asking(&self) -> StepKernel {
        StepKernel { asking: Some(self.step_io()), ..self.step_kernel() }
    }

    pub(super) fn kernel_introspect(&self) -> Arc<dyn KernelIntrospect> {
        let mut step = self.step_kernel_asking();
        step.mailbox = step.mailbox.take().map(|held| match held {
            StepMailbox::Message(mailbox) => StepMailbox::Named { pool: mailbox.pool, process: mailbox.process.clone() },
            named => named,
        });
        Arc::new(step)
    }
}

impl RuntimeKernel {
    /// Note the scratch of a unit a turn enters, so the introspection counts see it while the unit steps.
    pub(crate) fn enter_scratch(&self, scratch: &Arc<super::run_scratch::RunScratch>) {
        self.introspect.enter_scratch(scratch);
    }

    /// The unit [`Self::enter_scratch`] noted has ended.
    pub(crate) fn leave_scratch(&self, scratch: &Arc<super::run_scratch::RunScratch>) {
        self.introspect.leave_scratch(scratch);
    }

    /// `program/inputs { turns }`'s `tables`: `[{ table, entries }]`, how many entries each kernel table holds now. The
    /// owner kernels share these tables, so the program kernel's are the whole program's. One lock at a time.
    pub fn tables_fact(&self) -> Value {
        let (renders, render_maps) = (self.renders.instance_count(), self.renders.map_count());
        let frames = self.records.count(|record| record.frames.len());
        let states = self.records.state_count();
        let deferred_asks: usize = self.records.deferred_count();
        let sessions = self.records.count(|record| usize::from(record.identity.is_some()));
        let ended_sessions = self.sessions.ended_sessions.read().len();
        let mailboxes = self.waiting_messages();
        let deadlines = self.armed_rows();
        let mut counted: Vec<(&'static str, usize)> = vec![
            ("renders", renders),
            ("renderMaps", render_maps),
            ("frames", frames),
            ("states", states),
            ("deferredAsks", deferred_asks),
            ("sessions", sessions),
            ("endedSessions", ended_sessions),
            ("mailboxes", mailboxes),
            ("deadlines", deadlines),
        ];
        counted.extend(self.more_tables());
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        counted.extend(crate::os_host::supervise::supervised_tables());
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        counted.extend(super::scheduler::scheduler_tables());
        let tables: Vec<Value> = counted
        .into_iter()
        .map(|(table, entries)| record([("table", Value::string(table)), ("entries", Value::Number(entries as f64))]))
        .collect();
        Value::array(tables)
    }

    /// The rest of `tables_fact`'s rows: the tables a session, an ask, a row, a thread or a dispatch keys, the shared
    /// ones read once, each owner kernel's own summed over the program's kernels, then the host's. One lock at a time.
    fn more_tables(&self) -> Vec<(&'static str, usize)> {
        let session_lives = self.session_lives.life_count();
        let left_waiting = self.session_lives.left_waiting_count();
        let themes = self.records.count(|record| usize::from(record.theme.is_some()));
        let locales = self.records.count(|record| usize::from(record.locale.is_some()));
        let pages = self.records.count(|record| usize::from(record.page.is_some()));
        let view_records = self.view_records.retained();
        let view_record_frames = self.view_records.frame_count();
        let view_record_bytes = usize::try_from(self.view_records.frame_bytes()).unwrap_or(usize::MAX);
        let scratch_sessions = self.view_records.scratch_count();
        let inbound_views = self.inbound_views.view_count();
        let mount_clients = self.mount_ledger.read().client_count();
        let mounted_traits = self.mount_ledger.read().mounted_count();
        let deadlines_fired = self.fired_rows();
        let deadline_instants_failed = self.failed_instants();
        let keyed_parks = self.keyed_open_count();
        let completions_dropped = self.keyed_parks.completions_dropped();
        let shared_reads = self.store_calls.in_flight_count();
        let store_call_bookings = self.store_calls.booking_count();
        let store_call_mailboxes = self.store_call_mailbox_count();
        let deliveries_seen = self.deliveries.read().seen_count();
        let (store_calls, retired_store_asks) = self.records.frame_counts();
        let store_seeds = self.store_seeds.lock().len();
        let carried_rows = self.records.count(|record| record.carried_rows.len());
        let composed_callsite = self.records.count(|record| record.composed.len());
        let composed_callsite_bytes = {
            let mut held = orbital_core_base::held::HeldBytes::default();
            self.records.count(|record| {
                for value in record.composed.values() {
                    held.value(value);
                }
                0
            });
            usize::try_from(held.bytes()).unwrap_or(usize::MAX)
        };
        let repaint_seen = self.records.count(|record| record.repaint_seen.values().map(HashMap::len).sum());
        let removed_rows = self.records.count(|record| record.removed_rows.len());
        let capture_children: usize = self.program().capture_children.values().map(Vec::len).sum();
        let guests = self.guests.read().len();
        let reply_waiters = self.reply_waiters.lock().len();
        let render_slots = self.renders.slot_count();
        let render_host_paints = self.renders.host_paint_count();
        let render_rows_written = self.renders.rows_written_count();
        let mem_entries = self.mem.read().entry_count();
        let gpu_entries = self.gpu.entry_count();
        let lazy_pending = self.lazy_pending().len();
        let mut counted: Vec<(&'static str, usize)> = vec![
            ("sessionLives", session_lives),
            ("leftWaiting", left_waiting),
            ("sessionsEnding", self.session_lives.ending_count()),
            ("askIdentities", self.session_lives.ask_identity_count()),
            ("themes", themes),
            ("locales", locales),
            ("pages", pages),
            ("viewRecords", view_records),
            ("viewRecordFrames", view_record_frames),
            ("viewRecordBytes", view_record_bytes),
            ("scratchSessions", scratch_sessions),
            ("inboundViews", inbound_views),
            ("mountClients", mount_clients),
            ("mountedTraits", mounted_traits),
            ("deadlinesFired", deadlines_fired),
            ("deadlineInstantsFailed", deadline_instants_failed),
            ("keyedParks", keyed_parks),
            ("completionsDropped", completions_dropped),
            ("sharedReads", shared_reads),
            ("storeCallBookings", store_call_bookings),
            ("storeFrameMailboxes", store_call_mailboxes),
            ("deliveriesSeen", deliveries_seen),
            ("storeAskFrames", store_calls),
            ("retiredStoreAsks", retired_store_asks),
            ("storeSeeds", store_seeds),
            ("carriedRows", carried_rows),
            ("composedCallsite", composed_callsite),
            ("composedCallsiteBytes", composed_callsite_bytes),
            ("repaintSeen", repaint_seen),
            ("removedRows", removed_rows),
            ("captureChildren", capture_children),
            ("guests", guests),
            ("replyWaiters", reply_waiters),
            ("renderSlots", render_slots),
            ("renderHostPaints", render_host_paints),
            ("renderRowsWritten", render_rows_written),
            ("memEntries", mem_entries),
            ("gpuEntries", gpu_entries),
            ("lazyPending", lazy_pending),
        ];
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        counted.push(("blockedInPlaceWaits", super::scheduler::SCHEDULER_BLOCKS.load(std::sync::atomic::Ordering::Relaxed)));
        match self.entity_source.count() {
            Ok(rows) => counted.push(("rows", rows)),
            Err(error) => {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, %error, "the store could not count its rows");
                counted.push(("rowsUncounted", 1));
            }
        }
        #[cfg(feature = "wire-drivers")]
        {
            let tls_sockets = self.tls.open_count();
            let tls_pending = self.tls.pending_count();
            let tls_parks = self.tls.parks_count();
            let tls_tombstones = self.tls.tombstone_count();
            let plain_socket_holds = self.tls.plain_hold_count();
            counted.extend([
                ("tlsSockets", tls_sockets),
                ("tlsPending", tls_pending),
                ("tlsParks", tls_parks),
                ("tlsTombstones", tls_tombstones),
                ("plainSocketHolds", plain_socket_holds),
            ]);
        }
        let (mount_held, mount_awaiting) = self.records.mount_counts();
        let (mut program_inbox, mut asker_inbox) = (0, 0);
        let (mut settled_rows, mut render_scopes, mut step_costs, mut dispatch_peaks) = (0, 0, 0, 0);
        let client_run = self.introspect.client_run.lock().as_ref().map_or(0, Vec::len);
        for scratch in self.introspect.live_scratches() {
            program_inbox += scratch.program_inbox.read().len();
            asker_inbox += scratch.asker_inbox.read().len();
            render_scopes += scratch.render_scopes.read().len();
            settled_rows += scratch.settled_rows.read().len();
        }
        step_costs += self.step_costs.iter().map(|shard| shard.lock().values().flat_map(|by_trait| by_trait.values()).map(|by_event| by_event.len()).sum::<usize>()).sum::<usize>();
        dispatch_peaks += self.dispatch_peaks_count();
        counted.extend([
            ("mountHeld", mount_held),
            ("mountAwaiting", mount_awaiting),
            ("programInbox", program_inbox),
            ("askerInbox", asker_inbox),
            ("settledRows", settled_rows),
            ("renderScopes", render_scopes),
            ("clientRun", client_run),
            ("stepCosts", step_costs),
            ("dispatchPeaks", dispatch_peaks),
        ]);
        let (sessions_waiting, dispatches_waiting) = self.session_call_counts();
        counted.extend([("sessionsWaitingOnCalls", sessions_waiting), ("dispatchesWaitingOnSessions", dispatches_waiting)]);
        let (calls_open, callers_waiting) = self.owner_call_counts();
        counted.extend([("ownerCallsOpen", calls_open), ("ownerCallersWaiting", callers_waiting)]);
        counted.extend(self.session_lives.pending_tables());
        counted.push(("storeCallsOldestMs", self.store_calls.oldest_age_ms()));
        counted.push(("ownerDecidedLegs", self.owner_decided_legs()));
        counted.push(("yieldedTurns", self.yielded_turn_count()));
        counted.push(("unitStepsPeak", usize::try_from(self.unit_steps_peak()).unwrap_or(usize::MAX)));
        let (viewer_open, viewer_queued) = self.viewer_dispatch_counts();
        counted.extend([("viewerDispatchesOpen", viewer_open), ("viewerDispatchesQueued", viewer_queued)]);
        counted.push(("parkedCalls", self.parked_call_count()));
        counted.push(("parkedOwnerCalls", self.parked_owner_call_count()));
        counted.extend(self.park_tables());
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        counted.extend(super::scheduler::run_next_tables());
        counted.push(("dispatchesCrashed", self.dispatches_crashed()));
        counted.push(("ownersHeldByParks", self.owner_hold_count()));
        counted.push(("rowChecksSkippedNoShape", self.rows.unchecked.count()));
        counted.extend(self.refusals.tables());
        counted.push(("viewRecordLogEntries", self.view_records.log_entries()));
        counted.push(("viewRecordLogBytes", usize::try_from(self.view_records.log_bytes()).unwrap_or(usize::MAX)));
        counted.extend(self.load_check_tables());
        counted.extend(self.due_tick_tables());
        counted.push(("droppedAsks", self.dropped_ask_count()));
        counted.push(("rowInstancesHeldByParks", self.row_hold_count()));
        counted
    }

    pub(super) fn reorder_queue(&self, queue: &mut VecDeque<CascadeItem>, directives: Vec<(String, bool)>) {
        for (event, front) in &directives {
            *queue = moved(std::mem::take(queue), event, *front);
        }
    }
}

impl crate::kernel::Turn<'_> {
    /// The step about to run is the `step`th delivery of its dispatch, with `pending` still on the worklist. Only an
    /// orbital whose grants cover `kernel/*` reads gets the worklist copied.
    pub(super) fn note_step<'a>(&self, trait_name: &str, step: usize, pending: impl Iterator<Item = &'a CascadeItem>) {
        if !self.introspect.enabled() {
            return;
        }
        let orbital = self.emit_source(trait_name).orbital;
        let worklist: Vec<WorklistEntry> = if self.program().os_grants.allows(orbital.as_deref(), &read_need()) {
            pending
                .map(|item| WorklistEntry {
                    event: item.event.clone(),
                    trait_name: item.trait_name.clone(),
                    orbital: self.emit_source(&item.trait_name).orbital.unwrap_or_default(),
                })
                .collect()
        } else {
            Vec::new()
        };
        self.step_kernel().note(|position| {
            position.step = step as u64;
            position.worklist = Some(Arc::new(worklist));
        });
    }

    /// The frame the step about to run stands on.
    pub(super) fn note_frame(&self, trait_name: &str, state: &str, event: &str, entity_id: &str, now: f64) {
        if !self.introspect.enabled() {
            return;
        }
        let orbital = self.emit_source(trait_name).orbital;
        let dispatch = self.held_dispatch().unwrap_or(0);
        self.step_kernel().note(|position| {
            position.trait_name = trait_name.to_string();
            position.state = state.to_string();
            position.event = event.to_string();
            position.entity_id = if entity_id == crate::process_result::RUNTIME_SINGLETON { String::new() } else { entity_id.to_string() };
            position.orbital = orbital;
            position.now = now;
            position.dispatch = dispatch;
        });
    }

    /// A step ended, committed or not: what it staged for the worklist is dropped and its snapshot cleared.
    pub(super) fn settle_kernel_step(&self) {
        self.scratch().queue_directives.write().clear();
        if self.introspect.enabled() {
            self.step_kernel().note(|position| {
                position.worklist = None;
            });
        }
    }

    /// Answer a `kernel/*` op the kernel owns. `None` for an op outside the family. `key` is the call's host key.
    pub(super) fn kernel_os(&self, op: OsOp, args: &[Value], orbital: Option<&str>, key: Option<&str>) -> Option<Result<Value, OsError>> {
        match op {
            OsOp::KernelSubmit => Some(self.submit_kernel(args, orbital, key)),
            OsOp::ProcSubmit => Some(self.submit_proc(args, orbital)),
            OsOp::SchedSubmit => Some(self.submit_sched(args, orbital)),
            OsOp::ClockSubmit => Some(self.submit_clock(args, orbital)),
            _ => None,
        }
    }

    /// The event a queue command names, once the reorder grant covers it.
    fn checked_queue_event(&self, orbital: Option<&str>, event: Option<&Value>) -> Result<String, OsError> {
        let need = OsRequirement::Kernel { kind: KernelKind::Reorder, operator: None };
        if !self.program().os_grants.allows(orbital, &need) {
            return Err(OsError::new(OsErrorKind::Denied, "no kernel grant covers it"));
        }
        match event {
            Some(Value::String(event)) => Ok(event.to_string()),
            _ => Err(OsError::new(OsErrorKind::Invalid, "the event must be text")),
        }
    }

    /// `sched/submit` (EXEC-METAL-8): the commands run in list order as one ask on the asking kernel's scheduler or a guest's.
    /// A failing command stops the list and is answered as data with every later command `skipped`.
    fn submit_sched(&self, args: &[Value], orbital: Option<&str>) -> Result<Value, OsError> {
        let invalid = |message: &str| OsError::new(OsErrorKind::Invalid, format!("sched/submit: {message}"));
        let Some(list) = args.first().and_then(Value::as_list) else {
            return Err(invalid("commands must be a list"));
        };
        let commands = list.iter().map(|command| SchedCommand::read(&command)).collect::<Result<Vec<_>, String>>().map_err(|message| invalid(&message))?;
        let step = self.step_kernel();
        let mut held: Vec<(Arc<RuntimeKernel>, super::process::ProcessId)> = Vec::new();
        let mut answers = Vec::with_capacity(commands.len());
        let mut failed: Option<usize> = None;
        for (at, (command, guest)) in commands.iter().enumerate() {
            if failed.is_some() {
                answers.push(Value::string("skipped"));
                continue;
            }
            let need = OsRequirement::Sched { kind: command.kind() };
            let outcome = if !self.program().os_grants.allows(orbital, &need) {
                Err(ProcFailure::new("denied", format!("no sched grant covers {}", command.kind().name())))
            } else {
                step.proc_kernel_of("sched/submit", guest.as_deref()).map_err(|message| ProcFailure::new("not-found", message)).and_then(|kernel| {
                    let answered = kernel.sched_command(command)?;
                    match command {
                        SchedCommand::Park { id } => track_holds(&mut held, &kernel, &ProcCommand::Hold { id: id.clone() }),
                        SchedCommand::Unpark { id } => track_holds(&mut held, &kernel, &ProcCommand::Release { id: id.clone() }),
                        _ => {}
                    }
                    Ok(answered)
                })
            };
            match outcome {
                Ok(answer) => answers.push(answer),
                Err(failure) => {
                    failed = Some(at);
                    answers.push(record([("failure", failure.value())]));
                }
            }
        }
        if failed.is_some() {
            give_back_holds(held, &super::process::ProcessId::Program);
        }
        Ok(record([("answers", Value::array(answers)), ("failed", failed.map_or(Value::Null, |at| count(at as u64)))]))
    }

    /// `clock/submit` (EXEC-METAL-9): the commands run in list order as one ask on the asking kernel's deadline table or a
    /// guest's. A failing command stops the list and is answered as data with every later command `skipped`.
    fn submit_clock(&self, args: &[Value], orbital: Option<&str>) -> Result<Value, OsError> {
        let invalid = |message: &str| OsError::new(OsErrorKind::Invalid, format!("clock/submit: {message}"));
        let Some(list) = args.first().and_then(Value::as_list) else {
            return Err(invalid("commands must be a list"));
        };
        let commands = list.iter().map(|command| ClockCommand::read(&command)).collect::<Result<Vec<_>, String>>().map_err(|message| invalid(&message))?;
        let step = self.step_kernel();
        let session = match step.proc_actor("clock/submit") {
            Ok((_, super::process::ProcessId::Session(viewer))) => Some(viewer.to_string()),
            _ => None,
        };
        let mut answers = Vec::with_capacity(commands.len());
        let mut failed: Option<usize> = None;
        for (at, (command, guest)) in commands.iter().enumerate() {
            if failed.is_some() {
                answers.push(Value::string("skipped"));
                continue;
            }
            let need = OsRequirement::Clock { kind: command.kind() };
            let outcome = if !self.program().os_grants.allows(orbital, &need) {
                Err(ProcFailure::new("denied", format!("no clock grant covers {}", command.kind().name())))
            } else {
                step.proc_kernel_of("clock/submit", guest.as_deref()).map_err(|message| ProcFailure::new("not-found", message)).and_then(|kernel| kernel.clock_command(command, if guest.as_deref().is_some_and(|handle| handle != "self") { None } else { session.as_deref() }))
            };
            match outcome {
                Ok(answer) => answers.push(answer),
                Err(failure) => {
                    failed = Some(at);
                    answers.push(record([("failure", failure.value())]));
                }
            }
        }
        Ok(record([("answers", Value::array(answers)), ("failed", failed.map_or(Value::Null, |at| count(at as u64)))]))
    }

    /// `proc/submit` (EXEC-METAL-8): the commands run in list order as one ask, each on the asking kernel's processes or on its
    /// guest's. A failing command stops the list and is answered as data with every later command `skipped`; the holds the
    /// list took are given back when it failed.
    fn submit_proc(&self, args: &[Value], orbital: Option<&str>) -> Result<Value, OsError> {
        let invalid = |message: &str| OsError::new(OsErrorKind::Invalid, format!("proc/submit: {message}"));
        let Some(list) = args.first().and_then(Value::as_list) else {
            return Err(invalid("commands must be a list"));
        };
        let commands = list.iter().map(|command| ProcCommand::read(&command)).collect::<Result<Vec<_>, String>>().map_err(|message| invalid(&message))?;
        let step = self.step_kernel();
        let (asking, asker) = step.proc_actor("proc/submit").map_err(|message| OsError::new(OsErrorKind::Invalid, message))?;
        let unkeyed_row = asker == super::process::ProcessId::Program && step.position(|position| !position.entity_id.is_empty() && !asking.program_wide(&position.trait_name));
        let mut answers = Vec::with_capacity(commands.len());
        let mut held: Vec<(Arc<RuntimeKernel>, super::process::ProcessId)> = Vec::new();
        let mut failed: Option<usize> = None;
        for (at, (command, guest)) in commands.iter().enumerate() {
            if failed.is_some() {
                answers.push(Value::string("skipped"));
                continue;
            }
            let need = OsRequirement::Proc { kind: command.kind() };
            let outcome = if !self.program().os_grants.allows(orbital, &need) {
                Err(ProcFailure::new("denied", format!("no proc grant covers {}", command.kind().name())))
            } else {
                step.proc_kernel_of("proc/submit", guest.as_deref()).map_err(|message| ProcFailure::new("not-found", message)).and_then(|kernel| {
                    if matches!(command, ProcCommand::Monitor { .. }) && unkeyed_row {
                        return Err(ProcFailure::new("invalid", "a monitor asked from an unkeyed trait's row would be heard by the program, not by this row: give the trait's $PROC_DOWN listen a key"));
                    }
                    let answered = kernel.proc_command(command, &asker)?;
                    track_holds(&mut held, &kernel, command);
                    Ok(answered)
                })
            };
            match outcome {
                Ok(answer) => answers.push(answer),
                Err(failure) => {
                    failed = Some(at);
                    answers.push(record([("failure", failure.value())]));
                }
            }
        }
        if failed.is_some() {
            give_back_holds(held, &asker);
        }
        Ok(record([("answers", Value::array(answers)), ("failed", failed.map_or(Value::Null, |at| count(at as u64)))]))
    }

    /// `kernel/submit`: the commands run in list order as one ask. A failing command stops the list and is answered as data
    /// with every later command `skipped`. A queue command stages its directive in the asking step, once its answer is known.
    fn submit_kernel(&self, args: &[Value], orbital: Option<&str>, key: Option<&str>) -> Result<Value, OsError> {
        let invalid = |message: &str| OsError::new(OsErrorKind::Invalid, format!("kernel/submit: {message}"));
        let (Some(guest), Some(list)) = (args.first(), args.get(1)) else {
            return Err(invalid("takes the guest handle and the command list"));
        };
        let Some(list) = list.as_list() else {
            return Err(invalid("commands must be a list"));
        };
        let mut rest = std::collections::VecDeque::with_capacity(list.len());
        let mut queued: Vec<(usize, String, bool)> = Vec::new();
        for (at, command) in list.iter().enumerate() {
            let Some((name, body)) = command.as_object().filter(|object| object.len() == 1).and_then(|object| object.get_index(0)) else {
                return Err(invalid("a command is a record with exactly one key"));
            };
            rest.push_back(match name.as_str() {
                "commit" => SubmitItem::Commit(self.step_kernel().prepared(guest, body, true)),
                "queue-front" | "queue-back" => {
                    let front = name.as_str() == "queue-front";
                    SubmitItem::Queue(self.checked_queue_event(orbital, Some(body)).map(|event| {
                        queued.push((at, event, front));
                    }).map_err(|error| format!("{}: {}", if front { "kernel/queue-front" } else { "kernel/queue-back" }, error.message)))
                }
                "snapshot" | "restore" | "drop-snapshot" => SubmitItem::Seal(self.step_kernel().sealing(name, guest, body)),
                "mount" => SubmitItem::Seal(self.step_kernel().mounting(guest, body)),
                "hold-mail" => SubmitItem::Seal(self.step_kernel().holding_mail(guest, body)),
                other => return Err(invalid(&format!("`{other}` is not a command; commit, mount, hold-mail, snapshot, restore, drop-snapshot, queue-front and queue-back are"))),
            });
        }
        let total = rest.len();
        let guest_commits = rest.iter().any(|item| matches!(item, SubmitItem::Commit(Ok(prepared)) if prepared.guest));
        let first_commit = rest.iter().position(|item| matches!(item, SubmitItem::Commit(_))).unwrap_or(total);
        let site = key.zip(self.step_io().routed_os_site());
        let deferring = guest_commits && site.is_some();
        if deferring && queued.iter().any(|(at, ..)| *at > first_commit) {
            return Err(invalid("a queue command after a commit cannot reorder a step that has ended; submit without a route, or queue before the commit"));
        }
        let chain = SubmitChain { rest, answers: Vec::with_capacity(total) };
        let stage = |failed: usize| {
            let scratch = self.scratch();
            let mut directives = scratch.queue_directives.write();
            for (at, event, front) in &queued {
                if *at < failed {
                    directives.push((event.clone(), *front));
                }
            }
        };
        if !guest_commits {
            let SubmitAdvance::Done(answer) = chain.advance() else {
                return Err(invalid("a step that answers later needs a guest"));
            };
            stage(failed_at(&answer, total));
            return Ok(answer);
        }
        let any_later = chain.rest.iter().any(|item| matches!(item, SubmitItem::Commit(Ok(prepared)) if prepared.later));
        let work = if any_later {
            crate::resumable::GuestWorkOnce::later(Box::new(move |done| chain.drive(done)))
        } else {
            crate::resumable::GuestWorkOnce::of(Box::new(move || match chain.advance() {
                SubmitAdvance::Done(answer) => Ok(answer),
                SubmitAdvance::Waiting(..) => Err(crate::agent_ports::guest_failure(OsErrorKind::Invalid, "kernel/submit: a step answered later in a list run in place")),
            }))
        };
        let (key, site) = site.map(|(key, site)| (Some(key.to_string()), Some(site))).unwrap_or_default();
        match self.step_io().guest_work_at("kernel/submit", work, args.to_vec(), key, site) {
            Ok(Some(answer)) => {
                stage(failed_at(&answer, total));
                Ok(answer)
            }
            Ok(None) => {
                stage(first_commit);
                Ok(Value::Null)
            }
            Err(failure) => Err(OsError::new(OsErrorKind::Invalid, failure.message)),
        }
    }

    pub(super) fn take_queue_directives(&self) -> Vec<(String, bool)> {
        std::mem::take(&mut *self.scratch().queue_directives.write())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default())
    }

    fn stand(turn: &crate::kernel::Turn<'_>, event: &str) {
        turn.step_kernel().note(|position| {
            position.event = event.to_string();
            position.worklist = Some(Arc::new(vec![WorklistEntry { event: event.to_string(), trait_name: "T".to_string(), orbital: "O".to_string() }]));
        });
    }

    fn listed(value: &Value) -> usize {
        match value {
            Value::Array(list) => list.len(),
            other => panic!("not a list: {other:?}"),
        }
    }

    fn seen(turn: &crate::kernel::Turn<'_>) -> (Value, Value) {
        let view = turn.step_kernel();
        (view.worklist(), view.frame())
    }

    #[test]
    fn two_threads_on_one_kernel_each_see_the_position_their_own_run_stands_on() {
        let kernel = kernel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let run = |event: &'static str| {
            let (kernel, barrier) = (Arc::clone(&kernel), Arc::clone(&barrier));
            std::thread::spawn(move || {
                let turn = kernel.program_turn();
                stand(&turn, event);
                barrier.wait();
                let seen = seen(&turn);
                barrier.wait();
                seen
            })
        };
        let (first, second) = (run("A"), run("B"));
        let (first, second) = (first.join().unwrap(), second.join().unwrap());
        assert_ne!(first, second, "the runs read one position");
        assert_eq!(listed(&first.0), 1);
        assert_eq!(listed(&seen(&kernel.program_turn()).0), 0, "the threads' positions leaked into this thread's");
    }

    #[test]
    fn control_one_thread_reads_the_position_it_stood_on() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        stand(&turn, "A");
        let view = turn.step_kernel();
        assert_eq!(listed(&view.worklist()), 1);
        assert_eq!(view.frame(), record([("trait", Value::string("")), ("state", Value::string("")), ("event", Value::string("A")), ("entityId", Value::string(""))]));
    }
}
