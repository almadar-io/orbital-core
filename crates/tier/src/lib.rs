use orbital_core_base::ir::step::island::{IslandCall, IslandSpec};
use orbital_core_base::language::registry::operator_table_identity;
use orbital_core_base::schema::OrbitalSchema;
use orbital_core_eval::evaluator::steps::StepMeter;
use orbital_core_eval::evaluator::islands::{answer_bytes, call_value, pow, publish_more, IslandRunner, IslandRunnerFactory, TraitCompiler};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use wasmtime::{Caller, Engine, Global, Instance, Linker, Memory, Module, Store, TypedFunc, Val};

/// A hard safety net only: a non-terminating island is bounded by its `steps_left` global; fuel guards a defect.
const FUEL_PER_RUN: u64 = 1_000_000_000;

/// The compiled islands, shared by every thread's runner.
struct Compiled {
    engine: Engine,
    islands: HashMap<String, (Module, Vec<IslandCall>)>,
}

struct Live {
    store: Store<Option<Arc<StepMeter>>>,
    memory: Memory,
    run: TypedFunc<i32, i32>,
    heap: Global,
    steps: Global,
}

pub struct WasmtimeRunner {
    compiled: Arc<Compiled>,
    live: RefCell<HashMap<String, Live>>,
}

fn engine() -> Result<Engine, String> {
    let mut config = wasmtime::Config::new();
    config.consume_fuel(true);
    Engine::new(&config).map_err(|e| e.to_string())
}

fn compile(compiled: &mut Compiled, specs: &[IslandSpec]) -> Result<(), String> {
    for spec in specs {
        if compiled.islands.contains_key(&spec.key) {
            continue;
        }
        let module = Module::new(&compiled.engine, &spec.wasm[..])
            .map_err(|e| format!("island {}: {e:?}", spec.key))?;
        compiled
            .islands
            .insert(spec.key.clone(), (module, spec.calls.clone()));
    }
    Ok(())
}

impl WasmtimeRunner {
    pub fn new(specs: &[IslandSpec]) -> Result<Self, String> {
        let mut compiled = Compiled {
            engine: engine()?,
            islands: HashMap::new(),
        };
        compile(&mut compiled, specs)?;
        Ok(Self::over(Arc::new(compiled)))
    }

    fn over(compiled: Arc<Compiled>) -> Self {
        Self {
            compiled,
            live: RefCell::new(HashMap::new()),
        }
    }

    fn instantiate(&self, key: &str) -> Option<Live> {
        let (module, calls) = self.compiled.islands.get(key)?;
        let mut store = Store::new(&self.compiled.engine, None);
        let linker = self.linker(calls.clone())?;
        let instance: Instance = linker.instantiate(&mut store, module).ok()?;
        let memory = instance.get_memory(&mut store, "memory")?;
        let run = instance.get_typed_func::<i32, i32>(&mut store, "run").ok()?;
        let heap = instance.get_global(&mut store, "heap")?;
        let steps = instance.get_global(&mut store, "steps_left")?;
        Some(Live {
            store,
            memory,
            run,
            heap,
            steps,
        })
    }

    fn execute(live: &mut Live, input: &[u8], steps_left: u64, meter: Option<&Arc<StepMeter>>) -> Option<(Vec<u8>, u64)> {
        let store = &mut live.store;
        *store.data_mut() = meter.cloned();
        store.set_fuel(FUEL_PER_RUN).ok()?;
        let pages = (input.len() as u64).div_ceil(65536);
        let have = live.memory.size(&*store);
        if pages > have {
            live.memory.grow(&mut *store, pages - have).ok()?;
        }
        live.memory.write(&mut *store, 0, input).ok()?;
        live.steps.set(&mut *store, Val::I64(steps_left as i64)).ok()?;
        live.run
            .call(&mut *store, input.len().next_multiple_of(8) as i32)
            .ok()?;
        let top = match live.heap.get(&mut *store) {
            Val::I32(top) => top as usize,
            _ => return None,
        };
        let after = match live.steps.get(&mut *store) {
            Val::I64(after) => after as u64,
            _ => return None,
        };
        Some((live.memory.data(&*store).get(..top)?.to_vec(), steps_left.checked_sub(after)?))
    }

