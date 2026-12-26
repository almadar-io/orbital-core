//! Compiling a filter or an `@read` policy into a row predicate.

use super::*;
use orbital_core_base::ir::expr::{OirBinding, OirBindingRootRef};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_eval::evaluator::operators::array::Callback;
use orbital_core_eval::evaluator::operators::util::int_of;
use orbital_core_eval::evaluator::Evaluator;
use orbital_core_eval::lower::recognized_call_head;

// ----- compiling a filter or an `@read` policy -----------------------------------------------

/// Why an S-expression is not a [`RowPredicate`]: the kernel runs it through the interpreter instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotExpressible {
    /// An operator with no predicate form (a function call on a field, `array/some` with a lambda, …).
    Operator(String),
    /// A form of an expressible operator the compiler does not map (two fields compared, a row path, …).
    Shape(String),
    /// A filter binding that does not resolve for this dispatch.
    Binding(String),
    /// A policy binding other than `@user` that names nothing here (an unheld root, or an `@held` path): the read
    /// cannot be judged, so no interpreter fallback may read it as null.
    Unbound(String),
    /// The evaluator and a predicate read a missing or null value differently here (an ordering comparison
    /// on a field the entity does not declare required or default, with no presence guard in an enclosing `and`):
    /// the interpreter keeps the result.
    NullSemantics(String),
    /// A part that reads no row did not evaluate: a fault, not a form, so no interpreter fallback answers for it.
    Fault(String),
}

impl NotExpressible {
    /// The `reason` of `kernel.fetch.pushdown-fallback`.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NullSemantics(_) => "null-semantics",
            _ => "not-expressible",
        }
    }
}

impl std::fmt::Display for NotExpressible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Operator(op) => write!(f, "operator `{op}` has no predicate form"),
            Self::Shape(what) => write!(f, "{what}"),
            Self::Binding(binding) => write!(f, "binding `{binding}` does not resolve"),
            Self::Fault(message) => f.write_str(message),
            Self::Unbound(binding) => write!(f, "the policy binding `{binding}` does not resolve"),
            Self::NullSemantics(field) => write!(
                f,
                "an ordering comparison on `{field}`, which is not declared required and no enclosing `and` guards"
            ),
        }
    }
}

/// Which predicate is being compiled: it decides what an unresolved binding means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredicateRole {
    Policy,
    Filter,
}

pub(super) enum Fail {
    Not(NotExpressible),
    Unresolved(String),
}

pub(super) enum Term {
    Field(String),
    Const(Value),
}

pub(super) fn shape(what: &str) -> Fail {
    Fail::Not(NotExpressible::Shape(what.to_string()))
}

pub(super) fn row_path_free(field: &str) -> Result<String, Fail> {
    if field.contains('.') || field.contains('[') {
        Err(shape("a row path is not a flat field"))
    } else {
        Ok(field.to_string())
    }
}

pub(super) fn as_field(value: &Value) -> Result<Option<String>, Fail> {
    as_field_in(value, None)
}

/// The row field `value` names. With a context, `(object/get @entity <binding>)` names the flat field the binding
/// holds: the evaluator reads that one field on every row, so it is the same predicate as the literal.
pub(super) fn as_field_in(
    value: &Value,
    ctx: Option<&BindingContext>,
) -> Result<Option<String>, Fail> {
    match value {
        Value::String(s) if s == "@entity" => Err(shape("the whole row is not a field")),
        Value::String(s) => match s.strip_prefix("@entity.") {
            Some(rest) => row_path_free(rest).map(Some),
            None => Ok(None),
        },
        Value::Array(items)
            if items.as_boxed().is_some_and(|items| {
                items.first().and_then(Value::as_str) == Some("object/get")
                    && items.get(1).and_then(Value::as_str) == Some("@entity")
            }) =>
        {
            let items = items.as_boxed().unwrap_or_default();
            match (items.len(), items.get(2).and_then(Value::as_str)) {
                (3, Some(field)) => match (field.starts_with('@'), ctx) {
                    (true, Some(ctx)) => match ctx.resolve_binding(field) {
                        Some(Value::String(name)) => row_path_free(&name).map(Some),
                        Some(_) => Err(shape("the row field name is not a string")),
                        None => Err(Fail::Unresolved(field.to_string())),
                    },
                    _ => row_path_free(field).map(Some),
                },
                _ => Err(shape("object/get on the row is not a single flat field")),
            }
        }
        _ => Ok(None),
    }
}

/// The field of `(default <field> [])`: a missing or null list read as empty, which contains nothing, as a
/// `hasElement` leaf answers for a missing or null field, so the default changes no row's answer. The default of
/// `(object/get @entity <field> [])` is not this: it replaces only a missing key, and a null list still fails.
fn empty_list_defaulted_field(value: &Value, ctx: &BindingContext) -> Result<Option<String>, Fail> {
    let Value::Array(items) = value else {
        return Ok(None);
    };
    let Some(items) = items.as_boxed() else {
        return Ok(None);
    };
    let empty_default = matches!(items.get(2), Some(Value::Array(default)) if default.is_empty());
    if items.len() != 3 || items[0].as_str() != Some("default") || !empty_default {
        return Ok(None);
    }
    as_field_in(&items[1], Some(ctx))
}

