//! `persist batch`: one effect that writes many rows.
//!
//! IR: `["persist", "batch", <ops>, { "emit": … }?]`. `<ops>` evaluates to an
//! array whose elements are `["create", E, data]`, `["update", E, id, data]`,
//! `["delete", E, id]` or `["upsert", E, data]`. This module is the one place that reads the STATIC shape
//! of that argument: which op tuples are written out literally, and so which
//! entities the batch is known to touch. Placement, validation and codegen all
//! ask here.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::runs_on::Residence;
use crate::schema::sexpr::SExpression;

/// The four op actions a batch element may carry.
pub const BATCH_ACTIONS: [&str; 4] = ["create", "update", "delete", "upsert"];

/// Element count (head included) an op tuple of `action` must have, or `None`
/// for an unknown action.
pub fn batch_op_arity(action: &str) -> Option<usize> {
    match action {
        "create" | "delete" | "upsert" => Some(3),
        "update" => Some(4),
        _ => None,
    }
}

/// How the `<ops>` argument is written.
#[derive(Debug, Clone, PartialEq)]
pub enum BatchOps<'a> {
    /// A literal list, each element authored in place (a well-formed element is an op tuple).
    Literal(&'a [SExpression]),
    /// `(array/map <coll> (fn r <tuple>))` whose lambda body is one op tuple.
    Mapped(&'a [SExpression]),
    /// Any other expression: only its array-ness is checkable.
    Expression,
}

/// An array's items, a `(list …)` data marker looked through.
fn as_items(expr: &SExpression) -> Option<&[SExpression]> {
    match expr {
        SExpression::Array(items) => Some(crate::schema::sexpr::strip_literal_list_marker(items)),
        _ => None,
    }
}

/// The items of an op tuple (an array whose head is a batch action), or `None` for an expression.
pub fn op_tuple(expr: &SExpression) -> Option<&[SExpression]> {
    as_items(expr).filter(|items| items.first().and_then(|h| h.as_str()).is_some_and(|h| BATCH_ACTIONS.contains(&h)))
}

/// An array whose head is a batch action is an op tuple, not an expression.
pub fn is_op_tuple(expr: &SExpression) -> bool {
    op_tuple(expr).is_some()
}

/// The lambda body of `["fn", <params>, <body>]`.
pub fn lambda_body(expr: &SExpression) -> Option<&SExpression> {
    let items = as_items(expr)?;
    match items.first()?.as_str()? {
        "fn" if items.len() >= 3 => items.last(),
        _ => None,
    }
}

/// Read the static shape of a batch's `<ops>` argument.
pub fn classify_ops(ops: &SExpression) -> BatchOps<'_> {
    let Some(items) = as_items(ops) else {
        return BatchOps::Expression;
    };
    match items.first() {
        None => BatchOps::Literal(items),
        Some(SExpression::String(head)) if head == "list" => BatchOps::Literal(&items[1..]),
        Some(SExpression::String(_)) => match mapped_body(ops) {
            Some(body) if is_op_tuple(body) => BatchOps::Mapped(as_items(body).unwrap_or_default()),
            _ => BatchOps::Expression,
        },
        Some(_) => BatchOps::Literal(items),
    }
}

/// The lambda body of `(array/map <coll> <lambda>)`: what each element becomes.
/// `Some` for any such call, whether or not the body is a recognised op tuple.
pub fn mapped_body(ops: &SExpression) -> Option<&SExpression> {
    let items = as_items(ops)?;
    match items.first()?.as_str()? {
        "array/map" if items.len() == 3 => lambda_body(&items[2]),
        _ => None,
    }
}

/// The entity a statically-readable op tuple names (a literal, never a binding).
pub fn op_entity(tuple: &[SExpression]) -> Option<&str> {
    tuple
        .get(1)
        .and_then(|e| e.as_str())
        .filter(|e| !e.starts_with('@'))
}

