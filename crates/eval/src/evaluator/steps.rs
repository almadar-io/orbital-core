//! The step budget of one unit (a trait's step, or one render): every evaluated node, every callback run and the work
//! an operator does in one call count against it, and past it the evaluation fails with
//! [`EvalError::StepBudgetExceeded`]. Nothing is suspended or resumed. The budget is a [`StepMeter`] the run owns and
//! its [`BindingContext`](super::BindingContext) carries; a context with no meter is unbounded.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::error::{EvalError, OrbitalError};
use orbital_core_base::sync::Mutex;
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

/// See [`Scope::drawn`].
const UNKNOWN: u64 = u64::MAX;

struct Scope {
    budget: u64,
    /// The unit's names are `names[depth]`: buffers reused by every unit at that nesting depth, so entering a unit
    /// allocates nothing once its meter has held names that long.
    depth: u32,
    pool: Option<Arc<Pool>>,
    /// What a worker's meter took from its pool so far; [`UNKNOWN`] once a section nested in it mixed its steps with
    /// those of other threads.
    drawn: u64,
    /// Whether the meter's own `left` is the steps of one thread (a worker's draws are kept there) rather than shared by
    /// every thread of a parallel section, which draw exactly what they need.
    chunked: bool,
    exceeded: bool,
}

#[derive(Default)]
struct State {
    scope: Option<Scope>,
    depth: usize,
    names: Vec<(String, String)>,
}

impl State {
    /// Write the names of a unit entered at the next depth into that depth's buffers; answers the depth.
    fn name_unit(&mut self, trait_name: &str, event: &str) -> usize {
        let depth = self.depth;
        self.depth += 1;
        if self.names.len() <= depth {
            self.names.resize_with(depth + 1, Default::default);
        }
        let (held_trait, held_event) = &mut self.names[depth];
        held_trait.clear();
        held_trait.push_str(trait_name);
        held_event.clear();
        held_event.push_str(event);
        depth
    }
}

/// The steps a run's units have left. One unit at a time spends it; a nested unit gives back the one it interrupted when
/// it ends. Outside a unit nothing is bounded.
pub struct StepMeter {
    left: AtomicU64,
    state: Mutex<State>,
}

impl std::fmt::Debug for StepMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StepMeter").field("left", &self.left.load(Ordering::Relaxed)).finish_non_exhaustive()
    }
}

impl Default for StepMeter {
    fn default() -> Self {
        Self { left: AtomicU64::new(u64::MAX), state: Mutex::new(State::default()) }
    }
}