/// Two constants of one non-null scalar kind: where the row-side equality is plain equality.
pub(super) fn same_scalar_kind(a: &Value, b: &Value) -> bool {
    matches!(
        (a, b),
        (
            Value::Number(_) | Value::Int(_),
            Value::Number(_) | Value::Int(_)
        ) | (Value::String(_), Value::String(_))
            | (Value::Bool(_), Value::Bool(_))
    )
}

pub(super) fn scalar_const(value: Value) -> Result<Value, Fail> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Int(_) | Value::String(_) => {
            Ok(value)
        }
        _ => Err(shape("the value is not a scalar")),
    }
}

pub(super) fn term(value: &Value, ctx: &BindingContext) -> Result<Term, Fail> {
    if let Some(field) = as_field_in(value, Some(ctx))? {
        return Ok(Term::Field(field));
    }
    match value {
        Value::String(s) if s.starts_with('@') => match ctx.resolve_binding(s) {
            Some(resolved) => scalar_const(resolved).map(Term::Const),
            None => Err(Fail::Unresolved(s.clone().into_inner())),
        },
        Value::String(s) if s.contains('@') => embedded_text(value, s, ctx).map(Term::Const),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Int(_) | Value::String(_) => {
            Ok(Term::Const(value.clone()))
        }
        Value::Array(items) => {
            if !reads_row(value) {
                if let Some(folded) = row_free_value(value, ctx) {
                    return folded.and_then(scalar_const).map(Term::Const);
                }
            }
            Err(Fail::Not(NotExpressible::Operator(
                items
                    .as_boxed()
                    .and_then(|items| items.first())
                    .and_then(Value::as_str)
                    .unwrap_or("[…]")
                    .to_string(),
            )))
        }
        _ => Err(shape("a value with no predicate form")),
    }
}

/// A string with an `@` inside it: the evaluator interpolates a real binding token and leaves any other text as data
/// (an email address), so the constant is what the evaluator's own resolver answers. A token naming the row cannot
/// be folded once for the whole read.
fn embedded_text(value: &Value, text: &str, ctx: &BindingContext) -> Result<Value, Fail> {
    if text.contains("@entity") {
        return Err(shape("a string with an embedded binding"));
    }
    Ok(ctx.resolve_value(value).into_owned())
}

fn root_held(value: &Value, ctx: &BindingContext) -> bool {
    value.as_str().is_some_and(|s| ctx.root_is_held(s))
}

fn reads_row(value: &Value) -> bool {
    match value {
        Value::String(s) => s == "@entity" || s.starts_with("@entity."),
        Value::Array(items) => items.view().iter().any(|item| reads_row(&item)),
        Value::Object(fields) => fields.values().any(reads_row),
        _ => false,
    }
}

/// A call that reads no row is one value for the whole read: evaluated once against the step (the evaluator's own
/// call rule). `None` when `value` is not a call; an error when it reads the row or does not evaluate.
fn row_free_value(value: &Value, ctx: &BindingContext) -> Option<Result<Value, Fail>> {
    let head = value.as_boxed_list()?.first()?.as_str()?;
    recognized_call_head(&SExpression::Array(vec![SExpression::string(head)].into()))?;
    if reads_row(value) {
        return Some(Err(shape("the expression reads the row")));
    }
    let fault = |e: String| Fail::Not(NotExpressible::Fault(e));
    let sexpr = match SExpression::try_from(value.clone()) {
        Ok(sexpr) => sexpr,
        Err(e) => return Some(Err(fault(e.to_string()))),
    };
    Some(Evaluator::new().evaluate(&sexpr, ctx).map_err(|e| fault(e.to_string())))
}

/// A row-free call in a predicate position: the constant it answers.
fn row_free_predicate(expr: &Value, ctx: &BindingContext) -> Option<Result<RowPredicate, Fail>> {
    if reads_row(expr) {
        return None;
    }
    Some(row_free_value(expr, ctx)?.and_then(|value| match value {
        Value::Bool(value) => Ok(RowPredicate::Const { value }),
        _ => Err(shape("the expression is not a boolean")),
    }))
}

/// The items of a list argument the row does not read: a literal list (an `@binding` item resolved), a list binding,
/// or a row-free call answering a list.
fn list_items(value: &Value, ctx: &BindingContext) -> Result<Vec<Value>, Fail> {
    if let Some(evaluated) = row_free_value(value, ctx) {
        return match evaluated? {
            Value::Array(items) => Ok(items.view().to_vec()),
            _ => Err(shape("the list expression is not a list")),
        };
    }
    if reads_row(value) {
        return Err(shape("the list reads the row"));
    }
    let written = match value {
        Value::Array(items) => items,
        // A bound list is what the evaluator's own resolver answers: its items are data, however they are spelled.
        Value::String(s) if s.starts_with('@') => {
            if ctx.resolve_binding(s).is_none() {
                return Err(Fail::Unresolved(s.clone().into_inner()));
            }
            return match ctx.resolve_value(value).into_owned() {
                Value::Array(items) => Ok(items.view().to_vec()),
                _ => Err(shape("the list binding is not a list")),
            };
        }
        _ => return Err(shape("the list is not a list")),
    };
    written
        .view()
        .iter()
        .map(|item| match &*item {
            Value::String(s) if s.starts_with('@') => ctx
                .resolve_binding(s)
                .ok_or_else(|| Fail::Unresolved(s.clone().into_inner())),
            Value::String(s) if s.contains('@') => embedded_text(&item, s, ctx),
            other => Ok(other.clone()),
        })
        .collect()
}

