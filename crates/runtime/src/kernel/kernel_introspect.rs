//! The kernel's view of its own step (EXEC-METAL-5/6): the pending worklist, the step's frame and stamp that a pure
//! `kernel/*` read answers, and the `queue-front` and `queue-back` commands' directives a step stages and the cascade applies after it.

use super::dispatch_run::OwnNext;
use super::viewer_dispatch::{DispatchName, KernelEntry};
use super::*;
use orbital_core_base::os::OsOp;
use orbital_core_base::os_grants::{ClockKind, KernelKind, OsRequirement, ProcKind, SchedKind};
use orbital_core_eval::evaluator::context::KernelIntrospect;
use super::owners::{ClockCommand, ProcCommand, ProcFailure, SchedCommand};
use super::session_grant::Act;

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
    guests: std::sync::Weak<super::guests::GuestTable>,
    /// The kernel this is the step reader of, which `kernel/step "self"` steps; set once the kernel is shared.
    owner: std::sync::OnceLock<std::sync::Weak<RuntimeKernel>>,
    /// The scratch of every unit a turn of this kernel steps now, one entry per unit entered; the introspection counts
    /// sum each scratch once.
    live: orbital_core_base::sync::Mutex<Vec<Arc<super::run_scratch::RunScratch>>>,
    /// What each dry isolated run puts back when it ends, by dispatch.
    pub(super) step_restores: orbital_core_base::sync::Mutex<HashMap<u64, StepRestore>>,
    pub(super) step_ends: orbital_core_base::sync::Mutex<HashMap<u64, super::guest_hosting::StepEnd>>,
    /// The ask of every program step with no other asker, shared so such a step allocates none.
    program_ask: Arc<StepAsk>,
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
    /// `None`: the step asks as its own session, with no program authority.
    ask: Option<Arc<StepAsk>>,
    /// The asking step's run: who it steps as.
    run: Option<Arc<super::identity_session::RunIdentity>>,
    /// The session the asking step runs in.
    caller: Option<Arc<str>>,
    /// The operation the asking step belongs to.
    op: Option<super::viewer_scope::OpId>,
}