/// One batch operation read once: its action, the literal entity it names (`None` for a binding or an absent
/// one) and the row it carries (`None` for `delete`). Every reader of a batch's ops goes through this value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatchOp<'a> {
    pub action: &'a str,
    pub entity: Option<&'a str>,
    pub data: Option<&'a SExpression>,
}

/// Read an op tuple's items (head a batch action) into a [`BatchOp`]; `None` for anything else.
pub fn read_batch_op(tuple: &[SExpression]) -> Option<BatchOp<'_>> {
    let action = tuple.first()?.as_str().filter(|a| BATCH_ACTIONS.contains(a))?;
    let data = match action {
        "create" | "upsert" => tuple.get(2),
        "update" => tuple.get(3),
        _ => None,
    };
    Some(BatchOp {
        action,
        entity: op_entity(tuple),
        data,
    })
}

/// Read an expression that is an op tuple into a [`BatchOp`]; `None` for any other expression.
fn read_batch_op_expr(expr: &SExpression) -> Option<BatchOp<'_>> {
    read_batch_op(op_tuple(expr)?)
}

/// Every distinct entity the batch's statically-readable ops name, in first-seen order.
pub fn batch_entities(ops: &SExpression) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for entity in readable_ops(ops).into_iter().filter_map(|op| op.entity) {
        if !out.contains(&entity) {
            out.push(entity);
        }
    }
    out
}

/// Every entity a batch's `<ops>` can create, update or upsert, following the list builders a program writes a batch
/// with (`array/concat`, `array/prepend`, `array/append`, `array/filter`, `array/map` over an op template,
/// `array/flatten` of lists, `array/take` (nothing for a literal 0), `if` branches). `None` when some element comes from something it cannot follow (a binding, another call, an op whose
/// entity is not a literal): the batch may then write anything.
pub fn batch_written_entities(ops: &SExpression) -> Option<std::collections::BTreeSet<&str>> {
    fn element<'a>(e: &'a SExpression, out: &mut std::collections::BTreeSet<&'a str>) -> Option<()> {
        if let Some(op) = read_batch_op_expr(e) {
            let entity = op.entity?;
            if op.action != "delete" {
                out.insert(entity);
            }
            return Some(());
        }
        let items = as_items(e)?;
        match items.first()?.as_str()? {
            "if" if items.len() == 4 => {
                element(&items[2], out)?;
                element(&items[3], out)
            }
            _ => None,
        }
    }
    fn list<'a>(e: &'a SExpression, out: &mut std::collections::BTreeSet<&'a str>) -> Option<()> {
        let items = as_items(e)?;
        match items.first() {
            None => Some(()),
            Some(SExpression::String(head)) => match head.as_str() {
                "list" => items[1..].iter().try_for_each(|x| element(x, out)),
                "array/concat" => items[1..].iter().try_for_each(|x| list(x, out)),
                "array/prepend" | "array/append" if items.len() == 3 => {
                    list(&items[1], out)?;
                    element(&items[2], out)
                }
                "array/filter" if items.len() == 3 => list(&items[1], out),
                "array/map" if items.len() == 3 => element(lambda_body(&items[2])?, out),
                "array/flatten" if items.len() == 2 => {
                    let lists = as_items(&items[1])?;
                    let lists = match lists.first().and_then(SExpression::as_str) {
                        Some("list") => &lists[1..],
                        Some(_) => return None,
                        None => lists,
                    };
                    lists.iter().try_for_each(|x| list(x, out))
                }
                "array/take" if items.len() == 3 => match &items[2] {
                    SExpression::Number(n) if *n == 0.0 => Some(()),
                    _ => list(&items[1], out),
                },
                "if" if items.len() == 4 => {
                    list(&items[2], out)?;
                    list(&items[3], out)
                }
                "let" if items.len() == 3 => list(&items[2], out),
                _ => None,
            },
            Some(_) => items.iter().try_for_each(|x| element(x, out)),
        }
    }
    let mut out = std::collections::BTreeSet::new();
    list(ops, &mut out)?;
    Some(out)
}