pub(super) fn list_of(value: &Value, ctx: &BindingContext) -> Result<Vec<Value>, Fail> {
    list_items(value, ctx)?.into_iter().map(scalar_const).collect()
}

/// Operands compiled in order into one `and` (or `or`) chain. The evaluator stops at the first truthy operand of an
/// or (falsy of an and), so an operand after a constant that decides the chain is never evaluated and need not
/// compile. A constant that does not decide it changes nothing, so it is dropped: a store sees only field predicates.
/// An operand with no predicate form does not hide a later fault.
fn chain(
    conjunction: bool,
    operands: impl IntoIterator<Item = Result<RowPredicate, Fail>>,
) -> Result<RowPredicate, Fail> {
    let decides = !conjunction;
    let mut of = Vec::new();
    let mut deferred = None;
    for operand in operands {
        match operand {
            Ok(RowPredicate::Const { value }) if value == decides => {
                return deferred.map_or(Ok(RowPredicate::Const { value: decides }), Err)
            }
            Ok(RowPredicate::Const { .. }) => {}
            Ok(compiled) => of.push(compiled),
            Err(fault @ Fail::Not(NotExpressible::Fault(_))) => return Err(fault),
            Err(unresolved @ Fail::Unresolved(_)) => return Err(deferred.unwrap_or(unresolved)),
            Err(inexpressible) => {
                deferred.get_or_insert(inexpressible);
            }
        }
    }
    if let Some(inexpressible) = deferred {
        return Err(inexpressible);
    }
    Ok(match (of.len(), conjunction) {
        (0, _) => RowPredicate::Const { value: !decides },
        (1, _) => of.pop().expect("one operand"),
        (_, true) => RowPredicate::All { of },
        (_, false) => RowPredicate::Any { of },
    })
}

/// The evaluator fails on a missing or null list of `array/includes` and text of `str/includes`, which drops the row:
/// that equals a failing leaf only where a failure makes the whole predicate false (a top-level `and` chain).
/// Under `or`/`not`, or anywhere the field may be missing, the interpreter keeps the result.
pub(super) fn erroring_leaf(
    field: &str,
    required: &dyn Fn(&str) -> bool,
    exact: bool,
) -> Result<(), Fail> {
    if exact || required(field) {
        Ok(())
    } else {
        Err(Fail::Not(NotExpressible::NullSemantics(field.to_string())))
    }
}

/// What the enclosing `and` chains establish: fields shown present, fields ordered against a number (where
/// `validate/required` is a null check, since a number has no empty form) and fields ordered against a string, a date or an
/// instant (written as text; where `validate/required` is a null check and a non-empty check).
#[derive(Clone, Default)]
pub(super) struct Scope {
    pub(super) guarded: std::collections::HashSet<String>,
    pub(super) numeric: std::collections::HashSet<String>,
    pub(super) text: std::collections::HashSet<String>,
}

/// The constant an ordering compares a field with; a date or an instant is written as text.
#[derive(Clone, Copy)]
pub(super) enum ConstKind {
    Number,
    Text,
}

impl ConstKind {
    fn holds(self, value: &Value) -> bool {
        match self {
            Self::Number => matches!(value, Value::Number(_) | Value::Int(_)),
            Self::Text => matches!(value, Value::String(_)),
        }
    }
}

/// The fields among the direct conjuncts that an ordering compares with a constant of `kind`.
pub(super) fn ordered_against(
    args: &[Value],
    ctx: &BindingContext,
    kind: ConstKind,
) -> std::collections::HashSet<String> {
    let mut fields = std::collections::HashSet::new();
    for arg in args {
        let Value::Array(items) = arg else { continue };
        let Some(items) = items.as_boxed() else { continue };
        let head = items.first().and_then(Value::as_str).unwrap_or("");
        if items.len() != 3 || !matches!(head, "<" | "<=" | ">" | ">=") {
            continue;
        }
        match (term(&items[1], ctx), term(&items[2], ctx)) {
            (Ok(Term::Field(field)), Ok(Term::Const(value)))
            | (Ok(Term::Const(value)), Ok(Term::Field(field)))
                if kind.holds(&value) =>
            {
                fields.insert(field);
            }
            _ => {}
        }
    }
    fields
}

