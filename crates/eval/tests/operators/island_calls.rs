//! `kernel.call` host side: an operator applied by id answers what the walker answers.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::language::registry::operator_id;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::islands::call_operator;
use orbital_core_eval::evaluator::Evaluator;

fn walk(expr: serde_json::Value) -> Result<Value, orbital_core_base::error::OrbitalError> {
    let ctx = BindingContextBuilder::new().build();
    Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &ctx)
}

fn id(name: &str) -> u32 {
    operator_id(name).expect("operator")
}

#[test]
fn sqrt_answers_what_the_walker_answers() {
    let called = call_operator(id("math/sqrt"), vec![Value::Int(16)], None).unwrap().unwrap();
    assert_eq!(called, walk(serde_json::json!(["math/sqrt", 16])).unwrap());
}

#[test]
fn abs_of_an_int_keeps_the_walkers_tag() {
    let called = call_operator(id("math/abs"), vec![Value::Int(-3)], None).unwrap().unwrap();
    let walked = walk(serde_json::json!(["math/abs", -3])).unwrap();
    assert_eq!(called, walked);
    assert!(matches!(called, Value::Int(3)));
}

#[test]
fn an_error_the_walker_raises_is_an_error_here() {
    let walked = walk(serde_json::json!(["math/sqrt", "x"]));
    let called = call_operator(id("math/sqrt"), vec![from_json_value(&serde_json::json!("x")).unwrap()], None).unwrap();
    assert_eq!(walked.is_err(), called.is_err());
}

#[test]
fn a_lambda_operator_answers_none() {
    let args = vec![Value::array(vec![Value::Int(1)]), Value::Int(0)];
    assert!(call_operator(id("array/map"), args, None).is_none());
}

#[test]
fn an_unknown_id_answers_none() {
    assert!(call_operator(u32::MAX, vec![], None).is_none());
}

#[test]
fn a_list_answer_lands_where_the_island_allocates_and_decodes_there() {
    use orbital_core_base::ir::step::island::{call_machines, decode, encode, INPUTS};
    use orbital_core_eval::evaluator::islands::{answer_bytes, call_value};
    let machines = call_machines("str/split").expect("str/split has a call layout");
    let args = [Value::String("a,b,c".into()), Value::String(",".into())];
    let pairs: Vec<_> = args.iter().zip(&machines.args).collect();
    let memory = encode(&pairs).expect("fits");
    let mut asked = None;
    let call = orbital_core_base::ir::step::island::IslandCall { op_id: id("str/split"), args: machines.args.clone(), result: machines.result.clone() };
    let value = call_value(memory.as_slice(), &call, INPUTS, None).expect("decodes and applies").expect("applies");
    let (origin, bytes) = answer_bytes(&value, &call, &mut |size| {
        asked = Some(size);
        Some(4096)
    })
    .expect("answers");
    assert_eq!(origin, 4096);
    assert_eq!(asked, Some(bytes.len() as u32));
    let mut island = vec![0u8; 4096 + bytes.len()];
    island[4096..].copy_from_slice(&bytes);
    let walked = walk(serde_json::json!(["str/split", "a,b,c", ","])).unwrap();
    assert_eq!(decode(&island, 4096, &machines.result), Some(walked));
}

#[test]
fn an_operator_called_from_an_island_spends_the_units_budget() {
    use orbital_core_eval::evaluator::steps::StepMeter;
    let meter = StepMeter::new();
    let unit = meter.enter(1_000, "Island", "CALL");
    let repeat = || vec![Value::String("ab".into()), Value::Int(100)];
    call_operator(id("str/repeat"), repeat(), Some(&meter)).expect("answers from values").expect("200 steps fit");
    assert_eq!(unit.used(), 200);
    call_operator(id("str/repeat"), repeat(), Some(&meter)).expect("answers from values").expect("400 steps fit");
    assert_eq!(unit.used(), 400);
    let past = call_operator(id("str/repeat"), vec![Value::String("ab".into()), Value::Int(1_000)], Some(&meter)).expect("answers from values");
    assert!(past.is_err(), "2000 steps of work past the unit's budget");
    assert!(unit.exceeded());
}

#[test]
fn control_an_operator_called_with_no_meter_spends_nothing_and_is_unbounded() {
    let called = call_operator(id("str/repeat"), vec![Value::String("ab".into()), Value::Int(1_000)], None).expect("answers from values");
    assert!(called.is_ok());
}

fn repeated(meter: Option<&std::sync::Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Result<Value, orbital_core_base::error::OrbitalError> {
    use orbital_core_base::ir::step::island::{call_machines, encode, IslandCall, INPUTS};
    use orbital_core_eval::evaluator::islands::call_value;
    let machines = call_machines("str/repeat").expect("str/repeat has a call layout");
    let args = [Value::String("ab".into()), Value::Int(1_000)];
    let pairs: Vec<_> = args.iter().zip(&machines.args).collect();
    let memory = encode(&pairs).expect("fits");
    let call = IslandCall { op_id: id("str/repeat"), args: machines.args.clone(), result: machines.result };
    call_value(memory.as_slice(), &call, INPUTS, meter).expect("decodes and applies")
}

#[test]
fn call_value_answers_the_operators_error() {
    let meter = orbital_core_eval::evaluator::steps::StepMeter::new();
    let unit = meter.enter(10, "Island", "CALL");
    assert!(repeated(Some(&meter)).is_err());
    assert!(unit.exceeded());
}

#[test]
fn control_call_value_answers_the_operators_value() {
    assert_eq!(repeated(None).expect("applies"), Value::String("ab".repeat(1_000).into()));
}