/// What a step asks with beyond its own session.
struct StepAsk {
    /// Who the asking step begins or addresses a leg as, when not its own session.
    asker: Option<Arc<str>>,
    /// Whether the asking step holds program authority.
    authority: bool,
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
        guests: std::sync::Weak<super::guests::GuestTable>,
    ) -> Self {
        Self { io, program, guests, owner: std::sync::OnceLock::new(), live: orbital_core_base::sync::Mutex::new(Vec::new()), step_restores: Default::default(), step_ends: Default::default(), program_ask: Arc::new(StepAsk { asker: None, authority: true }) }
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
    /// The open guest `handle` names, reachable only by the session that opened it (EXEC-CONC-7).
    fn asker(&self) -> Option<&str> {
        self.ask.as_deref().and_then(|ask| ask.asker.as_ref()).or(self.caller.as_ref()).map(|asker| &**asker)
    }

    fn holds_authority(&self) -> bool {
        self.ask.as_ref().is_some_and(|ask| ask.authority)
    }

    fn opened(&self, op: &str, handle: &str) -> Result<super::guests::GuestSession, ProcFailure> {
        let session = self
            .guests
            .upgrade()
            .and_then(|open| open.read().get(handle).cloned())
            .ok_or_else(|| ProcFailure::new("not-found", format!("{op}: no open guest '{handle}' (it was never opened or is closed)")))?;
        match session.opener_refusal(self.caller.as_deref(), handle) {
            Some(refused) => Err(ProcFailure::new("denied", format!("{op}: denied: {refused}"))),
            None => Ok(session),
        }
    }

    /// The kernel a proc read or command names: the asking kernel (no guest, or "self") or the guest's own (EXEC-CONC-7).
    fn named_kernel(&self, op: &str, guest: Option<&str>) -> Result<Arc<RuntimeKernel>, ProcFailure> {
        match guest {
            None | Some("self") => self.owner.get().and_then(std::sync::Weak::upgrade).ok_or_else(|| ProcFailure::new("not-found", format!("{op}: this kernel is not shared"))),
            Some(handle) => Ok(Arc::clone(&self.opened(op, handle)?.kernel)),
        }
    }

    fn proc_kernel_of(&self, op: &str, guest: Option<&str>) -> Result<Arc<RuntimeKernel>, String> {
        self.named_kernel(op, guest).map_err(|refused| refused.message)
    }

    /// Whether the asking step may name `session` in an operator argument (EXEC-BOUND-7).
    fn may_name(&self, op: &str, orbital: Option<&str>, session: &str, act: Act) -> Result<(), String> {
        self.proc_kernel_of(op, None)?
            .may_name_session(orbital.unwrap_or(""), Some(session), self.caller.as_deref(), act)
            .map_err(|refused| format!("{op}: denied: {}", refused.message))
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
                    Value::record([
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
            Value::record([
                ("trait", Value::string(position.trait_name.as_str())),
                ("state", Value::string(position.state.as_str())),
                ("event", Value::string(position.event.as_str())),
                ("entityId", Value::string(position.entity_id.as_str())),
            ])
        })
    }

    fn stamp(&self) -> Value {
        self.position(|position| {
            Value::record([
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
        let pool = self.proc_kernel_of("sched/slots", guest)?.owner_pool().id();
        let rows = super::scheduler::slot_rows(pool).into_iter().map(|slot| {
            Value::record([("slot", count(slot.slot as u64)), ("queued", count(slot.queued as u64)), ("sleeping", Value::Bool(slot.sleeping))])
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
        Ok(Value::record([("perTurn", count(super::scheduler::UNITS_PER_TURN as u64)), ("left", super::scheduler::units_left().map_or(Value::Null, |left| count(left as u64)))]))
    }

    fn may_clock_read(&self) -> bool {
        let need = OsRequirement::Clock { kind: ClockKind::Read };
        self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))
    }

    fn clock_next(&self, guest: Option<&str>) -> Result<Value, String> {
        let rows = self.proc_kernel_of("clock/next", guest)?.clock_rows()?;
        Ok(match rows.first() {
            Some(row) => Value::record([("at", Value::Int(row.at as i64)), ("key", Value::string(row.key.as_str()))]),
            None => Value::record([("at", Value::Null), ("key", Value::Null)]),
        })
    }

    fn clock_table(&self, guest: Option<&str>) -> Result<Value, String> {
        let rows = self.proc_kernel_of("clock/table", guest)?.clock_rows()?;
        Ok(Value::array(
            rows.iter()
                .map(|row| {
                    let rows = Value::array(row.rows.iter().map(|id| Value::string(id.as_str())).collect::<Vec<Value>>());
                    let base = [("key", Value::string(row.key.as_str())), ("at", Value::Int(row.at as i64)), ("trait", Value::string(row.trait_name.as_str())), ("kind", Value::string(row.kind.as_str())), ("tick", Value::string(row.fires.as_str())), ("rows", rows)];
                    match &row.session {
                        Some(session) => {
                            let [a, b, c, d, e, f] = base;
                            Value::record([a, b, c, d, e, f, ("session", Value::string(session.as_str()))])
                        }
                        None => Value::record(base),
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
        let handle = super::guests::guest_handle(guest, OP).map_err(|failure| failure.error)?;
        let want = index_want(options)?;
        let kernel = self.proc_kernel_of(OP, Some(handle))?;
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
            super::process::ProcessId::Part(..) => "session-trait",
            super::process::ProcessId::Row(..) => "row",
            super::process::ProcessId::StoreCall(_) => "store-call",
            super::process::ProcessId::Driver(_) => "store-driver",
        };
        ProcRow { id: id.spelled(), kind, mailbox, held, asking, arrival, rank }
    }

    fn value(self) -> Value {
        Value::record([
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
        use super::process::ProcessId;
        let mut rows = std::collections::BTreeMap::new();
        let mut add = |id: ProcessId, mailbox: usize, held: bool, asking: bool, arrival: u64, rank: u8| {
            let row = ProcRow::of(&id, mailbox, held, asking, arrival, rank);
            rows.insert(row.id.clone(), row);
        };
        add(ProcessId::Program, 0, false, false, 0, 1);
        for key in self.records.keys() {
            add(key, 0, false, false, 0, 1);
        }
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
        let mut answer = ValueMap::default();
        for name in want {
            let value = match name.as_str() {
                "orbitals" => self.index_orbitals(),
                "initial" => self.index_initial_states(),
                "shares" => self.index_shares(),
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

    fn index_orbitals(&self) -> Value {
        let mut orbitals = ValueMap::default();
        for (orbital, traits) in self.orbital_trait_names() {
            for name in traits {
                orbitals.insert(name.as_str().into(), Value::string(orbital.as_str()));
            }
        }
        Value::object(orbitals)
    }

    fn index_initial_states(&self) -> Value {
        let program = self.program();
        let mut initial = ValueMap::default();
        for name in self.orbital_trait_names().into_iter().flat_map(|(_, traits)| traits) {
            let Some(def) = program.trait_definitions.get(&name) else { continue };
            let start = def.state_machine.states.iter().find(|state| state.is_initial == Some(true)).map_or("", |state| state.name.as_ref());
            initial.insert(name.as_str().into(), Value::string(start));
        }
        Value::object(initial)
    }

    fn index_shares(&self) -> Value {
        let program = self.program();
        let mut shares = ValueMap::default();
        for name in self.orbital_trait_names().into_iter().flat_map(|(_, traits)| traits) {
            let linked = program.trait_definitions.get(&name).and_then(|def| def.linked_entity.as_deref());
            let shared = linked.and_then(|linked| program.entity_definitions.get(linked).filter(|entity| entity.shared).map(|entity| (linked, entity)));
            if let Some((linked, entity)) = shared {
                let intrinsic = crate::entity_access::intrinsic_field_names(entity).into_iter().map(Value::string).collect::<Vec<Value>>();
                shares.insert(name.as_str().into(), Value::record([("key", Value::string(format!("$shared::{linked}"))), ("intrinsic", Value::array(intrinsic))]));
            }
        }
        Value::object(shares)
    }
}

impl StepKernel {
    /// The answer of `kernel/step`, or with `guards_only` of `kernel/guards`: the arm selection alone, no effect run.
    fn answer_step(&self, guest: &Value, request: &Value, guards_only: bool) -> Result<Value, String> {
        let prepared = match self.prepared_as(guest, request, false, guards_only) {
            Ok(prepared) => prepared,
            Err(failure) => return Ok(refused_step(request, failure)),
        };
        let Some(io) = self.asking.as_ref() else {
            let op = if guards_only { "kernel/guards" } else { "kernel/step" };
            return Ok(refused_step(request, format!("{op}: this step is a guest kernel's message, answered when it has run; a step with no port to ask through cannot wait for it")));
        };
        // The step answers when its message has run, holding no thread while it runs (G-ORBITAL-CORE-366).
        let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
            let done = super::guests::owed(done);
            prepared.start(Box::new(move |answer| {
                done(answer.map_err(|failure| crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, failure)))
            }))
        }));
        Ok(match io.guest_work_at("kernel/step", work, vec![guest.clone(), request.clone()], None, None) {
            Ok(answer) => answer.unwrap_or(Value::Null),
            Err(failure) => refused_step(request, failure.message),
        })
    }

    /// A `snapshot`, `restore` or `drop-snapshot` command of `kernel/submit`, checked in the asking step and run in list
    /// order, from a turn of the guest's program process.
    fn sealing(&self, command: &str, guest: &Value, body: &Value) -> Result<GuestCommand, String> {
        let op = format!("kernel/submit: {command}");
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{op}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        let handle = super::guests::guest_handle(guest, &op).map_err(|failure| failure.error)?;
        if handle == "self" {
            return Err(format!("{op}: invalid: a kernel does not seal its own state; name an opened guest"));
        }
        let session = self.opened(&op, handle).map_err(|refused| refused.message)?;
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
                let guest = Arc::clone(&kernel);
                Ok(GuestCommand::InGuest(guest, None, Box::new(move |_: &crate::kernel::Turn<'_>, written: Written| {
                    kernel.seal(source.copy_rows(), Box::new(move |sealed| written(Ok(Value::record([("snapshot", Value::string(snapshots.keep(sealed)))])))));
                })))
            }
            "restore" => {
                let id = named(body)?;
                let guest = Arc::clone(&kernel);
                Ok(GuestCommand::InGuest(guest, None, Box::new(move |_: &crate::kernel::Turn<'_>, written: Written| {
                    let Some(sealed) = snapshots.get(&id) else {
                        return written(Err(format!("{op}: no snapshot '{id}' of this guest (it was never taken, was dropped, or is another guest's)")));
                    };
                    source.restore_rows(&sealed.rows);
                    kernel.unseal(sealed, Box::new(move || written(Ok(Value::object(ValueMap::default())))));
                })))
            }
            _ => {
                let id = named(body)?;
                Ok(GuestCommand::InGuest(kernel, None, Box::new(move |_: &crate::kernel::Turn<'_>, written: Written| {
                    written(if snapshots.drop_one(&id) {
                        Ok(Value::object(ValueMap::default()))
                    } else {
                        Err(format!("{op}: no snapshot '{id}' of this guest (it was never taken, was dropped, or is another guest's)"))
                    });
                })))
            }
        }
    }

    /// A `mount` command of `kernel/submit`: records the page `route` resolves to as the guest's session page, in the
    /// named `session` or the guest's program session, as a route mount does, with no deliveries (the .lolo kernel steps the seeds).
    fn mounting(&self, guest: &Value, body: &Value) -> Result<GuestCommand, String> {
        let op = "kernel/submit: mount";
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{op}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        let handle = super::guests::guest_handle(guest, op).map_err(|failure| failure.error)?;
        if handle == "self" {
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
        let opened = self.opened(op, handle).map_err(|refused| refused.message)?;
        if let Some(name) = &session {
            let orbital = self.position(|position| position.orbital.clone());
            self.may_name(op, orbital.as_deref(), name, Act::Act)?;
        }
        let kernel = Arc::clone(&opened.kernel);
        Ok(GuestCommand::InGuest(kernel, session, Box::new(move |turn: &crate::kernel::Turn<'_>, written: Written| {
            written(turn.record_route_page(&route).map(|()| Value::object(ValueMap::default())).map_err(|error| format!("{op}: {error}")));
        })))
    }

    /// `kernel/submit hold-mail`: posted mail of the named kernel ("self" or an opened guest) waits for its `.lolo` kernel
    /// to take it, as a guest opened `kernel: "lolo"` does.
    fn holding_mail(&self, guest: &Value, body: &Value) -> Result<GuestCommand, String> {
        let op = "kernel/submit: hold-mail";
        let need = OsRequirement::Kernel { kind: KernelKind::Step, operator: None };
        if !(self.enabled() && self.position(|position| self.grants().allows(position.orbital.as_deref(), &need))) {
            return Err(format!("{op}: denied: no `kernel: {{ \"guest\": [step] }}` grant covers it"));
        }
        if !matches!(body, Value::Bool(true)) {
            return Err(format!("{op}: takes true"));
        }
        let Value::String(handle) = guest else {
            return Err(format!("{op}: guest must be \"self\" or the handle program/open answered"));
        };
        let kernel = self.proc_kernel_of(op, Some(handle.as_str()))?;
        let hold = |kernel: &RuntimeKernel| -> Result<Value, String> {
            kernel.hold_mail_for_opener();
            Ok(Value::object(ValueMap::default()))
        };
        Ok(match handle.as_str() {
            "self" => GuestCommand::Own(Box::new(move || hold(&kernel))),
            _ => GuestCommand::InGuest(Arc::clone(&kernel), None, Box::new(move |_: &crate::kernel::Turn<'_>, written: Written| written(hold(&kernel)))),
        })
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
        let handle = super::guests::guest_handle(guest, op).map_err(|failure| failure.error)?;
        // "self" names the kernel the step runs on: a client kernel's .lolo kernel stepping its own traits inside the
        // client dispatch it runs, each step committed (EXEC-METAL-7).
        let stepping_self = handle == "self";
        if stepping_self && !committing {
            return Err(format!("{op}: a step of \"self\" always commits; step it with kernel/commit"));
        }
        let (step_kernel, step_host, embedded, plain_legs, opener_session): (Arc<RuntimeKernel>, Option<Arc<dyn super::guest_hosting::GuestHost>>, _, _, _) = if stepping_self {
            (self.proc_kernel_of(op, Some("self"))?, None, Default::default(), Default::default(), None)
        } else {
            let session = self.opened(op, handle).map_err(|refused| refused.message)?;
            (Arc::clone(&session.kernel), session.host.clone(), session.embedded_traits(), session.plain_legs.clone(), session.opener_session.clone())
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
        // A plain leg steps as who the kernel fixed when it began, for its beginner only; a held completion's step
        // carries the run that asked (EXEC-FIELD-3).
        let leg_viewer = match &leg {
            Some(leg) => plain_legs.admit(leg, self.asker()).map_err(|refused| format!("{op}: {refused}"))?.flatten().filter(|_| held_run.is_none()),
            None => None,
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
            Some(name) => {
                let orbital = self.position(|position| position.orbital.clone());
                self.may_name(op, orbital.as_deref(), name, Act::Act)?;
                Some(name.clone())
            }
        };
        let requested =match (request.request, &request.route) {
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
        if stepping_self {
            let own_kernel = step_kernel;
            let own: OwnStep = Box::new(move |turn: &crate::kernel::Turn<'_>| {
                // EXEC-BOUND-9: the step is its instance's owner's; only the owner's own turn runs it here.
                let session = turn.thread_session();
                // The step of another trait of this session is that session's message; the program's and a row's is their own.
                let (here, posted_in) = match turn.unit_owner_in(&trait_name, entity_id.as_deref(), true, session.as_deref()) {
                    Ok(super::owners::UnitOwner::Here) => (true, None),
                    Ok(super::owners::UnitOwner::Call(_, owner) | super::owners::UnitOwner::Send(_, owner)) => (false, owner.of_session().map(|session| session.to_string())),
                    Err(error) => return Isolated::Answered(Err(format!("{op}: {error}"))),
                };
                let target = (trait_name.clone(), entity_id.clone().unwrap_or_else(|| crate::process_result::RUNTIME_SINGLETON.to_string()));
                let step_name = match &tick {
                    Some(tick) => DispatchName::Tick { trait_name: trait_name.clone(), tick: tick.clone() },
                    None => DispatchName::Event { trait_name: trait_name.clone(), event: event.clone() },
                };
                let step = move |turn: &crate::kernel::Turn<'_>| -> Result<SelfRun, Result<Value, String>> {
                    let from = match from {
                        Some(from) => from,
                        None => match turn.current_state_of(&trait_name, entity_id.as_deref()) {
                            Some(state) => state,
                            None => return Err(Err(format!("{op}: {}", no_guest_trait(&trait_name)))),
                        },
                    };
                    let mut suspended: Option<SelfRun> = None;
                    let answer = turn.step_isolated(IsolatedStep {
                        own: true,
                        run_out: Some(&mut suspended),
                        contained: false,
                        host: None,
                        embedded,
                        delivery,
                        entry,
                        facts,
                        mount,
                        tick: tick.as_deref(),
                        guards_only,
                        emitter: emitter.as_deref(),
                        commit,
                        trait_name: &trait_name,
                        entity_id: entity_id.as_deref(),
                        from: &from,
                        event: &event,
                        payload,
                        entity,
                        now,
                        session: None,
                        later: None,
                    });
                    match suspended {
                        Some((run, tail)) => {
                            let tail: IsolatedRunTail = Box::new(move |turn: &crate::kernel::Turn<'_>, ran| tail(turn, ran).map_err(|error| format!("{op}: {error}")));
                            Ok((run, tail))
                        }
                        None => Err(answer.map_err(|error| format!("{op}: {error}"))),
                    }
                };
                if here {
                    return match step(turn) {
                        Ok((run, tail)) => Isolated::Run(run, tail),
                        Err(answer) => Isolated::Answered(answer),
                    };
                }
                // The asker's facts travel in the message: who the step runs as is not decided by where it runs.
                let (asker, asker_row) = (turn.thread_asker(), turn.thread_asker_row());
                let (program, identity, steps) = (turn.program_step(), turn.run_identity(), turn.thread_self_steps());
                let operation = turn.thread_op();
                Isolated::Elsewhere(crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
                    let start: crate::kernel::dispatch_run::OwnStart = Box::new(move |turn: &crate::kernel::Turn<'_>| {
                        let _session = session.as_deref().map(|name| turn.enter_session(name));
                        let _asker = turn.enter_asker(asker);
                        let _asker_row = turn.enter_asker_row(asker_row);
                        let _program_step = turn.enter_program_step(program);
                        let _identity = identity.map(|identity| turn.enter_run_identity(identity));
                        let _collecting = steps.map(|steps| turn.enter_collecting(steps));
                        match step(turn) {
                            Ok((run, tail)) => OwnNext::Run(run, Box::new(move |turn: &crate::kernel::Turn<'_>, ran| OwnNext::Done(tail(turn, ran).map_err(submit_failure)))),
                            Err(answer) => OwnNext::Done(answer.map_err(submit_failure)),
                        }
                    });
                    own_kernel.program_turn_of(operation).post_own_at(posted_in, Some((&target.0, &target.1)), step_name, start, done);
                })))
            });
            let unrun = Box::new(move |done: StepDone| done(Err(format!("{op}: a step of \"self\" is a leg of the asking dispatch"))));
            return Ok(PreparedStep { guest: false, own: Some(own), run: unrun });
        }
        let kernel = step_kernel;
        let host = step_host;
        // A visitor's step on a guest, outside a leg and naming none of its sessions, is that viewer's, fixed here
        // (EXEC-FIELD-3); only a step no one asked for is the guest program's.
        let visiting = leg.is_none() && session.is_none() && (self.asker().is_some() || self.run.as_ref().is_some_and(|run| run.for_host_viewer()));
        let visitor = if visiting {
            let asked = self.proc_kernel_of(op, None)?.asking_viewer(self.asker(), self.run.as_deref(), opener_session.as_deref());
            Some(kernel.program_turn().fixed_viewer(&asked))
        } else {
            None
        };
        // A step naming a client session is that client's.
        let authority = session.is_none() && self.holds_authority();
        let step_asker = match (leg_viewer, &visitor) {
            (leg_viewer, visitor) if authority => super::guest_hosting::StepAsker::Authority(leg_viewer.or_else(|| visitor.clone())),
            (Some(viewer), _) => super::guest_hosting::StepAsker::Viewer(viewer),
            (None, Some(viewer)) => super::guest_hosting::StepAsker::Viewer(viewer.clone()),
            (None, None) if leg.is_some() => super::guest_hosting::StepAsker::Leg,
            (None, None) => super::guest_hosting::StepAsker::Program,
        };
        let in_leg_host = host.clone();
        let held = held_run.clone();
        let operation = self.op;
        let run = move |done: StepDone| {
            // A hosted guest's step is posted by its host as the guest's message; any other kernel's step is that
            // kernel's message.
            let named = session.clone();
            let step_name = match &tick {
                Some(tick) => DispatchName::Tick { trait_name: trait_name.clone(), tick: tick.clone() },
                None => DispatchName::Event { trait_name: trait_name.clone(), event: event.clone() },
            };
            let hosted_ask = host.clone().map(|host| {
                let listened = delivery.and_then(|at| {
                    let program = kernel.program();
                    let listen = program.trait_definitions.get(trait_name.as_str()).and_then(|def| def.listens.as_ref()?.get(at));
                    listen.map(|listen| listen.triggers.as_ref().unwrap_or(&listen.event).to_string())
                });
                let trigger = listened.unwrap_or_else(|| event.clone());
                (host, trigger, trait_name.clone(), entity_id.clone(), payload.clone(), tick.clone(), leg.clone(), held.clone())
            });
            let step = move|process: &crate::kernel::Turn<'_>, later: Option<LaterStep>, run_out: Option<&mut Option<SelfRun>>| -> Result<_, KernelError> {
                let _session = session.as_deref().map(|name| process.enter_session(name));
                let _authority = authority.then(|| process.enter_program_step(true));
                // A client request's lifecycle step runs with the payload the host's request runs with (EXEC-DIST-18): the
                // params of the `route` its mount opens, which the session keeps; with none, those of the session's page.
                let payload = match &requested {
                    Some(route) => {
                        if let Some(route) = route {
                            if let Err(error) = process.record_route_page(route) {
                                return Ok(Err(error));
                            }
                        }
                        let asked = crate::effects::response::EventRequest {
                            event: event.clone(),
                            target_trait: Some(trait_name.clone()),
                            client_id: session.clone(),
                            route: route.clone(),
                            ..Default::default()
                        };
                        process.request_payload(&asked, payload)
                    }
                    None => payload,
                };
                let from = match from {
                    Some(from) => from,
                    None => match process.current_state_of(&trait_name, entity_id.as_deref()) {
                        Some(state) => state,
                        None => return Ok(Err(no_guest_trait(&trait_name))),
                    },
                };
                let input = IsolatedStep {
                    contained: host.is_none(),
                    own: false,
                    run_out,
                    host: host.clone(),
                    embedded,
                    delivery,
                    entry,
                    facts,
                    mount,
                    tick: tick.as_deref(),
                    guards_only,
                    emitter: emitter.as_deref(),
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
            // A commit into a guest kernel is the guest's own run, answered when it has ended (G-ORBITAL-CORE-366).
            let Some((host, trigger, trait_name, entity_id, payload, tick, leg, held)) = hosted_ask else {
                // EXEC-DIST-9: a step in a client session is that session's message.
                let start: crate::kernel::dispatch_run::OwnStart = Box::new(move |turn: &crate::kernel::Turn<'_>| {
                    let mut run_out = None;
                    let _as_viewer = visitor.as_ref().map(|viewer| turn.enter_host_viewer(viewer));
                    let answered = settled(step(turn, None, Some(&mut run_out)));
                    match run_out {
                        Some((run, tail)) => OwnNext::Run(run, Box::new(move |turn: &crate::kernel::Turn<'_>, ran| OwnNext::Done(tail(turn, ran).map_err(submit_failure)))),
                        None => OwnNext::Done(answered.map_err(submit_failure)),
                    }
                });
                kernel.program_turn_of(operation).post_own(named, step_name, start, Box::new(move |answered| done(answered.map_err(|failure| failure.message))));
                return;
            };
            // A hosted guest's step is checked and run in the guest's own message: this thread only hands it to the host.
            let answered: Arc<orbital_core_base::sync::Mutex<Option<Result<Value, String>>>> = Default::default();
            let registered: Arc<orbital_core_base::sync::Mutex<Option<u64>>> = Default::default();
            // What the run's tail answered; `answered` holds what admission answered with no run.
            let finished: Arc<orbital_core_base::sync::Mutex<Option<Result<Value, String>>>> = Default::default();
            let admit: super::guest_hosting::Admission = {
                let answered = Arc::clone(&answered);
                let registered = Arc::clone(&registered);
                let finished = Arc::clone(&finished);
                Box::new(move |turn: &crate::kernel::Turn<'_>| {
                    let sink: LaterStep = Default::default();
                    let sent = step(turn, Some(Arc::clone(&sink)), None);
                    let left = sink.lock().take();
                    match left {
                        Some((row, payload, frame, tail)) => {
                            let end: super::guest_hosting::StepEnd = Box::new(move |turn: &crate::kernel::Turn<'_>, ran: Result<crate::resumable::DispatchOutcomes, String>| {
                                let _session = tail.session.clone().map(|name| turn.enter_session(&name));
                                let _program_step = turn.enter_program_step(tail.program);
                                let _identity = tail.identity.clone().map(|identity| turn.enter_run_identity(identity));
                                let ran = hosted_step_of(ran, &tail.trait_name);
                                // Contained as the run it ends is: `end_framed_run` is outside `drive_entry`'s containment.
                                let answer = turn
                                    .contain_dispatch(|| Ok::<_, crate::resumable::DispatchError>(turn.finish_isolated(tail, ran, None)))
                                    .unwrap_or_else(|crashed| Err(crashed.to_string()));
                                *finished.lock() = Some(answer);
                            });
                            Some(super::guest_hosting::Admitted { row, payload, frame, end, registered })
                        }
                        None => {
                            *answered.lock() = Some(settled(sent));
                            None
                        }
                    }
                })
            };
            let frame = super::guest_hosting::IsolatedFrame {
                from: String::new(),
                entity: None,
                keep: false,
                enter: false,
                before: Default::default(),
                admit: Some(admit),
            };
            let asked_trait = trait_name.clone();
            let end = HostedStepEnd(Some(Box::new(move |outcomes: Result<crate::resumable::DispatchOutcomes, String>| {
                // A run that was dropped never concluded: its tail has no turn to run in and is dropped here.
                let unrun = registered.lock().take();
                let restore = unrun.and_then(|dispatch| {
                    kernel.introspect.step_ends.lock().remove(&dispatch);
                    kernel.introspect.step_restores.lock().remove(&dispatch)
                });
                let unadmitted = answered.lock().take();
                if let Some(answer) = unadmitted {
                    return done(answer);
                }
                let finished = finished.lock().take();
                let answer = match (outcomes, finished) {
                    (Ok(_), Some(answer)) => answer,
                    (Ok(_), None) => Err(format!("the host ran no step of {asked_trait}")),
                    (Err(error), None) if unrun.is_none() => Err(error),
                    // The host's failure of an admitted step is the answer, whatever the run built.
                    (Err(error), _) => {
                        let reply = crate::resumable::DispatchError::Kernel(KernelError::Internal(error)).to_string();
                        Err(KernelError::Internal(reply).to_string())
                    }
                };
                let Some(restore) = restore else { return done(answer) };
                // An abandoned dry step is put back by a message of its own process; the asker is answered after it.
                let start: crate::kernel::dispatch_run::OwnStart = Box::new(move |turn: &crate::kernel::Turn<'_>| {
                    turn.restore_isolated_step(restore);
                    OwnNext::Done(Ok(Value::Null))
                });
                kernel.program_turn_of(operation).post_own(named, step_name, start, Box::new(move |_| done(answer)));
            })));
            let ended: super::guest_hosting::StepDone = Box::new(move |outcomes| end.report(outcomes));
            host.step_later(super::guest_hosting::GuestStepLater {
                trait_name: &trait_name,
                row: entity_id.as_deref(),
                event: &trigger,
                payload,
                tick: tick.as_deref(),
                leg: leg.as_deref(),
                held: held.as_deref(),
                frame: Some(frame),
                asker: step_asker,
                op: operation,
                done: ended,
            });
        };
        let in_leg = request.leg.clone();
        let run = move |done: StepDone| {
            let tagged = move |answer: Result<Value, String>| answer.map_err(|error| format!("{op}: {error}"));
            match (in_leg_host, in_leg.as_deref()) {
                (Some(host), Some(leg)) => {
                    let slot = Arc::new(orbital_core_base::sync::Mutex::new(Some(done)));
                    let handed = Arc::clone(&slot);
                    // The leg scope covers posting the step only; its answer lands later.
                    let post: Box<dyn FnOnce() -> Result<(), String> + '_> = Box::new(move || {
                        let done = handed.lock().take();
                        if let Some(done) = done {
                            run(Box::new(move |answer| done(tagged(answer))));
                        }
                        Ok(())
                    });
                    let scoped = match held_run.as_deref() {
                        Some(held) => host.in_leg_run(leg, held, post),
                        None => host.in_leg(leg, post),
                    };
                    if let Err(error) = scoped {
                        let unposted = slot.lock().take();
                        if let Some(done) = unposted {
                            done(tagged(Err(error)));
                        }
                    }
                }
                _ => run(Box::new(move |answer| done(tagged(answer)))),
            }
        };
        Ok(PreparedStep { guest: committing, own: None, run: Box::new(run) })
    }
}

/// One `clock/submit` command, its grant and kernel resolved in the asking step; `true` marks a guest's.
struct ClockItem {
    command: ClockCommand,
    target: Result<(Arc<RuntimeKernel>, bool), ProcFailure>,
}

/// What is left of a `clock/submit` and what it has answered.
struct ClockChain {
    rest: std::collections::VecDeque<ClockItem>,
    answers: Vec<Value>,
    failed: Option<usize>,
    /// The client session the asking kernel's own commands run for.
    session: Option<String>,
}

enum ClockAdvance {
    Done(Value),
    Posted(Arc<RuntimeKernel>, ClockCommand, ClockChain),
}

impl ClockChain {
    fn answered(&mut self, outcome: Result<Value, ProcFailure>) {
        match outcome {
            Ok(answer) => self.answers.push(answer),
            Err(failure) => {
                self.failed = Some(self.answers.len());
                self.answers.push(Value::record([("failure", failure.value())]));
            }
        }
    }

    /// Run the commands until one is a guest's or the list ends.
    fn advance(mut self) -> ClockAdvance {
        while let Some(ClockItem { command, target }) = self.rest.pop_front() {
            if self.failed.is_some() {
                self.answers.push(Value::string("skipped"));
                continue;
            }
            match target {
                Ok((guest, true)) => return ClockAdvance::Posted(guest, command, self),
                Ok((kernel, false)) => {
                    let outcome = kernel.clock_command(&command, self.session.as_deref());
                    self.answered(outcome);
                }
                Err(failure) => self.answered(Err(failure)),
            }
        }
        let failed = self.failed.map_or(Value::Null, |at| count(at as u64));
        ClockAdvance::Done(Value::record([("answers", Value::array(self.answers)), ("failed", failed)]))
    }

    /// The next step of the list, on a turn of the asking process.
    fn next(self) -> OwnNext {
        match self.advance() {
            ClockAdvance::Done(answer) => OwnNext::Done(Ok(answer)),
            ClockAdvance::Posted(guest, command, mut chain) => {
                let slot = Arc::new(orbital_core_base::sync::Mutex::new(None));
                let landed = Arc::clone(&slot);
                let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
                    let done = super::guests::owed(done);
                    let target = Arc::clone(&guest);
                    super::guests::in_owner(&target, None, move |_| {
                        *landed.lock() = Some(guest.clock_command(&command, None));
                        done(Ok(Value::Null));
                    });
                }));
                OwnNext::Wait(work, Box::new(move |_: &crate::kernel::Turn<'_>, answer| {
                    let outcome = slot.lock().take();
                    match (answer, outcome) {
                        (Ok(_), Some(outcome)) => {
                            chain.answered(outcome);
                            chain.next()
                        }
                        (Err(failure), _) => OwnNext::Done(Err(failure)),
                        (Ok(_), None) => OwnNext::Done(Err(crate::resumable::GuestWorkOnce::unanswered())),
                    }
                }))
            }
        }
    }
}