/// The field a null comparison `(op f null)` names.
pub(super) fn null_compared_field(expr: &Value, op: &str) -> Option<String> {
    let Value::Array(items) = expr else {
        return None;
    };
    let items = items.as_boxed()?;
    if items.len() != 3 || items[0].as_str() != Some(op) {
        return None;
    }
    let other = match (&items[1], &items[2]) {
        (left, Value::Null) => left,
        (Value::Null, right) => right,
        _ => return None,
    };
    as_field(other).ok().flatten()
}

/// The fields the direct conjuncts of one `and` show present: `(!= f null)`, `(not (= f null))`, and
/// `(validate/required f)` where `f` is ordered against a number or a text constant in the chain.
pub(super) fn present_fields(
    args: &[Value],
    numeric: &std::collections::HashSet<String>,
    text: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    let mut fields = std::collections::HashSet::new();
    for arg in args {
        let not_null = null_compared_field(arg, "!=").or_else(|| match arg {
            Value::Array(items) => match items.as_boxed() {
                Some([head, inner]) if head.as_str() == Some("not") => null_compared_field(inner, "="),
                _ => None,
            },
            _ => None,
        });
        fields.extend(not_null);
        if let Some([head, operand]) = arg.as_boxed_list() {
            if head.as_str() == Some("validate/required") {
                if let Ok(Some(field)) = as_field(operand) {
                    if numeric.contains(&field) || text.contains(&field) {
                        fields.insert(field);
                    }
                }
            }
        }
    }
    fields
}

pub(super) fn compare_leaf_of(
    field: String,
    op: RowCompareOp,
    value: Value,
    required: &dyn Fn(&str) -> bool,
    scope: &Scope,
) -> Result<RowPredicate, Fail> {
    let ordering = matches!(
        op,
        RowCompareOp::Lt | RowCompareOp::Le | RowCompareOp::Gt | RowCompareOp::Ge
    );
    if ordering && !required(&field) && !scope.guarded.contains(&field) {
        return Err(Fail::Not(NotExpressible::NullSemantics(field)));
    }
    Ok(match (&value, op) {
        (Value::Null, RowCompareOp::Eq) => RowPredicate::IsNull {
            field,
            is_null: true,
        },
        (Value::Null, RowCompareOp::Ne) => RowPredicate::IsNull {
            field,
            is_null: false,
        },
        _ => RowPredicate::Compare { field, op, value },
    })
}

/// `(= (default <row field> D) C)` with D and C constants of one scalar kind: a null field reads as D, so the row
/// matches when the field equals C, or is null when D is C. `None` when `defaulted` is not that call.
fn defaulted_equality(
    defaulted: &Value,
    other: &Value,
    ctx: &BindingContext,
    required: &dyn Fn(&str) -> bool,
    scope: &Scope,
) -> Option<Result<RowPredicate, Fail>> {
    let Value::Array(items) = defaulted else { return None };
    let items = items.as_boxed()?;
    if items.len() != 3 || items[0].as_str() != Some("default") {
        return None;
    }
    let field = match as_field_in(&items[1], Some(ctx)) {
        Ok(Some(field)) => field,
        _ => return None,
    };
    let (Ok(Term::Const(fallback)), Ok(Term::Const(wanted))) = (term(&items[2], ctx), term(other, ctx)) else {
        return None;
    };
    if !same_scalar_kind(&fallback, &wanted) {
        return None;
    }
    let equal = compare_leaf_of(field.clone(), RowCompareOp::Eq, wanted.clone(), required, scope);
    Some(if same_value(&fallback, &wanted) {
        equal.map(|leaf| RowPredicate::Any { of: vec![leaf, RowPredicate::IsNull { field, is_null: true }] })
    } else {
        equal
    })
}

pub(super) fn compare_op_of(head: &str) -> Option<RowCompareOp> {
    match head {
        "=" | "==" => Some(RowCompareOp::Eq),
        "!=" => Some(RowCompareOp::Ne),
        "<" => Some(RowCompareOp::Lt),
        "<=" => Some(RowCompareOp::Le),
        ">" => Some(RowCompareOp::Gt),
        ">=" => Some(RowCompareOp::Ge),
        _ => None,
    }
}