impl StepMeter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Back to a meter that never held a unit, its name buffers kept; for a meter nothing else holds.
    pub fn reset(&self) {
        self.left.store(u64::MAX, Ordering::Relaxed);
        let mut state = self.state.lock();
        state.scope = None;
        state.depth = 0;
    }

    /// The steps the current unit has left; `u64::MAX` outside a unit.
    #[inline]
    pub fn left(&self) -> u64 {
        self.left.load(Ordering::Relaxed)
    }

    /// Sets the steps the current unit has left back to `left`, undoing charges made since `left` was read.
    #[inline]
    pub fn restore(&self, left: u64) {
        self.left.store(left, Ordering::Relaxed);
    }

    /// One evaluated node.
    #[inline]
    pub fn step(&self) -> Result<(), OrbitalError> {
        self.charge(1)
    }

    /// `work` steps: what an operator does in one call that no node or callback counts (elements it makes, iterations).
    #[inline]
    pub fn charge(&self, work: u64) -> Result<(), OrbitalError> {
        let held = self.left.load(Ordering::Relaxed);
        if held >= work {
            self.left.store(held - work, Ordering::Relaxed);
            Ok(())
        } else {
            self.left.store(0, Ordering::Relaxed);
            self.short(work - held)
        }
    }

    #[cold]
    #[inline(never)]
    fn short(&self, need: u64) -> Result<(), OrbitalError> {
        let mut state = self.state.lock();
        let State { scope, names, .. } = &mut *state;
        let Some(scope) = scope.as_mut() else {
            self.left.store(u64::MAX, Ordering::Relaxed);
            return Ok(());
        };
        if let Some(pool) = &scope.pool {
            if scope.chunked {
                let drawn = pool.draw(need.saturating_add(DRAW));
                if drawn >= need {
                    if scope.drawn != UNKNOWN {
                        scope.drawn += drawn;
                    }
                    self.left.store(drawn - need, Ordering::Relaxed);
                    return Ok(());
                }
            } else if pool.draw(need) >= need {
                return Ok(());
            }
            pool.exceeded.store(true, Ordering::Relaxed);
        }
        scope.exceeded = true;
        let (trait_name, event) = names.get(scope.depth as usize).cloned().unwrap_or_default();
        Err(EvalError::StepBudgetExceeded { trait_name, event, budget: scope.budget }.into())
    }

    /// The steps this thread took so far, for the difference of two readings; `None` outside a unit and where other
    /// threads' steps are mixed in.
    pub(crate) fn taken(&self) -> Option<u64> {
        let state = self.state.lock();
        let scope = state.scope.as_ref()?;
        let from = match (&scope.pool, scope.chunked) {
            (None, _) => scope.budget,
            (Some(_), true) if scope.drawn != UNKNOWN => scope.drawn,
            (Some(_), _) => return None,
        };
        from.checked_sub(self.left())
    }

    /// Start a unit of `budget` steps: the step of `trait_name` handling `event`, or a render it names.
    pub fn enter(self: &Arc<Self>, budget: u64, trait_name: &str, event: &str) -> UnitSteps {
        let depth = self.state.lock().name_unit(trait_name, event);
        self.install(Scope { budget, depth: depth as u32, pool: None, drawn: 0, chunked: false, exceeded: false }, budget)
    }

    fn install(self: &Arc<Self>, scope: Scope, left: u64) -> UnitSteps {
        let (budget, depth) = (scope.budget, scope.depth as usize);
        let outer = self.state.lock().scope.replace(scope);
        let outer_left = self.left.swap(left, Ordering::Relaxed);
        UnitSteps { meter: Arc::clone(self), budget, depth, outer, outer_left }
    }

    /// Before a parallel section: this meter's steps left go to a pool its workers draw from.
    #[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
    pub(crate) fn share(&self) -> Shared {
        let mut state = self.state.lock();
        let State { scope, names, .. } = &mut *state;
        let Some(scope) = scope.as_mut() else { return Shared(None) };
        let left = self.left.swap(0, Ordering::Relaxed);
        let was_chunked = std::mem::replace(&mut scope.chunked, false);
        let (pool, owned) = match &scope.pool {
            Some(pool) => {
                pool.left.fetch_add(left, Ordering::Relaxed);
                scope.drawn = UNKNOWN;
                (Arc::clone(pool), false)
            }
            None => {
                let pool = Arc::new(Pool { left: AtomicU64::new(left), exceeded: AtomicBool::new(false) });
                scope.pool = Some(Arc::clone(&pool));
                (pool, true)
            }
        };
        let (trait_name, event) = names.get(scope.depth as usize).cloned().unwrap_or_default();
        Shared(Some(Section { pool, unit: Arc::new(UnitName { trait_name, event }), budget: scope.budget, owned, was_chunked }))
    }

    /// After a parallel section: what its workers left comes back to the unit.
    #[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
    pub(crate) fn rejoin(&self, shared: Shared) {
        let Some(Section { pool, owned, was_chunked, .. }) = shared.0 else { return };
        let mut state = self.state.lock();
        if let Some(scope) = state.scope.as_mut() {
            if pool.exceeded.load(Ordering::Relaxed) {
                scope.exceeded = true;
            }
            scope.chunked = was_chunked;
            if owned {
                scope.pool = None;
                self.left.store(pool.left.swap(0, Ordering::Relaxed), Ordering::Relaxed);
            }
        }
    }
}

/// A unit's budget on a meter while it is held; dropping it puts back the unit it interrupted, if any.
pub struct UnitSteps {
    meter: Arc<StepMeter>,
    budget: u64,
    depth: usize,
    outer: Option<Scope>,
    outer_left: u64,
}

impl UnitSteps {
    /// The steps the unit took so far; its budget once it exceeded it.
    pub fn used(&self) -> u64 {
        self.budget - self.meter.left().min(self.budget)
    }

    /// Whether an evaluation of the unit failed on its budget.
    pub fn exceeded(&self) -> bool {
        self.meter.state.lock().scope.as_ref().is_some_and(|scope| scope.exceeded)
    }

    pub fn budget(&self) -> u64 {
        self.budget
    }
}