enum ProcStep {
    Here(ProcCommand),
    Drop(super::process::ProcessId),
}

/// One `proc/submit` command, its grant and kernel resolved in the asking step.
struct ProcItem {
    command: ProcStep,
    target: Result<Arc<RuntimeKernel>, ProcFailure>,
}

/// What is left of a `proc/submit`, what it has answered and the holds it has taken.
struct ProcChain {
    rest: std::collections::VecDeque<ProcItem>,
    answers: Vec<Value>,
    failed: Option<usize>,
    held: Vec<(Arc<RuntimeKernel>, super::process::ProcessId)>,
    asker: super::process::ProcessId,
}

enum ProcAdvance {
    Done(Value),
    Drop(Arc<RuntimeKernel>, super::process::ProcessId, ProcChain),
}

impl ProcChain {
    fn answered(&mut self, outcome: Result<Value, ProcFailure>) {
        match outcome {
            Ok(answer) => self.answers.push(answer),
            Err(failure) => {
                self.failed = Some(self.answers.len());
                self.answers.push(Value::record([("failure", failure.value())]));
            }
        }
    }

    /// Run the commands until one is a drop or the list ends.
    fn advance(mut self) -> ProcAdvance {
        while let Some(ProcItem { command, target }) = self.rest.pop_front() {
            if self.failed.is_some() {
                self.answers.push(Value::string("skipped"));
                continue;
            }
            match (target, command) {
                (Ok(kernel), ProcStep::Drop(id)) => return ProcAdvance::Drop(kernel, id, self),
                (Ok(kernel), ProcStep::Here(command)) => {
                    let outcome = kernel.proc_command(&command, &self.asker);
                    if outcome.is_ok() {
                        track_holds(&mut self.held, &kernel, &command);
                    }
                    self.answered(outcome);
                }
                (Err(failure), _) => self.answered(Err(failure)),
            }
        }
        if self.failed.is_some() {
            give_back_holds(std::mem::take(&mut self.held), &self.asker);
        }
        let failed = self.failed.map_or(Value::Null, |at| count(at as u64));
        ProcAdvance::Done(Value::record([("answers", Value::array(self.answers)), ("failed", failed)]))
    }