pub(super) fn compile_expr(
    expr: &Value,
    ctx: &BindingContext,
    required: &dyn Fn(&str) -> bool,
    exact: bool,
    scope: &Scope,
) -> Result<RowPredicate, Fail> {
    match expr {
        Value::Bool(value) => Ok(RowPredicate::Const { value: *value }),
        Value::Array(items) => {
            // A packed list holds numbers only: it has no call head, as any list whose first item is not text.
            let items = items.as_boxed().unwrap_or(&[]);
            let head = items.first().and_then(Value::as_str).unwrap_or("");
            let args = items.get(1..).unwrap_or(&[]);
            match head {
                "and" | "or" => {
                    let exact = exact && head == "and";
                    let inner = if head == "and" {
                        let mut numeric = scope.numeric.clone();
                        numeric.extend(ordered_against(args, ctx, ConstKind::Number));
                        let mut text = scope.text.clone();
                        text.extend(ordered_against(args, ctx, ConstKind::Text));
                        let mut guarded = scope.guarded.clone();
                        guarded.extend(present_fields(args, &numeric, &text));
                        Scope { guarded, numeric, text }
                    } else {
                        scope.clone()
                    };
                    chain(
                        head == "and",
                        args.iter()
                            .map(|a| compile_expr(a, ctx, required, exact, &inner)),
                    )
                }
                // Over a list the row does not read, `every` is the conjunction of its body per item, each item (and
                // its index) bound as the evaluator binds them.
                "array/every" if args.len() == 2 => {
                    let callable = SExpression::try_from(args[1].clone())
                        .map_err(|_| shape("the array/every callback is not an expression"))?;
                    let Some(callback) = Callback::literal(&callable) else {
                        return Err(shape("the array/every callback is not a fn literal"));
                    };
                    let items = list_items(&args[0], ctx)?;
                    chain(
                        true,
                        items.into_iter().enumerate().map(|(i, item)| {
                            let (body, child) = callback
                                .bound(vec![item, int_of(i)], ctx)
                                .expect("a fn literal binds its parameters");
                            compile_expr(&Value::from(body.clone()), &child, required, exact, scope)
                        }),
                    )
                }
                // A condition the row does not read picks one branch for the whole read.
                "if" if args.len() == 3 && !reads_row(&args[0]) => {
                    match row_free_value(&args[0], ctx).unwrap_or_else(|| {
                        term(&args[0], ctx).and_then(|t| match t {
                            Term::Const(value) => Ok(value),
                            Term::Field(_) => Err(shape("the if condition names a row field")),
                        })
                    })? {
                        Value::Bool(true) => compile_expr(&args[1], ctx, required, exact, scope),
                        Value::Bool(false) => compile_expr(&args[2], ctx, required, exact, scope),
                        _ => Err(shape("the if condition is not a boolean")),
                    }
                }
                // A boolean field read with a boolean default: true where the field is true, or where it is missing
                // and the default is true. Spelled with explicit null checks so a negation keeps the evaluator's answer.
                "default" if args.len() == 2 && matches!(args[1], Value::Bool(_)) => {
                    let Some(field) = as_field_in(&args[0], Some(ctx))? else {
                        return row_free_predicate(expr, ctx).unwrap_or_else(|| Err(shape("default names no row field")));
                    };
                    let is_true = RowPredicate::Compare { field: field.clone(), op: RowCompareOp::Eq, value: Value::Bool(true) };
                    Ok(if args[1] == Value::Bool(true) {
                        RowPredicate::Any { of: vec![RowPredicate::IsNull { field, is_null: true }, is_true] }
                    } else {
                        RowPredicate::All { of: vec![RowPredicate::IsNull { field, is_null: false }, is_true] }
                    })
                }
                "not" if args.len() == 1 => Ok(match compile_expr(&args[0], ctx, required, false, scope)? {
                    RowPredicate::Const { value } => RowPredicate::Const { value: !value },
                    of => RowPredicate::Not { of: Box::new(of) },
                }),
                "validate/required" if args.len() == 1 => {
                    // Equal to "not null" where the field is ordered against a number in the same chain, and to "not null
                    // and not empty" where it is ordered against a text constant (a string, or a date or an instant
                    // written as text): a string is "required" only when non-empty.
                    match as_field_in(&args[0], Some(ctx))? {
                        Some(field) if scope.numeric.contains(&field) => Ok(RowPredicate::IsNull {
                            field,
                            is_null: false,
                        }),
                        Some(field) if scope.text.contains(&field) => Ok(RowPredicate::All {
                            of: vec![
                                RowPredicate::IsNull { field: field.clone(), is_null: false },
                                RowPredicate::Compare { field, op: RowCompareOp::Ne, value: Value::string("") },
                            ],
                        }),
                        Some(_) => Err(shape(
                            "validate/required is a null check only on a field ordered against a number or a text constant",
                        )),
                        None => row_free_predicate(expr, ctx)
                            .unwrap_or_else(|| Err(shape("validate/required names no row field"))),
                    }
                }
                "array/includes" if args.len() == 2 => {
                    // A missing or null needle is simply not in the list (the evaluator answers false, as a
                    // member leaf does), so a member leaf needs no presence guard.
                    if let Some(field) = as_field_in(&args[1], Some(ctx))? {
                        let values = list_of(&args[0], ctx)?;
                        if values.is_empty() {
                            return Ok(RowPredicate::Const { value: false });
                        }
                        Ok(RowPredicate::Member { field, values })
                    } else if let Some(field) = empty_list_defaulted_field(&args[0], ctx)? {
                        match term(&args[1], ctx)? {
                            Term::Const(value) => Ok(RowPredicate::HasElement { field, value }),
                            Term::Field(_) => Err(shape("two row fields")),
                        }
                    } else if let Some(field) = as_field_in(&args[0], Some(ctx))? {
                        erroring_leaf(&field, required, exact)?;
                        match term(&args[1], ctx)? {
                            Term::Const(value) => Ok(RowPredicate::HasElement { field, value }),
                            Term::Field(_) => Err(shape("two row fields")),
                        }
                    } else {
                        // Reads no row: both sides are constants for this dispatch (a role list tested against
                        // `@user.role`), so it is decided here like a comparison of two constants.
                        let list = list_of(&args[0], ctx)?;
                        match term(&args[1], ctx)? {
                            Term::Const(needle) => Ok(RowPredicate::Const {
                                value: list.iter().any(|item| same_value(item, &needle)),
                            }),
                            Term::Field(_) => Err(shape("array/includes names no row field")),
                        }
                    }
                }
                "str/includes" if args.len() == 2 => {
                    let Term::Const(Value::String(text)) = term(&args[1], ctx)? else {
                        return Err(shape("str/includes needle is not a constant string"));
                    };
                    if let Some(field) = as_field_in(&args[0], Some(ctx))? {
                        erroring_leaf(&field, required, exact)?;
                        return Ok(RowPredicate::Contains {
                            field,
                            text: text.into_inner(),
                            case_sensitive: true,
                        });
                    }
                    if let Some([lower_head, lower_arg]) = args[0].as_boxed_list() {
                        if lower_head.as_str() == Some("str/lower") {
                            if let Some(field) = as_field_in(lower_arg, Some(ctx))? {
                                erroring_leaf(&field, required, exact)?;
                                if text.to_lowercase() != text {
                                    return Err(shape(
                                        "case-insensitive needle is not already lower case",
                                    ));
                                }
                                return Ok(RowPredicate::Contains {
                                    field,
                                    text: text.into_inner(),
                                    case_sensitive: false,
                                });
                            }
                        }
                    }
                    Err(shape("str/includes haystack is not a row field"))
                }
                other => match compare_op_of(other) {
                    Some(op) if args.len() == 2 => {
                        if op == RowCompareOp::Eq {
                            if let Some(predicate) = defaulted_equality(&args[0], &args[1], ctx, required, scope)
                                .or_else(|| defaulted_equality(&args[1], &args[0], ctx, required, scope))
                            {
                                return predicate;
                            }
                        }
                        let binding_value = |v: &Value| matches!(v, Value::String(s) if s.starts_with('@') && !(s.as_str() == "@entity" || s.starts_with("@entity.")));
                        let (left, right) = (term(&args[0], ctx), term(&args[1], ctx));
                        let terms = match (left, right) {
                            // A comparison that reads no row is one answer for the whole read, whatever its
                            // operands hold (`(= @user.permissions null)` with a list of permissions).
                            (Err(Fail::Not(_)), _) | (_, Err(Fail::Not(_))) if !reads_row(expr) => {
                                return row_free_predicate(expr, ctx)
                                    .unwrap_or_else(|| Err(shape("a comparison needs one row field and one constant")));
                            }
                            (Err(Fail::Unresolved(_)), Ok(Term::Const(c)))
                                if binding_value(&args[0]) =>
                            {
                                (Term::Const(Value::Null), Term::Const(c))
                            }
                            (Ok(Term::Const(c)), Err(Fail::Unresolved(_)))
                                if binding_value(&args[1]) =>
                            {
                                (Term::Const(c), Term::Const(Value::Null))
                            }
                            // A held root missing only the path reads null, as the evaluator reads it (G-CROSS-942).
                            (Err(Fail::Unresolved(_)), Ok(Term::Field(f)))
                                if binding_value(&args[0]) && root_held(&args[0], ctx) =>
                            {
                                (Term::Const(Value::Null), Term::Field(f))
                            }
                            (Ok(Term::Field(f)), Err(Fail::Unresolved(_)))
                                if binding_value(&args[1]) && root_held(&args[1], ctx) =>
                            {
                                (Term::Field(f), Term::Const(Value::Null))
                            }
                            (Err(fault @ Fail::Not(NotExpressible::Fault(_))), _)
                            | (_, Err(fault @ Fail::Not(NotExpressible::Fault(_)))) => return Err(fault),
                            (left, right) => (left?, right?),
                        };
                        match terms {
                            (Term::Field(field), Term::Const(value)) => {
                                compare_leaf_of(field, op, value, required, scope)
                            }
                            (Term::Const(value), Term::Field(field)) => {
                                compare_leaf_of(field, op.flipped(), value, required, scope)
                            }
                            (Term::Const(left), Term::Const(right))
                                if matches!(op, RowCompareOp::Eq | RowCompareOp::Ne)
                                    && (same_scalar_kind(&left, &right)
                                        || left.is_null()
                                        || right.is_null()) =>
                            {
                                let equal = if left.is_null() || right.is_null() {
                                    left.is_null() && right.is_null()
                                } else {
                                    same_value(&left, &right)
                                };
                                Ok(RowPredicate::Const {
                                    value: equal == (op == RowCompareOp::Eq),
                                })
                            }
                            _ => Err(shape("a comparison needs one row field and one constant")),
                        }
                    }
                    _ => row_free_predicate(expr, ctx)
                        .unwrap_or_else(|| Err(Fail::Not(NotExpressible::Operator(other.to_string())))),
                },
            }
        }
        _ => Err(shape("not a predicate form")),
    }
}

