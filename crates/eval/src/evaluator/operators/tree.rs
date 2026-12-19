//! `tree/fold`: the one structural fold over a value of a recursive type.
//!
//! `(tree/fold value step Shape definition)`. `Shape` names the value's recursive type; `definition` is that type's
//! `.orb` field definition as JSON text (the form lowering writes for a field of the type: a struct's `properties`, or
//! a tagged union's `values` + `properties`), in which every recursive back-reference is the by-name reference
//! `{type: "union", values: [Shape]}`. `definition` is written by the compiler from the declared type, never by hand.
//!
//! The children of a node are the fields whose DECLARED type is `Shape` (the child value), `[Shape]` (a list) or
//! `Map K Shape` (a map), read from the definition and never from the value's shape or names. A union node is
//! read through the one variant it belongs to: the variant whose single-valued tags it all carries, else the one
//! untagged variant whose closed shape it fits (every key declared; on a tie, every required member present),
//! else the one `Map K V` variant (`type IrExpr = … | Map string IrExpr`), whose values are the node's children
//! when `V` is `Shape`; none or several answers null for the whole fold, never a guess.
//!
//! A node that is not an object (a list, a string, a number, a boolean) is read through the one variant of a union
//! declared with that kind (`type Expr = string | number | boolean | [Expr]`), or through the definition itself when
//! it is not a union. A list declared `[Shape]` has every element as a child.
//!
//! The fold is bottom-up: `step` is called with `(node childResults)`, where `childResults` holds one entry per
//! child field present on the node, mirroring its position (field → the child's result, list → the list of
//! results, map → the map of results); a list node's `childResults` is the list of its elements' results, a map
//! node's is the map of its values' results, and a node with no children gets `{}`. A null node folds to null without a step. Every call works on a strict subterm
//! of a finite value, so it terminates, and the walk keeps its own stack so a deep value cannot overflow the
//! thread's (G-ORB-433).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;
use orbital_core_base::schema::types::{
    FieldDefinition, FieldType, TagReading, UnionVariantChoice,
};
use orbital_core_base::value::Shared;
use std::sync::Arc;

fn bad(message: impl std::fmt::Display) -> OrbitalError {
    OrbitalError::Eval(EvalError::InvalidArgument(format!("tree/fold: {message}")))
}

/// The declaration a fold's call wrote: the one the program parsed when it registered (`ctx.fold_definition`), else
/// the text read here, for a context no program built.
pub fn definition_of(text: &str, ctx: &BindingContext) -> Result<Arc<FieldDefinition>, OrbitalError> {
    if let Some(parsed) = ctx.fold_definition(text) {
        return Ok(parsed);
    }
    parse_definition(text)
}

static DEFINITION_PARSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many declaration texts `parse_definition` has read in this process; tests read the difference across a run to
/// see whether a fold was answered from the program's table.
pub fn definition_parses() -> usize {
    DEFINITION_PARSES.load(std::sync::atomic::Ordering::Relaxed)
}

/// A fold's declaration text read as a field definition; the program registration and `definition_of` share it.
pub fn parse_definition(text: &str) -> Result<Arc<FieldDefinition>, OrbitalError> {
    DEFINITION_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    orbital_core_base::json_value::from_json_str(text)
        .map(Arc::new)
        .map_err(|e| bad(format!("the definition is not a field definition: {e}")))
}

/// Where a declared field holds children of the recursive type `shape`.
enum ChildPosition {
    Field,
    List,
    Map,
}

fn child_position(def: &FieldDefinition, shape: &str) -> Option<ChildPosition> {
    if def.by_name_reference() == Some(shape) {
        return Some(ChildPosition::Field);
    }
    let element = def.items.as_deref()?;
    if element.by_name_reference() != Some(shape) {
        return None;
    }
    match def.field_type {
        FieldType::Array => Some(ChildPosition::List),
        FieldType::Object if def.properties.is_none() => Some(ChildPosition::Map),
        _ => None,
    }
}