impl Drop for UnitSteps {
    fn drop(&mut self) {
        let mut state = self.meter.state.lock();
        state.scope = self.outer.take();
        state.depth = self.depth;
        self.meter.left.store(self.outer_left, Ordering::Relaxed);
    }
}

/// The unit a parallel section's workers run under: its steps left, moved into a pool they share.
#[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) struct Shared(Option<Section>);

struct Section {
    pool: Arc<Pool>,
    unit: Arc<UnitName>,
    budget: u64,
    owned: bool,
    was_chunked: bool,
}

/// A parallel worker's meter: it draws from the section's pool, and gives what it holds back when dropped.
#[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
pub(crate) struct Worker(Arc<StepMeter>);

impl Shared {
    /// The meter a worker of this section evaluates under; `None` when the section's unit holds no budget.
    #[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
    pub(crate) fn worker(&self) -> Option<Worker> {
        let section = self.0.as_ref()?;
        let state = State {
            scope: Some(Scope { budget: section.budget, depth: 0, pool: Some(Arc::clone(&section.pool)), drawn: 0, chunked: true, exceeded: false }),
            depth: 1,
            names: vec![(section.unit.trait_name.clone(), section.unit.event.clone())],
        };
        Some(Worker(Arc::new(StepMeter { left: AtomicU64::new(0), state: Mutex::new(state) })))
    }
}

impl Worker {
    #[cfg_attr(not(all(feature = "parallel", not(target_arch = "wasm32"))), allow(dead_code))]
    pub(crate) fn meter(&self) -> &Arc<StepMeter> {
        &self.0
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let state = self.0.state.lock();
        if let Some(Scope { pool: Some(pool), exceeded, .. }) = state.scope.as_ref() {
            pool.left.fetch_add(self.0.left.load(Ordering::Relaxed), Ordering::Relaxed);
            if *exceeded {
                pool.exceeded.store(true, Ordering::Relaxed);
            }
        }
    }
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

    fn metered(mut ctx: BindingContext, meter: &Arc<StepMeter>) -> BindingContext {
        ctx.set_step_meter(Arc::clone(meter));
        ctx
    }

    fn with_items(n: i64, meter: &Arc<StepMeter>) -> BindingContext {
        let mut ctx = BindingContext::new();
        let items: Vec<i64> = (0..n).collect();
        ctx.set_payload(from_json_value(&serde_json::json!({ "items": items })).unwrap());
        metered(ctx, meter)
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
        let meter = StepMeter::new();
        let unit = meter.enter(1_000, "Counter", "GO");
        let failed = failed_on_budget(run(MAP, &with_items(5_000, &meter)));
        assert_eq!(failed, ("Counter".to_string(), "GO".to_string(), 1_000));
        assert!(unit.exceeded());
        assert_eq!(unit.used(), 1_000);
        let message = OrbitalError::Eval(EvalError::StepBudgetExceeded { trait_name: failed.0, event: failed.1, budget: failed.2 }).to_string();
        assert!(message.contains("Counter") && message.contains("GO") && message.contains("1000"), "{message}");
    }

    #[test]
    fn control_the_same_map_within_the_budget_answers() {
        let meter = StepMeter::new();
        let unit = meter.enter(1_000, "Counter", "GO");
        assert_eq!(run(MAP, &with_items(10, &meter)).unwrap(), Value::Int(10));
        assert!(!unit.exceeded());
    }