/// Compile an S-expression (as a `Value`) over `@entity` fields and literals into a [`RowPredicate`].
/// `@user`, `@payload`, `@config`, `@now` and the like are specialised to their value in `ctx`. A policy
/// whose binding names nothing is [`NotExpressible::Unbound`]; one reading an absent `@user` (a signed-out viewer)
/// or missing only a path under a held root hides every row; a filter that cannot be specialised is [`NotExpressible::Binding`]. The compiler never drops a conjunct.
///
/// The evaluator reads a missing or null value as below a number while a predicate fails the comparison.
/// `orb validate` rejects an ordering over a field that can be missing unless the program guards it (ORB_X_ORDERING_OPTIONAL_OPERAND),
/// so an ordering comparison compiles on a field `required` says the entity declares required or defaulted, or when
/// a direct conjunct of an enclosing `and` is a presence guard on it: a null field then makes the whole
/// conjunction false in both worlds.
pub fn compile_predicate(
    expr: &Value,
    ctx: &BindingContext,
    role: PredicateRole,
    required: &dyn Fn(&str) -> bool,
) -> Result<RowPredicate, NotExpressible> {
    match compile_expr(expr, ctx, required, true, &Scope::default()) {
        Ok(predicate) => Ok(predicate),
        Err(Fail::Not(why)) => Err(why),
        Err(Fail::Unresolved(binding)) => match role {
            PredicateRole::Policy => match OirBinding::root_of(&binding) {
                Some(OirBindingRootRef::User) => Ok(RowPredicate::Const { value: false }),
                // An `@held` path is absent only when its memberships could not be read.
                Some(OirBindingRootRef::Local("held")) => Err(NotExpressible::Unbound(binding)),
                _ if ctx.root_is_held(&binding) => Ok(RowPredicate::Const { value: false }),
                _ => Err(NotExpressible::Unbound(binding)),
            },
            PredicateRole::Filter => Err(NotExpressible::Binding(binding)),
        },
    }
}

