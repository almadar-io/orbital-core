//! `row/matches` and `row/fits`. `row/matches`: whether a row satisfies a typed `RowPredicate`, decided by the kernel's one predicate evaluator
//! (`RowPredicate::matches`, the evaluator every store and `compile_predicate`'s output run through).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::row_set::RowPredicate;
use orbital_core_base::ir::types::field_shape;
use orbital_core_base::schema::types::{
    EntityDefinition, EntityRef, FieldDefinition, FieldType, OrbitalSchema, Persistence, FRAMEWORK_STAMPED_FIELDS,
};
use orbital_core_base::type_compat::{field_declarations_disagree, sub};

/// row/matches - `(row/matches pred row)`: `true` when `row` satisfies `pred`. An absent operand is an absent result; a value that is not a `RowPredicate` is an error.
pub struct RowMatchesOp;
impl StrictOperator for RowMatchesOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "row/matches", == 2);
        let pred = args[0];
        let row = args[1];
        if pred.is_null() || row.is_null() {
            return Ok(Value::Null);
        }
        if !matches!(row, Value::Object(_)) {
            return Err(OrbitalError::Eval(EvalError::TypeMismatch {
                expected: "Row".into(),
                actual: row.type_name().into(),
            }));
        }
        let pred = orbital_core_base::json_value::from_json_value::<RowPredicate>(&value_to_json(pred)).map_err(|e| {
            EvalError::InvalidArgument(format!("row/matches: not a RowPredicate: {e}"))
        })?;
        Ok(Value::Bool(pred.matches(row)))
    }
}

/// row/fits - `(row/fits stored declared)`: whether the persistent entities of the program text `declared` still fit
/// the rows kept under the program text `stored` (the program the store was written under), decided once in the kernel.
/// The answer is `{ fits, misfits: [{ entity, field, reason, stored, declared }] }`. A misfit is a stored required field
/// the declaration dropped (`removed`), a field whose stored type is not statically assignable to the declared one, so a
/// stored value may not fit it (`retyped`; a widening such as int to number is not one), or a required field with no
/// default the stored rows cannot hold (`added`). An entity absent on either side, or not persistent on both, is not
/// compared. `changed: [{ entity, field, from, to }]` lists every field of a persistent entity on both sides whose declared type or
/// values changed, misfit or not (`from` and `to` the two declarations as JSON text). An absent operand is an absent result; text that is not a program answers null.
pub struct RowFitsOp;
impl StrictOperator for RowFitsOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "row/fits", == 2);
        if args[0].is_null() || args[1].is_null() {
            return Ok(Value::Null);
        }
        let Some(stored) = program_entities(args[0], "stored")? else { return Ok(Value::Null) };
        let Some(declared) = program_entities(args[1], "declared")? else { return Ok(Value::Null) };
        let misfits = store_misfits(&stored, &declared)?;
        let changed = changed_fields(&stored, &declared)?;
        let answer = serde_json::json!({ "fits": misfits.is_empty(), "misfits": misfits, "changed": changed });
        from_json_value::<Value>(&answer).map_err(|e| EvalError::InvalidArgument(format!("row/fits: {e}")).into())
    }
}

fn program_entities(value: &Value, which: &str) -> Result<Option<Vec<EntityDefinition>>, OrbitalError> {
    let Value::String(text) = value else {
        return Err(OrbitalError::Eval(EvalError::TypeMismatch {
            expected: "string".into(),
            actual: value.type_name().into(),
        }));
    };
    let program = match orbital_core_base::json_value::program_from_json::<OrbitalSchema>(text.as_bytes()) {
        Ok(program) => program,
        Err(e) => {
            tracing::warn!("row/fits: the {which} text is not a program: {e}");
            return Ok(None);
        }
    };
    Ok(Some(program
        .orbitals
        .into_iter()
        .filter_map(|orbital| match orbital.entity {
            EntityRef::Inline(entity) => Some(entity),
            _ => None,
        })
        .collect()))
}

fn field_named<'a>(entity: &'a EntityDefinition, name: &str) -> Option<&'a FieldDefinition> {
    entity.fields.iter().find(|field| field.name.as_deref() == Some(name))
}

fn field_shape_text(field: &FieldDefinition) -> Result<String, OrbitalError> {
    serde_json::to_value(field)
        .map(|json| json.to_string())
        .map_err(|e| EvalError::InvalidArgument(format!("row/fits: {e}")).into())
}

fn may_not_fit(was: &FieldDefinition, now: &FieldDefinition) -> bool {
    match (field_shape(was), field_shape(now)) {
        (Ok(src), Ok(dst)) => !sub(&src, &dst).is_some_and(|coercion| coercion.is_static()),
        _ => field_declarations_disagree(was, now).is_some(),
    }
}

fn type_and_values(field: &FieldDefinition) -> (&FieldType, &Option<Vec<String>>) {
    (&field.field_type, &field.values)
}

fn changed_fields(
    stored: &[EntityDefinition],
    declared: &[EntityDefinition],
) -> Result<Vec<serde_json::Value>, OrbitalError> {
    let persistent = |entity: &EntityDefinition| entity.persistence == Some(Persistence::Persistent);
    let mut changed = Vec::new();
    for next in declared.iter().filter(|entity| persistent(entity)) {
        let Some(old) = stored.iter().find(|entity| entity.name == next.name && persistent(entity)) else {
            continue;
        };
        for now in next.fields.iter() {
            let Some(name) = now.name.as_deref() else { continue };
            let Some(was) = field_named(old, name) else { continue };
            if type_and_values(was) != type_and_values(now) {
                changed.push(serde_json::json!({
                    "entity": next.name,
                    "field": name,
                    "from": field_shape_text(was)?,
                    "to": field_shape_text(now)?,
                }));
            }
        }
    }
    Ok(changed)
}

fn store_misfits(
    stored: &[EntityDefinition],
    declared: &[EntityDefinition],
) -> Result<Vec<serde_json::Value>, OrbitalError> {
    let persistent = |entity: &EntityDefinition| entity.persistence == Some(Persistence::Persistent);
    let mut misfits = Vec::new();
    for next in declared.iter().filter(|entity| persistent(entity)) {
        let Some(old) = stored.iter().find(|entity| entity.name == next.name && persistent(entity)) else {
            continue;
        };
        let mut misfit = |field: &str,
                          reason: &str,
                          was: Option<&FieldDefinition>,
                          now: Option<&FieldDefinition>|
         -> Result<(), OrbitalError> {
            misfits.push(serde_json::json!({
                "entity": next.name,
                "field": field,
                "reason": reason,
                "stored": was.map(field_shape_text).transpose()?,
                "declared": now.map(field_shape_text).transpose()?,
            }));
            Ok(())
        };
        for was in old.fields.iter() {
            let Some(name) = was.name.as_deref() else { continue };
            match field_named(next, name) {
                None => {
                    let stamped = FRAMEWORK_STAMPED_FIELDS.contains(&name) || was.intrinsic == Some(true);
                    if was.required == Some(true) && !stamped {
                        misfit(name, "removed", Some(was), None)?;
                    }
                }
                Some(now) => {
                    if may_not_fit(was, now) {
                        misfit(name, "retyped", Some(was), Some(now))?;
                    }
                }
            }
        }
        for name in next.required_create_field_names() {
            if field_named(old, &name).is_none() {
                misfit(&name, "added", None, field_named(next, &name))?;
            }
        }
    }
    Ok(misfits)
}
