//! Compiled islands (P-039, G-CROSS-1212): an expression the program's build compiled answers from its island, which a
//! host that can run WebAssembly gives the run (on its binding context) with its runner. The island answers what evaluation answers (EXEC-PERF-1):
//! where it cannot, because a value does not fit its shape or it trapped, the expression is evaluated as before.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::context::BindingContext;
use super::steps::StepMeter;
use orbital_core_base::ir::expr::OirBinding;
use orbital_core_base::ir::layout::PathStep;
use orbital_core_base::error::{EvalError, OrbitalError};
use orbital_core_base::ir::step::island::{decode, encode, encode_at, IslandCall, IslandMemory, IslandSpec, Machine, ANSWER};
use orbital_core_base::language::registry::{operator_by_id, operator_table_identity, operators};
use super::operators::{get_operator, CallSite, EvalResult, OperatorKind};
use orbital_core_base::schema::expression_fingerprint;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::OrbitalSchema;
use orbital_core_base::value::Value;
use std::collections::HashMap;
use orbital_core_base::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

pub trait IslandRunner: Send {
    /// Runs the island of `key` with `input` written from address 0, its `steps_left` global set to `steps_left`;
    /// answers its memory up to the top of its heap and the steps it used, or `None` when it trapped (running out of
    /// steps included). `meter` is the caller's: the island's host calls ([`call_operator`], [`call_value`]) charge it.
    fn run(&self, key: &str, input: &[u8], steps_left: u64, meter: Option<&Arc<StepMeter>>) -> Option<(Vec<u8>, u64)>;

    /// Told the specs `with_more` added, so a runner that holds its own modules can take them in; native runners built from a full `Compiled` need nothing.
    fn learn(&self, _specs: &[IslandSpec]) {}
}

#[derive(Clone)]
struct Entry {
    key: String,
    reads: Vec<(String, Machine)>,
    output: Machine,
}

/// Builds the runner of each run that takes the published islands.
pub trait IslandRunnerFactory: Send + Sync {
    fn runner(&self) -> Box<dyn IslandRunner>;
}

struct Published {
    specs: Arc<Vec<IslandSpec>>,
    factory: Arc<dyn IslandRunnerFactory>,
    table: Arc<IslandTable>,
}

/// Which islands exist: immutable and shared by every run that holds it.
pub struct IslandTable {
    entries: Vec<Entry>,
    heads: Heads,
    id: u64,
}

impl IslandTable {
    fn build(entries: Vec<Entry>, heads: Heads) -> Arc<Self> {
        Arc::new(Self { entries, heads, id: TABLES.fetch_add(1, Ordering::Relaxed) + 1 })
    }
}

/// What one run carries: the table and the runner that executes its islands.
#[derive(Clone)]
pub struct RunIslands {
    table: Arc<IslandTable>,
    runner: Arc<Mutex<Box<dyn IslandRunner>>>,
}

impl std::fmt::Debug for RunIslands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunIslands").field("table", &self.table.id).finish_non_exhaustive()
    }
}

impl RunIslands {
    /// An owner's own island set (the browser host, a test): `specs` run by `runner`.
    pub fn own(specs: &[IslandSpec], runner: Box<dyn IslandRunner>) -> Result<Self, String> {
        let (entries, heads) = tabulate(specs, Vec::new(), HashMap::new())?;
        Ok(Self { table: IslandTable::build(entries, heads), runner: Arc::new(Mutex::new(runner)) })
    }

    /// This set plus `specs` not yet in it: a new table, the same runner, which is told the added specs through
    /// `learn`. A spec already present is kept.
    pub fn with_more(&self, specs: &[IslandSpec]) -> Result<Self, String> {
        let added: Vec<IslandSpec> = specs
            .iter()
            .filter(|spec| self.table.entries.iter().all(|entry| entry.key != spec.key))
            .cloned()
            .collect();
        let (entries, heads) = tabulate(specs, self.table.entries.clone(), self.table.heads.clone())?;
        let runner = self.runner.try_lock().ok_or_else(|| "the islands are in use".to_string())?;
        runner.learn(&added);
        drop(runner);
        Ok(Self { table: IslandTable::build(entries, heads), runner: Arc::clone(&self.runner) })
    }

