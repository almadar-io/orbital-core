//! The step budget of one unit (a trait's step, or one render): every evaluated node, every callback run and the work
//! an operator does in one call count against it, and past it the evaluation fails with
//! [`EvalError::StepBudgetExceeded`]. Nothing is suspended or resumed. Outside a unit nothing is bounded.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::error::{EvalError, OrbitalError};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Steps a parallel worker takes from its unit's pool at a time.
const DRAW: u64 = 4096;

/// A parallel section's unit names, copied once for its workers.
struct UnitName {
    trait_name: String,
    event: String,
}

/// What a unit's parallel workers draw their steps from.
struct Pool {
    left: AtomicU64,
    exceeded: AtomicBool,
}

impl Pool {
    fn draw(&self, want: u64) -> u64 {
        let mut held = self.left.load(Ordering::Relaxed);
        loop {
            let take = held.min(want);
            match self.left.compare_exchange_weak(held, held - take, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return take,
                Err(now) => held = now,
            }
        }
    }
}

struct Scope {
    budget: u64,
    /// The unit's names are `NAMES[depth]`: buffers reused by every unit at that nesting depth, so entering a unit
    /// allocates nothing once its thread has held names that long.
    depth: usize,
    pool: Option<Arc<Pool>>,
    exceeded: bool,
}

orbital_core_base::kernel_local! {
    static LEFT: Cell<u64> = const { Cell::new(u64::MAX) };
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    static NAMES: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

/// Write the names of a unit entered at the next depth into that depth's buffers; answers the depth.
fn name_unit(trait_name: &str, event: &str) -> usize {
    let depth = DEPTH.with(|held| held.replace(held.get() + 1));
    NAMES.with(|names| {
        let mut names = names.borrow_mut();
        if names.len() <= depth {
            names.resize_with(depth + 1, Default::default);
        }
        let (held_trait, held_event) = &mut names[depth];
        held_trait.clear();
        held_trait.push_str(trait_name);
        held_event.clear();
        held_event.push_str(event);
    });
    depth
}

fn unit_names(depth: usize) -> (String, String) {
    NAMES.with(|names| names.borrow().get(depth).cloned().unwrap_or_default())
}

/// The steps the current unit has left; `u64::MAX` outside a unit.
#[inline]
pub fn left() -> u64 {
    LEFT.with(Cell::get)
}

/// Sets the steps the current unit has left back to `left`, undoing charges made since `left` was read.
#[inline]
pub fn restore(left: u64) {
    LEFT.with(|held| held.set(left));
}

/// One evaluated node.
#[inline]
pub fn step() -> Result<(), OrbitalError> {
    charge(1)
}

/// `work` steps: what an operator does in one call that no node or callback counts (elements it makes, iterations).
#[inline]
pub fn charge(work: u64) -> Result<(), OrbitalError> {
    LEFT.with(|left| {
        let held = left.get();
        if held >= work {
            left.set(held - work);
            Ok(())
        } else {
            left.set(0);
            short(left, work - held)
        }
    })
}

#[cold]
#[inline(never)]
fn short(left: &Cell<u64>, need: u64) -> Result<(), OrbitalError> {
    SCOPE.with(|scope| {
        let mut scope = scope.borrow_mut();
        let Some(scope) = scope.as_mut() else {
            left.set(u64::MAX);
            return Ok(());
        };
        if let Some(pool) = &scope.pool {
            let drawn = pool.draw(need.saturating_add(DRAW));
            if drawn >= need {
                left.set(drawn - need);
                return Ok(());
            }
            pool.exceeded.store(true, Ordering::Relaxed);
        }
        scope.exceeded = true;
        let (trait_name, event) = unit_names(scope.depth);
        Err(EvalError::StepBudgetExceeded { trait_name, event, budget: scope.budget }.into())
    })
}

/// A unit's budget on this thread while it is held; dropping it puts back the unit it interrupted, if any.
pub struct UnitSteps {
    budget: u64,
    depth: usize,
    outer: Option<Scope>,
    outer_left: u64,
}

/// Start a unit of `budget` steps on this thread: the step of `trait_name` handling `event`, or a render it names.
pub fn enter(budget: u64, trait_name: &str, event: &str) -> UnitSteps {
    let depth = name_unit(trait_name, event);
    install(Scope { budget, depth, pool: None, exceeded: false }, budget)
}

fn install(scope: Scope, left: u64) -> UnitSteps {
    let (budget, depth) = (scope.budget, scope.depth);
    let outer = SCOPE.with(|held| held.replace(Some(scope)));
    let outer_left = LEFT.with(|held| held.replace(left));
    UnitSteps { budget, depth, outer, outer_left }
}

impl UnitSteps {
    /// The steps the unit took so far; its budget once it exceeded it.
    pub fn used(&self) -> u64 {
        self.budget - LEFT.with(Cell::get).min(self.budget)
    }

    /// Whether an evaluation of the unit failed on its budget.
    pub fn exceeded(&self) -> bool {
        SCOPE.with(|scope| scope.borrow().as_ref().is_some_and(|scope| scope.exceeded))
    }

    pub fn budget(&self) -> u64 {
        self.budget
    }
}

impl Drop for UnitSteps {
    fn drop(&mut self) {
        SCOPE.with(|scope| {
            if let Some(Scope { pool: Some(pool), exceeded, .. }) = scope.borrow().as_ref() {
                pool.left.fetch_add(LEFT.with(Cell::get), Ordering::Relaxed);
                if *exceeded {
                    pool.exceeded.store(true, Ordering::Relaxed);
                }
            }
            *scope.borrow_mut() = self.outer.take();
        });
        LEFT.with(|left| left.set(self.outer_left));
        DEPTH.with(|depth| depth.set(self.depth));
    }
}

/// The unit a parallel section's workers run under: its steps left, moved into a pool they share.
#[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) struct Shared(Option<(Arc<Pool>, Arc<UnitName>, u64)>);

/// Before a parallel section: this thread's steps left go to a pool its workers draw from.
#[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) fn share() -> Shared {
    Shared(SCOPE.with(|scope| {
        let scope = scope.borrow();
        let scope = scope.as_ref()?;
        let left = LEFT.with(|left| left.replace(0));
        let pool = match &scope.pool {
            Some(pool) => {
                pool.left.fetch_add(left, Ordering::Relaxed);
                Arc::clone(pool)
            }
            None => Arc::new(Pool { left: AtomicU64::new(left), exceeded: AtomicBool::new(false) }),
        };
        let (trait_name, event) = unit_names(scope.depth);
        Some((pool, Arc::new(UnitName { trait_name, event }), scope.budget))
    }))
}

