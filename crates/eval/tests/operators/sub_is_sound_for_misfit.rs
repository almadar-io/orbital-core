//! The static relation is sound against the kernel's run-time check (Track T, I1): when the checked relation
//! (`checked_sub_with_named`, an assignment whose declaration supplies no run-time conversion or check) admits one, no value of `S` misfits `D` at the check every payload and row meets (`misfit_of_declared`). Each type
//! of the lattice below carries witnesses, values that belong to it; a pair the relation admits whose witness the
//! kernel refuses is a program `orb validate` passes and the kernel then refuses.

use orbital_core_base::ir::types::{OirField, OirType};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::type_compat::checked_sub_with_named;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::operators::arg_types::misfit_of_declared;
use serde_json::json;
use std::collections::BTreeMap;

fn v(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn field(name: &str, ty: OirType, required: bool) -> OirField {
    let mut field = OirField::new(name, ty);
    field.required = required;
    field
}

fn record(fields: Vec<OirField>) -> OirType {
    OirType::Struct { fields: fields.into(), additional: None }
}

fn scalars() -> Vec<OirType> {
    vec![
        OirType::String,
        OirType::Number,
        OirType::Integer,
        OirType::Boolean,
        OirType::Date,
        OirType::DateTime,
        OirType::Instant,
        OirType::Email,
        OirType::Money,
        OirType::Bytes,
        OirType::Enum { name: "\"active\" | \"inactive\"".to_string() },
        OirType::Enum { name: "\"online\" | \"away\"".to_string() },
    ]
}

/// The lattice: each scalar, its optional, a list of it and of its optional, and the record shapes whose member
/// presence and nullability a payload declaration can spell (`f`, `f!`, `f?`, `f?!`).
fn lattice() -> Vec<OirType> {
    let mut types = Vec::new();
    for scalar in scalars() {
        types.push(scalar.clone());
        types.push(OirType::optional(scalar.clone()));
        types.push(OirType::array(scalar.clone()));
        types.push(OirType::array(OirType::optional(scalar.clone())));
        types.push(OirType::Map { key: Box::new(OirType::String), value: Box::new(scalar.clone()) });
    }
    for member in [OirType::String, OirType::Enum { name: "\"active\" | \"inactive\"".to_string() }] {
        types.push(record(vec![field("a", member.clone(), true)]));
        types.push(record(vec![field("a", member.clone(), false)]));
        types.push(record(vec![field("a", OirType::optional(member.clone()), false)]));
        types.push(record(vec![field("a", OirType::optional(member.clone()), true)]));
        types.push(record(vec![field("value", record(vec![field("a", member.clone(), true)]), true)]));
        types.push(record(vec![field("value", record(vec![field("a", OirType::optional(member.clone()), false)]), true)]));
    }
    types
}

/// Values of `ty` as the kernel holds them at run time: a member declared without `!` may be absent, one typed `T?`
/// may be null.
fn witnesses(ty: &OirType) -> Vec<Value> {
    match ty {
        OirType::String => vec![v(json!("s"))],
        OirType::Number => vec![v(json!(1.5))],
        OirType::Integer => vec![Value::Int(2)],
        OirType::Money => vec![v(json!(3.25))],
        OirType::Boolean => vec![v(json!(true))],
        OirType::Date => vec![v(json!("2026-12-04"))],
        OirType::DateTime | OirType::Instant => vec![v(json!("2026-12-04T10:00:00.000Z"))],
        OirType::Email => vec![v(json!("a@b.co"))],
        OirType::Bytes => vec![v(json!("aGk="))],
        OirType::Enum { name } => orbital_core_base::type_compat::decode_literal_union(name)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(Value::string)
            .collect(),
        OirType::Optional { inner } => {
            let mut values = vec![Value::Null];
            values.extend(witnesses(inner));
            values
        }
        OirType::Array { inner } => {
            let mut values = vec![v(json!([]))];
            values.extend(witnesses(inner).into_iter().map(|item| Value::array(vec![item])));
            values
        }
        OirType::Map { value, .. } => {
            let mut values = vec![v(json!({}))];
            values.extend(witnesses(value).into_iter().map(|item| {
                let mut map = orbital_core_base::value::ValueMap::new();
                map.insert("k".to_string().into(), item);
                Value::object(map)
            }));
            values
        }
        OirType::Struct { fields, .. } => {
            let mut values = vec![orbital_core_base::value::ValueMap::new()];
            for member in fields.iter() {
                let mut next = Vec::new();
                for partial in &values {
                    if !member.required {
                        next.push(partial.clone());
                    }
                    for item in witnesses(&member.field_type) {
                        let mut with = partial.clone();
                        with.insert(member.name.clone().into(), item);
                        next.push(with);
                    }
                }
                values = next;
            }
            values.into_iter().map(Value::object).collect()
        }
        other => panic!("no witnesses for {other:?}"),
    }
}

fn checked(src: &OirType, dst: &OirType) -> Option<orbital_core_base::type_compat::Coercion> {
    checked_sub_with_named(src, dst, &|_| None)
}

fn describe(ty: &OirType) -> String {
    serde_json::to_string(ty).unwrap_or_else(|_| format!("{ty:?}"))
}

#[test]
fn every_assignment_the_relation_admits_is_admitted_by_the_kernels_check() {
    let named = BTreeMap::new();
    let types = lattice();
    let mut unsound = Vec::new();
    for src in &types {
        for dst in &types {
            if checked(src, dst).is_none() {
                continue;
            }
            for witness in witnesses(src) {
                if let Some((path, actual)) = misfit_of_declared(&witness, dst, &named) {
                    unsound.push(format!("{} ⊑ {}: {witness:?} misfits at `{path}` ({actual})", describe(src), describe(dst)));
                    break;
                }
            }
        }
    }
    assert!(unsound.is_empty(), "{} unsound pairs:\n{}", unsound.len(), unsound.join("\n"));
}

#[test]
fn control_a_pair_the_kernel_refuses_is_refused_by_the_relation() {
    let src = OirType::optional(OirType::String);
    assert!(checked(&src, &OirType::String).is_none(), "`string?` into `string` needs a presence check");
    let named = BTreeMap::new();
    assert!(misfit_of_declared(&Value::Null, &OirType::String, &named).is_some(), "the kernel refuses null at `string`");
}