/// A fetch `filter` in the object form `{ field: value, ... }` as the equality conjunction it means,
/// `(and (= row.field value) ...)` (one field is its equality alone: `and` takes two or more); `{}` is the empty
/// conjunction, `true`. Any other form is returned as is.
pub fn lower_object_filter(filter: &Value) -> std::borrow::Cow<'_, Value> {
    use std::borrow::Cow;
    let Value::Object(map) = filter else {
        return Cow::Borrowed(filter);
    };
    if map.is_empty() {
        return Cow::Owned(Value::Bool(true));
    }
    let mut conjunction = vec![Value::string("and")];
    for (field, value) in map {
        conjunction.push(Value::array(vec![
            Value::String(("=".to_string()).into()),
            Value::Array(
                vec![
                    Value::String(("object/get".to_string()).into()),
                    Value::String(("@entity".to_string()).into()),
                    Value::String(field.clone()),
                ]
                .into(),
            ),
            value.clone(),
        ]));
    }
    if conjunction.len() == 2 {
        return Cow::Owned(conjunction.pop().expect("one equality"));
    }
    Cow::Owned(Value::array(conjunction))
}

/// The `RowOrder` of a fetch's `(field, descending)` spec.
pub fn order_of(field: &str, descending: bool) -> Result<RowOrder, NotExpressible> {
    if field.contains('.') || field.contains('[') {
        return Err(NotExpressible::Shape(
            "an order field that is a path".to_string(),
        ));
    }
    Ok(RowOrder {
        field: field.to_string(),
        direction: if descending {
            RowDirection::Desc
        } else {
            RowDirection::Asc
        },
    })
}

#[cfg(test)]
mod row_free_call_tests {
    use super::*;

    const BEYOND_EXACT: i64 = 9_007_199_254_740_993;

    fn member_of(list: Vec<Value>) -> Result<RowPredicate, NotExpressible> {
        let filter = Value::array(vec![Value::string("array/includes"), Value::array(list), Value::string("@entity.n")]);
        compile_predicate(&filter, &BindingContext::new(), PredicateRole::Filter, &|_| false)
    }

    fn compile_filter(filter: serde_json::Value) -> Result<RowPredicate, NotExpressible> {
        let filter = orbital_core_base::json_value::from_json_value(&filter).expect("filter");
        compile_predicate(&filter, &BindingContext::new(), PredicateRole::Filter, &|_| false)
    }

    fn items_for_viewer(list: serde_json::Value, payload: serde_json::Value) -> Vec<Value> {
        let read = |json: &serde_json::Value| orbital_core_base::json_value::from_json_value(json).expect("a value");
        let mut ctx = BindingContext::new();
        ctx.set_user(read(&serde_json::json!({ "id": "ana" })));
        ctx.set_payload(read(&payload));
        list_of(&read(&list), &ctx).ok().expect("a list of scalars")
    }

