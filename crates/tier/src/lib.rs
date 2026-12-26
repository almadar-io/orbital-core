use orbital_core_base::ir::step::island::{IslandCall, IslandSpec};
use orbital_core_base::language::registry::operator_table_identity;
use orbital_core_base::logging::ns;
use orbital_core_base::schema::OrbitalSchema;
use orbital_core_eval::evaluator::steps::StepMeter;
use orbital_core_eval::evaluator::islands::{answer_bytes, call_value, pow, publish_more, IslandRunner, IslandRunnerFactory, TraitCompiler, TypingFacts};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wasmtime::{Caller, Engine, Global, Instance, Linker, Memory, Module, Store, Trap, TypedFunc, Val};

/// A hard safety net only: a non-terminating island is bounded by its `steps_left` global; fuel guards a defect.
const FUEL_PER_RUN: u64 = 1_000_000_000;

/// The compiled islands, shared by every thread's runner.
struct Compiled {
    engine: Engine,
    islands: HashMap<String, (Module, Vec<IslandCall>)>,
}

/// What an island's host calls see of one run.
#[derive(Default)]
struct Host {
    meter: Option<Arc<StepMeter>>,
    failed: Option<String>,
}

struct Live {
    store: Store<Host>,
    memory: Memory,
    run: TypedFunc<i32, i32>,
    heap: Global,
    steps: Global,
}

pub struct WasmtimeRunner {
    compiled: Arc<Compiled>,
    slots: RefCell<HashMap<String, Slot>>,
}

#[derive(Default)]
struct Slot {
    live: Option<Live>,
    reported: bool,
}