/// The variant of the tagged union `def` that `node` belongs to (the LOLO tagged-union rule).
fn select_variant<'d>(
    def: &'d FieldDefinition,
    node: &ValueMap,
) -> Result<Option<&'d FieldDefinition>, OrbitalError> {
    let keys: Vec<&str> = node.keys().map(|k| k.as_str()).collect();
    let choice = def.select_union_variant(&keys, |field, tag| match node.get(field) {
        Some(Value::String(s)) if s == tag => TagReading::Equal,
        _ => TagReading::Differs,
    });
    match choice {
        UnionVariantChoice::Matched(one) => Ok(Some(one)),
        UnionVariantChoice::NoMatch | UnionVariantChoice::Deferred => map_variant(def),
        UnionVariantChoice::Ambiguous(_) => Ok(None),
        UnionVariantChoice::Malformed(reason) => Err(bad(reason)),
    }
}

fn is_map(def: &FieldDefinition) -> bool {
    def.field_type == FieldType::Object && def.properties.is_none() && def.items.is_some()
}

/// The one `Map K V` variant of the union `def`: an object no tag or closed shape claims belongs to it.
fn map_variant(def: &FieldDefinition) -> Result<Option<&FieldDefinition>, OrbitalError> {
    let (Some(names), Some(variants)) = (&def.values, &def.properties) else {
        return Err(bad(
            "a union definition declares its variants (values + properties)",
        ));
    };
    let maps: Vec<(&String, &FieldDefinition)> = names
        .iter()
        .filter_map(|name| variants.get(name).map(|v| (name, v)))
        .filter(|(_, v)| is_map(v))
        .collect();
    match maps.as_slice() {
        [(_, one)] => Ok(Some(*one)),
        _ => Ok(None),
    }
}

/// The variant of the union `def` declared with the kind of the non-object `value`; exactly one, never a guess.
fn kind_variant<'d>(
    def: &'d FieldDefinition,
    shape: &str,
    value: &Value,
) -> Result<Option<&'d FieldDefinition>, OrbitalError> {
    let (Some(names), Some(variants)) = (&def.values, &def.properties) else {
        return Err(bad(
            "a union definition declares its variants (values + properties)",
        ));
    };
    let matching: Vec<(&String, &FieldDefinition)> = names
        .iter()
        .filter_map(|name| variants.get(name).map(|v| (name, v)))
        .filter(|(_, v)| match (value, &v.field_type) {
            (Value::Array(_), FieldType::Array) => true,
            (Value::Number(_) | Value::Int(_), FieldType::Number) => true,
            (Value::Number(_) | Value::Int(_), FieldType::Int) => value.as_int().is_some(),
            (Value::Number(_) | Value::Int(_), FieldType::Sized(width)) => width.fits(value),
            (Value::Bool(_), FieldType::Boolean) => true,
            (Value::String(s), FieldType::String) => {
                v.values.as_ref().is_none_or(|allowed| allowed.contains(s))
            }
            _ => false,
        })
        .collect();
    match matching.as_slice() {
        [(_, one)] => Ok(Some(*one)),
        [] => Err(OrbitalError::Eval(EvalError::TypeMismatch {
            expected: shape.to_string(),
            actual: value.type_name().to_string(),
        })),
        _ => Ok(None),
    }
}

/// How a node's children are laid out, in the order they are folded.
enum TreePlan {
    /// One entry per child field: the key and where it sits (`Map` carries the map's keys in order).
    Fields(Vec<(Shared<String>, Slot)>),
    /// A list node whose elements are all children.
    List,
    /// A map node whose values are all children, in key order.
    Map(Vec<Shared<String>>),
    Leaf,
}

enum Slot {
    Field,
    List(usize),
    Map(Vec<Shared<String>>),
}

/// A node being folded: its value, its plan, the children still to fold, and the results so far.
struct Frame<'v> {
    value: &'v Value,
    plan: TreePlan,
    children: Vec<&'v Value>,
    results: Vec<Value>,
}

struct Fold<'a> {
    shape: &'a str,
    root: &'a str,
    def: &'a FieldDefinition,
    /// The step, given `(node childResults)`.
    step: &'a dyn Fn(Value, Value) -> EvalResult,
}

