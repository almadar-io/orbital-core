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
    let called = call_operator(id("math/sqrt"), vec![Value::Int(16)]).unwrap().unwrap();
    assert_eq!(called, walk(serde_json::json!(["math/sqrt", 16])).unwrap());
}

#[test]
fn abs_of_an_int_keeps_the_walkers_tag() {
    let called = call_operator(id("math/abs"), vec![Value::Int(-3)]).unwrap().unwrap();
    let walked = walk(serde_json::json!(["math/abs", -3])).unwrap();
    assert_eq!(called, walked);
    assert!(matches!(called, Value::Int(3)));
}

#[test]
fn an_error_the_walker_raises_is_an_error_here() {
    let walked = walk(serde_json::json!(["math/sqrt", "x"]));
    let called = call_operator(id("math/sqrt"), vec![from_json_value(&serde_json::json!("x")).unwrap()]).unwrap();
    assert_eq!(walked.is_err(), called.is_err());
}

#[test]
fn a_lambda_operator_answers_none() {
    let args = vec![Value::array(vec![Value::Int(1)]), Value::Int(0)];
    assert!(call_operator(id("array/map"), args).is_none());
}

#[test]
fn an_unknown_id_answers_none() {
    assert!(call_operator(u32::MAX, vec![]).is_none());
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
    let value = call_value(memory.as_slice(), &call, INPUTS).expect("decodes and applies");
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
