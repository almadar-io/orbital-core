//! Array operators.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;
use orbital_core_base::array_data::{ArrayData, ListView};
use orbital_core_base::value::{Shared, ValueMap};
use crate::evaluator::literal_list::{callback_kind, ListKind};
use std::borrow::Cow;
use std::sync::Arc;

/// The numbers `array/sum` / `max` / `min` / `avg` fold: each element (or its `args[1]` field), which must be a
/// number or an int; any other kind, or an object missing the field, is an error.
fn numbers_of(args: &[&Value], _ctx: &BindingContext) -> Result<Vec<Value>, OrbitalError> {
    let arr = args[0];
    let array = require_array!(arr);
    let key = match args.get(1).copied() {
        Some(k) => Some(k.text()?.to_string()),
        None => None,
    };
    let mut numbers = Vec::with_capacity(array.len());
    for item in array.view().iter() {
        let value = match &key {
            Some(k) => match item
                .as_object()
                .ok_or_else(|| item.kind_error("object"))?
                .get(k)
            {
                None | Some(Value::Null) => continue,
                Some(field) => field,
            },
            None => item.as_ref(),
        };
        if !value.is_numeric() {
            return Err(value.kind_error("number").into());
        }
        numbers.push(value.clone());
    }
    Ok(numbers)
}

enum Packed<'a> {
    Ints(&'a [i64]),
    Floats(&'a [f64]),
}

/// The packed run a no-key numeric fold reads directly: a packed list with no field argument; an empty one reads as
/// the empty boxed list does.
fn packed_numbers<'a>(args: &[&'a Value]) -> Option<Packed<'a>> {
    if args.get(1).is_some() {
        return None;
    }
    let view = args[0].as_list()?;
    if view.is_empty() {
        return (view.as_i64().is_some() || view.as_f64().is_some()).then_some(Packed::Ints(&[]));
    }
    view.as_i64().map(Packed::Ints).or_else(|| view.as_f64().map(Packed::Floats))
}

fn int_sum(items: &[i64]) -> EvalResult {
    let mut sum = 0i64;
    for n in items {
        sum = sum.checked_add(*n).ok_or_else(|| EvalError::InvalidArgument("array/sum: int overflow".to_string()))?;
    }
    Ok(Value::Int(sum))
}

/// The representation a list's elements are held in; a result built from some of its elements keeps it.
#[derive(Clone, Copy)]
enum Kind {
    Boxed,
    Ints,
    Floats,
}

impl Kind {
    fn of(view: &ListView<'_>) -> Kind {
        if view.as_i64().is_some() {
            Kind::Ints
        } else if view.as_f64().is_some() {
            Kind::Floats
        } else {
            Kind::Boxed
        }
    }

    /// A list of `items` (taken from a list of this kind) held in this kind.
    fn rebuild(self, items: Vec<Value>) -> Value {
        match self {
            Kind::Boxed => Value::array(items),
            Kind::Ints => packed_ints(items.iter().filter_map(Value::as_int).collect()),
            Kind::Floats => packed_floats(
                items
                    .iter()
                    .filter_map(|v| match v {
                        Value::Number(n) => Some(*n),
                        _ => None,
                    })
                    .collect(),
            ),
        }
    }
}

fn packed_ints(items: Vec<i64>) -> Value {
    if items.is_empty() {
        return Value::array(Vec::new());
    }
    Value::Array(Shared::new(ArrayData::i64(items)))
}

fn packed_floats(items: Vec<f64>) -> Value {
    if items.is_empty() {
        return Value::array(Vec::new());
    }
    Value::Array(Shared::new(ArrayData::f64(items)))
}

/// The elements `start..end` of a packed list as a packed list; `None` for a boxed one.
fn packed_window(array: &ArrayData, start: usize, end: usize) -> Option<Value> {
    if let Some(items) = array.as_i64() {
        return Some(packed_ints(items[start..end].to_vec()));
    }
    array.as_f64().map(|items| packed_floats(items[start..end].to_vec()))
}

fn all_ints(numbers: &[Value]) -> bool {
    numbers.iter().all(|n| matches!(n, Value::Int(_)))
}

fn floats_of(numbers: &[Value]) -> Result<Vec<f64>, OrbitalError> {
    numbers.iter().map(|n| n.number().map_err(OrbitalError::from)).collect()
}

/// A higher-order operator's callback, read once per call and applied per element: a `(fn …)` literal binds its
/// params and runs its body where it is written, and a value that is a lambda binds its own; any other value is a
/// type mismatch (the table declares the parameter as a function). Reading it once spares every element a copy of
/// the body.
pub enum Callback<'a> {
    Literal {
        params: Vec<&'a Shared<String>>,
        body: &'a SExpression,
        list: &'a Shared<Vec<SExpression>>,
    },
    Lambda {
        params: Vec<String>,
        body: Arc<SExpression>,
    },
    /// The callable the call site gives at an operand position (a value entry, see [`CallSite::invoke`]).
    Site {
        site: &'a dyn CallSite,
        index: usize,
    },
}

impl<'a> Callback<'a> {
    /// A `(fn …)` literal as written, read without evaluating anything; `None` for any other form.
    pub fn literal(callable: &'a SExpression) -> Option<Self> {
        let SExpression::Array(items) = callable else { return None };
        if items.len() < 3 || items[0].as_str() != Some("fn") {
            return None;
        }
        let params = match &items[1] {
            SExpression::String(name) => vec![name],
            SExpression::Array(names) => names
                .iter()
                .map(|name| match name {
                    SExpression::String(name) => Some(name),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        Some(Callback::Literal { params, body: &items[2], list: items })
    }

    /// The result kind a `(fn …)` literal is declared to produce; read only when a map asks, so reading a callback's
    /// shape (the trait typer does) never types its trait.
    fn kind(&self, ctx: &BindingContext) -> Option<ListKind> {
        match self {
            Callback::Literal { list, .. } => callback_kind(ctx.program_memo(), list),
            _ => None,
        }
    }

    pub fn of(callable: &'a SExpression, ctx: &BindingContext) -> Result<Self, OrbitalError> {
        if let Some(literal) = Self::literal(callable) {
            return Ok(literal);
        }
        match eval_expr(callable, ctx)? {
            Value::Lambda(l) => {
                if let Some(memo) = ctx.map_memo() {
                    memo.lock().applied_a_lambda_value();
                }
                Ok(Callback::Lambda { params: l.params.clone(), body: l.body.clone() })
            }
            other => Err(other.kind_error("function").into()),
        }
    }

    /// Run the callback on one element: `values` are bound to the parameters it declares, in order, and to nothing
    /// else (G-ORBITAL-CORE-205: no implicit `@item` or `@index`).
    pub fn apply(&self, values: Vec<Value>, ctx: &BindingContext) -> EvalResult {
        if let Callback::Site { site, index } = self {
            return site.invoke(*index, values);
        }
        match self.bound(values, ctx) {
            Some((body, child)) => eval_expr(body, &child),
            None => unreachable!("a site callback is answered before the bindings"),
        }
    }

    /// Whether the callback takes a second parameter (the position); a call-site callable always does.
    pub fn wants_index(&self) -> bool {
        match self {
            Callback::Literal { params, .. } => params.len() >= 2,
            Callback::Lambda { params, .. } => params.len() >= 2,
            Callback::Site { .. } => true,
        }
    }

    /// This callback run element after element in one scope: each element's values are bound over the last's.
    pub fn each<'s>(&'s self, ctx: &BindingContext) -> Each<'s, 'a> {
        Each { callback: self, child: ctx.child() }
    }

    /// The body and the scope it runs in for one element: `values` bound to the declared parameters, in order.
    /// `None` for a call-site callable, which binds its own.
    pub fn bound(&self, values: Vec<Value>, ctx: &BindingContext) -> Option<(&SExpression, BindingContext)> {
        let mut child = ctx.child();
        match self {
            Callback::Literal { params, body, .. } => {
                for (param, value) in params.iter().zip(values) {
                    child.set_local(crate::evaluator::LocalName::Shared((*param).clone()), value);
                }
                Some((*body, child))
            }
            Callback::Lambda { params, body } => {
                for (param, value) in params.iter().zip(values) {
                    child.set_local(param, value);
                }
                Some((&**body, child))
            }
            Callback::Site { .. } => None,
        }
    }
}

/// A [`Callback`] applied to the elements of one walk, reusing one scope.
pub struct Each<'s, 'a> {
    callback: &'s Callback<'a>,
    child: BindingContext,
}

impl Each<'_, '_> {
    /// [`Each::apply`] on an element and its position; the position is built only when the callback declares a second parameter.
    pub fn apply_indexed(&mut self, item: Value, i: usize) -> EvalResult {
        if self.callback.wants_index() {
            self.apply([item, super::util::int_of(i)])
        } else {
            self.apply([item])
        }
    }

    /// [`Callback::apply`] on one element: its declared parameters are bound to `values`, in order.
    pub fn apply<const N: usize>(&mut self, values: [Value; N]) -> EvalResult {
        match self.callback {
            Callback::Site { site, index } => site.invoke(*index, values.into()),
            Callback::Literal { params, body, .. } => {
                for (param, value) in params.iter().zip(values) {
                    self.child.set_local_again(param.as_str(), value);
                }
                eval_expr(body, &self.child)
            }
            Callback::Lambda { params, body } => {
                for (param, value) in params.iter().zip(values) {
                    self.child.set_local_again(param, value);
                }
                eval_expr(body, &self.child)
            }
        }
    }
}

/// Run a higher-order operator's callback on one element, read afresh: an operator that applies it to many elements
/// reads it once with [`Callback::of`].
pub fn apply_callback(
    callable: &SExpression,
    values: Vec<Value>,
    ctx: &BindingContext,
) -> EvalResult {
    Callback::of(callable, ctx)?.apply(values, ctx)
}

/// A count or index operand: a whole number from 0 up, else `InvalidArgument` naming the operator.
pub(super) fn whole_count(
    value: &Value,
    operator: &str,
    what: &str,
) -> Result<usize, OrbitalError> {
    if !value.is_numeric() {
        return Err(value.kind_error("number").into());
    }
    match value.as_int().filter(|n| (0..=i64::from(u32::MAX)).contains(n)) {
        Some(n) => Ok(n as usize),
        None => Err(EvalError::InvalidArgument(format!(
            "{operator}: {what} {} is not a whole number from 0 to {}",
            value.to_string_value(),
            u32::MAX
        ))
        .into()),
    }
}

// ============================================================================
// Array Operators
// ============================================================================

pub struct CountOp;
impl Operator for CountOp {
    fn operand_read(&self, operand: usize) -> orbital_core_base::ir::step::OperandRead {
        super::util::operand_read_at(operand, 0, orbital_core_base::ir::step::OperandRead::InPlace)
    }

    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        if args.is_empty() {
            return Err(OrbitalError::Eval(EvalError::ArityMismatch {
                operator: "count".to_string(),
                expected: 1,
                actual: 0,
            }));
        }

        super::with_operand(&args[0], ctx, |val| {
            let arr = val.as_list().ok_or_else(|| val.kind_error("array"))?;
            let Some(predicate) = args.get(1) else {
                return Ok(super::util::int_of(arr.len()));
            };
            counted(arr, &Callback::of(predicate, ctx)?, ctx)
        })
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "count", 1);
        let Some(arr) = args[0].as_list() else {
            return Some(Err(args[0].kind_error("array").into()));
        };
        Some(if args.len() < 2 {
            Ok(super::util::int_of(arr.len()))
        } else {
            counted(arr, &Callback::Site { site, index: 1 }, ctx)
        })
    }
}

/// How many elements of `arr` the callback accepts.
fn counted(arr: ListView<'_>, callback: &Callback, ctx: &BindingContext) -> EvalResult {
    let mut count = 0usize;
    let mut each = callback.each(ctx);
    for (i, item) in arr.iter().enumerate() {
        if each.apply_indexed(item.into_owned(), i)?.boolean()? {
            count += 1;
        }
    }
    Ok(super::util::int_of(count))
}

pub struct ArrayLenOp;
impl StrictOperator for ArrayLenOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/len", 1);
        let val = args[0];
        match val {
            Value::Array(items) => Ok(super::util::int_of(items.len())),
            other => Err(other.kind_error("array").into()),
        }
    }
}

pub struct FirstOp;
impl StrictOperator for FirstOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "first", 1);
        let val = args[0];
        match val {
            Value::Array(arr) => Ok(arr.view().get(0).map_or(Value::Null, Cow::into_owned)),
            _ => Err(OrbitalError::Eval(EvalError::TypeMismatch {
                expected: "array".to_string(),
                actual: val.type_name().to_string(),
            })),
        }
    }
}