    #[test]
    fn an_item_of_a_bound_list_spelled_like_a_binding_is_data() {
        let sent = serde_json::json!({ "ids": ["@user.id", "@user.absent", "to @user.id", "b"] });
        let held = ["@user.id", "@user.absent", "to @user.id", "b"].map(Value::string).to_vec();
        assert_eq!(items_for_viewer(serde_json::json!("@payload.ids"), sent), held);
    }

    #[test]
    fn control_an_item_a_config_list_names_is_the_bindings_value() {
        let read = |json: serde_json::Value| orbital_core_base::json_value::from_json_value(&json).expect("a value");
        let mut ctx = BindingContext::new();
        ctx.set_user(read(serde_json::json!({ "id": "ana" })));
        ctx.set_config(read(serde_json::json!({ "ids": ["@user.id", "b"] })));
        let items = list_of(&Value::string("@config.ids"), &ctx).ok().expect("a list of scalars");
        assert_eq!(items, vec![Value::string("ana"), Value::string("b")]);
    }

    #[test]
    fn control_an_item_the_program_wrote_is_the_bindings_value() {
        let items = items_for_viewer(serde_json::json!(["@user.id", "b"]), serde_json::json!({}));
        assert_eq!(items, vec![Value::string("ana"), Value::string("b")]);
    }

    #[test]
    fn a_row_free_part_that_does_not_evaluate_is_a_fault_even_behind_an_inexpressible_operand() {
        let fault = serde_json::json!(["=", "@entity.n", ["/", "a", 1]]);
        let inexpressible = serde_json::json!(["custom/op", "@entity.n"]);
        for filter in [fault.clone(), serde_json::json!(["and", inexpressible, fault])] {
            let compiled = compile_filter(filter);
            assert!(matches!(compiled, Err(NotExpressible::Fault(_))), "{compiled:?}");
        }
    }

    #[test]
    fn control_an_inexpressible_operand_with_no_fault_stays_inexpressible() {
        let compiled = compile_filter(serde_json::json!(["and", ["custom/op", "@entity.n"], ["=", "@entity.n", ["/", 2, 1]]]));
        assert!(matches!(compiled, Err(NotExpressible::Operator(_))), "{compiled:?}");
    }

    #[test]
    fn a_call_holding_an_int_with_no_literal_is_not_read_as_a_literal_list() {
        let compiled = member_of(vec![Value::string("str/concat"), Value::Int(BEYOND_EXACT)]);
        assert!(matches!(compiled, Err(NotExpressible::Fault(_))), "{compiled:?}");
    }

    fn value(json: serde_json::Value) -> Value {
        orbital_core_base::json_value::from_json_value(&json).expect("value")
    }

    #[test]
    fn a_policy_binding_that_names_nothing_fails_the_read_and_leaves_no_row() {
        let policy = value(serde_json::json!(["not", ["=", "@entity.owner", "@payload.who"]]));
        let ctx = BindingContext::new();
        let compiled = compile_predicate(&policy, &ctx, PredicateRole::Policy, &|_| false);
        assert_eq!(compiled, Err(NotExpressible::Unbound("@payload.who".to_string())));
        let mut rows = vec![value(serde_json::json!({ "id": "a", "owner": "u1" }))];
        let read = crate::entity_access::apply_read_access(&mut rows, Some(&crate::entity_access::Policy::new(policy)), None, &ctx, "Row");
        assert!(read.is_err() && rows.is_empty(), "{read:?} {rows:?}");
    }

    #[test]
    fn control_a_policy_reading_user_for_a_signed_out_viewer_hides_every_row_without_an_error() {
        let policy = value(serde_json::json!(["=", "@entity.owner", "@user.id"]));
        let ctx = BindingContext::new();
        let compiled = compile_predicate(&policy, &ctx, PredicateRole::Policy, &|_| false);
        assert_eq!(compiled, Ok(RowPredicate::Const { value: false }));
        let mut rows = vec![value(serde_json::json!({ "id": "a", "owner": "u1" }))];
        let read = crate::entity_access::apply_read_access(&mut rows, Some(&crate::entity_access::Policy::new(policy)), None, &ctx, "Row");
        assert!(read.is_ok() && rows.is_empty(), "{read:?} {rows:?}");
    }

    #[test]
    fn control_a_policy_missing_only_a_path_under_a_held_root_hides_every_row() {
        let policy = value(serde_json::json!(["array/includes", ["default", "@entity.access", []], "@user.email"]));
        let ctx = orbital_core_eval::evaluator::context::BindingContextBuilder::new()
            .user(value(serde_json::json!({ "id": "u1" })))
            .build();
        let compiled = compile_predicate(&policy, &ctx, PredicateRole::Policy, &|_| false);
        assert_eq!(compiled, Ok(RowPredicate::Const { value: false }));
    }

    #[test]
    fn control_a_literal_list_holding_that_int_is_a_member_list() {
        let compiled = member_of(vec![Value::Int(BEYOND_EXACT), Value::Int(1)]);
        assert!(matches!(compiled, Ok(RowPredicate::Member { .. })), "{compiled:?}");
    }
}