    #[test]
    fn once_exceeded_every_later_evaluation_of_the_unit_fails() {
        let meter = StepMeter::new();
        let _unit = meter.enter(1_000, "Counter", "GO");
        failed_on_budget(run(MAP, &with_items(5_000, &meter)));
        failed_on_budget(run(r#"["+", 1, 2]"#, &metered(BindingContext::new(), &meter)));
    }

    #[test]
    fn nested_callbacks_share_one_budget() {
        let nested = r#"["array/len", ["array/map", "@payload.items", ["fn", "x", ["array/len", ["array/map", "@payload.items", ["fn", "y", ["+", "@y", 1]]]]]]]"#;
        let meter = StepMeter::new();
        {
            let _unit = meter.enter(1_000, "Grid", "FILL");
            failed_on_budget(run(nested, &with_items(40, &meter)));
        }
        let _unit = meter.enter(1_000, "Grid", "FILL");
        assert_eq!(run(MAP, &with_items(40, &meter)).unwrap(), Value::Int(40), "control: one inner map fits the budget alone");
    }

    #[test]
    fn a_unit_counts_the_nodes_it_evaluates() {
        let meter = StepMeter::new();
        let unit = meter.enter(1_000_000, "Counter", "GO");
        assert_eq!(run(r#"["+", 1, 2]"#, &metered(BindingContext::new(), &meter)).unwrap(), Value::Number(3.0));
        assert_eq!(unit.used(), 3, "the call and its two literal operands");
    }

    #[test]
    fn the_budget_is_per_unit_and_a_nested_unit_gives_back_the_one_it_interrupted() {
        let meter = StepMeter::new();
        let outer = meter.enter(1_000, "Outer", "GO");
        run(MAP, &with_items(10, &meter)).unwrap();
        let before = outer.used();
        assert!(before > 0);
        {
            let inner = meter.enter(50, "Inner", "STEP");
            failed_on_budget(run(MAP, &with_items(5_000, &meter)));
            assert!(inner.exceeded());
        }
        assert_eq!(outer.used(), before, "the nested unit spent the outer unit's steps");
        assert!(!outer.exceeded());
        for _ in 0..20 {
            let unit = meter.enter(1_000, "Outer", "AGAIN");
            run(MAP, &with_items(100, &meter)).unwrap();
            assert!(!unit.exceeded());
        }
    }

    #[test]
    fn outside_a_unit_nothing_is_bounded() {
        let meter = StepMeter::new();
        assert_eq!(run(MAP, &with_items(50_000, &meter)).unwrap(), Value::Int(50_000));
        assert_eq!(run(MAP, &{
            let mut ctx = BindingContext::new();
            ctx.set_payload(from_json_value(&serde_json::json!({ "items": (0..50_000).collect::<Vec<i64>>() })).unwrap());
            ctx
        })
        .unwrap(), Value::Int(50_000), "a context with no meter is unbounded");
    }

    #[test]
    fn a_unit_held_on_this_thread_does_not_bound_another_runs_context() {
        let held = StepMeter::new();
        let unit = held.enter(10, "Held", "GO");
        failed_on_budget(run(MAP, &with_items(5_000, &held)));
        assert!(unit.exceeded());
        let other = StepMeter::new();
        let other_unit = other.enter(1_000_000, "Other", "GO");
        assert_eq!(run(MAP, &with_items(5_000, &other)).unwrap(), Value::Int(5_000), "another run's meter on the same thread is its own");
        assert!(!other_unit.exceeded());
        assert_eq!(run(MAP, &{
            let mut ctx = BindingContext::new();
            ctx.set_payload(from_json_value(&serde_json::json!({ "items": (0..5_000).collect::<Vec<i64>>() })).unwrap());
            ctx
        }).unwrap(), Value::Int(5_000), "control: a context with no meter is not bounded by the held unit");
    }

    #[test]
    fn a_parallel_map_draws_from_the_units_budget() {
        let pmap = r#"["array/len", ["array/pmap", "@payload.items", ["fn", "x", ["+", "@x", 1]]]]"#;
        let meter = StepMeter::new();
        {
            let unit = meter.enter(1_000, "Batch", "RUN");
            failed_on_budget(run(pmap, &with_items(20_000, &meter)));
            assert!(unit.exceeded());
        }
        let unit = meter.enter(100_000, "Batch", "RUN");
        assert_eq!(run(pmap, &with_items(1_000, &meter)).unwrap(), Value::Int(1_000), "control");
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
            let meter = StepMeter::new();
            let _unit = meter.enter(1_000, "Builder", "MAKE");
            failed_on_budget(run(huge, &metered(BindingContext::new(), &meter)));
        }
        for small in [
            r#"["str/repeat", "ab", 10]"#,
            r#"["str/padStart", "x", 10, "-"]"#,
            r#"["array/range", 0, 10]"#,
            r#"["grid/cells-in-radius", {"x": 0, "y": 0}, 3]"#,
            r#"["grid/line", {"x": 0, "y": 0}, {"x": 10, "y": 0}]"#,
            r#"["prob/histogram", [1, 2, 3], 4]"#,
        ] {
            let meter = StepMeter::new();
            let unit = meter.enter(1_000, "Builder", "MAKE");
            assert!(run(small, &metered(BindingContext::new(), &meter)).is_ok(), "control: {small}");
            assert!(!unit.exceeded(), "control: {small}");
        }
    }
}