pub struct LastOp;
impl StrictOperator for LastOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "last", 1);
        let val = args[0];
        match val {
            Value::Array(arr) => Ok(arr.view().len().checked_sub(1).and_then(|last| arr.view().get(last)).map_or(Value::Null, Cow::into_owned)),
            _ => Err(OrbitalError::Eval(EvalError::TypeMismatch {
                expected: "array".to_string(),
                actual: val.type_name().to_string(),
            })),
        }
    }
}

pub struct NthOp;
impl StrictOperator for NthOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "nth", >= 2);
        let arr = args[0];
        let idx = args[1];
        let Value::Array(array) = arr else {
            return Err(OrbitalError::Eval(EvalError::TypeMismatch {
                expected: "array".to_string(),
                actual: arr.type_name().to_string(),
            }));
        };
        let position = whole_count(idx, "nth", "index")?;
        Ok(array.view().get(position).map_or(Value::Null, Cow::into_owned))
    }
}

/// The first position holding a value equal to `needle`; a packed list is compared lane by lane, and a needle that is not a number matches none.
fn position_of(items: ListView<'_>, needle: &Value) -> Option<usize> {
    match items {
        ListView::Boxed(items) => items.iter().position(|candidate| candidate == needle),
        ListView::I64(items) => needle.is_numeric().then(|| items.iter().position(|n| Value::Int(*n) == *needle)).flatten(),
        ListView::F64(items) => needle.is_numeric().then(|| items.iter().position(|n| Value::Number(*n) == *needle)).flatten(),
    }
}

pub struct IncludesOp;
impl StrictOperator for IncludesOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "includes", >= 2);
        let arr = args[0];
        let item = args[1];
        let items = arr.as_list().ok_or_else(|| arr.kind_error("array"))?;
        Ok(Value::Bool(position_of(items, item).is_some()))
    }
}

pub struct MapOp;
impl Operator for MapOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "map", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let array = require_array!(arr);
        map_each(array, &Callback::of(&args[1], ctx)?, ctx)
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "map", 2);
        Some(listed(std::mem::take(&mut args[0])).and_then(|array| map_each(array, &Callback::Site { site, index: 1 }, ctx)))
    }
}

fn listed(value: Value) -> Result<Shared<ArrayData>, OrbitalError> {
    Ok(require_array!(value))
}

/// What the render slot being resolved kept for `callback` (EXEC-RENDER-9), when it keeps this callback's results.
fn kept<'a>(callback: &Callback, ctx: &'a BindingContext) -> Option<crate::evaluator::map_memo::Kept<'a>> {
    crate::evaluator::map_memo::Kept::open(ctx.map_memo()?, callback, ctx)
}

/// A map's results as one list: packed when the callback's declared kind is Int or Number and every result is exactly
/// that, boxed otherwise (an Int is never read as a Number or the reverse).
fn mapped(kind: Option<ListKind>, results: impl Iterator<Item = Result<Value, OrbitalError>>, capacity: usize) -> EvalResult {
    enum Built {
        Floats(Vec<f64>),
        Ints(Vec<i64>),
        Boxed(Vec<Value>),
    }
    let mut built: Option<Built> = None;
    for result in results {
        let value = result?;
        built = Some(match (built, value, kind) {
            (None, Value::Number(n), Some(ListKind::Number)) => {
                let mut v = Vec::with_capacity(capacity);
                v.push(n);
                Built::Floats(v)
            }
            (None, Value::Int(n), Some(ListKind::Int)) => {
                let mut v = Vec::with_capacity(capacity);
                v.push(n);
                Built::Ints(v)
            }
            (None, value, _) => {
                let mut v = Vec::with_capacity(capacity);
                v.push(value);
                Built::Boxed(v)
            }
            (Some(Built::Floats(mut v)), Value::Number(n), _) => {
                v.push(n);
                Built::Floats(v)
            }
            (Some(Built::Ints(mut v)), Value::Int(n), _) => {
                v.push(n);
                Built::Ints(v)
            }
            (Some(Built::Floats(v)), value, _) => {
                let mut boxed: Vec<Value> = v.into_iter().map(Value::Number).collect();
                boxed.push(value);
                Built::Boxed(boxed)
            }
            (Some(Built::Ints(v)), value, _) => {
                let mut boxed: Vec<Value> = v.into_iter().map(Value::Int).collect();
                boxed.push(value);
                Built::Boxed(boxed)
            }
            (Some(Built::Boxed(mut v)), value, _) => {
                v.push(value);
                Built::Boxed(v)
            }
        });
    }
    Ok(match built {
        None => Value::array(Vec::new()),
        Some(Built::Floats(v)) => packed_floats(v),
        Some(Built::Ints(v)) => packed_ints(v),
        Some(Built::Boxed(v)) => Value::array(v),
    })
}

fn map_each(array: Shared<ArrayData>, callback: &Callback, ctx: &BindingContext) -> EvalResult {
    if let Some(mut kept) = kept(callback, ctx) {
        let results: Result<Vec<Value>, _> = array.view().iter().enumerate().map(|(i, item)| kept.answer(i, item.as_ref(), callback, ctx)).collect();
        return Ok(Value::array(results?));
    }
    if let Some(walk) = super::super::kept_results::KeptWalk::open(callback, &array, ctx) {
        let inner = ctx.kept_child();
        let results: Result<Vec<Value>, _> = array.view().iter().enumerate().map(|(i, item)| walk.answer(i, item.as_ref(), callback, &inner)).collect();
        return Ok(Value::array(results?));
    }
    let kind = callback.kind(ctx);
    let mut each = callback.each(ctx);
    let mut array = array;
    if let Some(kind) = kind {
        if let Some(answer) = map_in_place(&mut array, kind, &mut each) {
            return answer.map(|missed| missed.map_or(Value::Array(array), Value::array));
        }
    }
    let len = array.len();
    if array.as_boxed().is_none() {
        return mapped(kind, array.view().iter().enumerate().map(|(i, item)| each.apply_indexed(item.into_owned(), i)), len);
    }
    if kind.is_none() {
        let results: Result<Vec<Value>, _> = array.into_inner().into_iter().enumerate().map(|(i, item)| each.apply_indexed(item, i)).collect();
        return Ok(Value::array(results?));
    }
    mapped(kind, array.into_inner().into_iter().enumerate().map(|(i, item)| each.apply_indexed(item, i)), len)
}

/// Maps a packed list this call alone holds into its own 8-byte slots when every result has the callback's declared
/// kind; `Some(Ok(None))` is done in place, `Some(Ok(Some(list)))` the boxed answer after a result of another shape.
fn map_in_place(array: &mut Shared<ArrayData>, kind: ListKind, each: &mut Each<'_, '_>) -> Option<Result<Option<Vec<Value>>, OrbitalError>> {
    if Shared::is_shared(array) || Shared::is_frozen(array) || array.is_empty() || array.as_boxed().is_some() {
        return None;
    }
    let mut answer = None;
    array.edit(|data| answer = Some(rewrite_slots(data, kind, each)));
    answer
}

fn rewrite_slots(data: &mut ArrayData, kind: ListKind, each: &mut Each<'_, '_>) -> Result<Option<Vec<Value>>, OrbitalError> {
    let floats = data.as_f64().is_some();
    let mut slots: Vec<u64> = match (data.f64_mut(), floats) {
        (Some(xs), _) => std::mem::take(xs).into_iter().map(f64::to_bits).collect(),
        (None, _) => match data.i64_mut() {
            Some(xs) => std::mem::take(xs).into_iter().map(|n| n as u64).collect(),
            None => unreachable!("map_in_place admits only packed lists"),
        },
    };
    let input = |slot: u64| if floats { Value::Number(f64::from_bits(slot)) } else { Value::Int(slot as i64) };
    let output = |slot: u64| match kind {
        ListKind::Number => Value::Number(f64::from_bits(slot)),
        ListKind::Int => Value::Int(slot as i64),
    };
    for i in 0..slots.len() {
        match (each.apply_indexed(input(slots[i]), i)?, kind) {
            (Value::Number(n), ListKind::Number) => slots[i] = n.to_bits(),
            (Value::Int(n), ListKind::Int) => slots[i] = n as u64,
            (other, _) => {
                let mut boxed: Vec<Value> = Vec::with_capacity(slots.len());
                boxed.extend(slots[..i].iter().map(|&slot| output(slot)));
                boxed.push(other);
                for (j, &slot) in slots.iter().enumerate().skip(i + 1) {
                    boxed.push(each.apply_indexed(input(slot), j)?);
                }
                return Ok(Some(boxed));
            }
        }
    }
    *data = match kind {
        ListKind::Number => ArrayData::f64(slots.into_iter().map(f64::from_bits).collect()),
        ListKind::Int => ArrayData::i64(slots.into_iter().map(|slot| slot as i64).collect()),
    };
    Ok(None)
}

/// The first element the predicate accepts with its position, or every element it accepts.
fn accepted(array: Shared<ArrayData>, callback: &Callback, ctx: &BindingContext, all: bool) -> Result<Vec<Value>, OrbitalError> {
    let mut kept = Vec::new();
    let mut held = self::kept(callback, ctx);
    let mut each = callback.each(ctx);
    for (i, item) in array.view().iter().enumerate() {
        let answer = match &mut held {
            Some(held) => held.answer(i, &item, callback, ctx)?,
            None => each.apply_indexed(item.clone().into_owned(), i)?,
        };
        if answer.boolean()? {
            kept.push(item.into_owned());
            if !all {
                break;
            }
        }
    }
    Ok(kept)
}

/// Whether the predicate answers `wanted` for some element: `some` looks for a `true`, `every` for a `false`.
fn any_answers(array: Shared<ArrayData>, callback: &Callback, ctx: &BindingContext, wanted: bool) -> Result<bool, OrbitalError> {
    let mut held = kept(callback, ctx);
    let mut each = callback.each(ctx);
    for (i, item) in array.view().iter().enumerate() {
        let answer = match &mut held {
            Some(held) => held.answer(i, &item, callback, ctx)?,
            None => each.apply_indexed(item.into_owned(), i)?,
        };
        if answer.boolean()? == wanted {
            return Ok(true);
        }
    }
    Ok(false)
}

fn accepted_list(array: Shared<ArrayData>, callback: &Callback, ctx: &BindingContext) -> EvalResult {
    let kind = Kind::of(&array.view());
    Ok(kind.rebuild(accepted(array, callback, ctx, true)?))
}

pub struct FilterOp;
impl Operator for FilterOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "filter", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let array = require_array!(arr);
        accepted_list(array, &Callback::of(&args[1], ctx)?, ctx)
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "filter", 2);
        Some(
            listed(std::mem::take(&mut args[0]))
                .and_then(|array| accepted_list(array, &Callback::Site { site, index: 1 }, ctx)),
        )
    }
}

pub struct FindOp;
impl Operator for FindOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "find", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let predicate = &args[1];

        let array = require_array!(arr);
        Ok(accepted(array, &Callback::of(predicate, ctx)?, ctx, false)?.pop().unwrap_or(Value::Null))
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "find", 2);
        Some(
            listed(std::mem::take(&mut args[0]))
                .and_then(|array| accepted(array, &Callback::Site { site, index: 1 }, ctx, false))
                .map(|mut found| found.pop().unwrap_or(Value::Null)),
        )
    }
}

// ============================================================================
// Phase 2.1: Array Essentials
// ============================================================================

/// array/slice - Extract portion of array
pub struct ArraySliceOp;
impl StrictOperator for ArraySliceOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        // ["slice", arr, start, end?]
        require_arity!(args, "slice", >= 2);
        let arr = args[0];
        let start = args[1];

        let array = require_array!(arr);

        let start_idx = whole_count(start, "slice", "start")?.min(array.len());
        let end_idx = match args.get(2).copied() {
            Some(end) => whole_count(end, "slice", "end")?.min(array.len()),
            None => array.len(),
        };

        if start_idx >= end_idx {
            return Ok(Value::array(vec![]));
        }

        if let Some(window) = packed_window(array, start_idx, end_idx) {
            return Ok(window);
        }
        Ok(Value::array(array.view().iter().skip(start_idx).take(end_idx - start_idx).map(Cow::into_owned).collect::<Vec<Value>>()))
    }
}

