//! The `(fn …)` callbacks of `array/map` and `array/pmap` calls whose result list the check types as numbers, by the
//! schema's own allocation of the callback, so a reader holding that list finds it in O(1).

use super::expr_types::{map_callbacks, map_callbacks_of_trait};
use super::trait_scopes::GuaranteedPayloads;
use crate::evaluator::literal_list::ListKind;
use orbital_core_base::ir::OirType;
use crate::evaluator::operators::array::Callback;
use orbital_core_base::schema::{OrbitalSchema, SExpression, TraitDefinition};
use orbital_core_base::value::Shared;

/// Each literal callback list of an `array/map` / `array/pmap` call the check types `[int]` or `[number]`, with that kind.
pub fn callback_result_kinds(schema: &OrbitalSchema) -> Vec<(Shared<Vec<SExpression>>, ListKind)> {
    numeric_kinds(map_callbacks(schema))
}

/// [`callback_result_kinds`] of the one inline trait `orbital_index`/`trait_index`, typing only that trait's units.
pub fn callback_result_kinds_of_trait(
    schema: &OrbitalSchema,
    guaranteed: &GuaranteedPayloads,
    orbital_index: usize,
    trait_index: usize,
) -> Vec<(Shared<Vec<SExpression>>, ListKind)> {
    numeric_kinds(map_callbacks_of_trait(schema, guaranteed, orbital_index, trait_index))
}

/// The literal `(fn …)` list of every `array/map` / `array/pmap` call in the trait, found by reading its expressions
/// alone, with no type checking.
pub fn map_callback_lists(def: &TraitDefinition) -> Vec<Shared<Vec<SExpression>>> {
    let mut found = Vec::new();
    let machine = &def.state_machine;
    for transition in &machine.transitions {
        transition.guard.iter().chain(transition.effects.iter().flatten()).for_each(|e| collect(e, &mut found));
    }
    for tick in def.ticks.iter().flatten() {
        tick.guard.iter().chain(tick.effects.iter()).for_each(|e| collect(e, &mut found));
    }
    found
}

fn collect(expr: &SExpression, found: &mut Vec<Shared<Vec<SExpression>>>) {
    expr.walk_lists(&mut |items| found.extend(literal_map_callback(items).cloned()));
}

/// The literal `(fn …)` list of an `array/map` / `array/pmap` call written as `items`.
pub(super) fn literal_map_callback(items: &[SExpression]) -> Option<&Shared<Vec<SExpression>>> {
    if !matches!(items.first().and_then(SExpression::as_str), Some("array/map" | "array/pmap")) {
        return None;
    }
    match items.get(2) {
        Some(callback @ SExpression::Array(list)) if Callback::literal(callback).is_some() => Some(list),
        _ => None,
    }
}

fn numeric_kinds(callbacks: Vec<(Shared<Vec<SExpression>>, OirType)>) -> Vec<(Shared<Vec<SExpression>>, ListKind)> {
    callbacks
        .into_iter()
        .filter_map(|(callback, ty)| match ty {
            OirType::Array { inner } => match *inner {
                OirType::Integer => Some((callback, ListKind::Int)),
                OirType::Number => Some((callback, ListKind::Number)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    fn program(effects: serde_json::Value) -> OrbitalSchema {
        from_json_value(&serde_json::json!({
            "name": "app",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "Row", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string", "required": true },
                    { "name": "count", "type": "number", "required": true }
                ] },
                "traits": [{
                    "name": "T",
                    "linkedEntity": "Row",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO", "name": "Go" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": effects }]
                    }
                }],
                "pages": []
            }]
        }))
        .expect("program")
    }

    #[test]
    fn a_map_over_a_numeric_callback_is_found_by_the_schemas_own_list() {
        let schema = program(serde_json::json!([["let", [["xs", ["array/map", ["array/range", 0, 4], ["fn", "x", ["*", "@x", 2.5]]]]], ["set", "@entity.count", ["array/len", "@xs"]]]]));
        let found = callback_result_kinds(&schema);
        assert_eq!(found.len(), 1, "{:?}", found.iter().map(|f| f.1).collect::<Vec<_>>());
        assert_eq!(found[0].1, ListKind::Number);
        let trait_ref = &schema.orbitals[0].traits[0];
        let orbital_core_base::schema::TraitReference::Inline(t) = trait_ref else { panic!("inline") };
        let SExpression::Array(let_call) = &t.state_machine.transitions[0].effects.as_ref().expect("effects")[0] else { panic!("let") };
        let SExpression::Array(pairs) = &let_call[1] else { panic!("pairs") };
        let SExpression::Array(pair) = &pairs[0] else { panic!("pair") };
        let SExpression::Array(call) = &pair[1] else { panic!("call") };
        let SExpression::Array(fn_list) = &call[2] else { panic!("fn") };
        assert!(Shared::ptr_eq(&found[0].0, fn_list));
    }

    #[test]
    fn a_string_callback_and_a_non_literal_callback_have_no_entry() {
        let strings = program(serde_json::json!([["let", [["xs", ["array/map", ["array/range", 0, 4], ["fn", "x", ["str/concat", "a", "b"]]]]], ["set", "@entity.count", ["array/len", "@xs"]]]]));
        assert!(callback_result_kinds(&strings).is_empty());
        let dynamic = program(serde_json::json!([["let", [["f", ["fn", "x", ["*", "@x", 2.5]]], ["xs", ["array/map", ["array/range", 0, 4], "@f"]]], ["set", "@entity.count", ["array/len", "@xs"]]]]));
        assert!(callback_result_kinds(&dynamic).is_empty());
    }
}
