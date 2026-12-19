// P-086 E1: a binding read walks its path in place. Reading `@payload.a.b.c` or `@entity.a.b.c` to a number
// allocates nothing: no split of the path into a list, no copy of what it passes through.

use orbital_core_base::alloc_meter;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::{BindingContext, BindingContextBuilder};
use orbital_core_eval::evaluator::Evaluator;
use serde_json::json;

fn allocs(expr: &serde_json::Value, ctx: &BindingContext) -> (Value, usize) {
    let sexpr = from_json_value(expr).unwrap();
    let evaluator = Evaluator::new();
    evaluator.evaluate(&sexpr, ctx).unwrap();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    let got = evaluator.evaluate(&sexpr, ctx).unwrap();
    (got, alloc_meter::thread_counts().since(before).allocs)
}

fn nested() -> Value {
    from_json_value(&json!({ "a": { "b": { "c": 7 } } })).unwrap()
}

#[test]
fn a_nested_payload_read_allocates_nothing() {
    let ctx = BindingContextBuilder::new().payload(nested()).build();
    let (got, allocs) = allocs(&json!("@payload.a.b.c"), &ctx);
    assert_eq!(got, Value::Int(7));
    assert_eq!(allocs, 0, "reading a number three levels down allocated {allocs} times");
}

#[test]
fn a_nested_entity_read_allocates_nothing() {
    let ctx = BindingContextBuilder::new().entity(nested()).build();
    let (got, allocs) = allocs(&json!("@entity.a.b.c"), &ctx);
    assert_eq!(got, Value::Int(7));
    assert_eq!(allocs, 0, "reading a number three levels down allocated {allocs} times");
}

#[test]
fn control_an_escaped_dot_still_names_one_key() {
    let ctx = BindingContextBuilder::new().payload(from_json_value(&json!({ "http.method": { "x": 1 } })).unwrap()).build();
    let (got, _) = allocs(&json!("@payload.http\\.method.x"), &ctx);
    assert_eq!(got, Value::Int(1));
}

fn numbers(n: i64) -> BindingContext {
    BindingContextBuilder::new().local("xs", Value::array((0..n).map(Value::Int).collect::<Vec<_>>())).build()
}

#[test]
fn a_map_callback_binds_each_element_without_allocating_a_scope_for_it() {
    let n = 1000;
    let (got, allocs) = allocs(&json!(["array/map", "@xs", ["fn", "x", ["+", "@x", 1]]]), &numbers(n));
    assert_eq!(got.as_array().map(|items| items.len()), Some(n as usize));
    assert!(allocs < 50, "mapping {n} numbers allocated {allocs} times");
}

#[test]
fn a_reduce_callback_binds_each_step_without_allocating_a_scope_for_it() {
    let n = 1000;
    let (got, allocs) = allocs(&json!(["array/reduce", "@xs", 0, ["fn", ["acc", "x"], ["+", "@acc", "@x"]]]), &numbers(n));
    assert_eq!(got, Value::Int((0..n).sum::<i64>()));
    assert!(allocs < 50, "summing {n} numbers allocated {allocs} times");
}

#[test]
fn control_a_nested_callback_reads_the_outer_element_it_runs_inside() {
    let expr = json!(["array/map", "@xs", ["fn", "x", ["array/map", ["list", 1, 2], ["fn", "y", ["+", "@x", "@y"]]]]]);
    let (got, _) = allocs(&expr, &numbers(3));
    assert_eq!(got, from_json_value(&json!([[1, 2], [2, 3], [3, 4]])).unwrap());
}


fn bytes(expr: &serde_json::Value, ctx: &BindingContext) -> usize {
    let sexpr = from_json_value(expr).unwrap();
    let evaluator = Evaluator::new();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    evaluator.evaluate(&sexpr, ctx).unwrap();
    alloc_meter::thread_counts().since(before).bytes
}

#[test]
fn a_reduce_that_reads_its_accumulator_before_writing_it_grows_in_linear_time() {
    let body = json!(["if", [">", ["array/len", "@acc"], 100000], "@acc", ["array/append", "@acc", "@x"]]);
    let expr = json!(["array/reduce", "@xs", ["list"], ["fn", ["acc", "x"], body]]);
    bytes(&expr, &numbers(10));
    let (small, large) = (bytes(&expr, &numbers(1000)), bytes(&expr, &numbers(4000)));
    assert!(large < small * 8, "4x the items cost {large} bytes against {small}: the accumulator is copied each step");
}

#[test]
fn control_a_path_that_reads_the_accumulator_fewer_times_still_answers_it() {
    let body = json!(["if", [">", ["array/len", "@acc"], 1], ["array/append", "@acc", "@x"], ["list", "@x", "@x"]]);
    let expr = json!(["array/reduce", "@xs", ["list"], ["fn", ["acc", "x"], body]]);
    let (got, _) = allocs(&expr, &numbers(4));
    assert_eq!(got, from_json_value(&json!([0, 0, 1, 2, 3])).unwrap());
}

#[test]
fn control_a_lazy_operand_reading_the_accumulator_keeps_it_copied() {
    let body = json!(["array/concat", ["array/filter", "@acc", ["fn", "y", [">", ["array/len", "@acc"], 0]]], ["list", "@x"]]);
    let expr = json!(["array/reduce", "@xs", ["list"], ["fn", ["acc", "x"], body]]);
    let (got, _) = allocs(&expr, &numbers(3));
    assert_eq!(got, from_json_value(&json!([0, 1, 2])).unwrap());
}

#[test]
fn an_escaped_dot_root_reads_the_same_on_a_second_read() {
    let ctx = BindingContextBuilder::new().payload(from_json_value(&json!({ "http.method": { "x": 1 } })).unwrap()).build();
    let sexpr = from_json_value(&json!("@payload.http\\.method.x")).unwrap();
    let evaluator = Evaluator::new();
    let first = evaluator.evaluate(&sexpr, &ctx).unwrap();
    let second = evaluator.evaluate(&sexpr, &ctx).unwrap();
    assert_eq!(first, Value::Int(1));
    assert_eq!(second, first);
}

#[test]
fn a_local_shadowed_in_a_child_frame_reads_the_child_value() {
    let parent = BindingContextBuilder::new().local("x", Value::Int(1)).build();
    let mut child = parent.child();
    child.set_local("x", Value::Int(2));
    let sexpr = from_json_value(&json!("@x")).unwrap();
    let evaluator = Evaluator::new();
    for _ in 0..2 {
        assert_eq!(evaluator.evaluate(&sexpr, &child).unwrap(), Value::Int(2));
        assert_eq!(evaluator.evaluate(&sexpr, &parent).unwrap(), Value::Int(1));
    }
}

#[test]
fn a_missing_local_answers_the_same_as_before() {
    let ctx = BindingContextBuilder::new().build();
    let sexpr = from_json_value(&json!("@nope.deeper")).unwrap();
    let evaluator = Evaluator::new();
    for _ in 0..2 {
        assert_eq!(evaluator.evaluate(&sexpr, &ctx).unwrap(), Value::Null);
    }
}