/// array/concat - Concatenate arrays
pub struct ArrayConcatOp;
owning_operator!(ArrayConcatOp);
impl OwningOperator for ArrayConcatOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        let Some((first, rest)) = args.split_first_mut() else {
            return Ok(Value::array(Vec::new()));
        };
        let mut parts = vec![require_array!(std::mem::take(first))];
        for arg in rest.iter_mut() {
            parts.push(require_array!(std::mem::take(arg)));
        }
        let kinds: Vec<Kind> = parts.iter().filter(|p| !p.is_empty()).map(|p| Kind::of(&p.view())).collect();
        if let Some(first_kind) = kinds.first() {
            if matches!(first_kind, Kind::Ints) && kinds.iter().all(|k| matches!(k, Kind::Ints)) {
                return Ok(packed_ints(parts.iter().filter_map(|p| p.as_i64()).flatten().copied().collect()));
            }
            if matches!(first_kind, Kind::Floats) && kinds.iter().all(|k| matches!(k, Kind::Floats)) {
                return Ok(packed_floats(parts.iter().filter_map(|p| p.as_f64()).flatten().copied().collect()));
            }
        }
        let mut parts = parts.into_iter();
        let mut result = parts.next().unwrap_or_default();
        for more in parts {
            result.boxed_mut().extend(more.into_inner());
        }
        Ok(Value::Array(result))
    }
}

/// array/append - Add element to end of array
pub struct ArrayAppendOp;
owning_operator!(ArrayAppendOp);
impl OwningOperator for ArrayAppendOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "append", >= 2);
        let arr = std::mem::take(&mut args[0]);
        let item = std::mem::take(&mut args[1]);

        let mut array = require_array!(arr);

        if let (Value::Int(n), Some(items)) = (&item, array.i64_mut()) {
            items.push(*n);
        } else if let (Value::Number(n), Some(items)) = (&item, array.f64_mut()) {
            items.push(*n);
        } else {
            array.boxed_mut().push(item);
        }
        Ok(Value::Array(array))
    }
}

fn sort_rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Number(_) | Value::Int(_) => 2,
        Value::String(_) => 3,
        Value::Array(_) => 4,
        _ => 5,
    }
}

/// Total order of two present (non-null) values (so `sort_by` can never panic): boolean < number (NaN last) <
/// string < array < other, then by value; `array/sort` places null after every value in both directions. Twin of almadar-evaluator `compareSortValues`.
fn sort_order(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (ra, rb) = (sort_rank(a), sort_rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Number(x), Value::Number(y)) => match (x.is_nan(), y.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            _ => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        },
        (Value::Int(_), Value::Int(_) | Value::Number(_)) | (Value::Number(_), Value::Int(_)) => {
            let nan = |v: &Value| matches!(v, Value::Number(n) if n.is_nan());
            match (nan(a), nan(b)) {
                (true, _) => Ordering::Greater,
                (_, true) => Ordering::Less,
                _ => a.compare(b).unwrap_or(Ordering::Equal),
            }
        }
        (Value::String(x), Value::String(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}

/// array/sort `(arr, key?, dir?)` - sorted copy; `key` orders objects by that field (null or empty = the
/// elements themselves), `dir` is "asc" (default) or "desc". Stable. Null and a row missing the key sort last in
/// both directions. Twin of
/// almadar-evaluator `evalArraySort`.
pub struct ArraySortOp;
owning_operator!(ArraySortOp);
impl OwningOperator for ArraySortOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "sort", 1);
        let arr = std::mem::take(&mut args[0]);
        let mut array = require_array!(arr);

        let key = match args.get(1) {
            Some(k) => match k {
                Value::Null => None,
                Value::String(s) if s.is_empty() => None,
                Value::String(s) => Some(s.clone()),
                other => return Err(other.kind_error("string").into()),
            },
            None => None,
        };
        let ascending = match args.get(2) {
            Some(d) => {
                let dir = d;
                match dir.text()? {
                    "asc" => true,
                    "desc" => false,
                    other => {
                        return Err(EvalError::InvalidArgument(format!(
                            "sort: direction \"{other}\" is neither \"asc\" nor \"desc\""
                        ))
                        .into())
                    }
                }
            }
            None => true,
        };

        let field = |v: &Value| -> Value {
            match &key {
                Some(k) => v
                    .as_object()
                    .and_then(|o| o.get(k.as_str()))
                    .cloned()
                    .unwrap_or(Value::Null),
                None => v.clone(),
            }
        };
        let mut anchor: Option<Value> = None;
        let checked = if key.is_none() && array.as_boxed_or_empty().is_none() { ListView::Boxed(&[]) } else { array.view() };
        for item in checked.iter() {
            let sort_key = field(&item);
            if sort_key.is_null() {
                continue;
            }
            match &anchor {
                None => anchor = Some(sort_key),
                Some(first)
                    if !(first.is_numeric() && sort_key.is_numeric())
                        && std::mem::discriminant(first) != std::mem::discriminant(&sort_key) =>
                {
                    return Err(sort_key.kind_error(first.type_name()).into());
                }
                Some(_) => {}
            }
        }
        if key.is_none() {
            if let Some(items) = array.i64_mut() {
                if ascending {
                    items.sort();
                } else {
                    items.sort_by(|a, b| b.cmp(a));
                }
                return Ok(Value::Array(array));
            }
            if let Some(items) = array.f64_mut() {
                let order = |x: &f64, y: &f64| match (x.is_nan(), y.is_nan()) {
                    (true, true) => std::cmp::Ordering::Equal,
                    (true, false) => std::cmp::Ordering::Greater,
                    (false, true) => std::cmp::Ordering::Less,
                    _ => x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal),
                };
                if ascending {
                    items.sort_by(order);
                } else {
                    items.sort_by(|a, b| order(a, b).reverse());
                }
                return Ok(Value::Array(array));
            }
        }
        array.boxed_mut().sort_by(|a, b| {
            let (x, y) = (field(a), field(b));
            match (x.is_null(), y.is_null()) {
                (true, true) => return std::cmp::Ordering::Equal,
                (true, false) => return std::cmp::Ordering::Greater,
                (false, true) => return std::cmp::Ordering::Less,
                (false, false) => {}
            }
            let ord = sort_order(&x, &y);
            if ascending {
                ord
            } else {
                ord.reverse()
            }
        });

        Ok(Value::Array(array))
    }
}

/// array/unique - Remove duplicates
pub struct ArrayUniqueOp;
owning_operator!(ArrayUniqueOp);
impl OwningOperator for ArrayUniqueOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "unique", 1);
        let arr = std::mem::take(&mut args[0]);

        let array = require_array!(arr);

        if let Some(items) = array.as_i64() {
            let mut seen = std::collections::HashSet::new();
            return Ok(packed_ints(items.iter().copied().filter(|n| seen.insert(*n)).collect()));
        }
        if let Some(items) = array.as_f64() {
            let mut kept: Vec<f64> = Vec::new();
            for n in items {
                if !kept.contains(n) {
                    kept.push(*n);
                }
            }
            return Ok(packed_floats(kept));
        }
        let items = array.into_inner();
        if items.len() < 2 {
            return Ok(Value::array(items));
        }
        let mut kept: Vec<Value> = Vec::new();
        let mut at: std::collections::HashMap<u64, Vec<usize>> = Default::default();
        for item in items {
            let alike = at.entry(item.equal_hash()).or_default();
            if !alike.iter().any(|i| kept[*i] == item) {
                alike.push(kept.len());
                kept.push(item);
            }
        }
        Ok(Value::array(kept))
    }
}

/// array/indexOf - Find index of element
pub struct ArrayIndexOfOp;
impl StrictOperator for ArrayIndexOfOp {
    fn apply(&self, args: &[&Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "indexOf", >= 2);
        let arr = args[0];
        let needle = args[1];

        let array = require_array!(arr);

        Ok(position_of(array.view(), needle).map_or(Value::Int(-1), super::util::int_of))
    }
}

/// array/every - Test all elements
pub struct ArrayEveryOp;
impl Operator for ArrayEveryOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "every", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let predicate = &args[1];

        let array = require_array!(arr);
        Ok(Value::Bool(!any_answers(array, &Callback::of(predicate, ctx)?, ctx, false)?))
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "every", 2);
        Some(
            listed(std::mem::take(&mut args[0]))
                .and_then(|array| any_answers(array, &Callback::Site { site, index: 1 }, ctx, false))
                .map(|refused| Value::Bool(!refused)),
        )
    }
}

/// array/some - Test any element
pub struct ArraySomeOp;
impl Operator for ArraySomeOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "some", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let predicate = &args[1];

        let array = require_array!(arr);
        Ok(Value::Bool(any_answers(array, &Callback::of(predicate, ctx)?, ctx, true)?))
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "some", 2);
        Some(
            listed(std::mem::take(&mut args[0]))
                .and_then(|array| any_answers(array, &Callback::Site { site, index: 1 }, ctx, true))
                .map(Value::Bool),
        )
    }
}

/// array/sum - Sum numeric array
pub struct ArraySumOp;
impl StrictOperator for ArraySumOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "sum", 1);
        match packed_numbers(args) {
            Some(Packed::Ints(items)) => return int_sum(items),
            Some(Packed::Floats(items)) => return Ok(Value::Number(items.iter().sum())),
            None => {}
        }
        let numbers = numbers_of(args, ctx)?;
        if all_ints(&numbers) {
            let mut sum = 0i64;
            for n in &numbers {
                sum = n
                    .as_int()
                    .and_then(|n| sum.checked_add(n))
                    .ok_or_else(|| EvalError::InvalidArgument("array/sum: int overflow".to_string()))?;
            }
            return Ok(Value::Int(sum));
        }

        Ok(Value::Number(floats_of(&numbers)?.into_iter().sum()))
    }
}

// ============================================================================
// Phase 3.1: Array Advanced
// ============================================================================

/// array/prepend - Add element to beginning
pub struct ArrayPrependOp;
owning_operator!(ArrayPrependOp);
impl OwningOperator for ArrayPrependOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "prepend", >= 2);
        let arr = std::mem::take(&mut args[0]);
        let item = std::mem::take(&mut args[1]);

        let mut array = require_array!(arr);

        if let (Value::Int(n), Some(items)) = (&item, array.i64_mut()) {
            items.insert(0, *n);
        } else if let (Value::Number(n), Some(items)) = (&item, array.f64_mut()) {
            items.insert(0, *n);
        } else {
            array.boxed_mut().insert(0, item);
        }
        Ok(Value::Array(array))
    }
}

/// array/insert - Insert element at index
pub struct ArrayInsertOp;
owning_operator!(ArrayInsertOp);
impl OwningOperator for ArrayInsertOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "insert", >= 3);
        let arr = std::mem::take(&mut args[0]);
        let idx = whole_count(&args[1], "insert", "index")?;
        let item = std::mem::take(&mut args[2]);

        let mut array = require_array!(arr);

        if idx > array.len() {
            return Err(EvalError::InvalidArgument(format!(
                "insert: index {idx} is past the end of a {}-item array",
                array.len()
            ))
            .into());
        }
        if let (Value::Int(n), Some(items)) = (&item, array.i64_mut()) {
            items.insert(idx, *n);
        } else if let (Value::Number(n), Some(items)) = (&item, array.f64_mut()) {
            items.insert(idx, *n);
        } else {
            array.boxed_mut().insert(idx, item);
        }
        Ok(Value::Array(array))
    }
}

/// array/remove - Remove element at index
pub struct ArrayRemoveOp;
owning_operator!(ArrayRemoveOp);
impl OwningOperator for ArrayRemoveOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "remove", >= 2);
        let arr = std::mem::take(&mut args[0]);
        let idx = whole_count(&args[1], "remove", "index")?;

        let mut array = require_array!(arr);

        if idx >= array.len() {
            return Err(EvalError::InvalidArgument(format!(
                "remove: index {idx} is outside a {}-item array",
                array.len()
            ))
            .into());
        }
        if let Some(items) = array.i64_mut() {
            items.remove(idx);
        } else if let Some(items) = array.f64_mut() {
            items.remove(idx);
        } else {
            array.boxed_mut().remove(idx);
        }
        Ok(Value::Array(array))
    }
}

/// array/reverse - Reverse order
pub struct ArrayReverseOp;
owning_operator!(ArrayReverseOp);
impl OwningOperator for ArrayReverseOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "reverse", 1);
        let arr = std::mem::take(&mut args[0]);

        let mut array = require_array!(arr);

        if let Some(items) = array.i64_mut() {
            items.reverse();
        } else if let Some(items) = array.f64_mut() {
            items.reverse();
        } else {
            array.boxed_mut().reverse();
        }
        Ok(Value::Array(array))
    }
}

