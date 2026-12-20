use crate::{compile_island, Island, Refused};
use orbital_core_base::ir::expr::OirExpr;
use orbital_core_base::ir::step::island::IslandSpec;
use orbital_core_base::ir::step::lower::{table_mode, RootLayouts};
use orbital_core_base::ir::step::lower_step_typed;
use orbital_core_base::ir::step::StepModule;
use orbital_core_base::schema::{expression_fingerprint, OrbitalSchema, SExpression};
use orbital_core_eval::lower::paired_children;
use orbital_core_eval::type_infer::StepTrace;
use orbital_core_eval::type_scope::declared_types::declared_struct_type;
use orbital_core_eval::type_scope::expr_types::step_units;

/// The islands of `schema`: each call of a guard or effect that compiles, outermost first, keyed by its source; a call
/// that does not compile is searched for the calls inside it, and a literal list is never one.
pub fn islands_of(schema: &OrbitalSchema) -> Vec<IslandSpec> {
    islands_of_units(schema, &step_units(schema))
}

/// [`islands_of`] over the typed `units` of `schema` (the whole program's, or one trait's).
pub fn islands_of_units(schema: &OrbitalSchema, units: &[(String, SExpression, OirExpr, StepTrace)]) -> Vec<IslandSpec> {
    let mut out: Vec<IslandSpec> = Vec::new();
    let mut attempt = |source: &SExpression, lowered: &OirExpr, trace: &StepTrace| spec_of(schema, source, lowered, trace);
    for (_, source, lowered, trace) in units {
        select(&mut attempt, source, lowered, trace, &mut out);
    }
    out
}

type Attempt<'a> = dyn FnMut(&SExpression, &OirExpr, &StepTrace) -> Result<IslandSpec, Refused> + 'a;

#[derive(PartialEq)]
enum Reach {
    Whole,
    Clear,
    Failed,
}

fn push_unique(out: &mut Vec<IslandSpec>, spec: IslandSpec) {
    if out.iter().all(|kept| kept.key != spec.key) {
        out.push(spec);
    }
}

fn select(attempt: &mut Attempt<'_>, source: &SExpression, lowered: &OirExpr, trace: &StepTrace, out: &mut Vec<IslandSpec>) -> Reach {
    let call_list = matches!(source, SExpression::Array(items)
        if matches!(items.first(), Some(SExpression::String(head)) if head.as_str() != "list"))
        && !matches!(lowered, OirExpr::Array { .. } | OirExpr::Object { .. });
    let mut inner: Vec<IslandSpec> = Vec::new();
    let mut blocked = false;
    for (child, lowered_child) in paired_children(source, lowered) {
        let reach = select(attempt, child, lowered_child, trace, &mut inner);
        if reach == Reach::Failed && !matches!(lowered_child, OirExpr::Lambda { .. }) {
            blocked = true;
        }
    }
    if call_list && !blocked {
        if let Ok(spec) = attempt(source, lowered, trace) {
            push_unique(out, spec);
            return Reach::Whole;
        }
    }
    for spec in inner {
        push_unique(out, spec);
    }
    if call_list || blocked {
        Reach::Failed
    } else {
        Reach::Clear
    }
}

fn spec_of(schema: &OrbitalSchema, source: &SExpression, lowered: &OirExpr, trace: &StepTrace) -> Result<IslandSpec, Refused> {
    spec_with(source, lowered, trace, &|module| compile_island_of(schema, module))
}

fn spec_with(
    source: &SExpression,
    lowered: &OirExpr,
    trace: &StepTrace,
    compile: &dyn Fn(&StepModule) -> Result<Island, Refused>,
) -> Result<IslandSpec, Refused> {
    let module = lower_step_typed(lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, trace)
        .map_err(|refusal| orbital_core_eval::evaluator::step_engine::refusal_name(&refusal))?;
    let island = compile(&module)?;
    let key = expression_fingerprint(source).map_err(|error| format!("no source key: {error}"))?;
    let SExpression::Array(items) = source else {
        return Err("not a call".to_string());
    };
    let Some(SExpression::String(head)) = items.first() else {
        return Err("not a call".to_string());
    };
    Ok(IslandSpec {
        key,
        head: head.to_string(),
        arity: items.len(),
        inputs: island.inputs,
        output: island.output,
        wasm: island.wasm,
        calls: island.calls,
        table: orbital_core_base::language::registry::operator_table_identity().ok_or("no operator table installed")?.to_string(),
    })
}