    fn linker(&self, calls: Vec<IslandCall>) -> Option<Linker<Option<Arc<StepMeter>>>> {
        let mut linker = Linker::<Option<Arc<StepMeter>>>::new(&self.compiled.engine);
        linker
            .func_wrap("kernel", "pow", |a: f64, b: f64| -> f64 { pow(a, b) })
            .ok()?;
        linker
            .func_wrap(
                "kernel",
                "call",
                move |mut caller: Caller<'_, Option<Arc<StepMeter>>>, index: i32, args: i32| -> i32 {
                    let answered = (|| {
                        let call = calls.get(usize::try_from(index).ok()?)?;
                        let meter = caller.data().clone();
                        let memory = caller.get_export("memory")?.into_memory()?;
                        let alloc = caller
                            .get_export("alloc")?
                            .into_func()?
                            .typed::<i32, i32>(&caller)
                            .ok()?;
                        let value = call_value(memory.data(&caller), call, args as u32, meter.as_ref())?;
                        let (origin, bytes) = answer_bytes(&value, call, &mut |size| {
                            alloc.call(&mut caller, size as i32).ok().map(|at| at as u32)
                        })?;
                        memory.write(&mut caller, origin as usize, &bytes).ok()?;
                        Some(origin as i32)
                    })();
                    answered.unwrap_or(0)
                },
            )
            .ok()?;
        Some(linker)
    }
}

impl IslandRunner for WasmtimeRunner {
    fn run(&self, key: &str, input: &[u8], steps_left: u64, meter: Option<&Arc<StepMeter>>) -> Option<(Vec<u8>, u64)> {
        let mut live = self.live.borrow_mut();
        let mut kept = match live.remove(key) {
            Some(kept) => kept,
            None => self.instantiate(key)?,
        };
        let answer = Self::execute(&mut kept, input, steps_left, meter);
        kept.store.data_mut().take();
        let answer = answer?;
        live.insert(key.to_string(), kept);
        Some(answer)
    }
}

struct Factory(Arc<Compiled>);

impl IslandRunnerFactory for Factory {
    fn runner(&self) -> Box<dyn IslandRunner> {
        Box::new(WasmtimeRunner::over(self.0.clone()))
    }
}

static PUBLISHED: Mutex<Option<Arc<Compiled>>> = Mutex::new(None);

/// Publishes `specs` to every thread of the process, the islands published before kept; answers how many islands are
/// compiled in all.
fn publish_new(specs: &[IslandSpec]) -> Result<usize, String> {
    let mut held = PUBLISHED.lock().map_err(|e| e.to_string())?;
    let mut compiled = match held.as_ref() {
        Some(old) => Compiled {
            engine: old.engine.clone(),
            islands: old.islands.clone(),
        },
        None => Compiled {
            engine: engine()?,
            islands: HashMap::new(),
        },
    };
    compile(&mut compiled, specs)?;
    let count = compiled.islands.len();
    let compiled = Arc::new(compiled);
    publish_more(specs, Arc::new(Factory(compiled.clone())))?;
    *held = Some(compiled);
    Ok(count)
}

/// Publishes the islands of the whole of `schema`, those of earlier publications kept; answers how many islands are
/// published.
pub fn publish_program(schema: &OrbitalSchema) -> Result<usize, String> {
    publish_new(&orbital_core_codegen::policy::islands_of(schema))
}

enum Job {
    Compile { schema: Arc<OrbitalSchema>, orbital: usize, trait_index: usize },
    Run(Box<dyn FnOnce() + Send>),
}

struct Shared {
    cache: Option<PathBuf>,
    open: Mutex<usize>,
    drained: Condvar,
    seen: Mutex<HashSet<String>>,
    compiled: Mutex<HashMap<String, Arc<Vec<IslandSpec>>>>,
    typings: AtomicUsize,
}

/// Compiles the islands of each trait that runs, off the thread that runs it: one worker, one job per trait body, the
/// typed islands of a body kept in `cache` so the same program installs them without typing again.
pub struct BackgroundCompiler {
    jobs: Mutex<Sender<Job>>,
    shared: Arc<Shared>,
}