/// array/flatten - Flatten nested arrays (one level)
pub struct ArrayFlattenOp;
owning_operator!(ArrayFlattenOp);
impl OwningOperator for ArrayFlattenOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "flatten", 1);
        let arr = std::mem::take(&mut args[0]);

        let array = require_array!(arr);

        if let Some(outer) = array.as_boxed() {
            let lists: Vec<&Shared<ArrayData>> = outer.iter().filter_map(|v| if let Value::Array(a) = v { Some(a) } else { None }).collect();
            if !lists.is_empty() && lists.len() == outer.len() {
                if lists.iter().all(|a| a.as_i64().is_some()) {
                    return Ok(packed_ints(lists.iter().flat_map(|a| a.as_i64().unwrap_or_default().iter().copied()).collect()));
                }
                if lists.iter().all(|a| a.as_f64().is_some()) {
                    return Ok(packed_floats(lists.iter().flat_map(|a| a.as_f64().unwrap_or_default().iter().copied()).collect()));
                }
            }
        }

        let mut result = Vec::new();
        for item in array.into_inner() {
            match item {
                Value::Array(inner) => result.extend(inner.into_inner()),
                other => return Err(other.kind_error("array").into()),
            }
        }
        Ok(Value::array(result))
    }
}

/// array/zip - Combine arrays pairwise
pub struct ArrayZipOp;
owning_operator!(ArrayZipOp);
impl OwningOperator for ArrayZipOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "zip", >= 2);
        let arr1 = std::mem::take(&mut args[0]);
        let arr2 = std::mem::take(&mut args[1]);

        let array1 = match arr1 {
            Value::Array(a) => a,
            _ => {
                return Err(OrbitalError::Eval(EvalError::TypeMismatch {
                    expected: "array".to_string(),
                    actual: arr1.type_name().to_string(),
                }))
            }
        };

        let array2 = match arr2 {
            Value::Array(a) => a,
            _ => {
                return Err(OrbitalError::Eval(EvalError::TypeMismatch {
                    expected: "array".to_string(),
                    actual: arr2.type_name().to_string(),
                }))
            }
        };

        let result: Vec<Value> = array1
            .view()
            .iter()
            .zip(array2.view().iter())
            .map(|(a, b)| Value::array(vec![a.into_owned(), b.into_owned()]))
            .collect();

        Ok(Value::array(result))
    }
}

/// array/findIndex - Find index by predicate
pub struct ArrayFindIndexOp;
impl Operator for ArrayFindIndexOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "findIndex", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let predicate = lambda_operand(&args[1], ctx)?;

        let array = require_array!(arr);

        // Handle lambda predicate
        let (params, body) = require_lambda!(predicate);
        first_index(array, params.len() >= 2, |item, index| {
            let mut child_ctx = ctx.child();
            if !params.is_empty() {
                child_ctx.set_local(&params[0], item);
            }
            if params.len() > 1 {
                child_ctx.set_local(&params[1], index);
            }
            eval_expr(&body, &child_ctx)
        })
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, _ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "findIndex", 2);
        Some(listed(std::mem::take(&mut args[0])).and_then(|array| first_index(array, true, |item, index| site.invoke(1, vec![item, index]))))
    }
}

/// The position of the first element `test` accepts, -1 when it accepts none.
fn first_index(array: Shared<ArrayData>, wants_index: bool, mut test: impl FnMut(Value, Value) -> EvalResult) -> EvalResult {
    for (i, item) in array.into_inner().into_iter().enumerate() {
        let position = if wants_index { super::util::int_of(i) } else { Value::Null };
        if test(item, position)?.boolean()? {
            return Ok(super::util::int_of(i));
        }
    }
    Ok(Value::Int(-1))
}

/// array/avg - Average of numeric array
pub struct ArrayAvgOp;
impl StrictOperator for ArrayAvgOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "avg", 1);
        match packed_numbers(args) {
            Some(Packed::Ints([])) => return Ok(Value::Null),
            Some(Packed::Ints(items)) => return Ok(Value::Number(items.iter().map(|n| *n as f64).sum::<f64>() / items.len() as f64)),
            Some(Packed::Floats(items)) => return Ok(Value::Number(items.iter().sum::<f64>() / items.len() as f64)),
            None => {}
        }
        let nums = floats_of(&numbers_of(args, ctx)?)?;
        if nums.is_empty() {
            return Ok(Value::Null);
        }

        let sum: f64 = nums.iter().sum();
        Ok(Value::Number(sum / nums.len() as f64))
    }
}

/// array/groupBy - Group by key function
pub struct ArrayGroupByOp;
impl Operator for ArrayGroupByOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "groupBy", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let key_fn = lambda_operand(&args[1], ctx)?;

        let array = require_array!(arr);
        if let Value::String(field) = &key_fn {
            return grouped(array, |item, _| field_group(item, field));
        }
        let wants_index = require_lambda!(key_fn).0.len() >= 2;
        let key = bound_lambda(&key_fn, ctx)?;
        grouped(array, |item, i| {
            let mut values = vec![item.clone()];
            if wants_index {
                values.push(super::util::int_of(i));
            }
            Ok(key(values)?.text()?.to_string())
        })
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, _ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "groupBy", 2);
        let key_fn = std::mem::take(&mut args[1]);
        Some(listed(std::mem::take(&mut args[0])).and_then(|array| match &key_fn {
            Value::String(field) => grouped(array, |item, _| field_group(item, field)),
            _ => grouped(array, |item, i| Ok(site.invoke(1, vec![item.clone(), super::util::int_of(i)])?.text()?.to_string())),
        }))
    }
}

/// A lambda value as the function of its own parameters (`@item` and `@index` are not bound): how an operator that
/// reads its callback as a value runs it.
pub(super) fn bound_lambda<'a>(
    callable: &Value,
    ctx: &'a BindingContext,
) -> Result<impl Fn(Vec<Value>) -> EvalResult + Sync + Send + 'a, OrbitalError> {
    let (params, body) = require_lambda!(callable);
    Ok(move |values: Vec<Value>| {
        let mut child = ctx.child();
        for (param, value) in params.iter().zip(values) {
            child.set_local(param, value);
        }
        eval_expr(&body, &child)
    })
}

/// The group a field-name key (`"stage"`) puts `item` in: that field's text. A missing or null key is an error (the
/// program `default`s it), never an implicit group.
fn field_group(item: &Value, field: &str) -> Result<String, OrbitalError> {
    let row = item.as_object().ok_or_else(|| item.kind_error("object"))?;
    match row.get(field) {
        Some(Value::String(text)) => Ok(text.to_string()),
        Some(Value::Null) | None => Err(EvalError::InvalidArgument(format!(
            "array/groupBy: an item has no `{field}` key; default it to group the item"
        ))
        .into()),
        Some(other) => Err(other.kind_error("string").into()),
    }
}

/// The items of `array` by the group `key_of` gives each, groups in first-seen order.
fn grouped(array: Shared<ArrayData>, mut key_of: impl FnMut(&Value, usize) -> Result<String, OrbitalError>) -> EvalResult {
    let mut groups: orbital_core_base::collections::IndexMap<String, Vec<Value>> = Default::default();
    for (i, item) in array.into_inner().into_iter().enumerate() {
        let key = key_of(&item, i)?;
        groups.entry(key).or_default().push(item);
    }
    Ok(Value::Object(groups.into_iter().map(|(k, v)| (k.into(), Value::array(v))).collect()))
}

/// array/take - Take first n elements
pub struct ArrayTakeOp;
owning_operator!(ArrayTakeOp);
impl OwningOperator for ArrayTakeOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "take", >= 2);
        let arr = std::mem::take(&mut args[0]);
        let n = whole_count(&args[1], "take", "count")?;

        let array = require_array!(arr);

        if let Some(window) = packed_window(&array, 0, n.min(array.len())) {
            return Ok(window);
        }
        let result: Vec<Value> = array.into_inner().into_iter().take(n).collect();
        Ok(Value::array(result))
    }
}

/// array/drop - Drop first n elements
pub struct ArrayDropOp;
owning_operator!(ArrayDropOp);
impl OwningOperator for ArrayDropOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "drop", >= 2);
        let arr = std::mem::take(&mut args[0]);
        let n = whole_count(&args[1], "drop", "count")?;

        let array = require_array!(arr);

        if let Some(window) = packed_window(&array, n.min(array.len()), array.len()) {
            return Ok(window);
        }
        let result: Vec<Value> = array.into_inner().into_iter().skip(n).collect();
        Ok(Value::array(result))
    }
}

/// array/range - Generate numeric range
/// The elements a range will hold, reserved up front but never past the steps the unit has left to make them.
fn range_capacity(count: f64, ctx: &BindingContext) -> usize {
    let count = count.ceil();
    if !count.is_finite() || count <= 0.0 {
        return 0;
    }
    (count as u64).min(ctx.steps_left()).min(1 << 24) as usize
}

pub struct ArrayRangeOp;
impl StrictOperator for ArrayRangeOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "range", 1);

        let first = args[0].clone();
        let end = match args.get(1).copied() {
            Some(end) => match end {
                Value::Null => None,
                end => Some(end.clone()),
            },
            None => None,
        };
        let step = match args.get(2).copied() {
            Some(step) => step.clone(),
            None => Value::Int(1),
        };
        let (start, end) = match end {
            Some(end) => (first, end),
            None => (Value::Int(0), first),
        };

        if let (Value::Int(start), Value::Int(end), Value::Int(step)) = (&start, &end, &step) {
            if *step == 0 {
                return Err(EvalError::InvalidArgument("range: step 0 must be a non-zero finite number".to_string()).into());
            }
            let span = if *step > 0 { end.saturating_sub(*start) } else { start.saturating_sub(*end) };
            let mut result: Vec<i64> = Vec::with_capacity(range_capacity(span.max(0) as f64 / (*step as f64).abs(), ctx));
            let mut current = *start;
            while if *step > 0 { current < *end } else { current > *end } {
                ctx.step()?;
                result.push(current);
                match current.checked_add(*step) {
                    Some(next) => current = next,
                    None => break,
                }
            }
            return Ok(packed_ints(result));
        }

        let (start, end, step) = (require_number!(start), require_number!(end), require_number!(step));

        if step == 0.0 || !step.is_finite() {
            return Err(EvalError::InvalidArgument(format!(
                "range: step {step} must be a non-zero finite number"
            ))
            .into());
        }

        let mut result: Vec<f64> = Vec::with_capacity(range_capacity(((end - start) / step).max(0.0), ctx));
        let mut current = start;

        if step > 0.0 {
            while current < end {
                ctx.step()?;
                result.push(current);
                current += step;
            }
        } else {
            while current > end {
                ctx.step()?;
                result.push(current);
                current += step;
            }
        }

        Ok(packed_floats(result))
    }
}

// ============================================================================
// Phase 4.1: Array Extras
// ============================================================================

/// array/shuffle - Randomize order
pub struct ArrayShuffleOp;
owning_operator!(ArrayShuffleOp);
impl OwningOperator for ArrayShuffleOp {
    fn apply_owned(&self, args: &mut [Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "shuffle", 1);
        let arr = std::mem::take(&mut args[0]);

        let array = require_array!(arr);

        // Fisher-Yates over the sealed-entropy stream (see `math::drawn`); the journal records the input and the order.
        let journaled = [Value::Array(array.clone())];
        super::math::drawn(ctx, "array/shuffle", &journaled, |rng| {
            let mut shuffled = array.clone();
            fn deal<T>(items: &mut [T], rng: &mut rand_chacha::ChaCha20Rng) {
                for i in (1..items.len()).rev() {
                    let j = super::math::below(rng, i as u64 + 1) as usize;
                    items.swap(i, j);
                }
            }
            if let Some(items) = shuffled.i64_mut() {
                deal(items, rng);
            } else if let Some(items) = shuffled.f64_mut() {
                deal(items, rng);
            } else {
                deal(shuffled.boxed_mut(), rng);
            }
            Value::Array(shuffled)
        })
    }
}

/// array/reject - Inverse of filter
pub struct ArrayRejectOp;
impl Operator for ArrayRejectOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "reject", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let predicate = lambda_operand(&args[1], ctx)?;

        let array = require_array!(arr);
        let wants_index = require_lambda!(predicate).0.len() >= 2;
        let test = bound_lambda(&predicate, ctx)?;
        Ok(parted(array, wants_index, test)?.1)
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, _ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "reject", 2);
        Some(listed(std::mem::take(&mut args[0])).and_then(|array| Ok(parted(array, true, |values| site.invoke(1, values))?.1)))
    }
}

