//! Compiled islands (P-039, G-CROSS-1212): an expression the program's build compiled answers from its island, which a
//! host that can run WebAssembly installs with its runner. The island answers what evaluation answers (EXEC-PERF-1):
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
use std::cell::RefCell;
use std::collections::HashMap;
use orbital_core_base::sync::Mutex;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

pub trait IslandRunner {
    /// Runs the island of `key` with `input` written from address 0, its `steps_left` global set to `steps_left`;
    /// answers its memory up to the top of its heap and the steps it used, or `None` when it trapped (running out of
    /// steps included). `meter` is the caller's: the island's host calls ([`call_operator`], [`call_value`]) charge it.
    fn run(&self, key: &str, input: &[u8], steps_left: u64, meter: Option<&Arc<StepMeter>>) -> Option<(Vec<u8>, u64)>;

    /// Told the specs `install_more` added, so a runner that holds its own modules can take them in; native runners built from a full `Compiled` need nothing.
    fn learn(&self, _specs: &[IslandSpec]) {}
}

struct Entry {
    key: String,
    reads: Vec<(String, Machine)>,
    output: Machine,
}

/// Builds the runner each thread uses for the published islands; one thread, one runner.
pub trait IslandRunnerFactory: Send + Sync {
    fn runner(&self) -> Box<dyn IslandRunner>;
}

struct Published {
    generation: u64,
    specs: Arc<Vec<IslandSpec>>,
    factory: Arc<dyn IslandRunnerFactory>,
}

#[derive(Clone, Copy)]
enum Origin {
    Own,
    Published(u64),
}

struct Installed {
    entries: Vec<Entry>,
    heads: HashMap<(String, usize), Vec<usize>>,
    runner: Box<dyn IslandRunner>,
    origin: Origin,
    table: u64,
}