    /// This set plus `specs`, all of them run by `runner` from now on; a spec already present is kept.
    pub fn with_runner(&self, specs: &[IslandSpec], runner: Box<dyn IslandRunner>) -> Result<Self, String> {
        let (entries, heads) = tabulate(specs, self.table.entries.clone(), self.table.heads.clone())?;
        Ok(Self { table: IslandTable::build(entries, heads), runner: Arc::new(Mutex::new(runner)) })
    }

    /// The current publication's table with a fresh runner from its factory; `None` when nothing is published.
    pub fn published() -> Option<Self> {
        let (table, factory) = {
            let held = PUBLISHED.lock();
            let published = held.as_ref()?;
            (Arc::clone(&published.table), Arc::clone(&published.factory))
        };
        Some(Self { table, runner: Arc::new(Mutex::new(factory.runner())) })
    }

    /// The publication generation counter (0 = nothing published); a pool compares it to know its runners are stale.
    pub fn published_generation() -> u64 {
        PUBLISHED_GENERATION.load(Ordering::Acquire)
    }
}

static TABLES: AtomicU64 = AtomicU64::new(0);
static PUBLISHED_GENERATION: AtomicU64 = AtomicU64::new(0);
static PUBLISHED: Mutex<Option<Published>> = Mutex::new(None);

/// How far each consultation got: consulted, its operator matched, its key matched, its inputs fit, the island ran,
/// its answer read back.
static STAGES: [AtomicUsize; 6] = [const { AtomicUsize::new(0) }; 6];

/// The count of consultations that reached `stage` (see [`STAGES`]); 0 past the last stage.
pub fn stage(stage: usize) -> usize {
    STAGES
        .get(stage)
        .map_or(0, |count| count.load(Ordering::Relaxed))
}

/// The power an island imports as `kernel.pow`: `math/pow`'s, so an island answers what evaluation answers.
pub fn pow(base: f64, exp: f64) -> f64 {
    super::operators::math::pow(base, exp)
}

struct Refuse(AtomicBool);

impl CallSite for Refuse {
    fn literal(&self, _index: usize) -> bool {
        false
    }

    fn invoke(&self, _index: usize, _values: Vec<Value>) -> EvalResult {
        self.0.store(true, Ordering::Relaxed);
        Err(EvalError::UnknownOperator("callable".into()).into())
    }
}

