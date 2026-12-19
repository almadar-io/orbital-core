// P-086 E3 wave 3: packed F64 reads and results of the prob and signal operators.

use orbital_core_base::alloc_meter;
use orbital_core_base::array_data::ArrayData;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::Evaluator;
use serde_json::{json, Value as Json};

fn eval(expr: Json, name: &str, list: Value) -> Result<Value, String> {
    let ctx = BindingContextBuilder::new().local(name, list).build();
    let sexpr = from_json_value(&expr).unwrap();
    Evaluator::new().evaluate(&sexpr, &ctx).map_err(|e| e.to_string())
}

fn packed(items: &[f64]) -> Value {
    Value::array(ArrayData::f64(items.to_vec()))
}

fn boxed(items: &[f64]) -> Value {
    Value::array(items.iter().map(|n| Value::Number(*n)).collect::<Vec<Value>>())
}

fn text(value: &Value) -> String {
    serde_json::to_string(value).unwrap()
}

fn json_of(value: &Value) -> Json {
    serde_json::from_str(&text(value)).unwrap()
}

#[test]
fn credible_interval_is_packed_and_unchanged() {
    let xs = [5.0, 1.0, 3.0, 2.0, 4.0];
    let got = eval(json!(["prob/credible-interval", "@xs", 0.5]), "xs", packed(&xs)).unwrap();
    assert!(got.as_list().unwrap().as_f64().is_some());
    assert_eq!(json_of(&got), json!([2.0, 4.0]));
    let from_boxed = eval(json!(["prob/credible-interval", "@xs", 0.5]), "xs", boxed(&xs)).unwrap();
    assert_eq!(text(&got), text(&from_boxed));
}

#[test]
fn prob_stats_match_over_packed_and_boxed() {
    let xs = [5.0, 1.0, 3.0, 2.0, 4.0];
    for expr in [json!(["prob/expected-value", "@xs"]), json!(["prob/variance", "@xs"]), json!(["prob/percentile", "@xs", 0.5])] {
        let a = eval(expr.clone(), "xs", packed(&xs)).unwrap();
        let b = eval(expr, "xs", boxed(&xs)).unwrap();
        assert_eq!(text(&a), text(&b));
    }
    let ints = Value::array(ArrayData::i64(vec![1, 2, 3]));
    assert_eq!(json_of(&eval(json!(["prob/expected-value", "@xs"]), "xs", ints).unwrap()), json!(2.0));
}

#[test]
fn prob_boxed_non_number_still_errors() {
    let list = Value::array(vec![Value::Number(1.0), Value::String("x".into())]);
    assert!(eval(json!(["prob/expected-value", "@xs"]), "xs", list).is_err());
}

#[test]
fn autocorrelate_is_packed_and_unchanged() {
    let xs = [1.0, 2.0, 3.0, 4.0];
    let expr = json!(["signal/autocorrelate", "@xs", 0, 2]);
    let got = eval(expr.clone(), "xs", packed(&xs)).unwrap();
    assert!(got.as_list().unwrap().as_f64().is_some());
    assert_eq!(json_of(&got), json!([7.5, 20.0 / 3.0, 5.5]));
    assert_eq!(text(&got), text(&eval(expr.clone(), "xs", boxed(&xs)).unwrap()));
    let ints = Value::array(ArrayData::i64(vec![1, 2, 3, 4]));
    assert_eq!(text(&got), text(&eval(expr, "xs", ints).unwrap()));
}

#[test]
fn prob_stat_over_a_packed_list_does_not_copy_it() {
    let xs: Vec<f64> = (0..1000).map(|n| n as f64).collect();
    let list = packed(&xs);
    let sexpr = from_json_value(&json!(["prob/expected-value", "@xs"])).unwrap();
    let ctx = BindingContextBuilder::new().local("xs", list).build();
    let evaluator = Evaluator::new();
    evaluator.evaluate(&sexpr, &ctx).unwrap();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    let v = evaluator.evaluate(&sexpr, &ctx).unwrap();
    let allocs = alloc_meter::thread_counts().since(before).allocs;
    assert_eq!(json_of(&v), json!(499.5));
    assert!(allocs <= 8, "{allocs}");
}

#[test]
fn prob_infer_answers_the_same_for_a_deterministic_model() {
    let expr = json!(["prob/infer", ["prob/seed", 7], true, 3, 4]);
    let got = eval(expr, "xs", packed(&[])).unwrap();
    let json = json_of(&got);
    assert_eq!(json["mean"], json!(3.0));
    assert_eq!(json["variance"], json!(0.0));
    assert_eq!(json["acceptRate"], json!(1.0));
    assert_eq!(json["samples"], json!([3.0, 3.0, 3.0, 3.0]));
}