static INSTALLED: AtomicUsize = AtomicUsize::new(0);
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
        return kinds.get(op_id as usize)?.clone();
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
/// `args_ptr` and applies the operator; the borrow of `memory` ends with the answer.
pub fn call_value(memory: &(impl IslandMemory + ?Sized), call: &IslandCall, args_ptr: u32, meter: Option<&Arc<StepMeter>>) -> Option<Value> {
    let mut at = args_ptr;
    let mut args = Vec::with_capacity(call.args.len());
    for machine in &call.args {
        args.push(decode(memory, at, machine)?);
        at += machine.size();
    }
    call_operator(call.op_id, args, meter)?.ok()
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

orbital_core_base::kernel_local! {
    static ISLANDS: RefCell<Option<Rc<Installed>>> = const { RefCell::new(None) };
    static WALKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `f` evaluated on the walker alone on this thread: no island answers inside it (the reference a compiled run is held
/// to, EXEC-EVAL-14).
pub fn walking<R>(f: impl FnOnce() -> R) -> R {
    let was = WALKING.with(|walking| walking.replace(true));
    let out = f();
    WALKING.with(|walking| walking.set(was));
    out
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

/// Adds `specs` to this thread's islands, all of them run by `runner` from now on; a spec already installed is kept.
/// A thread's own install is never replaced by a publication.
pub fn install(specs: &[IslandSpec], runner: Box<dyn IslandRunner>) -> Result<(), String> {
    let had = ISLANDS.with(|cell| cell.borrow_mut().take());
    let (entries, heads) = match had {
        Some(installed) if matches!(installed.origin, Origin::Own) => {
            INSTALLED.fetch_sub(1, Ordering::Relaxed);
            let installed =
                Rc::try_unwrap(installed).map_err(|_| "the islands are in use".to_string())?;
            (installed.entries, installed.heads)
        }
        _ => (Vec::new(), HashMap::new()),
    };
    let (entries, heads) = tabulate(specs, entries, heads)?;
    let installed = Rc::new(Installed {
        entries,
        heads,
        runner,
        origin: Origin::Own,
        table: TABLES.fetch_add(1, Ordering::Relaxed) + 1,
    });
    ISLANDS.with(|cell| *cell.borrow_mut() = Some(installed));
    INSTALLED.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Adds `specs` to this thread's own install, its runner kept; nothing changes when the thread has no own install.
pub fn install_more(specs: &[IslandSpec]) -> Result<(), String> {
    let had = ISLANDS.with(|cell| cell.borrow_mut().take());
    let Some(installed) = had else { return Ok(()) };
    if !matches!(installed.origin, Origin::Own) {
        ISLANDS.with(|cell| *cell.borrow_mut() = Some(installed));
        return Ok(());
    }
    INSTALLED.fetch_sub(1, Ordering::Relaxed);
    let installed = Rc::try_unwrap(installed).map_err(|_| "the islands are in use".to_string())?;
    let known: Vec<String> = installed.entries.iter().map(|entry| entry.key.clone()).collect();
    let (entries, heads) = tabulate(specs, installed.entries, installed.heads)?;
    let added: Vec<IslandSpec> = specs.iter().filter(|spec| !known.contains(&spec.key)).cloned().collect();
    installed.runner.learn(&added);
    let installed = Rc::new(Installed {
        entries,
        heads,
        runner: installed.runner,
        origin: Origin::Own,
        table: TABLES.fetch_add(1, Ordering::Relaxed) + 1,
    });
    ISLANDS.with(|cell| *cell.borrow_mut() = Some(installed));
    INSTALLED.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Publishes `specs` (every island, the union of what was published before) to the whole process: each thread without
/// its own install builds its table from them, with a runner of `factory`, on its next consultation.
pub fn publish(specs: &[IslandSpec], factory: Arc<dyn IslandRunnerFactory>) -> Result<(), String> {
    tabulate(specs, Vec::new(), HashMap::new())?;
    let mut held = PUBLISHED.lock();
    let generation = PUBLISHED_GENERATION.load(Ordering::Acquire) + 1;
    *held = Some(Published {
        generation,
        specs: Arc::new(specs.to_vec()),
        factory,
    });
    PUBLISHED_GENERATION.store(generation, Ordering::Release);
    Ok(())
}

/// Adds the islands of `specs` not yet published to what the process holds, under `factory` (which must run every
/// island published so far and these); threads rebuild their tables on their next consultation.
pub fn publish_more(specs: &[IslandSpec], factory: Arc<dyn IslandRunnerFactory>) -> Result<(), String> {
    let mut held = PUBLISHED.lock();
    let mut all: Vec<IslandSpec> = held.as_ref().map(|published| published.specs.as_ref().clone()).unwrap_or_default();
    let fresh: Vec<IslandSpec> = specs.iter().filter(|spec| all.iter().all(|kept| kept.key != spec.key)).cloned().collect();
    if fresh.is_empty() {
        return Ok(());
    }
    all.extend(fresh);
    tabulate(&all, Vec::new(), HashMap::new())?;
    let generation = PUBLISHED_GENERATION.load(Ordering::Acquire) + 1;
    *held = Some(Published { generation, specs: Arc::new(all), factory });
    PUBLISHED_GENERATION.store(generation, Ordering::Release);
    Ok(())
}

/// Compiles the islands of one trait of a program; a host that wants islands installs one, and none is installed by
/// default, so a run that should not compile never does.
pub trait TraitCompiler: Send + Sync {
    fn first_run(&self, schema: &Arc<OrbitalSchema>, orbital: usize, trait_index: usize);

    /// The islands of the trait compiled so far: none while it is not compiled; never compiles, never waits.
    fn compiled_of(&self, schema: &OrbitalSchema, orbital: usize, trait_index: usize) -> Vec<IslandSpec>;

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
pub fn compiled_islands_of(schema: &OrbitalSchema, orbital: usize, trait_index: usize) -> Vec<IslandSpec> {
    let compiler = COMPILER.lock().clone();
    compiler.map(|compiler| compiler.compiled_of(schema, orbital, trait_index)).unwrap_or_default()
}

/// Hands the trait at `orbital`/`trait_index` of `schema` to the installed compiler; nothing when none is installed.
pub fn trait_first_run(schema: &Arc<OrbitalSchema>, orbital: usize, trait_index: usize) {
    let compiler = COMPILER.lock().clone();
    if let Some(compiler) = compiler {
        compiler.first_run(schema, orbital, trait_index);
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
    orbital: usize,
    trait_index: usize,
    once: std::sync::OnceLock<()>,
}

impl TraitFirstRun {
    pub fn new(schema: Arc<OrbitalSchema>, orbital: usize, trait_index: usize) -> Arc<Self> {
        Arc::new(Self { schema, orbital, trait_index, once: std::sync::OnceLock::new() })
    }

    pub fn fire(&self) {
        self.once.get_or_init(|| trait_first_run(&self.schema, self.orbital, self.trait_index));
    }
}

fn current() -> Option<Rc<Installed>> {
    let held = ISLANDS.with(|cell| cell.borrow().clone());
    if matches!(held.as_ref().map(|installed| installed.origin), Some(Origin::Own)) {
        return held;
    }
    let generation = PUBLISHED_GENERATION.load(Ordering::Acquire);
    if generation == 0 {
        return held;
    }
    if matches!(held.as_ref().map(|installed| installed.origin), Some(Origin::Published(at)) if at == generation) {
        return held;
    }
    let (generation, specs, factory) = {
        let published = PUBLISHED.lock();
        let published = published.as_ref()?;
        (published.generation, published.specs.clone(), published.factory.clone())
    };
    let (entries, heads) = tabulate(&specs, Vec::new(), HashMap::new()).ok()?;
    let installed = Rc::new(Installed {
        entries,
        heads,
        runner: factory.runner(),
        origin: Origin::Published(generation),
        table: TABLES.fetch_add(1, Ordering::Relaxed) + 1,
    });
    ISLANDS.with(|cell| *cell.borrow_mut() = Some(installed.clone()));
    Some(installed)
}

/// Clears this thread's own install; a publication still reaches it.
pub fn uninstall() {
    let had = ISLANDS.with(|cell| {
        let mut slot = cell.borrow_mut();
        if matches!(slot.as_ref().map(|installed| installed.origin), Some(Origin::Own)) {
            slot.take();
            true
        } else {
            false
        }
    });
    if had {
        INSTALLED.fetch_sub(1, Ordering::Relaxed);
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

/// Whether any island may answer on this thread.
pub(crate) fn present() -> bool {
    (INSTALLED.load(Ordering::Relaxed) != 0 || PUBLISHED_GENERATION.load(Ordering::Acquire) != 0) && !WALKING.with(|walking| walking.get())
}

/// The answer of the island of the call list `expr` in `ctx`, or `None` when it has none or
/// the island could not answer it.
pub(crate) fn answer(
    expr: &SExpression,
    kept: &super::literal_list::Kept,
    ctx: &BindingContext,
) -> Option<Value> {
    let installed = current()?;
    reached(0);
    let index = kept.island(installed.table, || {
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
    let Some((memory, used)) = installed.runner.run(&entry.key, &input, left, ctx.step_meter()) else {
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
