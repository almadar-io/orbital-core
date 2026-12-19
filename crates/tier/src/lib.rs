use orbital_core_base::ir::step::island::{IslandCall, IslandSpec};
use orbital_core_base::schema::OrbitalSchema;
use orbital_core_eval::evaluator::islands::{answer_call, pow, publish, IslandRunner, IslandRunnerFactory};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use wasmtime::{Caller, Engine, Global, Instance, Linker, Memory, Module, Store, TypedFunc, Val};

/// A hard safety net only: a non-terminating island is bounded by its `steps_left` global; fuel guards a defect.
const FUEL_PER_RUN: u64 = 1_000_000_000;

/// The compiled islands, shared by every thread's runner.
struct Compiled {
    engine: Engine,
    islands: HashMap<String, (Module, Vec<IslandCall>)>,
}

struct Live {
    store: Store<()>,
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
            .map_err(|e| format!("island {}: {e}", spec.key))?;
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
        let mut store = Store::new(&self.compiled.engine, ());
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

    fn execute(live: &mut Live, input: &[u8], steps_left: u64) -> Option<(Vec<u8>, u64)> {
        let store = &mut live.store;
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

    fn linker(&self, calls: Vec<IslandCall>) -> Option<Linker<()>> {
        let mut linker = Linker::<()>::new(&self.compiled.engine);
        linker
            .func_wrap("kernel", "pow", |a: f64, b: f64| -> f64 { pow(a, b) })
            .ok()?;
        linker
            .func_wrap(
                "kernel",
                "call",
                move |mut caller: Caller<'_, ()>, index: i32, args: i32| -> i32 {
                    let answered = (|| {
                        let call = calls.get(usize::try_from(index).ok()?)?;
                        let memory = caller.get_export("memory")?.into_memory()?;
                        let alloc = caller
                            .get_export("alloc")?
                            .into_func()?
                            .typed::<i32, i32>(&caller)
                            .ok()?;
                        let snapshot = memory.data(&caller).to_vec();
                        let (origin, bytes) =
                            answer_call(&snapshot, call, args as u32, &mut |size| {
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
    fn run(&self, key: &str, input: &[u8], steps_left: u64) -> Option<(Vec<u8>, u64)> {
        let mut live = self.live.borrow_mut();
        let mut kept = match live.remove(key) {
            Some(kept) => kept,
            None => self.instantiate(key)?,
        };
        let answer = Self::execute(&mut kept, input, steps_left)?;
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

static PUBLISHED: Mutex<Option<(Vec<IslandSpec>, Arc<Compiled>)>> = Mutex::new(None);

/// Publishes the islands of `schema` to every thread of the process, those of earlier publications kept; answers how
/// many islands are published.
pub fn publish_program(schema: &OrbitalSchema) -> Result<usize, String> {
    let specs = orbital_core_codegen::policy::islands_of(schema);
    let mut held = PUBLISHED.lock().map_err(|e| e.to_string())?;
    let (mut all, mut compiled) = match held.as_ref() {
        Some((all, old)) => (
            all.clone(),
            Compiled {
                engine: old.engine.clone(),
                islands: old.islands.clone(),
            },
        ),
        None => (
            Vec::new(),
            Compiled {
                engine: engine()?,
                islands: HashMap::new(),
            },
        ),
    };
    let fresh: Vec<IslandSpec> = specs
        .into_iter()
        .filter(|spec| all.iter().all(|kept| kept.key != spec.key))
        .collect();
    compile(&mut compiled, &fresh)?;
    all.extend(fresh);
    let compiled = Arc::new(compiled);
    publish(&all, Arc::new(Factory(compiled.clone())))?;
    let count = all.len();
    *held = Some((all, compiled));
    Ok(count)
}