    /// The next step of the list, on a turn of the asking process.
    fn next(self) -> OwnNext {
        match self.advance() {
            ProcAdvance::Done(answer) => OwnNext::Done(Ok(answer)),
            ProcAdvance::Drop(kernel, id, mut chain) => {
                let slot = Arc::new(orbital_core_base::sync::Mutex::new(None));
                let landed = Arc::clone(&slot);
                let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
                    let done = super::guests::owed(done);
                    kernel.begin_drop(
                        &id,
                        Box::new(move |outcome| {
                            *landed.lock() = Some(outcome);
                            done(Ok(Value::Null));
                        }),
                    );
                }));
                OwnNext::Wait(work, Box::new(move |_: &crate::kernel::Turn<'_>, answer: Result<Value, crate::effects::executor::SubstrateFailure>| {
                    let outcome: Option<Result<(), ProcFailure>> = slot.lock().take();
                    match (answer, outcome) {
                        (Ok(_), Some(outcome)) => {
                            chain.answered(outcome.map(|()| Value::object(ValueMap::default())));
                            chain.next()
                        }
                        (answer, _) => {
                            give_back_holds(chain.held, &chain.asker);
                            OwnNext::Done(Err(answer.err().unwrap_or_else(crate::resumable::GuestWorkOnce::unanswered)))
                        }
                    }
                }))
            }
        }
    }
}

/// A `kernel/step` or a `kernel/submit` commit read and checked in the asking step.
pub(super) struct PreparedStep {
    /// A commit into an opened guest: its run may wait on the guest's own owners, so a keyed, routed call is handed to
    /// the host to run off the asking dispatch (G-ORBITAL-CORE-371).
    guest: bool,
    /// A step of "self": a leg of the asking dispatch, run in place of `run`.
    own: Option<OwnStep>,
    /// Answers through its callback, holding no thread (G-ORBITAL-CORE-366).
    run: Box<dyn FnOnce(StepDone) + Send>,
}

