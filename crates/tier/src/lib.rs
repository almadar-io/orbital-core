use orbital_core_base::ir::step::island::{IslandCall, IslandSpec};
use orbital_core_eval::evaluator::islands::{answer_call, pow, IslandRunner};
use std::collections::HashMap;
use wasmtime::{Caller, Engine, Linker, Module, Store, Val};

/// A hard safety net only: a non-terminating island is bounded by its `steps_left` global; fuel guards a defect.
const FUEL_PER_RUN: u64 = 1_000_000_000;

struct Compiled {
    module: Module,
    calls: Vec<IslandCall>,
}

pub struct WasmtimeRunner {
    engine: Engine,
    islands: HashMap<String, Compiled>,
}

impl WasmtimeRunner {
    pub fn new(specs: &[IslandSpec]) -> Result<Self, String> {
        let mut config = wasmtime::Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).map_err(|e| e.to_string())?;
        let mut islands = HashMap::new();
        for spec in specs {
            let module = Module::new(&engine, &spec.wasm[..])
                .map_err(|e| format!("island {}: {e}", spec.key))?;
            islands.insert(
                spec.key.clone(),
                Compiled {
                    module,
                    calls: spec.calls.clone(),
                },
            );
        }
        Ok(Self { engine, islands })
    }

    fn linker(&self, calls: Vec<IslandCall>) -> Option<Linker<()>> {
        let mut linker = Linker::<()>::new(&self.engine);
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
        let island = self.islands.get(key)?;
        let mut store = Store::new(&self.engine, ());
        store.set_fuel(FUEL_PER_RUN).ok()?;
        let linker = self.linker(island.calls.clone())?;
        let instance = linker.instantiate(&mut store, &island.module).ok()?;
        let memory = instance.get_memory(&mut store, "memory")?;
        let pages = (input.len() as u64).div_ceil(65536);
        let have = memory.size(&store);
        if pages > have {
            memory.grow(&mut store, pages - have).ok()?;
        }
        memory.write(&mut store, 0, input).ok()?;
        let steps = instance.get_global(&mut store, "steps_left")?;
        steps.set(&mut store, Val::I64(steps_left as i64)).ok()?;
        let run = instance.get_typed_func::<i32, i32>(&mut store, "run").ok()?;
        run.call(&mut store, input.len().next_multiple_of(8) as i32)
            .ok()?;
        let top = match instance.get_global(&mut store, "heap")?.get(&mut store) {
            Val::I32(top) => top as usize,
            _ => return None,
        };
        let after = match steps.get(&mut store) {
            Val::I64(after) => after as u64,
            _ => return None,
        };
        Some((memory.data(&store).get(..top)?.to_vec(), steps_left.checked_sub(after)?))
    }
}