/// One statically-readable write of a batch: what a single `persist` of that op
/// would do. `data` is `None` for `delete`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatchWrite<'a> {
    pub action: &'a str,
    pub entity: &'a str,
    pub data: Option<&'a SExpression>,
}

/// Every statically-readable write of the batch's `<ops>` argument, so analyses
/// that look at what `persist` writes read a batch the way they read a single op.
pub fn batch_writes(ops: &SExpression) -> Vec<BatchWrite<'_>> {
    readable_ops(ops)
        .into_iter()
        .filter_map(|op| {
            Some(BatchWrite {
                action: op.action,
                entity: op.entity?,
                data: op.data,
            })
        })
        .collect()
}

/// The op tuples of a batch's `<ops>` that can be read statically, found by the one value-source walk (the declared
/// `returnSemantics` of the list builders, a branch, a map's op template): a source that is anything else is skipped.
fn readable_ops(ops: &SExpression) -> Vec<BatchOp<'_>> {
    let walk = crate::value_walk::all_sources();
    let mut sources = Vec::new();
    readable_sources(ops, &walk, &mut sources);
    let mut found = Vec::new();
    for source in sources {
        if let Some(op) = read_batch_op_expr(source) {
            found.push(op);
            continue;
        }
        let Some(items) = as_items(source).filter(|items| !items.first().is_some_and(|head| matches!(head, SExpression::String(_)))) else {
            continue;
        };
        for element in items {
            let mut elements = Vec::new();
            readable_sources(element, &walk, &mut elements);
            found.extend(elements.into_iter().filter_map(read_batch_op_expr));
        }
    }
    found
}

/// [`value_sources`] that keeps every source it can reach: a slot it cannot follow is left out, not fatal.
fn readable_sources<'a>(expr: &'a SExpression, walk: &crate::schema::ValueWalk<'_>, out: &mut Vec<&'a SExpression>) {
    if is_op_tuple(expr) {
        out.push(expr);
        return;
    }
    let (Some(slots), Some(args)) = (expr.value_source_slots(walk), expr.arguments()) else {
        out.push(expr);
        return;
    };
    for slot in slots {
        match slot {
            crate::schema::ValueSlot::Arg(i) => args.get(i).into_iter().for_each(|arg| readable_sources(arg, walk, out)),
            crate::schema::ValueSlot::LambdaBody(i) => {
                if let Some(body) = args.get(i).and_then(lambda_body) {
                    readable_sources(body, walk, out);
                }
            }
        }
    }
}

/// Where every op tuple of a batch's `<ops>` sits, as a path of child indices from `ops` (an index addresses the
/// array's raw items, head included): through the list builders the value walk follows, a branch, a map's op
/// template and a literal list's elements. A tuple that is `ops` itself is not an element and has no path.
pub fn op_tuple_paths(ops: &SExpression) -> Vec<Vec<usize>> {
    fn collect(expr: &SExpression, walk: &crate::schema::ValueWalk<'_>, path: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if is_op_tuple(expr) {
            out.push(path.clone());
            return;
        }
        let SExpression::Array(arr) = expr else {
            return;
        };
        let elements_from = match arr.first() {
            None => return,
            Some(SExpression::String(head)) if head == "list" => Some(1),
            Some(SExpression::String(_)) => None,
            Some(_) => Some(0),
        };
        if let Some(from) = elements_from {
            for (i, element) in arr.iter().enumerate().skip(from) {
                path.push(i);
                collect(element, walk, path, out);
                path.pop();
            }
            return;
        }
        let Some(slots) = expr.value_source_slots(walk) else {
            return;
        };
        for slot in slots {
            match slot {
                crate::schema::ValueSlot::Arg(i) => {
                    if let Some(arg) = arr.get(i + 1) {
                        path.push(i + 1);
                        collect(arg, walk, path, out);
                        path.pop();
                    }
                }
                crate::schema::ValueSlot::LambdaBody(i) => {
                    if let Some(SExpression::Array(lambda)) = arr.get(i + 1) {
                        if let Some(body) = lambda_body(&arr[i + 1]) {
                            path.push(i + 1);
                            path.push(lambda.len() - 1);
                            collect(body, walk, path, out);
                            path.pop();
                            path.pop();
                        }
                    }
                }
            }
        }
    }
    let walk = crate::value_walk::all_sources();
    let mut out = Vec::new();
    let mut path = Vec::new();
    collect(ops, &walk, &mut path, &mut out);
    out.retain(|p| !p.is_empty());
    out
}