enum Failure {
    /// The island's own `unreachable`: the walker evaluates instead.
    Bailed,
    Failed(String),
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<&str> for Failure {
    fn from(error: &str) -> Self {
        Self::Failed(error.to_string())
    }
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
            slots: RefCell::new(HashMap::new()),
        }
    }

    fn instantiate(&self, key: &str) -> Result<Live, String> {
        let (module, calls) = self.compiled.islands.get(key).ok_or("no module compiled")?;
        let mut store = Store::new(&self.compiled.engine, Host::default());
        let linker = self.linker(calls.clone()).map_err(|e| format!("link: {e:?}"))?;
        let instance: Instance = linker
            .instantiate(&mut store, module)
            .map_err(|e| format!("instantiate: {e:?}"))?;
        let memory = instance.get_memory(&mut store, "memory").ok_or("no memory export")?;
        let run = instance
            .get_typed_func::<i32, i32>(&mut store, "run")
            .map_err(|e| format!("run export: {e:?}"))?;
        let heap = instance.get_global(&mut store, "heap").ok_or("no heap export")?;
        let steps = instance.get_global(&mut store, "steps_left").ok_or("no steps_left export")?;
        Ok(Live {
            store,
            memory,
            run,
            heap,
            steps,
        })
    }

    fn execute(live: &mut Live, input: &[u8], steps_left: u64, meter: Option<&Arc<StepMeter>>) -> Result<(Vec<u8>, u64), Failure> {
        let store = &mut live.store;
        *store.data_mut() = Host { meter: meter.cloned(), failed: None };
        store.set_fuel(FUEL_PER_RUN).map_err(|e| format!("fuel: {e:?}"))?;
        let pages = (input.len() as u64).div_ceil(65536);
        let have = live.memory.size(&*store);
        if pages > have {
            live.memory
                .grow(&mut *store, pages - have)
                .map_err(|e| format!("memory grow: {e:?}"))?;
        }
        live.memory
            .write(&mut *store, 0, input)
            .map_err(|e| format!("input write: {e:?}"))?;
        live.steps
            .set(&mut *store, Val::I64(steps_left as i64))
            .map_err(|e| format!("steps_left set: {e:?}"))?;
        if let Err(error) = live.run.call(&mut *store, input.len().next_multiple_of(8) as i32) {
            return Err(match store.data_mut().failed.take() {
                Some(call) => Failure::Failed(format!("island call failed: {call}")),
                None if error.downcast_ref::<Trap>() == Some(&Trap::UnreachableCodeReached) => Failure::Bailed,
                None => Failure::Failed(format!("run: {error:?}")),
            });
        }
        let top = match live.heap.get(&mut *store) {
            Val::I32(top) => top as usize,
            other => return Err(format!("heap is not an i32: {other:?}").into()),
        };
        let after = match live.steps.get(&mut *store) {
            Val::I64(after) => after as u64,
            other => return Err(format!("steps_left is not an i64: {other:?}").into()),
        };
        let memory = live.memory.data(&*store).get(..top).ok_or("heap top past the memory")?.to_vec();
        let used = steps_left.checked_sub(after).ok_or("steps_left grew")?;
        Ok((memory, used))
    }

    fn linker(&self, calls: Vec<IslandCall>) -> Result<Linker<Host>, wasmtime::Error> {
        let mut linker = Linker::<Host>::new(&self.compiled.engine);
        linker.func_wrap("kernel", "pow", pow)?;
        linker.func_wrap(
            "kernel",
            "call",
            move |mut caller: Caller<'_, Host>, index: i32, args: i32| -> i32 {
                let answered = (|| -> Result<i32, String> {
                    let call = usize::try_from(index)
                        .ok()
                        .and_then(|index| calls.get(index))
                        .ok_or_else(|| format!("no call {index}"))?;
                    let meter = caller.data().meter.clone();
                    let memory = caller
                        .get_export("memory")
                        .and_then(|export| export.into_memory())
                        .ok_or("no memory export")?;
                    let alloc = caller
                        .get_export("alloc")
                        .and_then(|export| export.into_func())
                        .ok_or("no alloc export")?
                        .typed::<i32, i32>(&caller)
                        .map_err(|e| format!("alloc export: {e:?}"))?;
                    let value = call_value(memory.data(&caller), call, args as u32, meter.as_ref())
                        .ok_or_else(|| format!("operator {} gave no value", call.op_id))?
                        .map_err(|error| format!("operator {}: {error}", call.op_id))?;
                    let mut refused = None;
                    let answer = answer_bytes(&value, call, &mut |size| {
                        match alloc.call(&mut caller, size as i32) {
                            Ok(at) => Some(at as u32),
                            Err(error) => {
                                refused = Some(format!("alloc: {error:?}"));
                                None
                            }
                        }
                    });
                    let (origin, bytes) = answer.ok_or_else(|| {
                        refused.unwrap_or_else(|| format!("operator {}: its value does not fit the island", call.op_id))
                    })?;
                    memory
                        .write(&mut caller, origin as usize, &bytes)
                        .map_err(|e| format!("answer write: {e:?}"))?;
                    Ok(origin as i32)
                })();
                answered.unwrap_or_else(|error| {
                    caller.data_mut().failed = Some(error);
                    0
                })
            },
        )?;
        Ok(linker)
    }
}

