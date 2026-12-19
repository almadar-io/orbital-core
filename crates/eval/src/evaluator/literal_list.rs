//! What an evaluated list is, read once per list allocation: a literal list with no binding in it is the same value at
//! every read, built once and shared (a compiler-substituted config list read per item was rebuilt per item, 168 MB a
//! trait-wars paint); a call names its operator, found and arity-checked once.

use super::operators::arg_types::declared_signature;
use super::operators::get_operator;
use super::operators::kind::OperatorKind;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::{value_map_with_capacity, ByAllocation, Shared, Value};
use orbital_core_base::effect_types::Effect;
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

/// What a list evaluates as.
#[derive(Clone, Debug)]
pub(crate) enum Plan {
    /// A literal: this value.
    Literal(Value),
    /// A call of this operator, its operand count already checked against the operator's declared signature.
    Call(OperatorKind),
    /// A list the evaluator reads as data: its elements evaluated one by one.
    Evaluate,
    /// The operator exists and the operand count breaks its declared arity; `expected` is the count it needs.
    ArityBreach(OperatorKind, usize),
    /// A string head that names no operator: bare `concat` and namespaced heads are refused, anything else is data.
    Unknown,
    /// Planned before the operator table loaded: read by the evaluator's full lookup, and planned again later.
    Unloaded,
}

/// Everything kept for one expression list: how it evaluates, the effect it parses to, the credential operands it names.
#[derive(Default)]
struct ExprPlan {
    list: OnceCell<Plan>,
    effect: OnceCell<Option<Arc<Effect>>>,
    credential_operands: OnceCell<Vec<SExpression>>,
    fingerprint: OnceCell<Option<String>>,
    reads: RefCell<Vec<(Vec<Shared<String>>, Option<Arc<super::map_memo::Reads>>)>>,
}

#[derive(Default)]
struct PlanTable {
    epoch: u64,
    entries: ByAllocation<Vec<SExpression>, Rc<ExprPlan>>,
}

orbital_core_base::kernel_local! {
    static PLANS: RefCell<PlanTable> = RefCell::new(PlanTable::default());
}

fn plan_for(items: &Shared<Vec<SExpression>>) -> Rc<ExprPlan> {
    PLANS.with(|table| {
        let mut table = table.borrow_mut();
        if let Some(kept) = table.entries.get(items) {
            return kept.clone();
        }
        let made = Rc::new(ExprPlan::default());
        table.entries.insert(items, made.clone());
        made
    })
}

/// Drops every kept plan when the program epoch is not `epoch`.
pub fn sync_epoch(epoch: u64) {
    PLANS.with(|table| {
        let mut table = table.borrow_mut();
        if table.epoch != epoch {
            table.epoch = epoch;
            table.entries.clear();
        }
    });
}

/// What the list `items` evaluates as.
pub(crate) fn plan(items: &Shared<Vec<SExpression>>) -> Plan {
    let kept = plan_for(items);
    if let Some(found) = kept.list.get() {
        return found.clone();
    }
    let (made, final_verdict) = plan_of(items);
    if final_verdict {
        let _ = kept.list.set(made.clone());
    }
    made
}

/// The effect the list `items` parses to, computed once per list allocation.
pub fn effect_of(items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Option<Arc<Effect>>) -> Option<Arc<Effect>> {
    match try_effect_of(items, || Ok::<_, std::convert::Infallible>(compute())) {
        Ok(effect) => effect,
        Err(never) => match never {},
    }
}

/// As `effect_of`, when computing may fail; a failure keeps nothing.
pub fn try_effect_of<E>(items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Result<Option<Arc<Effect>>, E>) -> Result<Option<Arc<Effect>>, E> {
    let kept = plan_for(items);
    if let Some(found) = kept.effect.get() {
        return Ok(found.clone());
    }
    let made = compute()?;
    Ok(kept.effect.get_or_init(|| made).clone())
}

/// The credential operands the list `items` names, computed once per list allocation.
pub fn credential_operands_of(items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Vec<SExpression>) -> Vec<SExpression> {
    plan_for(items).credential_operands.get_or_init(compute).clone()
}

/// The fingerprint of the list `items`, computed once per list allocation; `None` when it cannot be computed.
pub fn fingerprint_of(items: &Shared<Vec<SExpression>>, compute: impl FnOnce() -> Option<String>) -> Option<String> {
    plan_for(items).fingerprint.get_or_init(compute).clone()
}