type OwnStep = Box<dyn FnOnce(&crate::kernel::Turn<'_>) -> Isolated + Send>;
/// A self step's run and what answers it once that run has landed.
type SelfRun = (Box<crate::resumable::DispatchContinuation>, IsolatedRunTail);
type IsolatedRunTail = Box<dyn FnOnce(&crate::kernel::Turn<'_>, Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>) -> Result<Value, String> + Send>;

enum Isolated {
    Answered(Result<Value, String>),
    Run(Box<crate::resumable::DispatchContinuation>, IsolatedRunTail),
    /// Another process owns the instance: the step is that process's message, and the asker parks on its answer.
    Elsewhere(crate::resumable::GuestWorkOnce),
}

/// One command of a `kernel/submit`, read and checked in the asking step.
enum SubmitItem {
    Commit(Result<PreparedStep, String>),
    Queue(Result<(), String>),
    /// A `mount`, `hold-mail` or sealing command, run in list order.
    State(Result<GuestCommand, String>),
}

/// Where a guest's write answers, once every turn it takes has run.
type Written = Box<dyn FnOnce(Result<Value, String>) + Send>;
type GuestWrite = Box<dyn FnOnce(&crate::kernel::Turn<'_>, Written) + Send>;

enum GuestCommand {
    /// The asking kernel's own state, written where the submit runs.
    Own(Box<dyn FnOnce() -> Result<Value, String> + Send>),
    /// An opened guest's state, written in a turn of the process that owns it: the named client session's, else the
    /// guest's program (EXEC-CONC-7).
    InGuest(Arc<RuntimeKernel>, Option<String>, GuestWrite),
}

/// What is left of a `kernel/submit` and what it has answered.
struct SubmitChain {
    rest: std::collections::VecDeque<SubmitItem>,
    answers: Vec<Value>,
}

enum SubmitAdvance {
    Done(Value),
    Waiting(PreparedStep, SubmitChain),
    Own(OwnStep, SubmitChain),
    Posted(Arc<RuntimeKernel>, Option<String>, GuestWrite, SubmitChain),
}

/// The index `kernel/submit` answered as failed, `total` when none failed.
fn failed_at(answer: &Value, total: usize) -> usize {
    answer.get("failed").and_then(Value::as_number).map(|at| at as usize).unwrap_or(total)
}

impl SubmitChain {
    fn push_step(&mut self, step: Value) {
        self.answers.push(Value::record([("step", step)]));
    }

    fn fail(mut self, message: String) -> Value {
        let at = self.answers.len();
        self.answers.push(Value::record([("failure", Value::string(message))]));
        self.answers.extend(self.rest.iter().map(|_| Value::string("skipped")));
        Value::record([("answers", Value::array(self.answers)), ("failed", count(at as u64))])
    }

    /// Run the commands until one answers later or the list ends.
    fn advance(mut self) -> SubmitAdvance {
        while let Some(item) = self.rest.pop_front() {
            match item {
                SubmitItem::Queue(Ok(())) => self.answers.push(Value::object(ValueMap::default())),
                SubmitItem::Queue(Err(message)) | SubmitItem::Commit(Err(message)) | SubmitItem::State(Err(message)) => return SubmitAdvance::Done(self.fail(message)),
                SubmitItem::State(Ok(GuestCommand::Own(run))) => match run() {
                    Ok(answer) => self.answers.push(answer),
                    Err(message) => return SubmitAdvance::Done(self.fail(message)),
                },
                SubmitItem::State(Ok(GuestCommand::InGuest(guest, session, write))) => return SubmitAdvance::Posted(guest, session, write, self),
                SubmitItem::Commit(Ok(PreparedStep { own: Some(step), .. })) => return SubmitAdvance::Own(step, self),
                SubmitItem::Commit(Ok(prepared)) => return SubmitAdvance::Waiting(prepared, self),
            }
        }
        SubmitAdvance::Done(Value::record([("answers", Value::array(self.answers)), ("failed", Value::Null)]))
    }

    /// The next step of the list, on a turn of the asking process: another owner's item is a later ask of that turn.
    fn next(self, turn: &crate::kernel::Turn<'_>) -> OwnNext {
        match self.advance() {
            SubmitAdvance::Done(answer) => OwnNext::Done(Ok(answer)),
            SubmitAdvance::Own(step, chain) => match step(turn) {
                Isolated::Answered(answer) => chain.took(turn, answer, true),
                Isolated::Elsewhere(work) => OwnNext::Wait(work, Box::new(move |turn: &crate::kernel::Turn<'_>, answer: Result<Value, crate::effects::executor::SubstrateFailure>| chain.took(turn, answer.map_err(|failure| failure.message), true))),
                Isolated::Run(run, tail) => OwnNext::Run(run, Box::new(move |turn: &crate::kernel::Turn<'_>, ran| {
                    let answer = tail(turn, ran);
                    chain.took(turn, answer, true)
                })),
            },
            SubmitAdvance::Posted(guest, session, write, chain) => {
                let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
                    let done = super::guests::owed(done);
                    super::guests::in_owner(&guest, session.as_deref(), move |turn| {
                        write(turn, Box::new(move |written: Result<Value, String>| done(written.map_err(submit_failure))))
                    });
                }));
                OwnNext::Wait(work, Box::new(move |turn: &crate::kernel::Turn<'_>, answer: Result<Value, crate::effects::executor::SubstrateFailure>| chain.took(turn, answer.map_err(|failure| failure.message), false)))
            }
            SubmitAdvance::Waiting(prepared, chain) => {
                let work = crate::resumable::GuestWorkOnce::later(Box::new(move |done| {
                    let done = super::guests::owed(done);
                    prepared.start(Box::new(move |answer: Result<Value, String>| done(answer.map_err(submit_failure))));
                }));
                OwnNext::Wait(work, Box::new(move |turn: &crate::kernel::Turn<'_>, answer: Result<Value, crate::effects::executor::SubstrateFailure>| chain.took(turn, answer.map_err(|failure| failure.message), true)))
            }
        }
    }

    fn took(mut self, turn: &crate::kernel::Turn<'_>, answer: Result<Value, String>, step: bool) -> OwnNext {
        match answer {
            Ok(answer) => {
                if step {
                    self.push_step(answer);
                } else {
                    self.answers.push(answer);
                }
                self.next(turn)
            }
            Err(message) => OwnNext::Done(Ok(self.fail(message))),
        }
    }
}

fn submit_failure(message: String) -> crate::effects::executor::SubstrateFailure {
    crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, message)
}

/// Where a step that answers later is answered.
type StepDone = Box<dyn FnOnce(Result<Value, String>) + Send>;

/// What a hosted step's `done` holds: reported once, by its host or else when dropped unused.
struct HostedStepEnd(Option<super::guest_hosting::StepDone>);

impl HostedStepEnd {
    fn report(mut self, outcomes: Result<crate::resumable::DispatchOutcomes, String>) {
        if let Some(report) = self.0.take() {
            report(outcomes);
        }
    }
}

impl Drop for HostedStepEnd {
    fn drop(&mut self) {
        if let Some(report) = self.0.take() {
            report(Err("the host dropped the step without reporting its end".to_string()));
        }
    }
}

/// Where a hosted guest's admitted step leaves what its host runs and what answers it.
type LaterStep = Arc<orbital_core_base::sync::Mutex<Option<(Option<String>, Value, super::guest_hosting::IsolatedFrame, IsolatedTail)>>>;

impl PreparedStep {
    /// Start the step, answering through `done`.
    fn start(self, done: StepDone) {
        (self.run)(done)
    }
}

/// One `kernel/step` request, read from its record.
pub(super) struct IsolatedStep<'a> {
    /// A step of `"self"`: the kernel's own, inside the client dispatch its `.lolo` kernel runs.
    own: bool,
    /// Where the run of a step with no host is left, not yet driven, for its asker's leg.
    run_out: Option<&'a mut Option<SelfRun>>,
    /// The guest has no host: its own rows answer its fetches and persists and every other ask fails in place, as a
    /// native dispatch into it does, so a step may run anything. A hosted guest's asks reach its host and are refused.
    contained: bool,
    /// The host of a hosted guest: it runs the step, I/O included (`GuestHost::step_later`).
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
    /// For a hosted guest's step: where it is left once admitted, for its host to run.
    later: Option<LaterStep>,
}

/// What a step's answer is built from once its run has landed: owned, so a hosted guest's step can finish when its
/// run ends.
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
            TraitSnapshot { state: self.kernel().initial_state_of(trait_name)?, entity: held.entity }
        } else {
            held
        };
        let row = entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
        let before = match frame.entity {
            Some(entity) => entity,
            None if frame.keep => {
                // As a native delivery makes it.
                if contained && self.kernel().is_keyed_row(trait_name, row) && self.keyed_instance_missing(trait_name, row) {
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
        self.forget_renders([trait_name]);
        Ok(Some(StepRestore { trait_name: trait_name.to_string(), row: entity_id.map(str::to_string), held, unmounted }))
    }

    pub(super) fn restore_isolated_step(&self, restore: StepRestore) {
        let StepRestore { trait_name, row, held, unmounted } = restore;
        self.restore_trait(&trait_name, row.as_deref(), held);
        if unmounted {
            self.remove_instance(&trait_name, row.as_deref().unwrap_or(crate::process_result::RUNTIME_SINGLETON));
        }
        self.forget_renders([trait_name.as_str()]);
    }

    /// `kernel/step` on this (guest) kernel: the trait set to `from` and `entity`, one `event` processed with no cascade,
    /// then the trait restored and its renders dropped, so the guest holds nothing a step left. A transition whose
    /// `from --event-->` arms hold an ask is refused before anything runs.
    pub(super) fn step_isolated(&self, mut input: IsolatedStep<'_>) -> Result<Value, String> {
        let trait_def = self
            .kernel().program()
            .trait_definitions
            .get(input.trait_name)
            .cloned()
            .ok_or_else(|| no_guest_trait(input.trait_name))?;
        // The row enters as native dispatch's intake renders it: declared instants in the `.mmmZ` form.
        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(input.trait_name);
        if let Some(canonical) = input.entity.as_ref().and_then(|row| super::row_intake::RowCheck { program: &self.program() }.canonical_row(entity_type, row)) {
            input.entity = Some(canonical);
        }
        if let Some(row) = input.entity.as_ref() {
            let id = input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON);
            if let Some(misfit) = (super::row_intake::RowCheck { program: &self.program() }).misfit(entity_type, id, row) {
                return Err(misfit);
            }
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
                let viewer = self.arm_user_value(None, None).map_err(|fault| fault.into_kernel().to_string())?;
                // EXEC-EVAL-13: a listen's guard and its `per` key are units on the step budget, as the native cascade runs them.
                let _steps = self.enter_unit_steps(input.trait_name, &trigger, input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON));
                self.listen_guard_passes(crate::kernel::ListenGuard {
                    guard,
                    trait_name: input.trait_name,
                    row: input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON),
                    source_payload: &input.payload,
                    from: input.from,
                    now: input.now,
                    user: &viewer,
                    view: &DispatchView::default(),
                })
                .map_err(|error| error.to_string())
            };
            if let Some(expr) = &listen.key {
                let user = self.arm_user_value(None, None).map_err(|fault| fault.into_kernel().to_string())?;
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
                                let viewer = self.arm_user_value(None, None).map_err(|fault| fault.into_kernel().to_string())?;
                                let initial = self.kernel().initial_state_of(input.trait_name).map_err(|error| error.to_string())?;
                                !self.listen_guard_passes(crate::kernel::ListenGuard {
                                    guard,
                                    trait_name: input.trait_name,
                                    row: input.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON),
                                    source_payload: &input.payload,
                                    from: &initial,
                                    now: input.now,
                                    user: &viewer,
                                    view: &DispatchView::default(),
                                })
                                .map_err(|error| error.to_string())?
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
                        return Ok(match refused {
                            Err(failure) => {
                                let mut answer = rejected(&input, failure.to_string());
                                if let (Some(refusal), Value::Object(fields)) = (failure.key_issue(), &mut answer) {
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
            let source = input.emitter.map(|emitter| self.kernel().emit_source(emitter)).unwrap_or_default();
            delivery_view = Some(DispatchView {
                event: Arc::new(crate::effects::response::delivery_record_value(&listen.event, &input.payload, &source)),
                ..DispatchView::default()
            });
            if let Some(mapping) = listen.payload_mapping.as_ref() {
                let mut ctx = BindingContextBuilder::new().payload(input.payload.clone()).build();
                self.meter(&mut ctx);
                match self.mapped_for_listener(&ctx, input.trait_name, Some(mapping), &input.payload) {
                    Ok(mapped) => input.payload = mapped,
                    Err(failed) => {
                        // EXEC-QUEUE-14: with no arm in this state the delivery waits and is judged when released.
                        let waits = input.emitter.is_some_and(|emitter| emitter != input.trait_name)
                            && !StateMachineCore::find_transitions_from_state(&trait_def.state_machine, input.from)
                                .iter()
                                .any(|arm| arm.event == trigger);
                        if !waits {
                            let reason = failed.reason();
                            // A `DELIVERY_REJECTED` that cannot be mapped is not refused again.
                            let heard_refusal = listen.event.to_string() == orbital_core_base::envelope::DELIVERY_REJECTED;
                            let Some(emitter) = input.emitter.filter(|_| !heard_refusal) else {
                                return Ok(rejected(&input, reason));
                            };
                            let kind = orbital_core_base::envelope::DeliverRefusalKind::MappingFailed;
                            let refused = self.refuse_delivery_of(kind, input.trait_name, &trigger, Some(emitter), &reason, &mut Vec::new());
                            return Ok(match refused {
                                Err(failure) => {
                                    let mut answer = rejected(&input, failure.to_string());
                                    if let (Some(refusal), Value::Object(fields)) = (failure.key_issue(), &mut answer) {
                                        fields.insert("refusal".into(), refusal);
                                    }
                                    answer
                                }
                                Ok(payload) => {
                                    let mut answer = not_delivered(&input, None);
                                    if let Value::Object(fields) = &mut answer {
                                        fields.insert("deliveryRejected".into(), payload);
                                    }
                                    if let (Some(row), Value::Object(fields)) = (keyed.as_deref(), &mut answer) {
                                        let entity_type = trait_def.linked_entity.as_deref().unwrap_or(input.trait_name);
                                        let held = match &input.entity {
                                            Some(entity) => SharedEntity::from_value(entity.clone()),
                                            None => self.unframed_trait_entity(input.trait_name, entity_type, row),
                                        };
                                        fields.insert("quiet".into(), Value::Bool(self.row_quiet(&trait_def, entity_type, row, input.from, &held)));
                                    }
                                    answer
                                }
                            });
                        }
                    }
                }
            }
        } else {
            trigger = input.event.to_string();
        }
        let event = trigger.as_str();
        if input.entry {
            let mut payload = std::mem::take(&mut input.payload);
            let checked = self.kernel().require_payload([(input.trait_name, event)], &mut payload);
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
        if !asks.is_empty() && input.host.is_none() && !input.own && !input.guards_only {
            return Ok(Value::record([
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
            admit: None,
        };
        let before_slot = Arc::clone(&frame.before);
        // A hosted guest's frame goes with the step into the guest's own message; with no host this turn is that message.
        let (hosted_frame, restore) = if input.host.is_some() || input.own {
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
            Some(_) => self.thread_session().is_none() && !self.steps_for_host_viewer(),
            None => self.program_step(),
        };
        let _program_step = self.enter_program_step(program);
        let identity = self
            .run_identity()
            .is_none()
            .then(|| self.starting_identity(self.thread_asker().as_ref().or(self.thread_session().as_ref())));
        let _identity = identity.clone().map(|identity| self.enter_run_identity(identity));
        let tail = IsolatedTail {
            hosted: input.host.is_some() || input.own,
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
        if input.host.is_some() {
            if let (Some(sink), Some(frame)) = (input.later.take(), hosted_frame) {
                *self.scratch().dispatch_now.write() = None;
                *sink.lock() = Some((stepped_row.map(str::to_string), input.payload, frame, tail));
                return Ok(Value::Null);
            }
            return Err("a hosted guest's step is admitted in the message that runs it".to_string());
        }
        if let Some(suspended) = if input.own { input.run_out.take() } else { None } {
            let steps = self.thread_self_steps().filter(|steps| steps.lock().is_some());
            let started = match &steps {
                None => Err("kernel/step \"self\" runs only inside a client dispatch the program's .lolo kernel runs".to_string()),
                Some(_) => self
                    .isolated_continuation(input.trait_name, stepped_row, event, input.payload, input.tick, hosted_frame)
                    .map_err(|error| RuntimeKernel::kernel_error(error).to_string()),
            };
            return match started {
                Ok(run) => {
                    let ran_in = Arc::clone(run.run.run_scratch());
                    *suspended = Some((Box::new(run), Box::new(move |turn: &crate::kernel::Turn<'_>, ran: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {
                        turn.take_step_directives(&ran_in);
                        let _program_step = turn.enter_program_step(tail.program);
                        let _identity = tail.identity.clone().map(|identity| turn.enter_run_identity(identity));
                        if let (Ok(outcomes), Some(steps)) = (&ran, &steps) {
                            if let Some(joined) = steps.lock().as_mut() {
                                joined.extend(outcomes.iter().cloned());
                            }
                        }
                        let ran = hosted_step_of(ran.map_err(|error| RuntimeKernel::kernel_error(error).to_string()), &tail.trait_name);
                        turn.finish_isolated(tail, ran, None)
                    })));
                    Ok(Value::Null)
                }
                Err(error) => {
                    let ran = hosted_step_of(Err(error), &tail.trait_name);
                    self.finish_isolated(tail, ran, None)
                }
            };
        }
        if let Some(out) = input.run_out.take() {
            let held: Option<Arc<orbital_core_base::sync::Mutex<Vec<StepRestore>>>> = (!commit).then(Default::default);
            let contained = super::dispatch_run::Contained { view: delivery_view, guards_only: input.guards_only, held: held.clone() };
            return match self.contained_continuation(input.trait_name, entity_id, event, input.payload, input.tick, contained) {
                Ok(run) => {
                    let ran_in = Arc::clone(run.run.run_scratch());
                    *out = Some((Box::new(run), Box::new(move |turn: &crate::kernel::Turn<'_>, ran: Result<crate::resumable::DispatchOutcomes, crate::resumable::DispatchError>| {
                        let _session = tail.session.clone().map(|name| turn.enter_session(&name));
                        let _program_step = turn.enter_program_step(tail.program);
                        let _identity = tail.identity.clone().map(|identity| turn.enter_run_identity(identity));
                        turn.take_step_directives(&ran_in);
                        let ran = ran.map_err(|error| Fault::Kernel(RuntimeKernel::kernel_error(error))).and_then(|outcomes| {
                            let found = outcomes.into_iter().find(|(name, _)| *name == tail.trait_name);
                            found.map(|(_, result)| result).ok_or_else(|| Fault::Kernel(KernelError::Internal(format!("the step ran nothing of {}", tail.trait_name))))
                        });
                        let drivers = held.map(|held| std::mem::take(&mut *held.lock())).unwrap_or_default();
                        for driver in drivers.into_iter().rev() {
                            turn.restore_isolated_step(driver);
                        }
                        turn.finish_isolated(tail, ran, restore)
                    })));
                    Ok(Value::Null)
                }
                Err(error) => self.finish_isolated(tail, Err(Fault::Kernel(RuntimeKernel::kernel_error(error))), restore),
            };
        }
        let ran = Err(Fault::Kernel(KernelError::Internal("a step is its own run or its host's message".to_string())));
        self.finish_isolated(tail, ran, restore)
    }

    /// The queue directives an isolated run staged in its own scratch, put where its answer is built.
    pub(super) fn take_step_directives(&self, ran_in: &super::run_scratch::RunScratch) {
        let directed = std::mem::take(&mut *ran_in.isolated_directives.write());
        self.scratch().isolated_directives.write().extend(directed);
    }

    /// The traits of the store driver orbital `driver` as they stand, to be put back when a dry step ends.
    pub(super) fn hold_driver_traits(&self, driver: &str) -> Result<Vec<StepRestore>, KernelError> {
        let names: Vec<String> = {
            let program = self.program();
            program
                .trait_homes
                .iter()
                .filter(|(name, _)| program.trait_definitions.contains_key(name.as_str()))
                .filter(|(_, (schema, at))| program.schemas.get(schema).and_then(|s| s.orbitals.get(*at)).is_some_and(|o| o.name == driver))
                .map(|(name, _)| name.clone())
                .collect()
        };
        names
            .into_iter()
            .map(|trait_name| {
                let held = self.snapshot_trait(&trait_name, None);
                let unmounted = held.state.is_empty();
                let held = if unmounted { TraitSnapshot { state: self.kernel().initial_state_of(&trait_name)?, entity: held.entity } } else { held };
                Ok(StepRestore { trait_name, row: None, held, unmounted })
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
                self.note_stepped(trait_name, result);
                self.rearm_deadlines();
            }
        }
        *self.scratch().dispatch_now.write() = None;
        let mut directed = self.take_queue_directives();
        directed.extend(std::mem::take(&mut *self.scratch().isolated_directives.write()));
        if let Some(restore) = restore {
            self.restore_isolated_step(restore);
        }
        let mut result = ran.map_err(|fault| fault.into_kernel().to_string())?;
        self.kernel().canonical_emits(trait_name, Some(&mut result));
        let before = before_slot.lock().take().ok_or_else(|| "the host ran the step without framing it".to_string())?;
        let residence = facts
            .then(|| orbital_core_base::runs_on::Residence::of_entities(self.program().entity_definitions.values()).with_operator_sites(Arc::clone(&self.program().operator_sites)));
        let mut answer = step_answer(&result, keyed.as_deref(), before, residence.as_ref());
        if let (Some(framed), Value::Object(fields)) = (framed, &mut answer) {
            fields.insert("entity".into(), result.entity_data.merged(&framed).to_value());
        }
        if let (true, Value::Object(fields)) = (facts, &mut answer) {
            fields.insert("owesHost".into(), Value::Bool(self.kernel().step_owes_host(trait_name, &result)));
            fields.insert("entryBefore".into(), result.entry.as_ref().map_or(Value::Null, |entry| entry.entity_before.to_value()));
            fields.insert("payload".into(), Value::clone(&result.payload));
            fields.insert("trait".into(), Value::string(trait_name));
            fields.insert("event".into(), Value::string(event));
            fields.insert("emitter".into(), emitter.as_deref().map_or(Value::Null, Value::string));
            fields.insert("viewerGuarded".into(), Value::Bool(self.kernel().guards_read_viewer(trait_name, event)));
        }
        let repainted = self.step_repaints(trait_name, row, &result, commit)?;
        if let Value::Object(fields) = &mut answer {
            let repaints = repainted.iter().map(|(child, ran)| {
                Value::record([
                    ("trait", Value::string(child.as_str())),
                    ("event", ran.event.as_deref().map_or(Value::Null, Value::string)),
                    ("from", Value::string(ran.previous_state.as_str())),
                    ("to", Value::string(ran.new_state.as_str())),
                    ("fired", Value::Bool(ran.executed)),
                    ("callsite", ran.callsite_payload.as_deref().cloned().unwrap_or(Value::Null)),
                ])
            });
            fields.insert("repaints".into(), Value::array(repaints.collect::<Vec<Value>>()));
        }
        let ran: Vec<(String, ProcessEventResult)> = std::iter::once((trait_name.to_string(), result.clone())).chain(repainted).collect();
        let response = crate::effects::response::EventResponse::from_process_results(&ran, trait_name, event);
        let (rendered, navigations) = super::guests::paints_of(&response, &super::guests::painter_orbitals(self.kernel(), &ran), &embedded);
        if let Value::Object(fields) = &mut answer {
            if let Some(Value::Array(emits)) = fields.get("emits") {
                // The same successful emits in the same order, each with the row facts the read filter reads.
                let sent = (0..result.effect_results.len()).filter_map(|at| crate::effects::response::emitted_event(&result, at));
                let seen = |emit: &Value, sent: crate::effects::response::EmittedEvent| -> Result<Value, String> {
                    let Value::Object(emit) = emit else { return Ok(emit.clone()) };
                    let mut shown = emit.get("payload").cloned();
                    self.kernel().redact_sealed_payload(trait_name, &sent.event, &mut shown);
                    // As a guest's answer is judged: for who asked, never with the program's authority.
                    let user = self.receiving_viewer().map_err(|fault| fault.into_kernel().to_string())?;
                    self.kernel()
                        .strip_payload(sent.source.as_ref(), &sent.event, &mut shown, crate::entity_access::Judge { user: &user, program: false, step: None })
                        .map_err(|fault| fault.to_string())?;
                    let mut emit = (**emit).clone();
                    emit.insert("seen".into(), shown.unwrap_or(Value::Null));
                    Ok(Value::object(emit))
                };
                let emits = emits.view().iter().zip(sent).map(|(emit, sent)| seen(&emit, sent)).collect::<Result<Vec<Value>, String>>()?;
                fields.insert("emits".into(), Value::array(emits));
            }
            let queue = directed.into_iter().map(|(event, front)| Value::record([("event", Value::string(event)), ("front", Value::Bool(front))]));
            fields.insert("queue".into(), Value::array(queue.collect::<Vec<Value>>()));
            fields.insert("rendered".into(), Value::array(rendered));
            fields.insert("navigations".into(), Value::array(navigations));
        }
        if let (Some(row), Value::Object(fields)) = (entity_id.filter(|row| self.kernel().is_keyed_row(trait_name, row)), &mut answer) {
            let entity_type = trait_def.linked_entity.as_deref().unwrap_or(trait_name);
            fields.insert("quiet".into(), Value::Bool(self.row_quiet(&trait_def, entity_type, row, &result.new_state, &result.entity_data)));
        }
        if let (Some(message), Value::Object(fields)) = (self.kernel().emit_rejection(trait_name, Some(&result)), &mut answer) {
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
        let held: Vec<(String, TraitSnapshot, bool, Option<super::dispatch_scope::Composed>)> = if commit {
            Vec::new()
        } else {
            reached
                .iter()
                .map(|child| {
                    let composed = self.composed_of(child, row);
                    let mut snapshot = self.snapshot_trait(child, entity_id);
                    let unmounted = snapshot.state.is_empty();
                    if unmounted {
                        snapshot.state = self.kernel().initial_state_of(child)?;
                    }
                    Ok((child.clone(), snapshot, unmounted, composed))
                })
                .collect::<Result<_, KernelError>>()
                .map_err(|error| error.to_string())?
        };
        let walked = self.repaint_walk(row, trait_name, result).map_err(|fault| fault.into_kernel().to_string());
        for (child, snapshot, unmounted, composed) in held {
            self.restore_trait(&child, entity_id, snapshot);
            if unmounted {
                self.remove_instance(&child, row);
            }
            self.set_composed(&child, row, composed);
            self.forget_renders([child.as_str()]);
        }
        walked
    }
}

fn no_guest_trait(trait_name: &str) -> String {
    format!("the guest has no trait \"{trait_name}\"")
}

/// The answer of an entry whose payload does not fit its declared event: nothing ran, and `rejected` carries the
/// refusal a native dispatch answers.
fn rejected(input: &IsolatedStep<'_>, message: String) -> Value {
    let mut answer = not_delivered(input, None);
    if let Value::Object(fields) = &mut answer {
        fields.insert("rejected".into(), Value::string(message));
    }
    answer
}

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

/// The answer of a `kernel/step` that could not run (G-STD-446): nothing ran, and `failure` carries the reason.
fn refused_step(request: &Value, failure: String) -> Value {
    let from = request.get("from").and_then(Value::as_str).map_or(Value::Null, Value::string);
    Value::record([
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

/// The answer of a keyed delivery that named no row: its `per` key, for the caller to step that row (EXEC-STEP-1a).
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
    Value::record([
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
                Value::record([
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
            Effect::RenderUi { slot, content } => Some(Value::record([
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
        .map(|tried| Value::record([("arm", count(tried.arm as u64)), ("passed", Value::Bool(tried.guard.passed))]))
        .collect::<Vec<Value>>();
    Value::record([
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
        let state = Arc::clone(&self.kernel().introspect);
        let ask = match (self.thread_asker(), self.step_holds_authority()) {
            (None, false) => None,
            (None, true) => Some(Arc::clone(&state.program_ask)),
            (asker, authority) => Some(Arc::new(StepAsk { asker, authority })),
        };
        StepKernel { state, scratch: self.scratch(), asking: None, mailbox: self.mailbox().cloned().map(StepMailbox::Message), ask, run: self.run_identity(), caller: self.thread_session(), op: self.thread_op() }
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
    /// A program turn whose posts continue `op`.
    fn program_turn_of(&self, op: Option<super::viewer_scope::OpId>) -> crate::kernel::Turn<'_> {
        self.turn(Arc::new(super::viewer_dispatch::RunContext::default().with_op(op)))
    }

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
        let sessions = self.records.published_count(|published| published.identity.is_some());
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
        .map(|(table, entries)| Value::record([("table", Value::string(table)), ("entries", Value::Number(entries as f64))]))
        .collect();
        Value::array(tables)
    }

    /// The rest of `tables_fact`'s rows: the tables a session, an ask, a row, a thread or a dispatch keys, the shared
    /// ones read once, each owner kernel's own summed over the program's kernels, then the host's. One lock at a time.
    fn more_tables(&self) -> Vec<(&'static str, usize)> {
        let session_lives = self.session_lives.life_count();
        let left_waiting = self.session_lives.left_waiting_count();
        let themes = self.records.published_count(|published| published.theme.is_some());
        let locales = self.records.published_count(|published| published.locale.is_some());
        let pages = self.records.published_count(|published| published.page.is_some());
        let view_records = self.records.views_retained();
        let view_record_frames = self.records.view_frame_count();
        let view_record_bytes = usize::try_from(self.records.view_frame_bytes()).unwrap_or(usize::MAX);
        let scratch_sessions = self.records.scratch_count();
        let inbound_views = self.inbound_views.view_count();
        let mount_clients = self.mount_ledger.read().client_count();
        let mounted_traits = self.mount_ledger.read().mounted_count();
        let deadlines_fired = self.fired_rows();
        let deadline_instants_failed = self.failed_instants();
        let keyed_parks = self.keyed_open_count();
        let completions_dropped = self.keyed_parks.completions_dropped();
        let (shared_reads, store_call_bookings, store_calls_oldest_ms) = self.store_call_counts();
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
                    held.value(&value.payload);
                }
                0
            });
            usize::try_from(held.bytes()).unwrap_or(usize::MAX)
        };
        let repaint_seen = self.records.count(|record| record.repaint_seen.values().map(HashMap::len).sum());
        let removed_rows = self.records.count(|record| record.removed_rows.len());
        let capture_children: usize = self.program().capture_children.values().map(Vec::len).sum();
        let guests = self.guests.read().len();
        let reply_waiters = self.reply_waiters.read().len();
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
            ("stepCosts", step_costs),
            ("dispatchPeaks", dispatch_peaks),
        ]);
        let (sessions_waiting, dispatches_waiting) = self.session_call_counts();
        counted.extend([("sessionsWaitingOnCalls", sessions_waiting), ("dispatchesWaitingOnSessions", dispatches_waiting)]);
        let (calls_open, callers_waiting) = self.owner_call_counts();
        counted.extend([("ownerCallsOpen", calls_open), ("ownerCallersWaiting", callers_waiting)]);
        counted.extend(self.session_lives.pending_tables());
        counted.push(("storeCallsOldestMs", store_calls_oldest_ms));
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
        counted.push(("viewRecordLogEntries", self.records.view_log_entries()));
        counted.push(("viewRecordLogBytes", usize::try_from(self.records.view_log_bytes()).unwrap_or(usize::MAX)));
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
        if !self.kernel().introspect.enabled() {
            return;
        }
        let orbital = self.kernel().emit_source(trait_name).orbital;
        let worklist: Vec<WorklistEntry> = if self.program().os_grants.allows(orbital.as_deref(), &read_need()) {
            pending
                .map(|item| WorklistEntry {
                    event: item.event.clone(),
                    trait_name: item.trait_name.clone(),
                    orbital: self.kernel().emit_source(&item.trait_name).orbital.unwrap_or_default(),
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
        if !self.kernel().introspect.enabled() {
            return;
        }
        let orbital = self.kernel().emit_source(trait_name).orbital;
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
        if self.kernel().introspect.enabled() {
            self.step_kernel().note(|position| {
                position.worklist = None;
            });
        }
    }

    /// Answer a `kernel/*` op the kernel owns. `None` for an op outside the family. `key` is the call's host key.
    pub(super) fn kernel_os(&self, op: OsOp, args: &[Value], orbital: Option<&str>, key: Option<&str>) -> Option<Result<Value, OsError>> {
        match op {
            OsOp::KernelSubmit => Some(self.submit_kernel(args, orbital, key)),
            OsOp::ProcSubmit => Some(self.submit_proc(args, orbital, key)),
            OsOp::SchedSubmit => Some(self.submit_sched(args, orbital)),
            OsOp::ClockSubmit => Some(self.submit_clock(args, orbital, key)),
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
                step.named_kernel("sched/submit", guest.as_deref()).and_then(|kernel| {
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
                    answers.push(Value::record([("failure", failure.value())]));
                }
            }
        }
        if failed.is_some() {
            give_back_holds(held, &super::process::ProcessId::Program);
        }
        Ok(Value::record([("answers", Value::array(answers)), ("failed", failed.map_or(Value::Null, |at| count(at as u64)))]))
    }

    /// `clock/submit` (EXEC-METAL-9): the commands run in list order as one ask on the asking kernel's deadline table or a
    /// guest's. A failing command stops the list and is answered as data with every later command `skipped`. A guest's
    /// command is a message of the guest, so a list naming one is answered when those have run.
    fn submit_clock(&self, args: &[Value], orbital: Option<&str>, key: Option<&str>) -> Result<Value, OsError> {
        let invalid = |message: &str| OsError::new(OsErrorKind::Invalid, format!("clock/submit: {message}"));
        let Some(list) = args.first().and_then(Value::as_list) else {
            return Err(invalid("commands must be a list"));
        };
        let commands = list.iter().map(|command| ClockCommand::read(&command)).collect::<Result<Vec<_>, String>>().map_err(|message| invalid(&message))?;
        let step = self.step_kernel();
        let session = match step.proc_actor("clock/submit") {
            Ok((_, super::process::ProcessId::Session(viewer) | super::process::ProcessId::Part(viewer, _))) => Some(viewer.to_string()),
            _ => None,
        };
        let mut posted = false;
        let rest = commands
            .into_iter()
            .map(|(command, guest)| {
                let another = guest.as_deref().is_some_and(|handle| handle != "self");
                posted |= another;
                let need = OsRequirement::Clock { kind: command.kind() };
                let named = match &command {
                    ClockCommand::Take { session: Some(name), .. } => step.may_name("clock/submit", orbital, name, Act::Act).map_err(|refused| ProcFailure::new("denied", refused)),
                    _ => Ok(()),
                };
                let target = if !self.program().os_grants.allows(orbital, &need) {
                    Err(ProcFailure::new("denied", format!("no clock grant covers {}", command.kind().name())))
                } else {
                    named.and_then(|()| step.named_kernel("clock/submit", guest.as_deref())).map(|kernel| (kernel, another))
                };
                ClockItem { command, target }
            })
            .collect::<std::collections::VecDeque<_>>();
        let chain = ClockChain { answers: Vec::with_capacity(rest.len()), rest, failed: None, session };
        if !posted {
            return match chain.advance() {
                ClockAdvance::Done(answer) => Ok(answer),
                ClockAdvance::Posted(..) => Err(invalid("a guest's command is answered later")),
            };
        }
        let (key, site) = key.zip(self.step_io().routed_os_site()).map(|(key, site)| (Some(key.to_string()), Some(site))).unwrap_or_default();
        let work = if key.is_some() {
            // Deferred work has no asking dispatch left to be a leg of: it is a new entry of the asker's mailbox.
            let kernel = step.proc_kernel_of("clock/submit", None).map_err(|message| invalid(&message))?;
            let session = chain.session.clone();
            let operation = self.thread_op();
            crate::resumable::GuestWorkOnce::later(Box::new(move |done| kernel.program_turn_of(operation).post_own(session, DispatchName::Kernel(KernelEntry::ClockSubmit), Box::new(move |_: &crate::kernel::Turn<'_>| chain.next()), done)))
        } else {
            crate::resumable::GuestWorkOnce::own(Box::new(move |_: &crate::kernel::Turn<'_>| chain.next()))
        };
        match self.step_io().guest_work_at("clock/submit", work, args.to_vec(), key, site) {
            Ok(answer) => Ok(answer.unwrap_or(Value::Null)),
            Err(failure) => Err(invalid(&failure.message)),
        }
    }

    /// `proc/submit` (EXEC-METAL-8): the commands run in list order as one ask, each on the asking kernel's processes or on its
    /// guest's. A failing command stops the list and is answered as data with every later command `skipped`; the holds the
    /// list took are given back when it failed. A drop is the target's own last message, so a list naming one is answered
    /// when it has run.
    fn submit_proc(&self, args: &[Value], orbital: Option<&str>, key: Option<&str>) -> Result<Value, OsError> {
        let invalid = |message: &str| OsError::new(OsErrorKind::Invalid, format!("proc/submit: {message}"));
        let Some(list) = args.first().and_then(Value::as_list) else {
            return Err(invalid("commands must be a list"));
        };
        let commands = list
            .iter()
            .map(|command| match ProcCommand::read_drop(&command) {
                Some(read) => read.map(|(id, guest)| (ProcStep::Drop(id), guest)),
                None => ProcCommand::read(&command).map(|(command, guest)| (ProcStep::Here(command), guest)),
            })
            .collect::<Result<Vec<_>, String>>()
            .map_err(|message| invalid(&message))?;
        let step = self.step_kernel();
        let (asking, asker) = step.proc_actor("proc/submit").map_err(|message| OsError::new(OsErrorKind::Invalid, message))?;
        let unkeyed_row = asker == super::process::ProcessId::Program && step.position(|position| !position.entity_id.is_empty() && !asking.program_wide(&position.trait_name));
        let mut dropping = false;
        let (_, posting) = self.caller_position();
        let poster = match self.scratch().step_frame.read().clone() {
            Some(row) => self.kernel().emit_source_on(&posting, &row),
            None => self.kernel().emit_source(&posting),
        };
        let rest = commands
            .into_iter()
            .map(|(mut command, guest)| {
                if let ProcStep::Here(ProcCommand::Post { poster: from, op, .. }) = &mut command {
                    *from = poster.clone();
                    *op = self.thread_op();
                }
                let kind = match &command {
                    ProcStep::Here(command) => command.kind(),
                    ProcStep::Drop(_) => ProcKind::Drop,
                };
                dropping |= kind == ProcKind::Drop;
                let need = OsRequirement::Proc { kind };
                let target = if !self.program().os_grants.allows(orbital, &need) {
                    Err(ProcFailure::new("denied", format!("no proc grant covers {}", kind.name())))
                } else {
                    step.named_kernel("proc/submit", guest.as_deref()).and_then(|kernel| {
                        if matches!(command, ProcStep::Here(ProcCommand::Monitor { .. })) && unkeyed_row {
                            return Err(ProcFailure::new("invalid", "a monitor asked from an unkeyed trait's row would be heard by the program, not by this row: give the trait's $PROC_DOWN listen a key"));
                        }
                        Ok(kernel)
                    })
                };
                ProcItem { command, target }
            })
            .collect::<std::collections::VecDeque<_>>();
        let session = match &asker {
            super::process::ProcessId::Session(viewer) | super::process::ProcessId::Part(viewer, _) => Some(viewer.to_string()),
            _ => None,
        };
        let chain = ProcChain { answers: Vec::with_capacity(rest.len()), rest, failed: None, held: Vec::new(), asker };
        if !dropping {
            return match chain.advance() {
                ProcAdvance::Done(answer) => Ok(answer),
                ProcAdvance::Drop(..) => Err(invalid("a drop is answered later")),
            };
        }
        let (key, site) = key.zip(self.step_io().routed_os_site()).map(|(key, site)| (Some(key.to_string()), Some(site))).unwrap_or_default();
        let work = if key.is_some() {
            // Deferred work has no asking dispatch left to be a leg of: it is a new entry of the asker's mailbox.
            let operation = self.thread_op();
            crate::resumable::GuestWorkOnce::later(Box::new(move |done| asking.program_turn_of(operation).post_own(session, DispatchName::Kernel(KernelEntry::ProcSubmit), Box::new(move |_: &crate::kernel::Turn<'_>| chain.next()), done)))
        } else {
            crate::resumable::GuestWorkOnce::own(Box::new(move |_: &crate::kernel::Turn<'_>| chain.next()))
        };
        match self.step_io().guest_work_at("proc/submit", work, args.to_vec(), key, site) {
            Ok(answer) => Ok(answer.unwrap_or(Value::Null)),
            Err(failure) => Err(invalid(&failure.message)),
        }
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
                "snapshot" | "restore" | "drop-snapshot" => SubmitItem::State(self.step_kernel().sealing(name, guest, body)),
                "mount" => SubmitItem::State(self.step_kernel().mounting(guest, body)),
                "hold-mail" => SubmitItem::State(self.step_kernel().holding_mail(guest, body)),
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
        // A list with a self step or another owner's write runs on the asker's turns, where no commit may wait in place.
        let posted = rest.iter().any(|item| match item {
            SubmitItem::State(Ok(GuestCommand::InGuest(..))) => true,
            SubmitItem::Commit(Ok(prepared)) => prepared.own.is_some(),
            _ => false,
        });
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
        if !guest_commits && !posted {
            let SubmitAdvance::Done(answer) = chain.advance() else {
                return Err(invalid("a step that answers later needs a guest"));
            };
            stage(failed_at(&answer, total));
            return Ok(answer);
        }
        let work = if deferring {
            // Deferred work has no asking dispatch left to be a leg of: it is a new entry of the asker's mailbox.
            let (kernel, asker) = self.step_kernel().proc_actor("kernel/submit").map_err(|message| invalid(&message))?;
            let session = match asker {
                super::process::ProcessId::Session(viewer) | super::process::ProcessId::Part(viewer, _) => Some(viewer.to_string()),
                _ => None,
            };
            let operation = self.thread_op();
            crate::resumable::GuestWorkOnce::later(Box::new(move |done| kernel.program_turn_of(operation).post_own(session, DispatchName::Kernel(KernelEntry::KernelSubmit), Box::new(move |turn: &crate::kernel::Turn<'_>| chain.next(turn)), done)))
        } else {
            crate::resumable::GuestWorkOnce::own(Box::new(move |turn: &crate::kernel::Turn<'_>| chain.next(turn)))
        };
        // Only a commit is deferred to a keyed route; a state write alone answers this call.
        let (key, site) = site.filter(|_| guest_commits).map(|(key, site)| (Some(key.to_string()), Some(site))).unwrap_or_default();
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
        RuntimeKernel::new(RuntimeEnvironment::Server, store, crate::support::config())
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
    fn the_kernel_resolver_answers_self_and_refuses_an_unknown_guest() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let view = turn.step_kernel();
        let own = view.proc_kernel_of("kernel/index", Some("self")).map(|found| Arc::ptr_eq(&found, &kernel));
        assert_eq!(own, Ok(true));
        let missing = view.proc_kernel_of("kernel/index", Some("no-such")).map(|_| ());
        assert_eq!(missing, Err("kernel/index: no open guest 'no-such' (it was never opened or is closed)".to_string()));
    }

    /// The host of a calling-thread kernel: drain, then sleep on the kernel's bell until the answer arrives.
    fn drained<T>(kernel: &RuntimeKernel, rx: &std::sync::mpsc::Receiver<T>) -> T {
        let bell = kernel.host_wake();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let seen = bell.generation();
            kernel.settle_host_work();
            if let Ok(answer) = rx.try_recv() {
                return answer;
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "the posted write ran");
            bell.sleep(seen, Some(left));
        }
    }

    #[test]
    fn a_continuation_posted_for_an_operation_runs_on_it() {
        let kernel = program(serde_json::json!({ "name": "Posted", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Cell",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }] }));
        kernel.serve_here();
        let op = kernel.mint_op();
        let (tx, rx) = std::sync::mpsc::channel();
        let start: crate::kernel::dispatch_run::OwnStart = Box::new(move |turn: &crate::kernel::Turn<'_>| {
            let _ = tx.send(turn.thread_op());
            OwnNext::Done(Ok(Value::Null))
        });
        kernel.program_turn_of(Some(op)).post_own(None, DispatchName::Kernel(KernelEntry::KernelSubmit), start, Box::new(|_| {}));
        assert_eq!(drained(&kernel, &rx), Some(op));
    }

    #[test]
    fn a_submit_advance_posted_from_an_io_thread_is_run() {
        let kernel = kernel();
        kernel.serve_here();
        let (tx, rx) = std::sync::mpsc::channel();
        let guest = Arc::clone(&kernel);
        let asking = Arc::clone(&kernel);
        std::thread::spawn(move || {
            let write: GuestWrite = Box::new(|_, written| written(Ok(Value::string("written"))));
            let rest = std::collections::VecDeque::from([SubmitItem::State(Ok(GuestCommand::InGuest(guest, None, write)))]);
            let turn = asking.program_turn();
            let OwnNext::Wait(work, resume) = (SubmitChain { rest, answers: Vec::new() }).next(&turn) else {
                panic!("a guest's write is a later ask of the asker's turn");
            };
            work.start(Box::new(move |answer| {
                let _ = tx.send((answer, resume));
            }));
        });
        let (answer, resume) = drained(&kernel, &rx);
        let turn = kernel.program_turn();
        let OwnNext::Done(Ok(done)) = resume(&turn, answer) else {
            panic!("the list ends once the guest's write has answered");
        };
        assert_eq!(done.get("failed").cloned(), Some(Value::Null));
    }

    #[test]
    fn an_own_command_after_a_guest_one_runs_only_when_the_asker_resumes() {
        let kernel = kernel();
        kernel.serve_here();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let marked = Arc::clone(&ran);
        let write: GuestWrite = Box::new(|_, written| written(Ok(Value::string("written"))));
        let own = GuestCommand::Own(Box::new(move || {
            marked.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Value::string("own"))
        }));
        let rest = std::collections::VecDeque::from([SubmitItem::State(Ok(GuestCommand::InGuest(Arc::clone(&kernel), None, write))), SubmitItem::State(Ok(own))]);
        let turn = kernel.program_turn();
        let OwnNext::Wait(work, resume) = (SubmitChain { rest, answers: Vec::new() }).next(&turn) else {
            panic!("a guest's write is a later ask of the asker's turn");
        };
        drop(turn);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            work.start(Box::new(move |answer| {
                let _ = tx.send(answer);
            }))
        });
        let answer = drained(&kernel, &rx);
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "the guest's answer ran the asker's command");
        let turn = kernel.program_turn();
        let OwnNext::Done(Ok(done)) = resume(&turn, answer) else {
            panic!("the list ends once the guest's write has answered");
        };
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(listed(done.get("answers").expect("answers")), 2);
    }

    /// `event` (or the delivery through the trait's first listen) stepped on a guest with no host, as its own run.
    fn stepped_hostless(delivery: Option<usize>, event: &'static str) -> Value {
        stepped_given(delivery, event, None).expect("the step ran")
    }

    /// [`stepped_hostless`] with the row the request gives, answering the step's refusal as text.
    fn stepped_given(delivery: Option<usize>, event: &'static str, entity: Option<Value>) -> Result<Value, String> {
        let kernel = kernel();
        kernel.serve_here();
        let program = serde_json::json!({ "name": "Stepped", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Cell",
                "listens": [{ "event": "PING", "triggers": "HEARD", "source": { "kind": "any" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "HEARD", "effects": [["set", "@entity.got", "@event.event"]] },
                    { "from": "idle", "to": "idle", "event": "BLOCKED", "guard": ["=", 1, 2] }] } }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "T" }] }] }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&program).unwrap()).unwrap();
        let start: crate::kernel::dispatch_run::OwnStart = Box::new(move |turn: &crate::kernel::Turn<'_>| {
            let mut run_out = None;
            let answered = turn.step_isolated(IsolatedStep {
                own: false,
                run_out: Some(&mut run_out),
                contained: true,
                host: None,
                embedded: Default::default(),
                delivery,
                entry: false,
                facts: false,
                mount: None,
                tick: None,
                guards_only: false,
                emitter: None,
                commit: true,
                trait_name: "T",
                entity_id: None,
                from: "idle",
                event,
                payload: Value::object(ValueMap::default()),
                entity,
                now: 1.0,
                session: None,
                later: None,
            });
            match run_out {
                Some((run, tail)) => OwnNext::Run(run, Box::new(move |turn: &crate::kernel::Turn<'_>, ran| OwnNext::Done(tail(turn, ran).map_err(submit_failure)))),
                None => OwnNext::Done(answered.map_err(submit_failure)),
            }
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let name = DispatchName::Event { trait_name: "T".to_string(), event: event.to_string() };
        kernel.program_turn().post_own(None, name, start, Box::new(move |answer| {
            let _ = tx.send(answer);
        }));
        kernel.settle_host_work();
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the step answered").map_err(|failure| format!("{failure:?}"))
    }

    fn row(field: &str, value: Value) -> Value {
        Value::record([(field, value)])
    }

    #[test]
    fn a_step_given_a_row_that_does_not_fit_its_declaration_is_refused() {
        let refusal = stepped_given(Some(0), "", Some(row("got", Value::Int(7)))).expect_err("a number is no string");
        assert!(refusal.contains("does not fit its declaration: Cell.got"), "{refusal}");
    }

    #[test]
    fn control_a_step_given_a_fitting_row_runs() {
        let answer = stepped_given(Some(0), "", Some(row("got", Value::string("held")))).expect("the row fits");
        assert_eq!(answer.get("entity").and_then(|entity| entity.get("got").cloned()), Some(Value::string("PING")), "{answer:?}");
    }

    #[test]
    fn a_step_given_a_partial_row_or_an_undeclared_field_runs() {
        for given in [Value::object(ValueMap::default()), row("undeclared", Value::Int(1))] {
            let answer = stepped_given(Some(0), "", Some(given)).expect("a missing or undeclared field is no misfit");
            assert_eq!(answer.get("fired").cloned(), Some(Value::Bool(true)), "{answer:?}");
        }
    }

    #[test]
    fn a_host_less_guests_delivery_step_reads_the_same_event() {
        let answer = stepped_hostless(Some(0), "");
        assert_eq!(answer.get("fired").cloned(), Some(Value::Bool(true)), "{answer:?}");
        assert_eq!(answer.get("entity").and_then(|entity| entity.get("got").cloned()), Some(Value::string("PING")), "{answer:?}");
    }

    #[test]
    fn a_host_less_guests_guard_blocked_step_reports_as_before() {
        let answer = stepped_hostless(None, "BLOCKED");
        assert_eq!(answer.get("fired").cloned(), Some(Value::Bool(false)), "{answer:?}");
        assert_eq!(answer.get("delivered").cloned(), Some(Value::Bool(true)), "{answer:?}");
        assert_eq!(answer.get("to").cloned(), Some(Value::string("idle")), "{answer:?}");
        assert_eq!(listed(answer.get("guards").expect("guards")), 1, "{answer:?}");
    }

    /// A host that answers each posted step with a refusal of its own, so an answer carrying it was handed to the host.
    struct SteppingHost(Arc<RuntimeKernel>);

    impl crate::kernel::guest_hosting::GuestHost for SteppingHost {
        fn kernel(&self) -> Arc<RuntimeKernel> {
            Arc::clone(&self.0)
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
        fn register(&self, _: orbital_core_base::schema::types::OrbitalSchema) -> Result<(), String> {
            Ok(())
        }
        fn mount_later(&self, _: crate::kernel::guest_hosting::GuestMount<'_>, done: crate::kernel::guest_hosting::MountDone) {
            done(Ok(Default::default()))
        }
        fn dispatch_later(&self, ask: crate::kernel::guest_hosting::GuestDispatch<'_>) {
            (ask.done)(Ok(Default::default()))
        }
        fn request_later(&self, _: &Value, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: crate::kernel::guest_hosting::GuestLegDone) {
            done(Ok(Value::Null))
        }
        fn inbound_later(&self, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: crate::kernel::guest_hosting::GuestLegDone) {
            done(Ok(Value::Null))
        }
        fn step_later(&self, ask: crate::kernel::guest_hosting::GuestStepLater<'_>) {
            (ask.done)(Err("stepped by the host".to_string()))
        }
        fn begin_leg_later(&self, _: &Value, _: &ValueMap, _op: Option<crate::kernel::OpId>, done: crate::kernel::guest_hosting::GuestLegDone) {
            done(Ok(Value::Null))
        }
        fn settle_leg_later(&self, _: &str, done: crate::kernel::guest_hosting::SettleDone) {
            done(Ok(Value::Null))
        }
        fn tick_pass(&self) -> Result<crate::resumable::DispatchOutcomes, String> {
            Ok(Default::default())
        }
    }

    fn program(json: serde_json::Value) -> Arc<RuntimeKernel> {
        let kernel = kernel();
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&json).expect("a program")).expect("it loads");
        kernel
    }

    /// An opener granted `step` with the hosted guest "guest-1".
    fn opener_of_a_hosted_guest() -> Arc<RuntimeKernel> {
        let opener = program(serde_json::json!({ "name": "Opener", "typeContractVersion": 1,
            "osGrants": { "kernel": [{ "target": "guest", "kinds": ["step"] }] },
            "orbitals": [{ "name": "Main",
                "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Opener", "linkedEntity": "Run",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "STEP", "effects": [["set", "@entity.got", ["kernel/step", "guest-1", "@payload.request"]]] }] } }] }] }));
        let guest = program(serde_json::json!({ "name": "Stepped", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Cell",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [] }] } }] }] }));
        let mut session = super::super::guests::GuestSession::fresh(Arc::clone(&guest), Arc::new(InMemoryEntityCache::new()), None);
        session.host = Some(Arc::new(SteppingHost(guest)));
        opener.guests.write().insert("guest-1".to_string(), session);
        opener
    }

    fn go_request() -> serde_json::Value {
        serde_json::json!({ "trait": "T", "from": "idle", "event": "GO", "payload": {} })
    }

    fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(work()));
        rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the step answered")
    }

    #[test]
    fn a_step_into_a_hosted_guest_with_no_port_to_park_on_is_refused_not_waited() {
        let answer = bounded(|| {
            let opener = opener_of_a_hosted_guest();
            let turn = opener.program_turn();
            let view = turn.step_kernel();
            view.note(|position| position.orbital = Some("Main".to_string()));
            let request = orbital_core_base::json_value::from_json_value::<Value>(&go_request()).expect("a request");
            view.answer_step(&Value::string("guest-1"), &request, false).expect("answered as data")
        });
        let failure = answer.get("failure").and_then(Value::as_str).unwrap_or_default().to_string();
        assert!(failure.contains("cannot wait for it"), "{answer:?}");
    }

    #[test]
    fn control_a_step_into_a_hosted_guest_with_a_port_parks_and_is_answered() {
        let entity = bounded(|| {
            let opener = opener_of_a_hosted_guest();
            let payload = orbital_core_base::json_value::from_json_value::<Value>(&serde_json::json!({ "request": go_request() })).expect("a payload");
            opener.program_turn().dispatch("Opener", None, "STEP", payload).expect("dispatched");
            serde_json::to_value(&opener.program_turn().snapshot_trait("Opener", None).entity).expect("a row")
        });
        assert!(entity["got"]["failure"].as_str().is_some_and(|failure| failure.contains("stepped by the host")), "{entity}");
    }

    #[test]
    fn control_one_thread_reads_the_position_it_stood_on() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        stand(&turn, "A");
        let view = turn.step_kernel();
        assert_eq!(listed(&view.worklist()), 1);
        assert_eq!(view.frame(), Value::record([("trait", Value::string("")), ("state", Value::string("")), ("event", Value::string("A")), ("entityId", Value::string(""))]));
    }

    fn frame_of_step(trait_name: &str) -> Result<Option<StepRestore>, Fault> {
        let schema: orbital_core_base::schema::types::OrbitalSchema = orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Holder", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [],
                    "transitions": []
                } }]
            }]
        }))
        .unwrap();
        let kernel = kernel();
        kernel.register_schema(schema).unwrap();
        let frame = super::super::guest_hosting::IsolatedFrame {
            from: "idle".to_string(),
            entity: None,
            keep: false,
            enter: false,
            before: Default::default(),
            admit: None,
        };
        let turn = kernel.program_turn();
        turn.frame_isolated_step(trait_name, None, frame, false)
    }

    #[test]
    fn framing_a_step_of_an_unknown_trait_is_refused_by_name() {
        assert!(matches!(frame_of_step("Nope"), Err(Fault::Kernel(KernelError::TraitNotFound(name))) if name == "Nope"));
    }

    #[test]
    fn control_framing_a_step_of_a_registered_trait_holds_its_initial_state() {
        assert!(matches!(frame_of_step("Holder"), Ok(Some(restore)) if restore.held.state == "idle"));
    }
}