/// The items of `array` the test accepts, then the ones it does not; the test is given the item and its index.
fn parted(array: Shared<ArrayData>, wants_index: bool, mut test: impl FnMut(Vec<Value>) -> EvalResult) -> Result<(Value, Value), OrbitalError> {
    let kind = Kind::of(&array.view());
    let (mut matches, mut non_matches) = (Vec::new(), Vec::new());
    for (i, item) in array.into_inner().into_iter().enumerate() {
        let mut values = vec![item.clone()];
        if wants_index {
            values.push(super::util::int_of(i));
        }
        if test(values)?.boolean()? {
            matches.push(item);
        } else {
            non_matches.push(item);
        }
    }
    Ok((kind.rebuild(matches), kind.rebuild(non_matches)))
}

/// array/partition - Split by predicate
pub struct ArrayPartitionOp;
impl Operator for ArrayPartitionOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "partition", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let predicate = lambda_operand(&args[1], ctx)?;

        let array = require_array!(arr);
        let wants_index = require_lambda!(predicate).0.len() >= 2;
        let test = bound_lambda(&predicate, ctx)?;
        parted(array, wants_index, test).map(halves)
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, _ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "partition", 2);
        Some(listed(std::mem::take(&mut args[0])).and_then(|array| parted(array, true, |values| site.invoke(1, values)).map(halves)))
    }
}

fn halves((matches, non_matches): (Value, Value)) -> Value {
    Value::array(vec![matches, non_matches])
}

/// array/takeLast - Take last n elements
pub struct ArrayTakeLastOp;
owning_operator!(ArrayTakeLastOp);
impl OwningOperator for ArrayTakeLastOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "takeLast", >= 2);
        let arr = std::mem::take(&mut args[0]);
        let n = whole_count(&args[1], "takeLast", "count")?;

        let array = require_array!(arr);

        let len = array.len();
        let skip = len.saturating_sub(n);
        if let Some(window) = packed_window(&array, skip, len) {
            return Ok(window);
        }
        let result: Vec<Value> = array.into_inner().into_iter().skip(skip).collect();
        Ok(Value::array(result))
    }
}

/// array/dropLast - Drop last n elements
pub struct ArrayDropLastOp;
owning_operator!(ArrayDropLastOp);
impl OwningOperator for ArrayDropLastOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "dropLast", >= 2);
        let arr = std::mem::take(&mut args[0]);
        let n = whole_count(&args[1], "dropLast", "count")?;

        let array = require_array!(arr);

        let len = array.len();
        let take = len.saturating_sub(n);
        if let Some(window) = packed_window(&array, 0, take) {
            return Ok(window);
        }
        let result: Vec<Value> = array.into_inner().into_iter().take(take).collect();
        Ok(Value::array(result))
    }
}

// ============================================================================
// Reduce Operator (Phase 1)
// ============================================================================

/// Whether `body` reads `@name` exactly once, outside any nested lambda (which may run many times), and never
/// names `name` bare (a binding of its own, which would shadow it): then that read is the value's last use.
fn read_once(body: &SExpression, name: &str) -> bool {
    fn walk(node: &SExpression, name: &str, in_lambda: bool, reads: &mut usize) -> bool {
        match node {
            SExpression::String(text) => {
                if text == name {
                    return false;
                }
                let token = format!("@{name}");
                let found = text
                    .match_indices(&token)
                    .filter(|(i, _)| {
                        !text[i + token.len()..]
                            .starts_with(|c: char| c.is_alphanumeric() || c == '_')
                    })
                    .count();
                *reads += found;
                !(in_lambda && found > 0)
            }
            SExpression::Array(items) => {
                let lambda =
                    matches!(items.first(), Some(SExpression::String(head)) if head == "fn");
                items
                    .iter()
                    .all(|item| walk(item, name, in_lambda || lambda, reads))
            }
            SExpression::Object(fields) => fields
                .values()
                .all(|value| walk(value, name, in_lambda, reads)),
            _ => true,
        }
    }
    let mut reads = 0;
    walk(body, name, false, &mut reads) && reads == 1
}

pub struct ReduceOp;
impl Operator for ReduceOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        // ["reduce", array, initialValue, fn]
        require_arity!(args, "reduce", >= 3);

        let arr = eval_expr(&args[0], ctx)?;
        let initial = eval_expr(&args[1], ctx)?;

        let array = require_array!(arr);

        let (params, body) = require_lambda!(lambda_operand(&args[2], ctx)?);
        let binding = params.first().map_or(AccBinding::Copied, |acc| acc_binding(&body, acc));
        let mut child = ctx.child();
        folded(array, initial, |acc, item| fold_step_in(&mut child, &params, &body, &binding, acc, item))
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, _ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "reduce", 3);
        let initial = std::mem::take(&mut args[1]);
        Some(listed(std::mem::take(&mut args[0])).and_then(|array| folded(array, initial, |acc, item| site.invoke(2, vec![acc, item]))))
    }
}

/// `array` folded left to right from `initial`: each step is given the accumulator and the element, both owned.
fn folded(array: Shared<ArrayData>, initial: Value, mut step: impl FnMut(Value, Value) -> EvalResult) -> EvalResult {
    let mut accumulator = initial;
    for item in array.into_inner() {
        accumulator = step(accumulator, item)?;
    }
    Ok(accumulator)
}

/// Elements per `array/preduce` chunk; the grouping is part of the operator's meaning, so a result never depends on
/// how many threads ran it.
const PREDUCE_CHUNK: usize = 1024;

/// The context a parallel worker evaluates under: `ctx`'s own scope and, when the section's unit holds a budget, a meter
/// of the worker's that draws from the section's pool.
#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn worker_of(ctx: &BindingContext, shared: &Option<crate::evaluator::steps::Shared>) -> (BindingContext, Option<crate::evaluator::steps::Worker>) {
    let worker = shared.as_ref().and_then(crate::evaluator::steps::Shared::worker);
    let mut scope = ctx.child();
    if let Some(worker) = &worker {
        scope.set_step_meter(Arc::clone(worker.meter()));
    }
    if let Some(front) = rayon::current_thread_index().and_then(|thread| ctx.program_memo().worker_front(thread)) {
        scope.set_program_memo(front);
    }
    (scope, worker)
}

/// `0..count` through `f`, in index order: on worker threads when the `parallel` feature is on, else on this one. `f`
/// evaluates under the context it is given. The first error in index order is the one returned, whichever thread met an
/// error first.
fn indexed<T: Send>(
    count: usize,
    ctx: &BindingContext,
    f: impl Fn(usize, &BindingContext) -> Result<T, OrbitalError> + Sync + Send,
) -> Result<Vec<T>, OrbitalError> {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        use rayon::prelude::*;
        let shared = ctx.step_meter().map(|meter| meter.share());
        let results: Vec<Result<T, OrbitalError>> = (0..count)
            .into_par_iter()
            .map_init(|| worker_of(ctx, &shared), |(scope, _), i| f(i, scope))
            .collect();
        if let (Some(meter), Some(shared)) = (ctx.step_meter(), shared) {
            meter.rejoin(shared);
        }
        results.into_iter().collect()
    }
    #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
    {
        (0..count).map(|i| f(i, ctx)).collect()
    }
}

/// [`indexed`] with one state per worker, built by `init` from the worker's context and reused for every index that
/// worker runs.
fn indexed_with<S, T: Send>(
    count: usize,
    ctx: &BindingContext,
    init: impl Fn(&BindingContext) -> S + Sync + Send,
    f: impl Fn(&mut S, usize) -> Result<T, OrbitalError> + Sync + Send,
) -> Result<Vec<T>, OrbitalError> {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        use rayon::prelude::*;
        let shared = ctx.step_meter().map(|meter| meter.share());
        let results: Vec<Result<T, OrbitalError>> = (0..count)
            .into_par_iter()
            .map_init(
                || {
                    let (scope, worker) = worker_of(ctx, &shared);
                    (init(&scope), worker)
                },
                |(state, _), i| f(state, i),
            )
            .collect();
        if let (Some(meter), Some(shared)) = (ctx.step_meter(), shared) {
            meter.rejoin(shared);
        }
        results.into_iter().collect()
    }
    #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
    {
        let mut state = init(ctx);
        (0..count).map(|i| f(&mut state, i)).collect()
    }
}

/// array/pmap (array, fn) - `array/map` with the elements evaluated in parallel; the result is in input order
pub struct ArrayPmapOp;
impl Operator for ArrayPmapOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/pmap", >= 2);
        let arr = eval_expr(&args[0], ctx)?;
        let items = require_array!(arr);
        each_in_parallel(&items, &Callback::of(&args[1], ctx)?, ctx)
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "array/pmap", 2);
        Some(
            listed(std::mem::take(&mut args[0]))
                .and_then(|array| each_in_parallel(&array, &Callback::Site { site, index: 1 }, ctx)),
        )
    }
}

fn each_in_parallel(items: &ArrayData, callback: &Callback, ctx: &BindingContext) -> EvalResult {
    let view = items.view();
    let at = |i| view.get(i).unwrap_or_else(|| unreachable!("an index under the list's length"));
    let results = match super::super::kept_results::KeptWalk::open(callback, items, ctx) {
        Some(walk) => indexed_with(view.len(), ctx, BindingContext::kept_child, |inner, i| walk.answer(i, at(i).as_ref(), callback, inner))?,
        None => indexed_with(view.len(), ctx, |scope| callback.each(scope), |each, i| each.apply_indexed(at(i).into_owned(), i))?,
    };
    let Some(kind) = callback.kind(ctx) else {
        return Ok(Value::array(results));
    };
    let len = results.len();
    mapped(Some(kind), results.into_iter().map(Ok), len)
}

/// How a fold binds its accumulator: moved on its one read, its fields moved on their last reads, or copied.
#[derive(Clone)]
enum AccBinding {
    /// Read this many times on its longest path; the last read moves it.
    Counted(usize),
    Moves(Vec<(String, usize)>),
    Copied,
}

fn acc_binding(body: &SExpression, acc: &str) -> AccBinding {
    if read_once(body, acc) {
        return AccBinding::Counted(1);
    }
    let Some(reads) = acc_reads(body, acc) else {
        return AccBinding::Copied;
    };
    match field_moves_of(&reads) {
        Some(moves) => AccBinding::Moves(moves),
        None if reads.counts.is_empty() && reads.reads > 1 => AccBinding::Counted(reads.reads),
        None => AccBinding::Copied,
    }
}

/// What a stretch of a fold body reads of the accumulator, along every path through it.
#[derive(Default)]
struct AccReads {
    counts: std::collections::BTreeMap<String, usize>,
    last_exact: std::collections::BTreeMap<String, bool>,
    dead: std::collections::BTreeSet<String>,
    whole: bool,
    /// Every read of the accumulator, whole or a field, on the path that reads it most.
    reads: usize,
}

impl AccReads {
    fn field(field: String, exact: bool) -> Self {
        let mut reads = AccReads::default();
        reads.counts.insert(field.clone(), 1);
        reads.last_exact.insert(field, exact);
        reads.reads = 1;
        reads
    }

    fn whole() -> Self {
        AccReads { whole: true, reads: 1, ..AccReads::default() }
    }

    fn then(&mut self, next: AccReads) {
        for field in self.counts.keys() {
            if !next.counts.contains_key(field) && next.whole {
                self.dead.insert(field.clone());
            }
        }
        for (field, count) in next.counts {
            *self.counts.entry(field.clone()).or_insert(0) += count;
            if let Some(exact) = next.last_exact.get(&field) {
                self.last_exact.insert(field.clone(), *exact);
            }
            if next.dead.contains(&field) {
                self.dead.insert(field);
            } else {
                self.dead.remove(&field);
            }
        }
        self.whole |= next.whole;
        self.reads += next.reads;
    }

    /// Exactly one of `branches` runs. The counter of a field counts the longest path's reads: that path moves it on
    /// its last read, a path that reads it fewer times never reaches the count and keeps copying.
    fn either(branches: Vec<AccReads>) -> Self {
        let mut merged = AccReads::default();
        let fields: std::collections::BTreeSet<&String> = branches.iter().flat_map(|b| b.counts.keys()).collect();
        for field in fields {
            let longest = branches.iter().map(|b| b.counts.get(field).copied().unwrap_or(0)).max().unwrap_or(0);
            let paths: Vec<&AccReads> =
                branches.iter().filter(|b| b.counts.get(field).copied().unwrap_or(0) == longest).collect();
            merged.counts.insert(field.clone(), longest);
            merged.last_exact.insert(field.clone(), paths.iter().all(|b| b.last_exact.get(field).copied().unwrap_or(false)));
            if paths.iter().any(|b| b.dead.contains(field)) {
                merged.dead.insert(field.clone());
            }
        }
        merged.whole = branches.iter().any(|b| b.whole);
        merged.reads = branches.iter().map(|b| b.reads).max().unwrap_or(0);
        merged
    }
}