impl BackgroundCompiler {
    pub fn new(cache: Option<PathBuf>) -> Self {
        let (jobs, queue) = channel::<Job>();
        let shared = Arc::new(Shared {
            cache,
            open: Mutex::new(0),
            drained: Condvar::new(),
            seen: Mutex::new(HashSet::new()),
            compiled: Mutex::new(HashMap::new()),
            typings: AtomicUsize::new(0),
        });
        let worker = shared.clone();
        std::thread::spawn(move || {
            for job in queue {
                match job {
                    Job::Compile { schema, orbital, trait_index } => {
                        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(&schema, orbital, trait_index)));
                        if ran.is_err() {
                            tracing::error!(target: "orbital_core_tier", program = %schema.name, "islands of a trait not compiled: the compiler panicked");
                        }
                    }
                    Job::Run(run) => {
                        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).is_err() {
                            tracing::error!(target: "orbital_core_tier", "a background job panicked");
                        }
                    }
                }
                let mut open = worker.open.lock().unwrap_or_else(|e| e.into_inner());
                *open -= 1;
                worker.drained.notify_all();
            }
        });
        Self { jobs: Mutex::new(jobs), shared }
    }

    /// Blocks until every job handed so far is done.
    pub fn idle(&self) {
        let mut open = self.shared.open.lock().unwrap_or_else(|e| e.into_inner());
        while *open > 0 {
            open = self.shared.drained.wait(open).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// How many traits this compiler typed (a cache hit types none).
    pub fn typings(&self) -> usize {
        self.shared.typings.load(Ordering::Relaxed)
    }
}

impl BackgroundCompiler {
    fn send(&self, job: Job) {
        if self.jobs.lock().unwrap_or_else(|e| e.into_inner()).send(job).is_err() {
            *self.shared.open.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        }
    }
}

impl TraitCompiler for BackgroundCompiler {
    fn compiled_of(&self, schema: &OrbitalSchema, orbital: usize, trait_index: usize) -> Vec<IslandSpec> {
        let Ok(key) = self.shared.key_in(schema, orbital, trait_index) else { return Vec::new() };
        let held = self.shared.compiled.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
        held.map(|specs| specs.as_ref().clone()).unwrap_or_default()
    }

    fn first_run(&self, schema: &Arc<OrbitalSchema>, orbital: usize, trait_index: usize) {
        *self.shared.open.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.send(Job::Compile { schema: schema.clone(), orbital, trait_index });
    }

    fn background(&self, job: Box<dyn FnOnce() + Send>) {
        *self.shared.open.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.send(Job::Run(job));
    }
}

impl Shared {
    /// What the islands of the trait follow from: the trait, what its typing reads of the program (entities, named
    /// types, expectations), the codegen version and the operator table.
    fn key_in(&self, schema: &OrbitalSchema, orbital: usize, trait_index: usize) -> Result<String, String> {
        let orbital = schema.orbitals.get(orbital).ok_or("no such orbital")?;
        let held = orbital.traits.get(trait_index).ok_or("no such trait")?;
        let table = operator_table_identity().ok_or("no operator table installed")?;
        let program: Vec<_> = schema
            .orbitals
            .iter()
            .map(|o| (&o.entity, &o.auxiliary_entities, &o.types, &o.expects))
            .collect();
        let bytes = serde_json::to_vec(&(held, program, &schema.types, orbital_core_codegen::VERSION, table))
            .map_err(|e| e.to_string())?;
        Ok(orbital_core_base::codec::hex(&orbital_core_base::codec::sha256(&bytes)))
    }

    fn run(&self, schema: &Arc<OrbitalSchema>, orbital: usize, trait_index: usize) {
        let key = match self.key_in(schema, orbital, trait_index) {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!(target: "orbital_core_tier", program = %schema.name, %error, "islands of a trait not compiled");
                return;
            }
        };
        if !self.seen.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()) {
            return;
        }
        let path = self.cache.as_ref().map(|dir| dir.join(format!("{key}.islands")));
        let cached = path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| orbital_core_base::json_value::from_json_slice::<Vec<IslandSpec>>(&bytes).ok());
        let specs = match cached {
            Some(specs) => specs,
            None => {
                self.typings.fetch_add(1, Ordering::Relaxed);
                let units = orbital_core_eval::type_scope::expr_types::step_units_of_trait(schema, orbital, trait_index);
                let specs = orbital_core_codegen::policy::islands_of_units(schema, &units);
                if let Some(path) = &path {
                    if let Err(error) = store(path, &specs) {
                        tracing::warn!(target: "orbital_core_tier", %error, "islands not cached");
                    }
                }
                specs
            }
        };
        self.compiled.lock().unwrap_or_else(|e| e.into_inner()).insert(key, Arc::new(specs.clone()));
        if specs.is_empty() {
            return;
        }
        match publish_new(&specs) {
            Ok(count) => tracing::debug!(target: "orbital_core_tier", program = %schema.name, islands = count, "published islands"),
            Err(error) => tracing::error!(target: "orbital_core_tier", program = %schema.name, %error, "islands not published"),
        }
    }
}

fn store(path: &std::path::Path, specs: &[IslandSpec]) -> Result<(), String> {
    let dir = path.parent().ok_or("no cache directory")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let temp = path.with_extension(format!("islands.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec(specs).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, path).map_err(|e| e.to_string())
}
