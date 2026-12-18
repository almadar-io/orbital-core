//! A literal list with no binding in it is the same value at every read: it is built once and every read shares it
//! (a compiler-substituted config list read per item was rebuilt per item, 168 MB a trait-wars paint).

use super::operators::get_operator;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::{value_map_with_capacity, ByAllocation, Shared, Value};
use std::cell::RefCell;

std::thread_local! {
    static LISTS: RefCell<ByAllocation<Vec<SExpression>, Option<Value>>> = RefCell::new(ByAllocation::default());
}

/// The value of the list `items` when nothing in it reads a binding or calls an operator other than `list`; `None`
/// for any other list, which the caller evaluates as before.
pub(crate) fn shared(items: &Shared<Vec<SExpression>>) -> Option<Value> {
    if !may_be_literal(items) {
        return None;
    }
    if let Some(kept) = LISTS.with(|lists| lists.borrow().get(items).cloned()) {
        return kept;
    }
    let value = list_value(items);
    LISTS.with(|lists| lists.borrow_mut().insert(items, value.clone()));
    value
}

/// Whether the list's head leaves it a literal: `list`, or a head the evaluator reads as data (not a string, or a
/// string that is no operator, no binding and no namespaced name).
fn may_be_literal(items: &[SExpression]) -> bool {
    match items.first() {
        None => false,
        Some(SExpression::String(head)) => {
            head.as_str() == "list"
                || !(head.starts_with('@')
                    || head.contains('/')
                    || head.as_str() == "concat"
                    || get_operator(head).is_some())
        }
        Some(_) => true,
    }
}

fn list_value(items: &[SExpression]) -> Option<Value> {
    let elements = match items.first() {
        Some(SExpression::String(head)) if head.as_str() == "list" => &items[1..],
        _ => items,
    };
    elements
        .iter()
        .map(literal_value)
        .collect::<Option<Vec<Value>>>()
        .map(Value::array)
}

fn literal_value(expr: &SExpression) -> Option<Value> {
    match expr {
        SExpression::Null => Some(Value::Null),
        SExpression::Bool(b) => Some(Value::Bool(*b)),
        SExpression::Number(n) => Some(orbital_core_base::value::literal_number(*n)),
        SExpression::String(s) if s.starts_with('@') => None,
        SExpression::String(s) => Some(Value::String(s.clone())),
        SExpression::Array(items) if items.is_empty() => Some(Value::array(Vec::new())),
        SExpression::Array(items) => {
            if may_be_literal(items) {
                list_value(items)
            } else {
                None
            }
        }
        SExpression::Object(map) => {
            let mut out = value_map_with_capacity(map.len());
            for (key, value) in map.iter() {
                out.insert(key.clone(), literal_value(value)?);
            }
            Some(Value::object(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn literal(n: usize) -> Shared<Vec<SExpression>> {
        match orbital_core_base::json_value::from_json_value(&serde_json::json!(["list", { "n": n }])).expect("a list") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        }
    }

    // G-CROSS-1219: lists built per request and dropped after it are kept only up to the memo's slack past the live ones.
    #[test]
    fn a_list_that_reads_a_binding_is_scanned_once() {
        let items = match orbital_core_base::json_value::from_json_value(&serde_json::json!(["list", { "n": 1 }, "@x"])).expect("a list") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        };
        assert_eq!(shared(&items), None);
        assert_eq!(LISTS.with(|lists| lists.borrow().get(&items).cloned()), Some(None), "the verdict is kept with the list");
        assert_eq!(shared(&items), None, "control: it still answers no value");
    }

    #[test]
    fn g_cross_1219_dropped_lists_are_held_only_up_to_a_slack_past_the_live_ones() {
        let live: Vec<_> = (0..2000).map(literal).collect();
        live.iter().for_each(|items| assert!(shared(items).is_some()));
        for n in 0..3000 {
            assert!(shared(&literal(10_000 + n)).is_some());
        }
        let held = LISTS.with(|lists| lists.borrow().len());
        assert!(held <= live.len() + orbital_core_base::value::BY_ALLOCATION_DEAD_SLACK + 1, "held {held} for {} live lists", live.len());
        assert_eq!(shared(&live[7]), list_value(&live[7]), "control: a live list keeps its value");
        assert!(LISTS.with(|lists| lists.borrow().get(&live[7]).is_some()), "control: a live list stays cached");
    }
}