/// The fields of `name` a body may move out on their last read, each with its count of reads: a field whose last read
/// on every path (in evaluation order) is exactly `@name.<field>`, read as often on each path, and follows every whole
/// read of `name`. The two branches of an `if` are separate paths. `None` when the body binds `name` itself or reads it
/// inside a nested lambda or another lazy operand (either may run again, or later).
fn field_moves_of(reads: &AccReads) -> Option<Vec<(String, usize)>> {
    let moves: Vec<(String, usize)> = reads
        .counts
        .iter()
        .filter(|(field, count)| {
            **count > 0
                && !reads.dead.contains(*field)
                && reads.last_exact.get(*field).copied().unwrap_or(false)
        })
        .map(|(field, count)| (field.clone(), *count))
        .collect();
    (!moves.is_empty()).then_some(moves)
}

/// What `body` reads of `name` along its paths; `None` when it binds `name` itself or reads it inside a nested lambda
/// or another lazy operand.
fn acc_reads(body: &SExpression, name: &str) -> Option<AccReads> {
    fn walk(node: &SExpression, name: &str, token: &str, deferred: bool) -> Option<AccReads> {
        match node {
            SExpression::String(text) => {
                if text == name {
                    return None;
                }
                let mut reads = AccReads::default();
                for (at, _) in text.match_indices(token) {
                    let after = &text[at + token.len()..];
                    if after.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                        continue;
                    }
                    if deferred {
                        return None;
                    }
                    let field = after.strip_prefix('.').map(|tail| {
                        tail.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or("").to_string()
                    });
                    let exact = field.as_ref().is_some_and(|f| text.len() == token.len() + 1 + f.len() && at == 0);
                    reads.then(match field.filter(|f| !f.is_empty()) {
                        Some(field) => AccReads::field(field, exact),
                        None => AccReads::whole(),
                    });
                }
                Some(reads)
            }
            SExpression::Array(items) => {
                let head = items.first().and_then(SExpression::as_str);
                if head == Some("if") && items.len() >= 3 {
                    let mut reads = walk(&items[1], name, token, deferred)?;
                    let branches = items[2..].iter().map(|branch| walk(branch, name, token, deferred)).collect::<Option<Vec<_>>>()?;
                    reads.then(AccReads::either(branches));
                    return Some(reads);
                }
                let lambda = head == Some("fn");
                let lazy: Vec<u32> = head
                    .and_then(|h| orbital_core_base::language::registry::lookup_operator(h).ok().flatten())
                    .map(|declared| declared.lazy_operands.clone())
                    .unwrap_or_default();
                let mut reads = AccReads::default();
                for (at, item) in items.iter().enumerate() {
                    let lazy_operand = at > 0 && lazy.iter().any(|l| *l as usize == at - 1);
                    reads.then(walk(item, name, token, deferred || lambda || lazy_operand)?);
                }
                Some(reads)
            }
            SExpression::Object(fields) => {
                let mut reads = AccReads::default();
                for value in fields.values() {
                    reads.then(walk(value, name, token, deferred)?);
                }
                Some(reads)
            }
            _ => Some(AccReads::default()),
        }
    }
    let token = format!("@{name}");
    walk(body, name, &token, false)
}

/// [`fold_step`] in a context the fold keeps across its steps: only the accumulator and element bindings change per step.
fn fold_step_in(child: &mut BindingContext, params: &[String], body: &SExpression, binding: &AccBinding, acc: Value, item: Value) -> EvalResult {
    if let Some(name) = params.first() {
        match binding {
            AccBinding::Counted(reads) => child.rebind_linear(name, acc, None, *reads),
            AccBinding::Moves(moves) => child.rebind_linear(name, acc, Some(moves), 0),
            AccBinding::Copied => {
                child.set_local_again(name, acc);
            }
        }
    }
    if let Some(name) = params.get(1) {
        child.set_local_again(name, item);
    }
    eval_expr(body, child)
}

/// array/preduce (array, init, fn) - `array/reduce` with a fixed grouping: the array splits into chunks of 1024, each
/// chunk folds left to right from its first element (chunks in parallel), then the chunk results fold left to right
/// from `init`. An empty array answers `init`.
pub struct ArrayPreduceOp;
impl Operator for ArrayPreduceOp {
    fn evaluate(&self, args: &[SExpression], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/preduce", >= 3);
        let arr = eval_expr(&args[0], ctx)?;
        let initial = eval_expr(&args[1], ctx)?;
        let array = require_array!(arr);
        let (params, body) = require_lambda!(lambda_operand(&args[2], ctx)?);
        let binding = params.first().map_or(AccBinding::Copied, |acc| acc_binding(&body, acc));
        folded_in_chunks(array.view(), initial, ctx, |scope| scope.child(), |child, acc, item| fold_step_in(child, &params, &body, &binding, acc, item))
    }

    fn evaluation(&self) -> OperatorEvaluation {
        OperatorEvaluation::Site
    }

    fn apply_values(&self, args: &mut [Value], site: &dyn CallSite, ctx: &BindingContext) -> Option<EvalResult> {
        require_arity_some!(args, "array/preduce", 3);
        let initial = std::mem::take(&mut args[1]);
        Some(listed(std::mem::take(&mut args[0])).and_then(|array| {
            folded_in_chunks(array.view(), initial, ctx, |_| (), |_, acc, item| site.invoke(2, vec![acc, item]))
        }))
    }
}

/// Folds each chunk in one frame `frame` makes for it, then the chunk results in one more.
fn folded_in_chunks<F>(
    items: ListView<'_>,
    initial: Value,
    ctx: &BindingContext,
    frame: impl Fn(&BindingContext) -> F + Sync + Send,
    step: impl Fn(&mut F, Value, Value) -> EvalResult + Sync + Send,
) -> EvalResult {
    let folded = indexed(items.len().div_ceil(PREDUCE_CHUNK), ctx, |c, scope| {
        let mut state = frame(scope);
        let start = c * PREDUCE_CHUNK;
        let mut rest = (start..items.len().min(start + PREDUCE_CHUNK)).filter_map(|i| items.get(i).map(Cow::into_owned));
        let mut accumulator = rest.next().unwrap_or(Value::Null);
        for item in rest {
            accumulator = step(&mut state, accumulator, item)?;
        }
        Ok(accumulator)
    })?;
    let mut state = frame(ctx);
    let mut accumulator = initial;
    for chunk in folded {
        accumulator = step(&mut state, accumulator, chunk)?;
    }
    Ok(accumulator)
}

// ============================================================================
// Phase 5: Parity Completion Operators
// ============================================================================

/// array/max - Maximum value in array
pub struct ArrayMaxOp;
impl StrictOperator for ArrayMaxOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/max", 1);
        match packed_numbers(args) {
            Some(Packed::Ints(items)) => return Ok(items.iter().copied().reduce(i64::max).map_or(Value::Null, Value::Int)),
            Some(Packed::Floats(items)) => return Ok(items.iter().copied().reduce(f64::max).map_or(Value::Null, Value::Number)),
            None => {}
        }
        let numbers = numbers_of(args, ctx)?;
        if all_ints(&numbers) {
            return Ok(numbers
                .iter()
                .filter_map(Value::as_int)
                .reduce(i64::max)
                .map_or(Value::Null, Value::Int));
        }
        Ok(floats_of(&numbers)?
            .into_iter()
            .reduce(f64::max)
            .map_or(Value::Null, Value::Number))
    }
}

/// array/min - Minimum value in array
pub struct ArrayMinOp;
impl StrictOperator for ArrayMinOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/min", 1);
        match packed_numbers(args) {
            Some(Packed::Ints(items)) => return Ok(items.iter().copied().reduce(i64::min).map_or(Value::Null, Value::Int)),
            Some(Packed::Floats(items)) => return Ok(items.iter().copied().reduce(f64::min).map_or(Value::Null, Value::Number)),
            None => {}
        }
        let numbers = numbers_of(args, ctx)?;
        if all_ints(&numbers) {
            return Ok(numbers
                .iter()
                .filter_map(Value::as_int)
                .reduce(i64::min)
                .map_or(Value::Null, Value::Int));
        }
        Ok(floats_of(&numbers)?
            .into_iter()
            .reduce(f64::min)
            .map_or(Value::Null, Value::Number))
    }
}

/// array/removeItem - return a new array with the first element equal to `item`
/// removed (others kept; unchanged if no match).
pub struct ArrayRemoveItemOp;
owning_operator!(ArrayRemoveItemOp);
impl OwningOperator for ArrayRemoveItemOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/removeItem", >= 2);
        let item = std::mem::take(&mut args[1]);
        let mut array = require_array!(std::mem::take(&mut args[0]));
        if let Some(pos) = position_of(array.view(), &item) {
            if let Some(items) = array.i64_mut() {
                items.remove(pos);
            } else if let Some(items) = array.f64_mut() {
                items.remove(pos);
            } else {
                array.boxed_mut().remove(pos);
            }
        }
        Ok(Value::Array(array))
    }
}

/// Shared cosine core for array/cosine and array/nearest — the exact twin of
/// `@almadar/evaluator`'s `cosineSimilarity` (std/array.ts), including its
/// error conditions; a length mismatch, an empty vector or a zero-magnitude vector has no similarity (`None`).
fn packed_lane<'a>(view: ListView<'a>) -> Option<Box<dyn Iterator<Item = f64> + 'a>> {
    match view {
        ListView::F64(items) => Some(Box::new(items.iter().copied())),
        ListView::I64(items) => Some(Box::new(items.iter().map(|n| *n as f64))),
        ListView::Boxed(_) => None,
    }
}

fn cosine_similarity(a: ListView<'_>, b: ListView<'_>) -> Result<Option<f64>, OrbitalError> {
    if a.len() != b.len() || a.is_empty() {
        return Ok(None);
    }
    let (mut dot, mut norm_a, mut norm_b) = (0.0, 0.0, 0.0);
    if let (Some(a), Some(b)) = (packed_lane(a), packed_lane(b)) {
        for (av, bv) in a.zip(b) {
            dot += av * bv;
            norm_a += av * av;
            norm_b += bv * bv;
        }
    } else {
        for (av, bv) in a.iter().zip(b.iter()) {
            let (av, bv) = (av.number()?, bv.number()?);
            dot += av * bv;
            norm_a += av * av;
            norm_b += bv * bv;
        }
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return Ok(None);
    }
    Ok(Some(dot / (norm_a.sqrt() * norm_b.sqrt())))
}

/// array/cosine - Cosine similarity between two numeric arrays. Pure math,
/// no side effects — works on arrays the caller already has (embeddings).
pub struct ArrayCosineOp;
owning_operator!(ArrayCosineOp);
impl OwningOperator for ArrayCosineOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/cosine", >= 2);
        let a = require_array!(std::mem::take(&mut args[0]));
        let b = require_array!(std::mem::take(&mut args[1]));
        Ok(cosine_similarity(a.view(), b.view())?.map_or(Value::Null, Value::Number))
    }
}

/// array/nearest - Best-matching candidate by cosine similarity, plus the
/// margin (best minus runner-up) that gates abstention. A single candidate
/// has no runner-up, so margin is 0 — a margin-gate must abstain rather
/// than fabricate confidence from a comparison never made.
pub struct ArrayNearestOp;
owning_operator!(ArrayNearestOp);
impl OwningOperator for ArrayNearestOp {
    fn apply_owned(&self, args: &mut [Value], _ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "array/nearest", >= 2);
        let query = require_array!(std::mem::take(&mut args[0]));
        let candidates = require_array!(std::mem::take(&mut args[1]));
        if candidates.is_empty() {
            return Ok(Value::Null);
        }
        let mut scores = Vec::with_capacity(candidates.len());
        for candidate in candidates.view().iter() {
            let c = match candidate.as_ref() {
                Value::Array(c) => c,
                other => {
                    return Err(OrbitalError::Eval(EvalError::TypeMismatch {
                        expected: "array".to_string(),
                        actual: other.type_name().to_string(),
                    }))
                }
            };
            match cosine_similarity(query.view(), c.view())? {
                Some(score) => scores.push(score),
                None => return Ok(Value::Null),
            }
        }
        let mut best_idx = 0usize;
        let mut best_score = scores[0];
        for (i, s) in scores.iter().enumerate().skip(1) {
            if *s > best_score {
                best_score = *s;
                best_idx = i;
            }
        }
        let mut second_best = f64::NEG_INFINITY;
        for (i, s) in scores.iter().enumerate() {
            if i != best_idx && *s > second_best {
                second_best = *s;
            }
        }
        let margin = if scores.len() == 1 {
            0.0
        } else {
            best_score - second_best
        };
        let mut result = ValueMap::default();
        result.insert("index".into(), super::util::int_of(best_idx));
        result.insert("score".into(), Value::Number(best_score));
        result.insert("margin".into(), Value::Number(margin));
        Ok(Value::object(result))
    }
}