/// What the callback body `items` reads under `params`, computed once per list allocation and parameter list.
pub(crate) fn reads_of(
    items: &Shared<Vec<SExpression>>,
    params: &[Shared<String>],
    compute: impl FnOnce() -> Option<Arc<super::map_memo::Reads>>,
) -> Option<Arc<super::map_memo::Reads>> {
    let kept = plan_for(items);
    if let Some((_, found)) = kept.reads.borrow().iter().find(|(key, _)| key.as_slice() == params) {
        return found.clone();
    }
    let made = compute();
    kept.reads.borrow_mut().push((params.to_vec(), made.clone()));
    made
}

/// How many lists hold a plan.
pub fn held_plans() -> usize {
    PLANS.with(|table| table.borrow().entries.len())
}

/// Whether the list `items` holds a plan.
pub fn holds_plan(items: &Shared<Vec<SExpression>>) -> bool {
    PLANS.with(|table| table.borrow().entries.get(items).is_some())
}

/// The plan, and whether it is final: a call seen before the operator table loads is planned again later.
fn plan_of(items: &[SExpression]) -> (Plan, bool) {
    if let Some(value) = may_be_literal(items).then(|| list_value(items)).flatten() {
        return (Plan::Literal(value), true);
    }
    let Some(operator) = items.first().and_then(SExpression::as_str).and_then(get_operator) else {
        let named = matches!(items.first(), Some(SExpression::String(_)));
        return (if named { Plan::Unknown } else { Plan::Evaluate }, true);
    };
    if orbital_core_base::language_data::operator_data_if_loaded().is_none() {
        return (Plan::Unloaded, false);
    }
    match declared_signature(&operator).and_then(|signature| signature.arity_breach(&items[1..])) {
        Some(expected) => (Plan::ArityBreach(operator, expected), true),
        None => (Plan::Call(operator), true),
    }
}

/// The value of the list `items` when nothing in it reads a binding or calls an operator other than `list`.
#[cfg(test)]
fn shared(items: &Shared<Vec<SExpression>>) -> Option<Value> {
    match plan(items) {
        Plan::Literal(value) => Some(value),
        _ => None,
    }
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

    fn kept_list(items: &Shared<Vec<SExpression>>) -> Option<Plan> {
        plan_for(items).list.get().cloned()
    }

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
        if orbital_core_base::language_data::operator_data_if_loaded().is_some() {
            assert!(kept_list(&items).is_some(), "the verdict is kept with the list");
        } else {
            assert!(kept_list(&items).is_none(), "a call planned before the operator table loads is not kept");
        }
        assert_eq!(shared(&items), None, "control: it still answers no value");
    }

    #[test]
    fn a_call_finds_its_operator_once() {
        crate::language_loader::operator_data().expect("the operator table");
        let items = match orbital_core_base::json_value::from_json_value(&serde_json::json!(["+", "@x", 1])).expect("a call") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        };
        assert!(matches!(plan(&items), Plan::Call(OperatorKind::AddOp)));
        assert!(matches!(kept_list(&items), Some(Plan::Call(_))), "the operator is kept with the call");
        let wrong = match orbital_core_base::json_value::from_json_value(&serde_json::json!(["not", 1, 2, 3])).expect("a call") {
            SExpression::Array(items) => items,
            other => panic!("{other:?}"),
        };
        assert!(matches!(plan(&wrong), Plan::ArityBreach(..)), "control: a call breaking its arity is refused by the plan");
    }

    #[test]
    fn g_cross_1219_dropped_lists_are_held_only_up_to_a_slack_past_the_live_ones() {
        let live: Vec<_> = (0..2000).map(literal).collect();
        live.iter().for_each(|items| assert!(shared(items).is_some()));
        for n in 0..3000 {
            assert!(shared(&literal(10_000 + n)).is_some());
        }
        let held = held_plans();
        assert!(held <= live.len() + orbital_core_base::value::BY_ALLOCATION_DEAD_SLACK + 1, "held {held} for {} live lists", live.len());
        assert_eq!(shared(&live[7]), list_value(&live[7]), "control: a live list keeps its value");
        assert!(holds_plan(&live[7]), "control: a live list stays cached");
    }
}