impl Fold<'_> {
    fn mismatch(&self, expected: String, actual: &Value) -> OrbitalError {
        OrbitalError::Eval(EvalError::TypeMismatch {
            expected,
            actual: actual.type_name().to_string(),
        })
    }

    /// The elements of a list of nodes: a packed list holds numbers, never nodes, so it is a mismatch.
    fn nodes<'v>(&self, items: &'v orbital_core_base::array_data::ArrayData) -> Result<&'v [Value], OrbitalError> {
        items.as_boxed_or_empty().ok_or_else(|| match items.view().get(0) {
            Some(first) => self.mismatch(self.shape.to_string(), first.as_ref()),
            None => bad("a list of nodes holds no nodes"),
        })
    }

    /// The node's plan and its children, read from its declaration, never from its shape or names.
    fn expand<'v>(&self, value: &'v Value) -> Result<Option<Frame<'v>>, OrbitalError> {
        let chosen = match (value, &self.def.field_type) {
            (Value::Object(node), FieldType::Union) => select_variant(self.def, node)?,
            (Value::Object(_), FieldType::Object) => Some(self.def),
            (Value::Object(_), _) => {
                return Err(bad("the definition is not a struct or a tagged union"))
            }
            (_, FieldType::Union) => kind_variant(self.def, self.shape, value)?,
            (Value::Array(_), FieldType::Array) => Some(self.def),
            (other, _) => return Err(self.mismatch(self.shape.to_string(), other)),
        };
        let Some(declared) = chosen else {
            return Ok(None);
        };
        let mut children = Vec::new();
        let plan = match value {
            Value::Array(items) => {
                if declared
                    .items
                    .as_deref()
                    .and_then(|i| i.by_name_reference())
                    == Some(self.root)
                {
                    children.extend(self.nodes(items)?);
                    TreePlan::List
                } else {
                    TreePlan::Leaf
                }
            }
            Value::Object(node) if is_map(declared) => {
                if declared
                    .items
                    .as_deref()
                    .and_then(|i| i.by_name_reference())
                    == Some(self.root)
                {
                    children.extend(node.values());
                    TreePlan::Map(node.keys().cloned().collect())
                } else {
                    TreePlan::Leaf
                }
            }
            Value::Object(node) => {
                let fields = declared
                    .properties
                    .as_ref()
                    .ok_or_else(|| bad("the definition declares no fields"))?;
                let mut slots = Vec::new();
                for (key, child) in node {
                    let Some(position) = fields.get(key.as_str()).and_then(|d| child_position(d, self.root))
                    else {
                        continue;
                    };
                    let slot = match (position, child) {
                        (_, Value::Null) => continue,
                        (ChildPosition::Field, child) => {
                            children.push(child);
                            Slot::Field
                        }
                        (ChildPosition::List, Value::Array(items)) => {
                            children.extend(self.nodes(items)?);
                            Slot::List(items.len())
                        }
                        (ChildPosition::Map, Value::Object(entries)) => {
                            children.extend(entries.values());
                            Slot::Map(entries.keys().cloned().collect())
                        }
                        (ChildPosition::List, other) => {
                            return Err(self.mismatch(format!("[{}]", self.shape), other))
                        }
                        (ChildPosition::Map, other) => {
                            return Err(self.mismatch(format!("Map string {}", self.shape), other))
                        }
                    };
                    slots.push((key.clone(), slot));
                }
                TreePlan::Fields(slots)
            }
            _ => TreePlan::Leaf,
        };
        Ok(Some(Frame {
            value,
            plan,
            children,
            results: Vec::new(),
        }))
    }

    fn step(&self, frame: Frame<'_>) -> EvalResult {
        let mut results = frame.results.into_iter();
        let child_results = match frame.plan {
            TreePlan::Leaf => Value::object(ValueMap::default()),
            TreePlan::List => Value::array(results.collect::<Vec<_>>()),
            TreePlan::Map(keys) => Value::Object(keys.into_iter().zip(results).collect()),
            TreePlan::Fields(slots) => {
                let mut out = ValueMap::default();
                for (key, slot) in slots {
                    let result = match slot {
                        Slot::Field => results
                            .next()
                            .ok_or_else(|| bad("a field child has no folded result"))?,
                        Slot::List(n) => Value::array(results.by_ref().take(n).collect::<Vec<_>>()),
                        Slot::Map(keys) => {
                            Value::Object(keys.into_iter().zip(results.by_ref()).collect())
                        }
                    };
                    out.insert(key.into(), result);
                }
                Value::object(out)
            }
        };
        (self.step)(frame.value.clone(), child_results)
    }

    fn run(&self, root: &Value) -> EvalResult {
        if root.is_null() {
            return Ok(Value::Null);
        }
        let Some(first) = self.expand(root)? else {
            return Ok(Value::Null);
        };
        let mut stack = vec![first];
        loop {
            let top = stack
                .last_mut()
                .expect("the walk holds the node in progress");
            if let Some(&child) = top.children.get(top.results.len()) {
                if child.is_null() {
                    top.results.push(Value::Null);
                } else {
                    let Some(frame) = self.expand(child)? else {
                        return Ok(Value::Null);
                    };
                    stack.push(frame);
                }
                continue;
            }
            let done = stack.pop().expect("the walk holds the node in progress");
            let result = self.step(done)?;
            match stack.last_mut() {
                Some(parent) => parent.results.push(result),
                None => return Ok(result),
            }
        }
    }
}