impl IslandRunner for WasmtimeRunner {
    fn run(&self, key: &str, input: &[u8], steps_left: u64, meter: Option<&Arc<StepMeter>>) -> Option<(Vec<u8>, u64)> {
        let mut slots = self.slots.borrow_mut();
        if !slots.contains_key(key) {
            slots.insert(key.to_string(), Slot::default());
        }
        let slot = slots.get_mut(key)?;
        let mut live = match slot.live.take() {
            Some(live) => live,
            None => match self.instantiate(key) {
                Ok(live) => live,
                Err(error) => {
                    if !std::mem::replace(&mut slot.reported, true) {
                        tracing::warn!(target: ns::RUNTIME_KERNEL, %key, %error, "island not instantiated");
                    }
                    return None;
                }
            },
        };
        let answer = Self::execute(&mut live, input, steps_left, meter);
        live.store.data_mut().meter = None;
        match answer {
            Ok(answer) => {
                slot.live = Some(live);
                Some(answer)
            }
            Err(Failure::Bailed) => None,
            Err(Failure::Failed(error)) => {
                if !std::mem::replace(&mut slot.reported, true) {
                    tracing::warn!(target: ns::RUNTIME_KERNEL, %key, %error, "island did not run");
                }
                None
            }
        }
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

/// Compiles the islands of each trait that runs, on the calling thread: one compile per trait body, the typed islands
/// of a body kept in `cache` so the same program installs them without typing again. A host that runs programs installs
/// it behind the kernel's pooled compiler.
pub struct IslandCompiler {
    cache: Option<PathBuf>,
    seen: Mutex<HashSet<String>>,
    compiled: Mutex<HashMap<String, Arc<Vec<IslandSpec>>>>,
    typings: AtomicUsize,
}

impl IslandCompiler {
    pub fn new(cache: Option<PathBuf>) -> Self {
        Self {
            cache,
            seen: Mutex::new(HashSet::new()),
            compiled: Mutex::new(HashMap::new()),
            typings: AtomicUsize::new(0),
        }
    }

    /// How many traits this compiler typed (a cache hit types none).
    pub fn typings(&self) -> usize {
        self.typings.load(Ordering::Relaxed)
    }
}

impl TraitCompiler for IslandCompiler {
    fn compiled_of(&self, schema: &OrbitalSchema, facts: &TypingFacts, orbital: usize, trait_index: usize) -> Vec<IslandSpec> {
        // A key is a hash over the trait and the program: not taken when nothing can be found under it.
        if self.compiled.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return Vec::new();
        }
        let Ok(key) = self.key_in(schema, facts, orbital, trait_index) else { return Vec::new() };
        let held = self.compiled.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
        held.map(|specs| specs.as_ref().clone()).unwrap_or_default()
    }

    fn first_run(&self, schema: &Arc<OrbitalSchema>, facts: &Arc<TypingFacts>, orbital: usize, trait_index: usize) {
        self.compile_trait(schema, facts, orbital, trait_index);
    }

    fn background(&self, job: Box<dyn FnOnce() + Send>) {
        job();
    }
}

impl IslandCompiler {
    /// What the islands of the trait follow from: the trait, what its typing reads of the program (entities, named
    /// types, expectations), the codegen version and the operator table. Expressions are written as their hashes, so
    /// keys asked for inside one `digest_scope` hash an expression many traits hold once.
    fn key_in(&self, schema: &OrbitalSchema, facts: &TypingFacts, orbital: usize, trait_index: usize) -> Result<String, String> {
        let orbital = schema.orbitals.get(orbital).ok_or("no such orbital")?;
        let held = orbital.traits.get(trait_index).ok_or("no such trait")?;
        let table = operator_table_identity().ok_or("no operator table installed")?;
        orbital_core_base::def_refs::digest_scope(|| {
            let key = (held, facts.digest(schema)?, orbital_core_codegen::VERSION, table);
            orbital_core_base::def_refs::sha256_of(&key).map(|hash| orbital_core_base::codec::hex(&hash)).map_err(|e| e.to_string())
        })
    }

    fn compile_trait(&self, schema: &Arc<OrbitalSchema>, facts: &TypingFacts, orbital: usize, trait_index: usize) {
        let key = match self.key_in(schema, facts, orbital, trait_index) {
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
        let cached = path.as_ref().and_then(|path| match load(path) {
            Ok(specs) => specs,
            Err(error) => {
                tracing::warn!(target: ns::RUNTIME_KERNEL, %key, %error, "islands not read from cache");
                None
            }
        });
        let specs = match cached {
            Some(specs) => specs,
            None => {
                self.typings.fetch_add(1, Ordering::Relaxed);
                let units = orbital_core_eval::type_scope::expr_types::step_units_of_trait(schema, &facts.guaranteed, orbital, trait_index);
                let specs = orbital_core_codegen::policy::islands_of_units(schema, &units);
                if let Some(path) = &path {
                    if let Err(error) = store(path, &specs) {
                        tracing::warn!(target: "orbital_core_tier", %key, %error, "islands not cached");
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

/// The specs cached at `path`; `None` when none were cached.
fn load(path: &std::path::Path) -> Result<Option<Vec<IslandSpec>>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    orbital_core_base::json_value::from_json_slice(&bytes)
        .map(Some)
        .map_err(|e| e.to_string())
}

fn store(path: &std::path::Path, specs: &[IslandSpec]) -> Result<(), String> {
    let dir = path.parent().ok_or("no cache directory")?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let temp = path.with_extension(format!("islands.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec(specs).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, path).map_err(|e| e.to_string())
}
