//! A literal list with no binding in it is the same value at every read: it is built once and every read shares it
//! (a compiler-substituted config list read per item was rebuilt per item, 168 MB a trait-wars paint).

use super::operators::get_operator;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::{value_map_with_capacity, Shared, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Weak;

/// `source` is `None` for a frozen list, which lives forever.
struct Entry {
    source: Option<Weak<Vec<SExpression>>>,
    value: Value,
}

#[derive(Default)]
struct Lists {
    by_source: HashMap<usize, Entry>,
    kept_at_sweep: usize,
}

std::thread_local! {
    static LISTS: RefCell<Lists> = RefCell::new(Lists::default());
}

/// The value of the list `items` when nothing in it reads a binding or calls an operator other than `list`; `None`
/// for any other list, which the caller evaluates as before.
pub(crate) fn shared(items: &Shared<Vec<SExpression>>) -> Option<Value> {
    if !may_be_literal(items) {
        return None;
    }
    let key = Shared::as_ptr(items) as usize;
    let kept = LISTS.with(|lists| {
        let lists = lists.borrow();
        lists.by_source.get(&key).and_then(|entry| {
            let same = match &entry.source {
                Some(source) => std::ptr::eq(std::sync::Arc::as_ptr(&source.upgrade()?), Shared::as_ptr(items)),
                None => true,
            };
            same.then(|| entry.value.clone())
        })
    });
    if kept.is_some() {
        return kept;
    }
    let value = list_value(items)?;
    LISTS.with(|lists| {
        let mut lists = lists.borrow_mut();
        if lists.by_source.len() >= 2 * lists.kept_at_sweep.max(64) {
            lists
                .by_source
                .retain(|_, entry| entry.source.as_ref().is_none_or(|source| source.strong_count() > 0));
            lists.kept_at_sweep = lists.by_source.len();
        }
        lists.by_source.insert(
            key,
            Entry {
                source: Shared::downgrade(items),
                value: value.clone(),
            },
        );
    });
    Some(value)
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