/// A parallel worker's task runs under the section's unit while this is held.
#[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) fn work(shared: &Shared) -> Option<UnitSteps> {
    let (pool, unit, budget) = shared.0.as_ref()?;
    let depth = name_unit(&unit.trait_name, &unit.event);
    Some(install(Scope { budget: *budget, depth, pool: Some(Arc::clone(pool)), exceeded: false }, 0))
}

/// After a parallel section: what its workers left comes back to the unit.
#[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) fn rejoin(shared: Shared) {
    let Some((pool, _, _)) = shared.0 else { return };
    SCOPE.with(|scope| {
        if let Some(scope) = scope.borrow_mut().as_mut() {
            if pool.exceeded.load(Ordering::Relaxed) {
                scope.exceeded = true;
            }
            if scope.pool.is_none() {
                LEFT.with(|left| left.set(pool.left.swap(0, Ordering::Relaxed)));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluator::{eval_expr, BindingContext, EvalResult, Value};
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use orbital_core_base::schema::sexpr::SExpression;

    fn run(json: &str, ctx: &BindingContext) -> EvalResult {
        let expr: SExpression = from_json_str(json).unwrap();
        eval_expr(&expr, ctx)
    }

    fn with_items(n: i64) -> BindingContext {
        let mut ctx = BindingContext::new();
        let items: Vec<i64> = (0..n).collect();
        ctx.set_payload(from_json_value(&serde_json::json!({ "items": items })).unwrap());
        ctx
    }

    fn failed_on_budget(result: EvalResult) -> (String, String, u64) {
        match result {
            Err(OrbitalError::Eval(EvalError::StepBudgetExceeded { trait_name, event, budget })) => (trait_name, event, budget),
            other => panic!("the evaluation was to fail on its step budget, got {other:?}"),
        }
    }

    const MAP: &str = r#"["array/len", ["array/map", "@payload.items", ["fn", "x", ["+", "@x", 1]]]]"#;

    #[test]
    fn a_map_far_past_the_budget_fails_naming_the_trait_the_event_and_the_budget() {
        let unit = enter(1_000, "Counter", "GO");
        let failed = failed_on_budget(run(MAP, &with_items(5_000)));
        assert_eq!(failed, ("Counter".to_string(), "GO".to_string(), 1_000));
        assert!(unit.exceeded());
        assert_eq!(unit.used(), 1_000);
        let message = OrbitalError::Eval(EvalError::StepBudgetExceeded { trait_name: failed.0, event: failed.1, budget: failed.2 }).to_string();
        assert!(message.contains("Counter") && message.contains("GO") && message.contains("1000"), "{message}");
    }

    #[test]
    fn control_the_same_map_within_the_budget_answers() {
        let unit = enter(1_000, "Counter", "GO");
        assert_eq!(run(MAP, &with_items(10)).unwrap(), Value::Int(10));
        assert!(!unit.exceeded());
    }

    #[test]
    fn once_exceeded_every_later_evaluation_of_the_unit_fails() {
        let _unit = enter(1_000, "Counter", "GO");
        failed_on_budget(run(MAP, &with_items(5_000)));
        failed_on_budget(run(r#"["+", 1, 2]"#, &BindingContext::new()));
    }

    #[test]
    fn nested_callbacks_share_one_budget() {
        let nested = r#"["array/len", ["array/map", "@payload.items", ["fn", "x", ["array/len", ["array/map", "@payload.items", ["fn", "y", ["+", "@y", 1]]]]]]]"#;
        {
            let _unit = enter(1_000, "Grid", "FILL");
            failed_on_budget(run(nested, &with_items(40)));
        }
        let _unit = enter(1_000, "Grid", "FILL");
        assert_eq!(run(MAP, &with_items(40)).unwrap(), Value::Int(40), "control: one inner map fits the budget alone");
    }

    #[test]
    fn a_unit_counts_the_nodes_it_evaluates() {
        let unit = enter(1_000_000, "Counter", "GO");
        assert_eq!(run(r#"["+", 1, 2]"#, &BindingContext::new()).unwrap(), Value::Number(3.0));
        assert_eq!(unit.used(), 3, "the call and its two literal operands");
    }

    #[test]
    fn the_budget_is_per_unit_and_a_nested_unit_gives_back_the_one_it_interrupted() {
        let outer = enter(1_000, "Outer", "GO");
        run(MAP, &with_items(10)).unwrap();
        let before = outer.used();
        assert!(before > 0);
        {
            let inner = enter(50, "Inner", "STEP");
            failed_on_budget(run(MAP, &with_items(5_000)));
            assert!(inner.exceeded());
        }
        assert_eq!(outer.used(), before, "the nested unit spent the outer unit's steps");
        assert!(!outer.exceeded());
        for _ in 0..20 {
            let unit = enter(1_000, "Outer", "AGAIN");
            run(MAP, &with_items(100)).unwrap();
            assert!(!unit.exceeded());
        }
    }

    #[test]
    fn outside_a_unit_nothing_is_bounded() {
        assert_eq!(run(MAP, &with_items(50_000)).unwrap(), Value::Int(50_000));
    }

    #[test]
    fn a_parallel_map_draws_from_the_units_budget() {
        let pmap = r#"["array/len", ["array/pmap", "@payload.items", ["fn", "x", ["+", "@x", 1]]]]"#;
        {
            let unit = enter(1_000, "Batch", "RUN");
            failed_on_budget(run(pmap, &with_items(20_000)));
            assert!(unit.exceeded());
        }
        let unit = enter(100_000, "Batch", "RUN");
        assert_eq!(run(pmap, &with_items(1_000)).unwrap(), Value::Int(1_000), "control");
        assert!(!unit.exceeded());
        assert!(unit.used() >= 2_000, "the workers' steps count against the unit: {}", unit.used());
    }

    #[test]
    fn an_operator_that_builds_a_huge_value_in_one_call_is_bounded() {
        for huge in [
            r#"["str/repeat", "ab", 1000000]"#,
            r#"["str/padStart", "x", 1000000, "-"]"#,
            r#"["str/padEnd", "x", 1000000, "-"]"#,
            r#"["array/range", 0, 1000000]"#,
            r#"["array/range", 1e20, 1e21, 1]"#,
            r#"["grid/cells-in-radius", {"x": 0, "y": 0}, 100000]"#,
            r#"["grid/line", {"x": 0, "y": 0}, {"x": 1000000, "y": 0}]"#,
            r#"["path/reachable", {"x": 0, "y": 0}, 100000, [], 100000, 100000]"#,
            r#"["prob/histogram", [1, 2, 3], 1000000000]"#,
        ] {
            let _unit = enter(1_000, "Builder", "MAKE");
            failed_on_budget(run(huge, &BindingContext::new()));
        }
        for small in [
            r#"["str/repeat", "ab", 10]"#,
            r#"["str/padStart", "x", 10, "-"]"#,
            r#"["array/range", 0, 10]"#,
            r#"["grid/cells-in-radius", {"x": 0, "y": 0}, 3]"#,
            r#"["grid/line", {"x": 0, "y": 0}, {"x": 10, "y": 0}]"#,
            r#"["prob/histogram", [1, 2, 3], 4]"#,
        ] {
            let unit = enter(1_000, "Builder", "MAKE");
            assert!(run(small, &BindingContext::new()).is_ok(), "control: {small}");
            assert!(!unit.exceeded(), "control: {small}");
        }
    }
}
