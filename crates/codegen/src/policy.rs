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
    for (_, source, lowered, trace) in units {
        select(schema, source, lowered, trace, &mut out);
    }
    out
}

fn select(schema: &OrbitalSchema, source: &SExpression, lowered: &OirExpr, trace: &StepTrace, out: &mut Vec<IslandSpec>) {
    let call_list = matches!(source, SExpression::Array(items)
        if matches!(items.first(), Some(SExpression::String(head)) if head.as_str() != "list"))
        && !matches!(lowered, OirExpr::Array { .. } | OirExpr::Object { .. });
    if call_list {
        if let Ok(spec) = spec_of(schema, source, lowered, trace) {
            if out.iter().all(|kept| kept.key != spec.key) {
                out.push(spec);
            }
            return;
        }
    }
    for (child, lowered_child) in paired_children(source, lowered) {
        select(schema, child, lowered_child, trace, out);
    }
}

fn spec_of(
    schema: &OrbitalSchema,
    source: &SExpression,
    lowered: &OirExpr,
    trace: &StepTrace,
) -> Result<IslandSpec, Refused> {
    let module = lower_step_typed(lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, trace)
        .map_err(|refusal| orbital_core_eval::evaluator::step_engine::refusal_name(&refusal))?;
    let island = compile_island_of(schema, &module)?;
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