/// `args` of a `persist` call (head stripped): the `<ops>` argument when the
/// action is `batch`.
pub fn batch_ops_arg(args: &[SExpression]) -> Option<&SExpression> {
    match args.first().and_then(|a| a.as_str()) {
        Some("batch") => args.get(1),
        _ => None,
    }
}

/// Where a batch's statically-readable ops live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchPlacement {
    /// Every named entity is browser-stored.
    Client,
    /// No named entity is browser-stored.
    Server,
    /// Browser-stored and server-stored entities in one batch: no single executor holds both.
    Mixed,
    /// No op names an entity statically.
    Undetermined,
}

/// Position of the entity-name literal in a `persist` call array: 2 for the
/// 4-element form (`["persist", "create"|"upsert"|"update"|"delete", "Entity", data]`),
/// 1 for the legacy 3-element form (`["persist", "Entity", data]`). Shared
/// with the compiler's field-usage collector (`phases/inline/entity.rs`) so
/// both readers agree on where the entity name and data literal sit — no
/// second copy of this positional rule.
pub fn persist_entity_index(arr: &[SExpression]) -> usize {
    match arr.get(1) {
        Some(SExpression::String(op))
            if op == "create" || op == "upsert" || op == "update" || op == "delete" =>
        {
            2
        }
        _ => 1,
    }
}

/// Every entity a batch's `<ops>` can touch (create, update, upsert or delete), following its value sources through
/// the installed operators' declared `returnSemantics` (a list builder, a branch, a map's op template): each source is
/// an op tuple or a literal list whose every element's sources are op tuples naming a literal entity. `None` when some
/// source is anything else (a binding, an undeclared call, an op whose entity is not a literal).
pub fn batch_touched_entities(ops: &SExpression) -> Option<std::collections::BTreeSet<&str>> {
    let walk = crate::value_walk::all_sources();
    let mut out = std::collections::BTreeSet::new();
    let mut sources = Vec::new();
    value_sources(ops, &walk, &mut sources)?;
    for source in sources {
        let elements: Vec<&SExpression> = if is_op_tuple(source) {
            vec![source]
        } else {
            let items = as_items(source)?;
            if items.first().is_some_and(|head| matches!(head, SExpression::String(_))) {
                return None;
            }
            items.iter().collect()
        };
        for element in elements {
            let mut ops = Vec::new();
            value_sources(element, &walk, &mut ops)?;
            for op in ops {
                out.insert(read_batch_op_expr(op)?.entity?);
            }
        }
    }
    Some(out)
}

/// The value sources of `expr` through the declared value-source slots, stopping at an op tuple (a `(list …)` marked
/// one included, which a declared walk would read through as a list). `None` for a lambda slot with no body.
fn value_sources<'a>(expr: &'a SExpression, walk: &crate::schema::ValueWalk<'_>, out: &mut Vec<&'a SExpression>) -> Option<()> {
    if is_op_tuple(expr) {
        out.push(expr);
        return Some(());
    }
    let (Some(slots), Some(args)) = (expr.value_source_slots(walk), expr.arguments()) else {
        out.push(expr);
        return Some(());
    };
    for slot in slots {
        match slot {
            crate::schema::ValueSlot::Arg(i) => value_sources(args.get(i)?, walk, out)?,
            crate::schema::ValueSlot::LambdaBody(i) => value_sources(lambda_body(args.get(i)?)?, walk, out)?,
        }
    }
    Some(())
}

