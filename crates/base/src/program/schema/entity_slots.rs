//! The one position rule for "this expression node names an entity at exactly this spot", as read-only addresses.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::persist_batch::{is_op_tuple, BATCH_ACTIONS};
use crate::schema::sexpr::SExpression;
use crate::value::Shared;

/// The address of one entity-name string below a node: the child indices that lead to it, and whether the name is the
/// part of an `@Name.suffix` token after `@` up to the first `.` (otherwise the whole string is the name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotSite {
    pub path: Vec<usize>,
    pub prefixed: bool,
}

impl SlotSite {
    /// The entity name this site holds in `root`; `None` when `root` has no string at the path.
    pub fn name<'a>(&self, root: &'a SExpression) -> Option<&'a str> {
        let mut node = root;
        for &i in &self.path {
            node = match node {
                SExpression::Array(items) => items.get(i)?,
                _ => return None,
            };
        }
        let text = node.as_str()?;
        if !self.prefixed {
            return Some(text);
        }
        let rest = text.strip_prefix('@')?;
        Some(&rest[..rest.find('.').unwrap_or(rest.len())])
    }
}

/// The string node at `path` below `expr`, writable.
pub fn slot_mut<'a>(expr: &'a mut SExpression, path: &[usize]) -> Option<&'a mut Shared<String>> {
    let mut node = expr;
    for &i in path {
        node = match node {
            SExpression::Array(items) => items.get_mut(i)?,
            _ => return None,
        };
    }
    match node {
        SExpression::String(s) => Some(s),
        _ => None,
    }
}

