//! The one position rule for "this expression node names an entity at exactly this spot", as read-only addresses.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;
use std::collections::BTreeSet;

use crate::effect_types::{parse_effect, Effect};
use crate::persist_batch::{batch_declared_targets, batch_touched_ops, is_op_tuple, BATCH_ACTIONS};
use crate::schema::sexpr::SExpression;
use crate::value::{Shared, Value};

/// How a step reaches an entity: a `persist`, a `fetch`, the row a keyed delivery makes and drops, an `@Entity`
/// binding, `persist/read-named`, `store/sample`, or `entity/relations` (which reads the declaration, no row).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccessVia {
    Persist,
    Keyed,
    Fetch,
    Binding,
    ReadNamed,
    Sample,
    Relations,
}

impl AccessVia {
    pub fn as_str(self) -> &'static str {
        match self {
            AccessVia::Persist => "persist",
            AccessVia::Keyed => "keyed",
            AccessVia::Fetch => "fetch",
            AccessVia::Binding => "binding",
            AccessVia::ReadNamed => "read-named",
            AccessVia::Sample => "sample",
            AccessVia::Relations => "relations",
        }
    }
}

/// The entity, or op, of an access only the run can name.
pub const UNKNOWN_ACCESS: &str = "unknown";

/// One read or write an expression may perform; `op` is `create`, `update`, `delete`, `read` or [`UNKNOWN_ACCESS`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntityAccess {
    pub op: &'static str,
    pub entity: String,
    pub via: AccessVia,
}

fn access(out: &mut BTreeSet<EntityAccess>, action: &str, entity: &str, via: AccessVia) {
    let entity = if entity.starts_with('@') { UNKNOWN_ACCESS } else { entity };
    let ops: &[&'static str] = match action {
        "create" => &["create"],
        "update" => &["update"],
        "delete" => &["delete"],
        "upsert" => &["create", "update"],
        "read" => &["read"],
        UNKNOWN_ACCESS => &[UNKNOWN_ACCESS],
        _ => &[],
    };
    out.extend(ops.iter().map(|op| EntityAccess { op, entity: entity.to_string(), via }));
}

/// Every access written anywhere in `expr`. `fetch_name` answers the entity an `entityName:` names when the text
/// alone does; an access only the run can name is listed as [`UNKNOWN_ACCESS`]. Every `@Name` token is listed, its
/// `Name` unchecked: the caller keeps the declared entities.
pub fn entity_accesses(expr: &SExpression, fetch_name: &dyn Fn(&Value) -> Option<String>, out: &mut BTreeSet<EntityAccess>) {
    let items = match expr {
        SExpression::Array(items) => items,
        SExpression::Object(fields) => {
            fields.values().for_each(|value| entity_accesses(value, fetch_name, out));
            return;
        }
        SExpression::String(text) => {
            if let Some(rest) = text.strip_prefix('@') {
                let name = rest.split('.').next().unwrap_or(rest);
                access(out, "read", name, AccessVia::Binding);
            }
            return;
        }
        _ => return,
    };
    let word = |at: usize| items.get(at).and_then(SExpression::as_str);
    let option = |at: usize, key: &str| match items.get(at) {
        Some(SExpression::Object(fields)) => fields.get(key),
        _ => None,
    };
    let named = |name: Option<&str>| name.unwrap_or(UNKNOWN_ACCESS).to_string();
    match head(items) {
        Some("fetch") => match parse_effect(expr) {
            Ok(Some(Effect::Fetch { entity_type, entity_name, .. })) => {
                let entity = match entity_name {
                    Some(name) => fetch_name(&name).unwrap_or_else(|| UNKNOWN_ACCESS.to_string()),
                    None => entity_type,
                };
                access(out, "read", &entity, AccessVia::Fetch);
            }
            Ok(_) => {}
            Err(_) => access(out, "read", UNKNOWN_ACCESS, AccessVia::Fetch),
        },
        Some("persist") if word(1) == Some("batch") => batch_accesses(items, out),
        Some("persist") => {
            if let (Some(action), Some(entity)) = (word(1), word(2)) {
                access(out, action, entity, AccessVia::Persist);
            }
        }
        Some("entity/relations") => access(out, "read", &named(word(1)), AccessVia::Relations),
        // A guest's rows are another program's.
        Some("persist/read-named") if option(2, "guest").is_none() => access(out, "read", &named(word(1)), AccessVia::ReadNamed),
        Some("store/sample") if option(1, "guest").is_none() => {
            let entity = named(option(1, "entity").and_then(SExpression::as_str));
            access(out, "read", &entity, AccessVia::Sample);
        }
        _ => {}
    }
    items.iter().for_each(|item| entity_accesses(item, fetch_name, out));
}

/// What a `["persist", "batch", <ops>, options?]` writes: the ops' own actions and entities, else the `targets` the
/// run refuses to write outside of, with the op unknown, else both unknown.
fn batch_accesses(items: &[SExpression], out: &mut BTreeSet<EntityAccess>) {
    let Some(ops) = items.get(2) else { return };
    if let Some(touched) = batch_touched_ops(ops) {
        touched.into_iter().for_each(|(action, entity)| access(out, action, entity, AccessVia::Persist));
        return;
    }
    match batch_declared_targets(&items[1..]) {
        Some(targets) => targets.into_iter().for_each(|entity| access(out, UNKNOWN_ACCESS, entity, AccessVia::Persist)),
        None => access(out, UNKNOWN_ACCESS, UNKNOWN_ACCESS, AccessVia::Persist),
    }
}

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