/// tree/fold - `(tree/fold value (fn (node childResults) …) Shape definition)`: the structural bottom-up fold.
pub struct TreeFoldOp;
impl Operator for TreeFoldOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "tree/fold", >= 3);
        let (shape, def) = declared(args[2].as_str(), args.get(3).and_then(SExpression::as_str), ctx)?;
        let value = eval_expr(&args[0], ctx)?;
        let Value::Lambda(lambda) = lambda_operand(&args[1], ctx)? else {
            return Err(bad("the step is a (fn (node childResults) …)"));
        };
        let (params, body) = (&lambda.params, &lambda.body);
        if params.len() != 2 {
            return Err(bad("the step takes exactly (node childResults)"));
        }
        let step = |node: Value, child_results: Value| {
            let mut step_ctx = ctx.child();
            step_ctx.set_local(&params[0], node);
            step_ctx.set_local(&params[1], child_results);
            eval_expr(body, &step_ctx)
        };
        Fold { shape, root: def.name.as_deref().unwrap_or(shape), def: &def, step: &step }.run(&value)
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "tree/fold", 3);
        let written = |index: usize| match args.get(index) {
            Some(Value::String(text)) if site.literal(index) => Some(text.as_str()),
            _ => None,
        };
        let step = |node: Value, child_results: Value| site.invoke(1, vec![node, child_results]);
        Some(declared(written(2), written(3), ctx).and_then(|(shape, def)| {
            Fold { shape, root: def.name.as_deref().unwrap_or(shape), def: &def, step: &step }.run(&args[0])
        }))
    }
}

/// The type name and declaration a fold's call wrote as its third and fourth operands (each `None` when not written
/// as a string).
fn declared<'a>(shape: Option<&'a str>, text: Option<&str>, ctx: &BindingContext) -> Result<(&'a str, Arc<FieldDefinition>), OrbitalError> {
    let Some(shape) = shape else {
        return Err(bad("the third argument names the value's type"));
    };
    let Some(text) = text else {
        return Err(bad(format!("the declaration of {shape} was not written into the call")));
    };
    Ok((shape, definition_of(text, ctx)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_fold_alias_uses_the_declared_root_but_keeps_its_authored_error_label() {
        let declaration =
            json!({"name":"Value","type":"union","values":["string","array"],"properties":{
                "string":{"type":"string"},
                "array":{"type":"array","items":{"type":"union","values":["Value"]}}
            }})
            .to_string();
        let expression = |value| {
            let body: SExpression = orbital_core_base::json_value::from_json_value(&value).unwrap();
            let quoted = orbital_core_base::schema::quote::quote_expr(&body);
            orbital_core_base::json_value::from_json_value::<SExpression>(&json!([
                "tree/fold",
                quoted,
                [
                    "fn",
                    ["n", "k"],
                    [
                        "if",
                        ["validate/array", "@n"],
                        ["array/flatten", "@k"],
                        ["list", "@n"]
                    ]
                ],
                "Alias",
                declaration
            ]))
            .unwrap()
        };
        let context = BindingContext::new();
        assert_eq!(
            eval_expr(&expression(json!(["a", ["b"]])), &context).unwrap(),
            orbital_core_base::json_value::from_json_value::<Value>(&json!(["a", "b"])).unwrap()
        );
        let error = eval_expr(&expression(json!(3)), &context)
            .unwrap_err()
            .to_string();
        assert!(error.contains("Alias"), "{error}");
    }
}