#[cfg(test)]
mod sort_tests {
    use serde_json::json;
    use {crate::evaluator::context::BindingContextBuilder, crate::evaluator::Evaluator};

    fn sort(args: serde_json::Value) -> Result<serde_json::Value, String> {
        let ctx = BindingContextBuilder::new().build();
        let sexpr = orbital_core_base::json_value::from_json_value(&args).unwrap();
        Evaluator::new()
            .evaluate(&sexpr, &ctx)
            .map(|v| serde_json::to_value(v).unwrap())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn sort_numbers_asc_desc() {
        assert_eq!(
            sort(json!(["array/sort", [3, 1, 2]])).unwrap(),
            json!([1, 2, 3])
        );
        assert_eq!(
            sort(json!(["array/sort", [3, 1, 2], null, "desc"])).unwrap(),
            json!([3, 2, 1])
        );
        assert_eq!(
            sort(json!(["array/sort", [3, 1, 2], null, "asc"])).unwrap(),
            json!([1, 2, 3])
        );
    }

    #[test]
    fn sort_strings_by_code_point() {
        assert_eq!(
            sort(json!(["array/sort", ["b", "a", "B", "é"]])).unwrap(),
            json!(["B", "a", "b", "é"])
        );
        assert_eq!(
            sort(json!(["array/sort", ["b", "a", "B", "é"], null, "desc"])).unwrap(),
            json!(["é", "b", "a", "B"])
        );
    }

    #[test]
    fn sort_objects_by_key_asc_desc() {
        let rows = json!([{"price": 3}, {"price": 9}, {"price": 5}]);
        assert_eq!(
            sort(json!(["array/sort", rows, "price", "desc"])).unwrap(),
            json!([{"price": 9}, {"price": 5}, {"price": 3}])
        );
        assert_eq!(
            sort(json!(["array/sort", rows, "price"])).unwrap(),
            json!([{"price": 3}, {"price": 5}, {"price": 9}])
        );
        // a direction word in the key slot is a key, never a direction
        assert_eq!(
            sort(json!(["array/sort", [3, 1, 2], "asc"])).unwrap(),
            json!([3, 1, 2])
        );
    }

    #[test]
    fn sort_equal_keys_keep_input_order_both_directions() {
        let rows =
            json!([{"k": 1, "i": "a"}, {"k": 0, "i": "b"}, {"k": 1, "i": "c"}, {"k": 1, "i": "d"}]);
        assert_eq!(
            sort(json!(["array/sort", rows, "k", "desc"])).unwrap(),
            json!([{"k": 1, "i": "a"}, {"k": 1, "i": "c"}, {"k": 1, "i": "d"}, {"k": 0, "i": "b"}])
        );
        assert_eq!(
            sort(json!(["array/sort", rows, "k"])).unwrap(),
            json!([{"k": 0, "i": "b"}, {"k": 1, "i": "a"}, {"k": 1, "i": "c"}, {"k": 1, "i": "d"}])
        );
    }

    #[test]
    fn sort_refuses_an_unknown_direction() {
        assert!(sort(json!(["array/sort", [1, 3, 2], null, "bogus"])).is_err());
        assert_eq!(
            sort(json!(["array/sort", [1, 3, 2], null, "desc"])).unwrap(),
            json!([3, 2, 1])
        );
    }

    #[test]
    fn sort_missing_and_null_keys_keep_every_row() {
        let rows = json!([{"k": 2}, {}, {"k": 1}, {"k": null}]);
        assert_eq!(
            sort(json!(["array/sort", rows, "k"]))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(
            sort(json!(["array/sort", rows, "k", "desc"]))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(
            sort(json!(["array/sort", [{"k": 2}, {"k": null}, {"k": 1}], "k"])).unwrap(),
            json!([{"k": 1}, {"k": 2}, {"k": null}])
        );
        assert_eq!(
            sort(json!(["array/sort", [{"k": 2}, {}, {"k": 1}, {"k": null}], "k", "desc"])).unwrap(),
            json!([{"k": 2}, {"k": 1}, {}, {"k": null}])
        );
    }

    #[test]
    fn sort_astral_after_high_bmp() {
        assert_eq!(
            sort(json!(["array/sort", ["\u{FF5E}", "\u{1F600}", "a"]])).unwrap(),
            json!(["a", "\u{FF5E}", "\u{1F600}"])
        );
    }

    #[test]
    fn sort_refuses_a_list_of_unlike_element_types() {
        let mixed = json!([2, "a", true, 1, null, [1], "B", {"x": 1}, false]);
        let message = "Evaluation error: Type mismatch: expected int, got string";
        assert_eq!(sort(json!(["array/sort", mixed])).unwrap_err(), message);
        assert_eq!(
            sort(json!(["array/sort", mixed, null, "desc"])).unwrap_err(),
            message
        );
    }

    #[test]
    fn sort_places_null_last_in_both_directions() {
        assert_eq!(
            sort(json!(["array/sort", [2, null, 1]])).unwrap(),
            json!([1, 2, null])
        );
        assert_eq!(
            sort(json!(["array/sort", [2, null, 1], null, "desc"])).unwrap(),
            json!([2, 1, null])
        );
        assert_eq!(
            sort(json!(["array/sort", [false, null, true]])).unwrap(),
            json!([false, true, null])
        );
        assert_eq!(
            sort(json!(["array/sort", [false, null, true], null, "desc"])).unwrap(),
            json!([true, false, null])
        );
    }

    #[test]
    fn sort_empty_and_null() {
        assert_eq!(sort(json!(["array/sort", []])).unwrap(), json!([]));
        assert_eq!(
            sort(json!(["array/sort", [], "k", "desc"])).unwrap(),
            json!([])
        );
        assert!(sort(json!(["array/sort", null])).is_err());
    }
}

#[cfg(test)]
mod strict_tests {
    use serde_json::json;
    use {crate::evaluator::context::BindingContextBuilder, crate::evaluator::Evaluator};

    fn run(args: serde_json::Value) -> Result<serde_json::Value, String> {
        let ctx = BindingContextBuilder::new().build();
        let sexpr = orbital_core_base::json_value::from_json_value(&args).unwrap();
        Evaluator::new()
            .evaluate(&sexpr, &ctx)
            .map(|v| serde_json::to_value(v).unwrap())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn max_over_numbers_and_refuses_a_text_item() {
        assert_eq!(run(json!(["array/max", [3, 9, 2]])).unwrap(), json!(9));
        assert!(run(json!(["array/max", [3, "9", 2]])).is_err());
    }

    #[test]
    fn includes_reads_a_list_only_and_flatten_reads_lists_only() {
        assert_eq!(
            run(json!(["array/includes", ["ell"], "ell"])).unwrap(),
            json!(true)
        );
        assert!(run(json!(["array/includes", "hello", "ell"]))
            .unwrap_err()
            .contains("expected array, got string"));
        assert_eq!(
            run(json!(["array/flatten", [[1], [2, 3]]])).unwrap(),
            json!([1, 2, 3])
        );
        assert!(run(json!(["array/flatten", [[1], 2]]))
            .unwrap_err()
            .contains("expected array, got int"));
    }

    #[test]
    fn group_by_a_field_needs_a_text_key_on_every_item() {
        assert!(run(json!(["array/groupBy", [{"k": "a"}, {"j": 1}], "k"])).is_err(), "a missing key is refused");
        assert!(run(json!(["array/groupBy", [{"k": null}], "k"])).is_err(), "a null key is refused");
        assert!(run(json!(["array/groupBy", [{"k": 1}], "k"])).is_err(), "a number key is not text");
        assert_eq!(
            run(json!(["array/groupBy", [{"k": "a", "n": 1}, {"k": "a", "n": 2}], "k"])).unwrap(),
            json!({"a": [{"k": "a", "n": 1}, {"k": "a", "n": 2}]}),
            "control: text keys group"
        );
    }

    #[test]
    fn includes_compares_structurally() {
        assert_eq!(
            run(json!(["array/includes", [1, 2], 2])).unwrap(),
            json!(true)
        );
        assert_eq!(
            run(json!(["array/includes", [1, 2], "2"])).unwrap(),
            json!(false),
            "a value of another kind is unequal, never an error"
        );
        assert!(run(json!(["array/includes", "12", 2])).is_err(), "control: the list must be a list");
    }

    #[test]
    fn nth_refuses_text_and_negative_indexes() {
        assert_eq!(run(json!(["array/nth", [5, 6], 1])).unwrap(), json!(6));
        assert!(run(json!(["array/nth", [5, 6], "1"])).is_err());
        assert!(run(json!(["array/nth", [5, 6], -1])).is_err());
    }

    #[test]
    fn concat_takes_arrays_only() {
        assert_eq!(
            run(json!(["array/concat", [1], [2, 3]])).unwrap(),
            json!([1, 2, 3])
        );
        assert!(run(json!(["array/concat", [1], null])).is_err());
        assert!(run(json!(["array/concat", [1], 2])).is_err());
    }

    #[test]
    fn count_takes_an_array_with_an_optional_predicate() {
        assert_eq!(run(json!(["array/count", [1, 2, 3]])).unwrap(), json!(3));
        assert_eq!(
            run(json!([
                "array/count",
                [1, 2, 3],
                ["fn", "x", [">", "@x", 1]]
            ]))
            .unwrap(),
            json!(2)
        );
        assert!(run(json!(["array/count", null])).is_err());
        assert!(run(json!(["array/count", "abc"])).is_err());
    }

    #[test]
    fn a_callback_must_be_a_function() {
        let double = json!(["fn", "x", ["*", "@x", 2]]);
        assert_eq!(
            run(json!(["array/map", [1, 2], double])).unwrap(),
            json!([2, 4])
        );
        assert!(run(json!(["array/map", [1, 2], null])).is_err());
        assert!(run(json!(["array/map", [1, 2], ["*", "@item", 2]])).is_err());
        assert!(run(json!(["array/filter", [1, 2], true])).is_err());
        assert!(run(json!(["array/reduce", [1, 2], 0, ["+", "@acc", "@item"]])).is_err());
        assert_eq!(
            run(json!([
                "array/reduce",
                [1, 2],
                0,
                ["fn", ["a", "x"], ["+", "@a", "@x"]]
            ]))
            .unwrap(),
            json!(3)
        );
    }

    fn inner_reduce(acc_name: &str, item: &str, body_item: serde_json::Value) -> serde_json::Value {
        json!([
            "array/reduce",
            ["array/range", 0, 2],
            [],
            ["fn", [acc_name, item], ["array/concat", format!("@{acc_name}"), ["list", body_item]]]
        ])
    }

    #[test]
    fn a_nested_reduce_reusing_the_accumulator_name_reads_its_own() {
        let inner = inner_reduce("acc", "j", json!(["+", "@i", "@j"]));
        assert_eq!(
            run(json!([
                "array/reduce",
                ["array/range", 0, 2],
                [],
                ["fn", ["acc", "i"], ["array/concat", "@acc", inner]]
            ]))
            .unwrap(),
            json!([0, 1, 1, 2])
        );
    }

    #[test]
    fn the_outer_accumulator_is_read_again_after_the_inner_reduce_returns() {
        let inner = inner_reduce("acc", "j", json!("@j"));
        assert_eq!(
            run(json!([
                "array/reduce",
                ["array/range", 0, 2],
                [],
                ["fn", ["acc", "i"], ["array/concat", inner, "@acc"]]
            ]))
            .unwrap(),
            json!([0, 1, 0, 1])
        );
    }

    #[test]
    fn three_nested_reduces_sharing_a_name_each_read_their_own() {
        let innermost = inner_reduce("acc", "k", json!(["+", ["+", "@i", "@j"], "@k"]));
        let middle = json!([
            "array/reduce",
            ["array/range", 0, 2],
            [],
            ["fn", ["acc", "j"], ["array/concat", "@acc", innermost]]
        ]);
        assert_eq!(
            run(json!([
                "array/reduce",
                ["array/range", 0, 2],
                [],
                ["fn", ["acc", "i"], ["array/concat", "@acc", middle]]
            ]))
            .unwrap(),
            json!([0, 1, 1, 2, 1, 2, 2, 3])
        );
    }

    #[test]
    fn a_let_inside_a_reduce_shadows_the_accumulator_and_the_fn_restores_it() {
        assert_eq!(
            run(json!([
                "array/reduce",
                [1, 2],
                [],
                ["fn", ["acc", "i"], ["array/concat", "@acc", ["let", [["acc", ["list", "@i"]]], "@acc"]]]
            ]))
            .unwrap(),
            json!([1, 2])
        );
    }

    #[test]
    fn a_reduce_inside_a_let_of_the_same_name_reads_its_own_accumulator() {
        assert_eq!(
            run(json!([
                "let",
                [["acc", [100]]],
                [
                    "array/concat",
                    ["array/reduce", [1, 2], [], ["fn", ["acc", "i"], ["array/concat", "@acc", ["list", "@i"]]]],
                    "@acc"
                ]
            ]))
            .unwrap(),
            json!([1, 2, 100])
        );
    }

    #[test]
    fn nested_map_params_shadow_and_the_outer_param_returns_after() {
        assert_eq!(
            run(json!([
                "array/map",
                [1, 2],
                ["fn", "x", ["array/concat", ["array/map", [10, 20], ["fn", "x", ["+", "@x", 1]]], ["list", "@x"]]]
            ]))
            .unwrap(),
            json!([[11, 21, 1], [11, 21, 2]])
        );
    }

    #[test]
    fn counts_and_indexes_are_whole_numbers_in_range() {
        assert_eq!(
            run(json!(["array/take", [1, 2, 3], 2])).unwrap(),
            json!([1, 2])
        );
        assert!(run(json!(["array/take", [1, 2, 3], -1])).is_err());
        assert!(run(json!(["array/drop", [1, 2, 3], 1.5])).is_err());
        assert!(run(json!(["array/takeLast", [1, 2, 3], -2])).is_err());
        assert!(run(json!(["array/dropLast", [1, 2, 3], 0.5])).is_err());
        assert_eq!(
            run(json!(["array/slice", [1, 2, 3], 1, 2])).unwrap(),
            json!([2])
        );
        assert!(run(json!(["array/slice", [1, 2, 3], -1])).is_err());
        assert!(run(json!(["array/slice", [1, 2, 3], 0, 1.5])).is_err());
        assert_eq!(
            run(json!(["array/insert", [1, 3], 1, 2])).unwrap(),
            json!([1, 2, 3])
        );
        assert!(run(json!(["array/insert", [1, 3], 3, 2])).is_err());
        assert_eq!(
            run(json!(["array/remove", [1, 2], 0])).unwrap(),
            json!([2])
        );
        assert!(run(json!(["array/remove", [1, 2], 2])).is_err());
    }

    #[test]
    fn range_treats_a_null_end_as_omitted_and_refuses_a_zero_step() {
        assert_eq!(
            run(json!(["array/range", 0, 5, 2])).unwrap(),
            json!([0, 2, 4])
        );
        assert_eq!(
            run(json!(["array/range", 5, null, 2])).unwrap(),
            json!([0, 2, 4])
        );
        assert_eq!(
            run(json!(["array/range", 3])).unwrap(),
            json!([0, 1, 2])
        );
        assert!(run(json!(["array/range", 0, 5, 0])).is_err());
        assert!(run(json!(["array/range", 0, "5"])).is_err());
    }

    #[test]
    fn group_by_demands_object_items_and_a_text_key() {
        assert!(run(json!(["array/groupBy", [{"k": "a"}], "k"])).is_ok());
        assert!(run(json!(["array/groupBy", [1, 2], "k"])).is_err());
        assert!(run(json!(["array/groupBy", [1, 2], ["fn", "x", "@x"]])).is_err());
        assert!(run(json!([
            "array/groupBy",
            [1, 2],
            ["fn", "x", ["str/concat", "k", "@x"]]
        ]))
        .is_ok());
    }

    #[test]
    fn predicates_receive_the_item_and_an_int_index() {
        let at_one = json!(["fn", ["x", "i"], ["=", "@i", 1]]);
        assert_eq!(
            run(json!(["array/filter", [5, 6, 7], at_one.clone()])).unwrap(),
            json!([6])
        );
        assert_eq!(run(json!(["array/find", [5, 6, 7], at_one.clone()])).unwrap(), json!(6));
        assert_eq!(run(json!(["array/findIndex", [5, 6, 7], at_one.clone()])).unwrap(), json!(1));
        assert_eq!(run(json!(["array/some", [5, 6, 7], at_one.clone()])).unwrap(), json!(true));
        assert_eq!(
            run(json!(["array/every", [5, 6, 7], ["fn", ["x", "i"], [">=", "@i", 0]]])).unwrap(),
            json!(true)
        );
    }

    #[test]
    fn control_predicates_ignoring_the_index_still_run() {
        let big = json!(["fn", "x", [">", "@x", 5]]);
        assert_eq!(run(json!(["array/filter", [5, 6, 7], big.clone()])).unwrap(), json!([6, 7]));
        assert_eq!(run(json!(["array/find", [5, 6, 7], big])).unwrap(), json!(6));
    }

    #[test]
    fn a_predicate_answering_a_number_is_an_error() {
        let number = json!(["fn", "x", "@x"]);
        assert!(run(json!(["array/filter", [1], number.clone()])).is_err());
        assert!(run(json!(["array/find", [1], number.clone()])).is_err());
        assert!(run(json!(["array/findIndex", [1], number.clone()])).is_err());
        assert!(run(json!(["array/some", [1], number.clone()])).is_err());
        assert!(run(json!(["array/every", [1], number])).is_err());
    }

    #[test]
    fn control_a_boolean_predicate_is_accepted() {
        let truthy = json!(["fn", "x", true]);
        assert_eq!(run(json!(["array/filter", [1], truthy.clone()])).unwrap(), json!([1]));
        assert_eq!(run(json!(["array/some", [1], truthy.clone()])).unwrap(), json!(true));
        assert_eq!(run(json!(["array/every", [1], truthy])).unwrap(), json!(true));
    }

    #[test]
    fn find_is_null_and_find_index_is_minus_one_when_nothing_matches() {
        let never = json!(["fn", "x", false]);
        assert_eq!(run(json!(["array/find", [1, 2], never.clone()])).unwrap(), json!(null));
        assert_eq!(run(json!(["array/findIndex", [1, 2], never.clone()])).unwrap(), json!(-1));
        assert_eq!(run(json!(["array/filter", [1, 2], never])).unwrap(), json!([]));
    }

    #[test]
    fn control_find_index_is_the_first_match() {
        let big = json!(["fn", "x", [">", "@x", 1]]);
        assert_eq!(run(json!(["array/findIndex", [1, 2, 3], big])).unwrap(), json!(1));
    }

    #[test]
    fn some_is_false_and_every_is_true_on_an_empty_list() {
        let never = json!(["fn", "x", false]);
        assert_eq!(run(json!(["array/some", [], never.clone()])).unwrap(), json!(false));
        assert_eq!(run(json!(["array/every", [], never])).unwrap(), json!(true));
    }

    #[test]
    fn some_and_every_stop_before_a_later_element_that_would_error() {
        let big = json!(["fn", "x", [">", "@x", 0]]);
        assert_eq!(run(json!(["array/some", [1, "a"], big.clone()])).unwrap(), json!(true));
        assert_eq!(
            run(json!(["array/every", [0, "a"], big.clone()])).unwrap(),
            json!(false)
        );
        assert!(run(json!(["array/some", [0, "a"], big.clone()])).is_err(), "control: the later element errors when reached");
        assert!(run(json!(["array/every", [1, "a"], big])).is_err(), "control: the later element errors when reached");
    }

    #[test]
    fn unique_keeps_first_occurrence_order_and_equates_an_int_with_a_float() {
        assert_eq!(
            run(json!(["array/unique", [3, 1, 3, 2, 1]])).unwrap(),
            json!([3, 1, 2])
        );
        assert_eq!(
            run(json!([
                "array/unique",
                ["array/concat", ["array/map", [5, 6], ["fn", ["x", "i"], "@i"]], [1.0, 0.0, 2]]
            ]))
            .unwrap(),
            json!([0, 1, 2])
        );
        assert_eq!(
            run(json!(["array/unique", [1, "1"]])).unwrap(),
            json!([1, "1"]),
            "control: another kind is not equal"
        );
    }

    use super::{ArrayUniqueOp, BindingContext, OwningOperator, Value};

    /// The answer `array/unique` is defined by: each item no earlier kept item equals.
    fn unique_by_pairs(items: &[Value]) -> Vec<Value> {
        let mut kept: Vec<Value> = Vec::new();
        for item in items {
            if !kept.contains(item) {
                kept.push(item.clone());
            }
        }
        kept
    }

    fn unique(items: Vec<Value>) -> Vec<Value> {
        let answer = ArrayUniqueOp.apply_owned(&mut [Value::array(items)], &BindingContext::default()).unwrap();
        match answer {
            Value::Array(items) => items.view().iter().map(|item| item.into_owned()).collect(),
            other => panic!("a list: {other:?}"),
        }
    }

    fn plain(json: serde_json::Value) -> Value {
        orbital_core_base::json_value::from_json_value(&json).unwrap()
    }

    #[test]
    fn unique_answers_what_comparing_every_pair_answers() {
        let text = [
            json!(null), json!(0), json!(-0.0), json!(0.0), json!(1), json!(1.0), json!(1.5), json!("1"), json!(true), json!(false), json!(""),
            json!(9007199254740993i64), json!(9007199254740992.0), json!(9223372036854775807i64), json!(9223372036854775808.0),
            json!([]), json!([1, 2]), json!([1.0, 2.0]), json!([2, 1]), json!([1, "a"]), json!([1.0, "a"]), json!({}),
            json!({"a": 1, "b": [1, null]}), json!({"b": [1.0, null], "a": 1.0}), json!({"a": 1}), json!({"a": null}), json!({"b": 1}),
        ];
        let mut items: Vec<Value> = text.iter().map(|item| plain(item.clone())).collect();
        items.push(Value::Number(f64::NAN));
        items.push(Value::Bytes(vec![1u8].into()));
        items.extend(items.clone());
        items.extend(items.iter().rev().cloned().collect::<Vec<_>>());
        let (found, expected) = (unique(items.clone()), unique_by_pairs(&items));
        assert_eq!(format!("{found:?}"), format!("{expected:?}"), "the same items, each as first met");
        assert!(expected.len() < items.len() / 2, "control: the list holds duplicates");
    }

    #[test]
    fn unique_of_a_long_list_does_not_compare_every_pair() {
        let items: Vec<Value> = (0..100_000).map(|i| plain(json!(format!("TraitNumber{}.EVENT", i % 50_000)))).collect();
        let began = std::time::Instant::now();
        assert_eq!(unique(items).len(), 50_000);
        assert!(began.elapsed() < std::time::Duration::from_secs(8), "comparing every pair is billions of comparisons: {:?}", began.elapsed());
    }

    #[test]
    fn index_of_is_an_int_and_minus_one_when_missing() {
        assert_eq!(run(json!(["array/indexOf", [5, 6], 6])).unwrap(), json!(1));
        assert_eq!(run(json!(["array/indexOf", [5, 6], 7])).unwrap(), json!(-1));
    }

    #[test]
    fn range_steps_fractionally_downward_and_not_against_its_direction() {
        assert_eq!(
            run(json!(["array/range", 0, 1, 0.5])).unwrap(),
            json!([0.0, 0.5])
        );
        assert_eq!(
            run(json!(["array/range", 3, 0, -1])).unwrap(),
            json!([3, 2, 1])
        );
        assert_eq!(run(json!(["array/range", 0, 3, -1])).unwrap(), json!([]));
        assert_eq!(run(json!(["array/range", 3, 0])).unwrap(), json!([]));
        assert_eq!(
            run(json!(["array/range", 0, 3])).unwrap(),
            json!([0, 1, 2]),
            "control: the default step walks up"
        );
    }

    #[test]
    fn nth_is_null_out_of_range_and_len_is_an_int() {
        assert_eq!(run(json!(["array/nth", [5, 6], 2])).unwrap(), json!(null));
        assert_eq!(run(json!(["array/nth", [], 0])).unwrap(), json!(null));
        assert_eq!(run(json!(["array/nth", [5, 6], 1])).unwrap(), json!(6), "control: in range");
        assert_eq!(run(json!(["array/len", [5, 6]])).unwrap(), json!(2));
        assert_eq!(run(json!(["array/len", []])).unwrap(), json!(0));
    }

    #[test]
    fn map_passes_the_index_as_an_int() {
        assert_eq!(
            run(json!(["array/map", [5, 6, 7], ["fn", ["x", "i"], "@i"]])).unwrap(),
            json!([0, 1, 2])
        );
        assert_eq!(
            run(json!(["array/map", [5, 6, 7], ["fn", ["x", "i"], "@x"]])).unwrap(),
            json!([5, 6, 7]),
            "control: the item keeps its number kind"
        );
    }
}