/// Every entity-name slot at `expr` itself, in the order a rename applies them: the `@EntityName[.path]` binding root,
/// `["fetch", Name, ..]`, `["entity/relations", Name]`, `["persist", create|upsert|update|delete, Name, ..]`, and the
/// entity of each op tuple a `["persist", "batch", <ops>]` writes out (literal tuples, an `array/map` lambda's tuple,
/// combined lists, through `let`/`if`/`do`, or built in the bindings of an enclosing `let`). Never recurses into
/// children for other slots: callers walk the tree themselves.
pub fn entity_slot_sites(expr: &SExpression) -> Vec<SlotSite> {
    let mut out = Vec::new();
    match expr {
        SExpression::String(s) => {
            if s.starts_with('@') {
                out.push(SlotSite { path: Vec::new(), prefixed: true });
            }
        }
        SExpression::Array(items) => {
            if let Some(SExpression::String(op)) = items.first() {
                match op.as_str() {
                    "fetch" | "entity/relations" => {
                        if matches!(items.get(1), Some(SExpression::String(_))) {
                            out.push(SlotSite { path: vec![1], prefixed: false });
                        }
                    }
                    "let" => let_bound_batch_sites(items, &mut out),
                    "persist" if matches!(items.get(1), Some(SExpression::String(a)) if a == "batch") => {
                        if let Some(ops) = items.get(2) {
                            batch_op_sites(ops, true, &mut vec![2], &mut out, &mut Vec::new());
                        }
                    }
                    "persist" => {
                        let is_single_record = matches!(
                            items.get(1),
                            Some(SExpression::String(action))
                                if matches!(action.as_str(), "create" | "upsert" | "update" | "delete")
                        );
                        if is_single_record && matches!(items.get(2), Some(SExpression::String(_))) {
                            out.push(SlotSite { path: vec![2], prefixed: false });
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
}

/// A binding name a batch's ops are built from, and whether it holds a list of op tuples (`true`) or one tuple.
type BindingUse = (String, bool);

fn head(items: &[SExpression]) -> Option<&str> {
    match items.first() {
        Some(SExpression::String(h)) => Some(h.as_str()),
        _ => None,
    }
}

fn is_action(e: Option<&SExpression>) -> bool {
    matches!(e, Some(SExpression::String(a)) if BATCH_ACTIONS.contains(&a.as_str()))
}

fn wrapped_indices(items: &[SExpression]) -> Vec<usize> {
    match head(items) {
        Some("let") | Some("do") => items.len().checked_sub(1).into_iter().collect(),
        Some("if") => (2..items.len()).collect(),
        _ => Vec::new(),
    }
}

fn yields_tuple(e: &SExpression) -> bool {
    match e {
        SExpression::String(_) => true,
        SExpression::Array(items) => {
            let list_tuple = head(items) == Some("list") && is_action(items.get(1));
            if list_tuple || is_op_tuple(e) {
                return true;
            }
            wrapped_indices(items).into_iter().any(|i| yields_tuple(&items[i]))
        }
        _ => false,
    }
}

fn binding(s: &str, is_list: bool, uses: &mut Vec<BindingUse>) {
    if let Some(name) = s.strip_prefix('@').filter(|n| !n.is_empty() && !n.contains('.')) {
        uses.push((name.to_string(), is_list));
    }
}

fn site(path: &[usize], last: usize, out: &mut Vec<SlotSite>) {
    let mut full = path.to_vec();
    full.push(last);
    out.push(SlotSite { path: full, prefixed: false });
}

fn tuple_sites(t: &SExpression, path: &mut Vec<usize>, out: &mut Vec<SlotSite>, uses: &mut Vec<BindingUse>) {
    if let SExpression::String(s) = t {
        binding(s.as_str(), false, uses);
        return;
    }
    let SExpression::Array(items) = t else {
        return;
    };
    if head(items) == Some("list") && is_action(items.get(1)) {
        if matches!(items.get(2), Some(SExpression::String(_))) {
            site(path, 2, out);
        }
        return;
    }
    if is_op_tuple(t) {
        if matches!(items.get(1), Some(SExpression::String(_))) {
            site(path, 1, out);
        }
        return;
    }
    for i in wrapped_indices(items) {
        path.push(i);
        tuple_sites(&items[i], path, out, uses);
        path.pop();
    }
}

fn list_sites(ops: &SExpression, path: &mut Vec<usize>, out: &mut Vec<SlotSite>, uses: &mut Vec<BindingUse>) {
    if let SExpression::String(s) = ops {
        binding(s.as_str(), true, uses);
        return;
    }
    let SExpression::Array(items) = ops else {
        return;
    };
    let child = |i: usize, as_list: bool, path: &mut Vec<usize>, out: &mut Vec<SlotSite>, uses: &mut Vec<BindingUse>| {
        path.push(i);
        if as_list {
            list_sites(&items[i], path, out, uses);
        } else {
            tuple_sites(&items[i], path, out, uses);
        }
        path.pop();
    };
    match head(items) {
        Some("array/map") if items.len() == 3 => {
            if let SExpression::Array(lambda) = &items[2] {
                if head(lambda) == Some("fn") && lambda.len() >= 3 {
                    let last = lambda.len() - 1;
                    if !matches!(lambda[last], SExpression::String(_)) {
                        path.push(2);
                        path.push(last);
                        tuple_sites(&lambda[last], path, out, uses);
                        path.pop();
                        path.pop();
                    }
                }
            }
        }
        Some("list") if is_action(items.get(1)) => {}
        Some("list") => (1..items.len()).for_each(|i| child(i, false, path, out, uses)),
        Some("array/concat") | Some("array/flatten") => (1..items.len()).for_each(|i| child(i, true, path, out, uses)),
        Some("array/filter") | Some("array/take") if items.len() == 3 => child(1, true, path, out, uses),
        Some("array/prepend") | Some("array/append") if items.len() == 3 => {
            child(1, true, path, out, uses);
            child(2, false, path, out, uses);
        }
        Some("let") | Some("do") | Some("if") => {
            for i in wrapped_indices(items) {
                child(i, true, path, out, uses);
            }
        }
        Some(_) => {}
        None => (0..items.len()).for_each(|i| child(i, !yields_tuple(&items[i]), path, out, uses)),
    }
}

fn batch_op_sites(
    ops: &SExpression,
    is_list: bool,
    path: &mut Vec<usize>,
    out: &mut Vec<SlotSite>,
    uses: &mut Vec<BindingUse>,
) {
    if is_list {
        list_sites(ops, path, out, uses);
    } else {
        tuple_sites(ops, path, out, uses);
    }
}

/// The binding names (and roles) every `persist batch` inside `expr` builds its ops from.
fn batch_binding_uses(expr: &SExpression, uses: &mut Vec<BindingUse>) {
    match expr {
        SExpression::Array(items) => {
            let is_batch = matches!(items.first(), Some(SExpression::String(p)) if p == "persist")
                && matches!(items.get(1), Some(SExpression::String(a)) if a == "batch");
            if let (true, Some(ops)) = (is_batch, items.get(2)) {
                batch_op_sites(ops, true, &mut Vec::new(), &mut Vec::new(), uses);
            }
            items.iter().for_each(|item| batch_binding_uses(item, uses));
        }
        SExpression::Object(map) => map.values().for_each(|v| batch_binding_uses(v, uses)),
        _ => {}
    }
}

/// `["let", [[name, value], ..], body..]`: a batch in the body that reads its ops from a binding names its entities in
/// that binding's value, directly or through earlier bindings it is built from.
fn let_bound_batch_sites(items: &[SExpression], out: &mut Vec<SlotSite>) {
    if items.len() < 3 {
        return;
    }
    let mut wanted: Vec<BindingUse> = Vec::new();
    items[2..].iter().for_each(|b| batch_binding_uses(b, &mut wanted));
    let SExpression::Array(bindings) = &items[1] else {
        return;
    };
    let mut visited: Vec<BindingUse> = Vec::new();
    while let Some(next) = wanted.iter().find(|u| !visited.contains(u)).cloned() {
        visited.push(next.clone());
        let (name, is_list) = next;
        for (index, pair) in bindings.iter().enumerate() {
            let SExpression::Array(pair) = pair else {
                continue;
            };
            if !matches!(pair.first(), Some(SExpression::String(n)) if n.as_str() == name) {
                continue;
            }
            if let Some(value) = pair.get(1) {
                let mut inner = Vec::new();
                batch_op_sites(value, is_list, &mut vec![1, index, 1], out, &mut inner);
                wanted.extend(inner);
            }
        }
    }
}