type OperatorKinds = Vec<Option<(OperatorKind, &'static str)>>;

fn kind_of(op_id: u32) -> Option<(OperatorKind, &'static str)> {
    static KINDS: OnceLock<OperatorKinds> = OnceLock::new();
    if let Some(kinds) = KINDS.get() {
        return *kinds.get(op_id as usize)?;
    }
    let built = {
        let mut kinds: OperatorKinds = Vec::new();
        for (name, operator) in operators() {
            let at = operator.op_id as usize;
            if kinds.len() <= at {
                kinds.resize_with(at + 1, || None);
            }
            if kinds[at].is_none() {
                kinds[at] = get_operator(name).map(|kind| (kind, name.as_str()));
            }
        }
        kinds
    };
    let found = built.get(op_id as usize).cloned().flatten();
    if !built.is_empty() {
        let _ = KINDS.set(built);
    }
    found
}

/// Applies operator `op_id` to `args` exactly as the walker does, charging `meter` the work it does; None when the
/// operator needs a call site or does not answer from values.
pub fn call_operator(op_id: u32, args: Vec<Value>, meter: Option<&Arc<StepMeter>>) -> Option<Result<Value, OrbitalError>> {
    let (kind, _) = kind_of(op_id)?;
    let declared = operator_by_id(op_id)?;
    if args.len() < declared.min_arity as usize || declared.max_arity.is_some_and(|max| args.len() > max as usize) {
        return None;
    }
    let mut args = args;
    let mut ctx = BindingContext::new();
    if let Some(meter) = meter {
        ctx.set_step_meter(Arc::clone(meter));
    }
    let site = Refuse(AtomicBool::new(false));
    let answer = kind.apply_values(&mut args, &site, &ctx)?;
    if site.0.load(Ordering::Relaxed) {
        return None;
    }
    Some(answer)
}

/// The host side of `kernel.call` (EXEC-EVAL-14), first half: decodes the arguments of `call` from `memory` at
/// `args_ptr` and applies the operator; the borrow of `memory` ends with the answer. `None` as [`call_operator`], or
/// when an argument does not decode.
pub fn call_value(memory: &(impl IslandMemory + ?Sized), call: &IslandCall, args_ptr: u32, meter: Option<&Arc<StepMeter>>) -> Option<Result<Value, OrbitalError>> {
    let mut at = args_ptr;
    let mut args = Vec::with_capacity(call.args.len());
    for machine in &call.args {
        args.push(decode(memory, at, machine)?);
        at += machine.size();
    }
    call_operator(call.op_id, args, meter)
}

/// Second half: takes room for `value` through the island's `alloc` and answers that address with the bytes to copy there.
pub fn answer_bytes(value: &Value, call: &IslandCall, alloc: &mut dyn FnMut(u32) -> Option<u32>) -> Option<(u32, Vec<u8>)> {
    let size = encode_at(0, value, &call.result)?.len();
    let origin = alloc(u32::try_from(size).ok()?)?;
    Some((origin, encode_at(origin, value, &call.result)?))
}

fn reached(stage: usize) {
    STAGES[stage].fetch_add(1, Ordering::Relaxed);
}

fn head(expr: &SExpression) -> Option<(String, usize)> {
    match expr {
        SExpression::Array(items) => match items.first() {
            Some(SExpression::String(head)) => Some((head.to_string(), items.len())),
            _ => None,
        },
        _ => None,
    }
}

type Heads = HashMap<(String, usize), Vec<usize>>;

fn tabulate(specs: &[IslandSpec], mut entries: Vec<Entry>, mut heads: Heads) -> Result<(Vec<Entry>, Heads), String> {
    for spec in specs {
        let running = operator_table_identity().unwrap_or_default();
        if spec.table != running {
            let error = format!("island {} is stamped with operator table {:?}, this kernel runs {running:?}", spec.key, spec.table);
            tracing::error!(target: "orbital_core_eval", %error, "islands refused");
            return Err(error);
        }
        if entries.iter().any(|entry: &Entry| entry.key == spec.key) {
            continue;
        }
        let reads = spec
            .inputs
            .iter()
            .map(|input| {
                let steps = input
                    .steps
                    .iter()
                    .map(|step| match step {
                        PathStep::Key { key } => Ok(key.clone()),
                        other => Err(format!("island {}: an input path step {other:?}", spec.key)),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((
                    OirBinding::new(input.root.clone(), steps).to_string(),
                    input.machine.clone(),
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        heads
            .entry((spec.head.clone(), spec.arity))
            .or_default()
            .push(entries.len());
        entries.push(Entry {
            key: spec.key.clone(),
            reads,
            output: spec.output.clone(),
        });
    }
    Ok((entries, heads))
}

/// Publishes `specs` (every island, the union of what was published before) to the whole process: each run that takes
/// the publication gets its table and a runner of `factory`.
pub fn publish(specs: &[IslandSpec], factory: Arc<dyn IslandRunnerFactory>) -> Result<(), String> {
    let (entries, heads) = tabulate(specs, Vec::new(), HashMap::new())?;
    let table = IslandTable::build(entries, heads);
    let mut held = PUBLISHED.lock();
    let generation = PUBLISHED_GENERATION.load(Ordering::Acquire) + 1;
    *held = Some(Published {
        specs: Arc::new(specs.to_vec()),
        factory,
        table,
    });
    PUBLISHED_GENERATION.store(generation, Ordering::Release);
    Ok(())
}

/// Adds the islands of `specs` not yet published to what the process holds, under `factory` (which must run every
/// island published so far and these); runs take the new publication when they next take one.
pub fn publish_more(specs: &[IslandSpec], factory: Arc<dyn IslandRunnerFactory>) -> Result<(), String> {
    let mut held = PUBLISHED.lock();
    let mut all: Vec<IslandSpec> = held.as_ref().map(|published| published.specs.as_ref().clone()).unwrap_or_default();
    let fresh: Vec<IslandSpec> = specs.iter().filter(|spec| all.iter().all(|kept| kept.key != spec.key)).cloned().collect();
    if fresh.is_empty() {
        return Ok(());
    }
    all.extend(fresh);
    let (entries, heads) = tabulate(&all, Vec::new(), HashMap::new())?;
    let table = IslandTable::build(entries, heads);
    let generation = PUBLISHED_GENERATION.load(Ordering::Acquire) + 1;
    *held = Some(Published { specs: Arc::new(all), factory, table });
    PUBLISHED_GENERATION.store(generation, Ordering::Release);
    Ok(())
}

/// What typing any one trait of a program reads of the whole program, each worked out on first use and shared by the
/// program's traits, so the program is read once and not once per trait.
#[derive(Default)]
pub struct TypingFacts {
    /// Entities, named types and expectations, as one hash every trait is keyed by.
    digest: OnceLock<Result<[u8; 32], String>>,
    /// Per event, the payload fields every producer of the program sets.
    pub guaranteed: crate::type_scope::trait_scopes::GuaranteedPayloads,
}

impl TypingFacts {
    /// The hash for `schema`, the one program these facts are of.
    pub fn digest(&self, schema: &OrbitalSchema) -> Result<[u8; 32], String> {
        self.digest
            .get_or_init(|| {
                let declared: Vec<_> =
                    schema.orbitals.iter().map(|o| (&o.entity, &o.auxiliary_entities, &o.types, &o.expects)).collect();
                orbital_core_base::def_refs::sha256_of(&(declared, &schema.types)).map_err(|e| e.to_string())
            })
            .clone()
    }
}

/// Compiles the islands of one trait of a program; a host that wants islands installs one, and none is installed by
/// default, so a run that should not compile never does. `facts` are the facts of `schema`, shared by its traits.
pub trait TraitCompiler: Send + Sync {
    fn first_run(&self, schema: &Arc<OrbitalSchema>, facts: &Arc<TypingFacts>, orbital: usize, trait_index: usize);

    /// The islands of the trait compiled so far: none while it is not compiled; never compiles, never waits.
    fn compiled_of(&self, schema: &OrbitalSchema, facts: &TypingFacts, orbital: usize, trait_index: usize) -> Vec<IslandSpec>;

    /// Runs `job` off the thread that runs the program, so optimization work never delays an answer.
    fn background(&self, job: Box<dyn FnOnce() + Send>);
}

static COMPILER: Mutex<Option<Arc<dyn TraitCompiler>>> = Mutex::new(None);
static COMPILER_INSTALLED: AtomicBool = AtomicBool::new(false);

pub fn install_compiler(compiler: Arc<dyn TraitCompiler>) {
    *COMPILER.lock() = Some(compiler);
    COMPILER_INSTALLED.store(true, Ordering::Release);
}

pub fn compiler_installed() -> bool {
    COMPILER_INSTALLED.load(Ordering::Acquire)
}

/// The islands compiled so far for the trait at `orbital`/`trait_index` of `schema`; none when no compiler is installed.
pub fn compiled_islands_of(schema: &OrbitalSchema, facts: &TypingFacts, orbital: usize, trait_index: usize) -> Vec<IslandSpec> {
    let compiler = COMPILER.lock().clone();
    compiler.map(|compiler| compiler.compiled_of(schema, facts, orbital, trait_index)).unwrap_or_default()
}

/// Hands the trait at `orbital`/`trait_index` of `schema` to the installed compiler; nothing when none is installed.
pub fn trait_first_run(schema: &Arc<OrbitalSchema>, facts: &Arc<TypingFacts>, orbital: usize, trait_index: usize) {
    let compiler = COMPILER.lock().clone();
    if let Some(compiler) = compiler {
        compiler.first_run(schema, facts, orbital, trait_index);
    }
}

/// Hands `job` to the installed compiler's background worker; answers whether one took it.
pub fn run_in_background(job: Box<dyn FnOnce() + Send>) -> bool {
    let compiler = COMPILER.lock().clone();
    match compiler {
        Some(compiler) => {
            compiler.background(job);
            true
        }
        None => false,
    }
}

/// One trait body's first step, noted once however many holders share the body.
pub struct TraitFirstRun {
    schema: Arc<OrbitalSchema>,
    facts: Arc<TypingFacts>,
    orbital: usize,
    trait_index: usize,
    once: std::sync::OnceLock<()>,
}

impl TraitFirstRun {
    pub fn new(schema: Arc<OrbitalSchema>, facts: Arc<TypingFacts>, orbital: usize, trait_index: usize) -> Arc<Self> {
        Arc::new(Self { schema, facts, orbital, trait_index, once: std::sync::OnceLock::new() })
    }

    pub fn fire(&self) {
        self.once.get_or_init(|| trait_first_run(&self.schema, &self.facts, self.orbital, self.trait_index));
    }
}

/// Steps a list's walked runs must charge before it tiers, and the mean steps per run it needs to go hot. The break-even
/// is one crossing into compiled code over one walked step, measured 12-20 (P-086 E6): 6.6 natively, 6.9 in V8.
pub(crate) const TIER_BUDGET: u64 = 10_000;
pub(crate) const TIER_BREAK_EVEN: u64 = 7;

#[cfg(feature = "test-hooks")]
pub(crate) static TIER_AT_ONCE: AtomicBool = AtomicBool::new(false);

/// Test hook: every list in this process consults its island from its first run, as if its budget were spent.
#[cfg(feature = "test-hooks")]
pub fn tier_every_list_at_once() {
    TIER_AT_ONCE.store(true, Ordering::Relaxed);
}

/// The answer of the island of the call list `expr` in `ctx`, or `None` when it has none or
/// the island could not answer it.
pub(crate) fn answer(
    expr: &SExpression,
    kept: &super::literal_list::Kept,
    ctx: &BindingContext,
) -> Option<Value> {
    let islands = ctx.islands()?;
    // Compiled code cannot refuse a read, so an unread viewer is walked (EXEC-EVAL-14).
    if ctx.walk_only() || ctx.viewer_unread() {
        return None;
    }
    let installed = &*islands.table;
    reached(0);
    let index = kept.island(installed.id, || {
        let candidates = installed.heads.get(&head(expr)?)?;
        let key = kept.fingerprint(|| expression_fingerprint(expr).ok())?;
        candidates.iter().copied().find(|index| installed.entries[*index].key == key)
    })?;
    reached(1);
    reached(2);
    let entry = &installed.entries[index];
    let values: Vec<Value> = entry
        .reads
        .iter()
        .map(|(binding, _)| match ctx.resolve_binding(binding) {
            Some(value) => value,
            None if binding.starts_with("@trait.") => Value::string(binding.clone()),
            None => Value::Null,
        })
        .collect();
    let pairs: Vec<(&Value, &Machine)> = values
        .iter()
        .zip(entry.reads.iter().map(|(_, machine)| machine))
        .collect();
    let input = encode(&pairs)?;
    reached(3);
    let held = ctx.steps_left();
    let left = held.min(i64::MAX as u64);
    let ran = {
        let runner = islands.runner.try_lock()?;
        runner.run(&entry.key, &input, left, ctx.step_meter())
    };
    let Some((memory, used)) = ran else {
        ctx.restore_steps(held);
        return None;
    };
    if ctx.charge(used).is_err() {
        ctx.restore_steps(held);
        return None;
    }
    reached(4);
    let at = u32::from_le_bytes(
        memory
            .get(ANSWER as usize..ANSWER as usize + 4)?
            .try_into()
            .ok()?,
    );
    let answer = decode(&memory, at, &entry.output)?;
    reached(5);
    Some(answer)
}
