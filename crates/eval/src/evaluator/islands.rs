//! Compiled islands (P-039, G-CROSS-1212): an expression the program's build compiled answers from its island, which a
//! host that can run WebAssembly installs with its runner. The island answers what evaluation answers (EXEC-PERF-1):
//! where it cannot, because a value does not fit its shape or it trapped, the expression is evaluated as before.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::context::BindingContext;
use orbital_core_base::ir::expr::OirBinding;
use orbital_core_base::ir::layout::PathStep;
use orbital_core_base::ir::step::island::{decode, encode, IslandSpec, Machine, ANSWER};
use orbital_core_base::schema::expression_fingerprint;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub trait IslandRunner {
    /// Runs the island of `key` with `input` written from address 0; answers its memory up to the top of its heap, or
    /// `None` when it trapped.
    fn run(&self, key: &str, input: &[u8]) -> Option<Vec<u8>>;
}

struct Entry {
    key: String,
    reads: Vec<(String, Machine)>,
    output: Machine,
}

struct Installed {
    entries: Vec<Entry>,
    heads: HashMap<(String, usize), Vec<usize>>,
    runner: Box<dyn IslandRunner>,
}

static INSTALLED: AtomicUsize = AtomicUsize::new(0);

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

fn reached(stage: usize) {
    STAGES[stage].fetch_add(1, Ordering::Relaxed);
}

orbital_core_base::kernel_local! {
    static ISLANDS: RefCell<Option<Rc<Installed>>> = const { RefCell::new(None) };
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

/// Adds `specs` to this thread's islands, all of them run by `runner` from now on; a spec already installed is kept.
pub fn install(specs: &[IslandSpec], runner: Box<dyn IslandRunner>) -> Result<(), String> {
    let had = ISLANDS.with(|cell| cell.borrow_mut().take());
    let (mut entries, mut heads) = match had {
        Some(installed) => {
            INSTALLED.fetch_sub(1, Ordering::Relaxed);
            let installed =
                Rc::try_unwrap(installed).map_err(|_| "the islands are in use".to_string())?;
            (installed.entries, installed.heads)
        }
        None => (Vec::new(), HashMap::new()),
    };
    for spec in specs {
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
    let installed = Rc::new(Installed {
        entries,
        heads,
        runner,
    });
    ISLANDS.with(|cell| *cell.borrow_mut() = Some(installed));
    INSTALLED.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub fn uninstall() {
    let had = ISLANDS.with(|cell| cell.borrow_mut().take()).is_some();
    if had {
        INSTALLED.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The answer of `expr`'s island in `ctx`, or `None` when it has none or the island could not answer it.
pub(crate) fn answer(expr: &SExpression, ctx: &BindingContext) -> Option<Value> {
    if INSTALLED.load(Ordering::Relaxed) == 0 || super::trace::is_active() {
        return None;
    }
    let installed = ISLANDS.with(|cell| cell.borrow().clone())?;
    reached(0);
    let candidates = installed.heads.get(&head(expr)?)?;
    reached(1);
    let key = match expr {
        SExpression::Array(items) => super::literal_list::fingerprint_of(items, || expression_fingerprint(expr).ok())?,
        _ => expression_fingerprint(expr).ok()?,
    };
    let index = *candidates
        .iter()
        .find(|index| installed.entries[**index].key == key)?;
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
    let memory = installed.runner.run(&entry.key, &input)?;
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