/// The island of `module` (an expression of `schema`, its values carrying the check's types).
pub fn compile_island_of(schema: &OrbitalSchema, module: &StepModule) -> Result<Island, Refused> {
    compile_island(module, &|name| {
        declared_struct_type(schema, name)
            .ok()
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_eval::lower::lower_sexpr;
    use orbital_core_eval::type_infer::trace_step_types_under;
    use orbital_core_eval::type_scope::binding_ctx::ExprReturnCtx;
    use std::collections::HashMap;

    fn call(op: &str, args: Vec<SExpression>) -> SExpression {
        let mut items = vec![SExpression::string(op)];
        items.extend(args);
        SExpression::Array(items.into())
    }

    fn num(n: f64) -> SExpression {
        SExpression::Number(n)
    }

    fn nodes(expr: &SExpression) -> usize {
        match expr {
            SExpression::Array(items) => 1 + items.iter().map(nodes).sum::<usize>(),
            _ => 0,
        }
    }

    fn try_spec(source: &SExpression, lowered: &OirExpr, trace: &StepTrace) -> Result<IslandSpec, Refused> {
        spec_with(source, lowered, trace, &|module| compile_island(module, &|_| None))
    }

    fn run(
        source: &SExpression,
        attempt: &mut Attempt<'_>,
        select_fn: &dyn Fn(&mut Attempt<'_>, &SExpression, &OirExpr, &StepTrace, &mut Vec<IslandSpec>),
    ) -> Vec<String> {
        let lowered = lower_sexpr(source).expect("lowers");
        let (entity, payload) = (HashMap::new(), HashMap::new());
        let ctx = ExprReturnCtx { entity: &entity, payload: &payload, types: None, schema: None };
        let trace = trace_step_types_under(&lowered, None, &ctx);
        let mut out = Vec::new();
        select_fn(attempt, source, &lowered, &trace, &mut out);
        out.into_iter().map(|spec| spec.key).collect()
    }

    fn new_select(attempt: &mut Attempt<'_>, source: &SExpression, lowered: &OirExpr, trace: &StepTrace, out: &mut Vec<IslandSpec>) {
        select(attempt, source, lowered, trace, out);
    }

    fn old_select(attempt: &mut Attempt<'_>, source: &SExpression, lowered: &OirExpr, trace: &StepTrace, out: &mut Vec<IslandSpec>) {
        let call_list = matches!(source, SExpression::Array(items)
            if matches!(items.first(), Some(SExpression::String(head)) if head.as_str() != "list"))
            && !matches!(lowered, OirExpr::Array { .. } | OirExpr::Object { .. });
        if call_list {
            if let Ok(spec) = attempt(source, lowered, trace) {
                if out.iter().all(|kept| kept.key != spec.key) {
                    out.push(spec);
                }
                return;
            }
        }
        for (child, lowered_child) in paired_children(source, lowered) {
            old_select(attempt, child, lowered_child, trace, out);
        }
    }

    fn deep_refusing(depth: usize) -> SExpression {
        let mut expr = call("no-such-operator", vec![num(1.0)]);
        for _ in 0..depth {
            expr = call("+", vec![expr, num(1.0)]);
        }
        expr
    }

    #[test]
    fn a_compiled_island_is_stamped_with_the_running_operator_table() {
        let source = call("+", vec![num(1.0), num(2.0)]);
        let lowered = lower_sexpr(&source).expect("lowers");
        let (entity, payload) = (HashMap::new(), HashMap::new());
        let ctx = ExprReturnCtx { entity: &entity, payload: &payload, types: None, schema: None };
        let trace = trace_step_types_under(&lowered, None, &ctx);
        let spec = try_spec(&source, &lowered, &trace).expect("compiles");
        let running = orbital_core_base::language::registry::operator_table_identity().expect("table");
        assert_eq!(spec.table, running);
    }

    #[test]
    fn a_refused_deep_tree_is_attempted_once_per_call() {
        let source = deep_refusing(30);
        let mut attempts = 0usize;
        let mut attempt = |s: &SExpression, l: &OirExpr, t: &StepTrace| {
            attempts += 1;
            try_spec(s, l, t)
        };
        run(&source, &mut attempt, &new_select);
        assert!(attempts <= nodes(&source) + 1, "{attempts} attempts for {} calls", nodes(&source));
    }

    #[test]
    fn post_order_select_keeps_the_top_down_islands() {
        let sum = |a: SExpression, b: SExpression| call("+", vec![a, b]);
        let bad = || call("no-such-operator", vec![num(1.0)]);
        let cases = vec![
            sum(num(1.0), sum(num(2.0), num(3.0))),
            sum(bad(), sum(num(2.0), num(3.0))),
            call("if", vec![SExpression::Bool(true), sum(num(1.0), num(2.0)), bad()]),
            call("*", vec![sum(num(1.0), num(2.0)), sum(num(3.0), num(4.0)), bad()]),
            call("list", vec![sum(num(1.0), num(2.0)), bad()]),
            call("and", vec![SExpression::Bool(true), call("not", vec![bad()])]),
            call("array/map", vec![call("list", vec![num(1.0)]), call("fn", vec![SExpression::string("x".to_string()), sum(SExpression::string("@x".to_string()), num(1.0))])]),
            deep_refusing(6),
        ];
        let mut selected = 0;
        for case in &cases {
            let mut a = |s: &SExpression, l: &OirExpr, t: &StepTrace| try_spec(s, l, t);
            let mut b = |s: &SExpression, l: &OirExpr, t: &StepTrace| try_spec(s, l, t);
            let old = run(case, &mut a, &old_select);
            selected += old.len();
            assert_eq!(old, run(case, &mut b, &new_select), "{case:?}");
        }
        assert!(selected > 0, "the cases must select some island, or the comparison proves nothing");
    }
}