/// Placement of a batch's `<ops>` argument under `residence`.
pub fn batch_placement(ops: &SExpression, residence: &Residence) -> BatchPlacement {
    let Some(entities) = batch_touched_entities(ops) else {
        return BatchPlacement::Undetermined;
    };
    let client = entities.iter().filter(|e| residence.is_client(e)).count();
    match (entities.len(), client) {
        (0, _) => BatchPlacement::Undetermined,
        (n, c) if c == n => BatchPlacement::Client,
        (_, 0) => BatchPlacement::Server,
        _ => BatchPlacement::Mixed,
    }
}

/// The entities a batch may write, as its options declare them: `["persist", "batch", <ops>, { "targets": [E, …] }]`.
/// `args` are the persist arguments from "batch" on. `None` when no options object, no `targets` key, or a
/// `targets` that is not a literal list of entity names.
pub fn batch_declared_targets(args: &[SExpression]) -> Option<std::collections::BTreeSet<&str>> {
    let options = args.get(2)?.as_object()?;
    let items = as_items(options.get("targets")?)?;
    items.iter().map(|t| t.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;
    use serde_json::json;

    #[test]
    fn a_batch_reads_the_targets_its_options_declare() {
        let args = ops(json!(["batch", "@payload.ops", { "targets": ["Person", "Task"], "emit": { "success": "DONE" } }]));
        let SExpression::Array(args) = args else { panic!() };
        let declared = batch_declared_targets(&args).expect("declared");
        assert_eq!(declared.into_iter().collect::<Vec<_>>(), ["Person", "Task"]);
    }

    #[test]
    fn control_a_batch_without_a_literal_target_list_declares_none() {
        for options in [json!({ "emit": { "success": "DONE" } }), json!({ "targets": "@config.list" }), json!({ "targets": ["Person", 3] })] {
            let SExpression::Array(args) = ops(json!(["batch", "@payload.ops", options])) else { panic!() };
            assert_eq!(batch_declared_targets(&args), None, "{options}");
        }
        let SExpression::Array(bare) = ops(json!(["batch", "@payload.ops"])) else { panic!() };
        assert_eq!(batch_declared_targets(&bare), None);
    }

    fn ops(v: serde_json::Value) -> SExpression {
        from_json_value(&v).unwrap()
    }

    #[test]
    fn a_flattened_batch_of_branches_names_what_each_branch_can_write() {
        // The std-name-claim shape.
        let built = ops(json!(["array/flatten", [
            [["create", "NameLock", { "id": "n" }]],
            ["if", "@entity.held", [["delete", "NameLock", "@entity.held"]], ["array/take", [["delete", "NameLock", ""]], 0.0]],
            ["if", "@entity.heldRow", [["update", "NameHolder", "h", { "name": "n" }]], [["create", "NameHolder", { "id": "h" }]]]
        ]]));
        assert_eq!(batch_written_entities(&built).unwrap().into_iter().collect::<Vec<_>>(), vec!["NameHolder", "NameLock"]);
        let listed = ops(json!(["array/flatten", ["list", [["create", "A", {}]], [["update", "B", "b", {}]]]]));
        assert_eq!(batch_written_entities(&listed).unwrap().into_iter().collect::<Vec<_>>(), vec!["A", "B"]);
    }

    #[test]
    fn a_take_of_none_writes_nothing_and_any_other_take_is_a_subset_of_its_list() {
        assert!(batch_written_entities(&ops(json!(["array/take", [["create", "A", {}]], 0.0]))).unwrap().is_empty());
        assert_eq!(batch_written_entities(&ops(json!(["array/take", [["create", "A", {}]], 1.0]))).unwrap().into_iter().collect::<Vec<_>>(), vec!["A"]);
        assert_eq!(batch_written_entities(&ops(json!(["array/take", [["create", "A", {}]], "@entity.n"]))).unwrap().into_iter().collect::<Vec<_>>(), vec!["A"]);
    }

    #[test]
    fn control_a_flatten_or_take_over_something_it_cannot_follow_may_write_anything() {
        assert!(batch_written_entities(&ops(json!(["array/flatten", "@entity.lists"]))).is_none());
        assert!(batch_written_entities(&ops(json!(["array/flatten", [[["create", "A", {}]], "@payload.more"]]))).is_none());
        assert!(batch_written_entities(&ops(json!(["array/take", "@payload.ops", 0.0]))).unwrap().is_empty(), "taking none of anything is nothing");
        assert!(batch_written_entities(&ops(json!(["array/take", "@payload.ops", 2.0]))).is_none());
        assert!(batch_written_entities(&ops(json!(["if", "@c", [["create", "A", {}]], "@payload.ops"]))).is_none());
    }

    #[test]
    fn a_built_batch_names_the_entities_its_op_templates_write() {
        // The std-graph shape: a literal create, concatenated with a mapped update, behind a filter and a prepend.
        let built = ops(json!(["array/concat",
            [["create", "GraphEdge", { "id": "e" }]],
            ["array/map", ["array/filter", "@entity.pending", ["fn", "u", true]], ["fn", "u", ["update", "GraphNode", "@u.id", { "depth": 1 }]]],
            ["array/prepend", ["array/map", "@entity.edges", ["fn", "e", ["delete", "GraphEdge", "@e.id"]]], ["delete", "GraphNode", "n"]]
        ]));
        let written: Vec<&str> = batch_written_entities(&built).unwrap().into_iter().collect();
        assert_eq!(written, vec!["GraphEdge", "GraphNode"]);
        let deletes_only = ops(json!(["array/map", "@entity.edges", ["fn", "e", ["delete", "GraphEdge", "@e.id"]]]));
        assert!(batch_written_entities(&deletes_only).unwrap().is_empty(), "a delete writes no row");
        let branch = ops(json!(["array/map", "@entity.items", ["fn", "i", ["if", "@i.new", ["create", "A", {}], ["update", "B", "@i.id", {}]]]]));
        assert_eq!(batch_written_entities(&branch).unwrap().into_iter().collect::<Vec<_>>(), vec!["A", "B"]);
    }

    #[test]
    fn a_let_bound_batch_names_what_its_body_writes() {
        let trim = ops(json!(["let", [["rows", ["array/sort", "@payload.data", "at", "asc"]]],
            ["array/map", ["array/take", "@rows", 2.0], ["fn", "r", ["delete", "Snapshot", "@r.id"]]]]));
        assert!(batch_written_entities(&trim).unwrap().is_empty(), "a let around deletes writes no row");
        let create = ops(json!(["let", [["n", 1.0]], ["array/map", "@payload.items", ["fn", "x", ["create", "A", {}]]]]));
        assert_eq!(batch_written_entities(&create).unwrap().into_iter().collect::<Vec<_>>(), vec!["A"]);
    }

    #[test]
    fn control_a_let_whose_body_is_a_binding_may_write_anything() {
        assert!(batch_written_entities(&ops(json!(["let", [["ops", "@payload.ops"]], "@ops"]))).is_none());
    }

    #[test]
    fn control_a_batch_it_cannot_follow_is_none() {
        assert!(batch_written_entities(&ops(json!("@payload.ops"))).is_none(), "a binding can hold any op");
        assert!(batch_written_entities(&ops(json!(["array/concat", [["create", "A", {}]], "@payload.ops"]))).is_none());
        assert!(batch_written_entities(&ops(json!(["array/map", "@entity.items", ["fn", "i", "@i.op"]]))).is_none());
        assert!(batch_written_entities(&ops(json!([["create", "@config.target", {}]]))).is_none(), "a bound entity name");
    }

    fn sx(v: serde_json::Value) -> SExpression {
        from_json_value(&v).unwrap()
    }

    #[test]
    fn literal_list_reads_each_tuple() {
        let ops = sx(json!([["create", "A", {}], ["delete", "B", "id"]]));
        match classify_ops(&ops) {
            BatchOps::Literal(e) => assert_eq!(e.len(), 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(batch_entities(&ops), vec!["A", "B"]);
    }

    #[test]
    fn list_marker_and_empty_literal() {
        assert!(matches!(classify_ops(&sx(json!([]))), BatchOps::Literal(t) if t.is_empty()));
        let ops = sx(json!(["list", ["update", "A", "i", {}]]));
        assert_eq!(batch_entities(&ops), vec!["A"]);
    }

    #[test]
    fn array_map_with_literal_tuple_body_is_mapped() {
        for lam in [
            json!(["fn", "r", ["update", "Row", ["object/get", "@r", "id"], {}]]),
            json!([
                "fn",
                ["r"],
                ["update", "Row", ["object/get", "@r", "id"], {}]
            ]),
        ] {
            let ops = sx(json!(["array/map", "@payload.data", lam]));
            assert!(matches!(classify_ops(&ops), BatchOps::Mapped(_)));
            assert_eq!(batch_entities(&ops), vec!["Row"]);
        }
    }

    #[test]
    fn other_expressions_are_opaque() {
        for ops in [
            json!("@payload.ops"),
            json!(["array/map", "@x", ["fn", "r", ["object/get", "@r", "op"]]]),
            json!(["array/filter", "@x", ["fn", "r", true]]),
        ] {
            let ops = sx(ops);
            assert_eq!(classify_ops(&ops), BatchOps::Expression);
            assert!(batch_entities(&ops).is_empty());
        }
    }

    #[test]
    fn binding_entities_are_not_static() {
        let ops = sx(json!([["create", "@config.entity", {}]]));
        assert!(batch_entities(&ops).is_empty());
    }

    #[test]
    fn batch_writes_read_each_op_like_a_single_persist() {
        let ops = sx(
            json!([["create", "A", {"x": 1}], ["update", "B", "id", {"y": 2}], ["delete", "C", "id"]]),
        );
        let writes = batch_writes(&ops);
        let seen: Vec<_> = writes
            .iter()
            .map(|w| (w.action, w.entity, w.data.is_some()))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("create", "A", true),
                ("update", "B", true),
                ("delete", "C", false)
            ]
        );
        let mapped = sx(json!(["array/map", "@x", ["fn", "r", ["update", "Row", "@r", {"s": 1}]]]));
        assert_eq!(batch_writes(&mapped).len(), 1);
        assert!(batch_writes(&sx(json!("@payload.ops"))).is_empty());
    }

    #[test]
    fn batch_writes_read_through_a_concat_of_a_literal_list_and_a_mapped_list() {
        let ops = sx(json!(["array/concat", [["create", "Run", {"id": "r", "stepCount": 2}]], ["array/map", "@steps", ["fn", "s", ["create", "Step", {"runId": "r", "step": "@s"}]]]]));
        let seen: Vec<_> = batch_writes(&ops).iter().map(|w| (w.action, w.entity)).collect();
        assert_eq!(seen, vec![("create", "Run"), ("create", "Step")]);
        let nested = sx(json!(["array/concat", ["array/concat", [["delete", "A", "x"]]], [["create", "B", {}]]]));
        assert_eq!(batch_writes(&nested).len(), 2, "a concat inside a concat is read through too");
    }

    #[test]
    fn control_a_concat_with_an_unreadable_part_yields_only_the_readable_writes() {
        let ops = sx(json!(["array/concat", "@payload.ops", [["create", "B", {}]]]));
        let seen: Vec<_> = batch_writes(&ops).iter().map(|w| w.entity).collect();
        assert_eq!(seen, vec!["B"]);
    }

    #[test]
    fn every_batch_reader_agrees_on_a_well_formed_operation_and_on_a_malformed_one() {
        let good = sx(json!([["update", "A", "id", {"y": 2}]]));
        assert_eq!(batch_entities(&good), vec!["A"]);
        assert_eq!(batch_written_entities(&good).unwrap().into_iter().collect::<Vec<_>>(), vec!["A"]);
        assert_eq!(batch_touched_entities(&good).unwrap().into_iter().collect::<Vec<_>>(), vec!["A"]);
        let writes = batch_writes(&good);
        assert_eq!(writes.len(), 1);
        assert_eq!((writes[0].action, writes[0].entity, writes[0].data.is_some()), ("update", "A", true));
        let tuple = sx(json!(["update", "A", "id", {"y": 2}]));
        let op = read_batch_op(as_items(&tuple).unwrap()).unwrap();
        assert_eq!((op.action, op.entity, op.data.is_some()), ("update", Some("A"), true));

        let bound = sx(json!([["create", "@config.target", {}]]));
        assert!(batch_entities(&bound).is_empty());
        assert!(batch_written_entities(&bound).is_none());
        assert!(batch_touched_entities(&bound).is_none());
        assert!(batch_writes(&bound).is_empty());
        let unknown = sx(json!(["rekey", "A", "x"]));
        assert!(read_batch_op(as_items(&unknown).unwrap()).is_none());
    }

    #[test]
    fn batch_writes_and_entities_read_the_list_builders_the_value_walk_follows() {
        let built = sx(json!(["let", [["n", 1.0]], ["array/prepend", ["array/append", [["create", "A", {}]], ["delete", "B", "x"]], ["update", "C", "i", {}]]]));
        let mut seen: Vec<_> = batch_writes(&built).iter().map(|w| w.entity).collect();
        seen.sort_unstable();
        assert_eq!(seen, vec!["A", "B", "C"]);
        let mut entities = batch_entities(&built);
        entities.sort_unstable();
        assert_eq!(entities, vec!["A", "B", "C"]);
        let branch = sx(json!(["if", "@payload.fresh", [["create", "A", {}]], [["update", "D", "i", {}]]]));
        let mut entities = batch_entities(&branch);
        entities.sort_unstable();
        assert_eq!(entities, vec!["A", "D"]);
    }

    #[test]
    fn control_a_binding_in_a_builder_contributes_no_write_but_its_readable_siblings_do() {
        let ops = sx(json!(["array/append", "@payload.ops", ["create", "B", {}]]));
        assert_eq!(batch_entities(&ops), vec!["B"]);
        assert!(batch_writes(&sx(json!(["array/flatten", "@payload.lists"]))).is_empty());
    }

    #[test]
    fn op_tuple_paths_find_every_tuple_the_builders_carry() {
        let ops = sx(json!(["array/concat", [["create", "A", {}]], ["array/map", "@xs", ["fn", "s", ["create", "B", {}]]]]));
        assert_eq!(op_tuple_paths(&ops), vec![vec![1, 0], vec![2, 2, 2]]);
        assert!(op_tuple_paths(&sx(json!("@payload.ops"))).is_empty());
    }

    #[test]
    fn control_op_tuple_paths_skip_a_tuple_that_is_the_whole_argument() {
        assert!(op_tuple_paths(&sx(json!(["create", "A", {}]))).is_empty());
    }

    #[test]
    fn arity_table() {
        assert_eq!(batch_op_arity("create"), Some(3));
        assert_eq!(batch_op_arity("update"), Some(4));
        assert_eq!(batch_op_arity("delete"), Some(3));
        assert_eq!(batch_op_arity("upsert"), Some(3));
        assert_eq!(batch_op_arity("rekey"), None);
    }

    #[test]
    fn an_upsert_tuple_is_an_op_and_carries_its_row() {
        let tuple = sx(json!(["upsert", "Row", {"id": "a", "s": 1}]));
        assert!(is_op_tuple(&tuple));
        let list = sx(json!([["upsert", "Row", {"id": "a", "s": 1}]]));
        let writes = batch_writes(&list);
        assert_eq!(writes.len(), 1);
        assert_eq!((writes[0].action, writes[0].entity), ("upsert", "Row"));
        assert_eq!(writes[0].data, Some(&sx(json!({"id": "a", "s": 1}))));
        assert!(batch_written_entities(&list).unwrap().contains("Row"));
        assert!(!is_op_tuple(&sx(json!(["rekey", "Row", "a"]))));
    }
}
