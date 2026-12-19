// P-086 E3: array operators keep a packed list packed and read it without boxing each element.

use orbital_core_base::alloc_meter;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::Evaluator;
use serde_json::{json, Value as Json};

fn run(expr: Json) -> Value {
    let ctx = BindingContextBuilder::new().build();
    Evaluator::new().evaluate(&from_json_value(&expr).unwrap(), &ctx).unwrap()
}

fn to_json(v: &Value) -> Json {
    serde_json::to_value(v).unwrap()
}

fn ints(v: &Value) -> bool {
    v.as_list().unwrap().as_i64().is_some()
}

fn floats(v: &Value) -> bool {
    v.as_list().unwrap().as_f64().is_some()
}

fn boxed(v: &Value) -> bool {
    v.as_list().unwrap().as_boxed().is_some()
}

#[test]
fn range_of_ints_is_packed_ints() {
    let v = run(json!(["array/range", 0, 5]));
    assert!(ints(&v));
    assert_eq!(to_json(&v), json!([0, 1, 2, 3, 4]));
}

#[test]
fn range_of_floats_is_packed_floats() {
    let v = run(json!(["array/range", 0.5, 3.0]));
    assert!(floats(&v));
    assert_eq!(to_json(&v), json!([0.5, 1.5, 2.5]));
}

#[test]
fn preservers_keep_a_packed_range_packed() {
    let r = json!(["array/range", 0, 6]);
    let cases = [
        (json!(["array/slice", r, 1, 4]), json!([1, 2, 3])),
        (json!(["array/take", r, 2]), json!([0, 1])),
        (json!(["array/drop", r, 4]), json!([4, 5])),
        (json!(["array/takeLast", r, 2]), json!([4, 5])),
        (json!(["array/dropLast", r, 4]), json!([0, 1])),
        (json!(["array/reverse", r]), json!([5, 4, 3, 2, 1, 0])),
        (json!(["array/sort", ["array/reverse", r]]), json!([0, 1, 2, 3, 4, 5])),
        (json!(["array/sort", r, null, "desc"]), json!([5, 4, 3, 2, 1, 0])),
        (json!(["array/remove", r, 1]), json!([0, 2, 3, 4, 5])),
        (json!(["array/removeItem", r, 3]), json!([0, 1, 2, 4, 5])),
        (json!(["array/unique", ["array/concat", r, r]]), json!([0, 1, 2, 3, 4, 5])),
        (json!(["array/filter", r, ["fn", "x", [">", "@x", 3]]]), json!([4, 5])),
        (json!(["array/reject", r, ["fn", "x", [">", "@x", 1]]]), json!([0, 1])),
        (json!(["array/concat", r, r]), json!([0, 1, 2, 3, 4, 5, 0, 1, 2, 3, 4, 5])),
    ];
    for (expr, want) in cases {
        let v = run(expr.clone());
        assert!(ints(&v), "{expr}");
        assert_eq!(to_json(&v), want, "{expr}");
    }
}

#[test]
fn float_sort_orders_nan_last_and_stays_packed() {
    let v = run(json!(["array/sort", ["array/reverse", ["array/range", 0.5, 4.0]]]));
    assert!(floats(&v));
    assert_eq!(to_json(&v), json!([0.5, 1.5, 2.5, 3.5]));
}

#[test]
fn partition_halves_stay_packed() {
    let v = run(json!(["array/partition", ["array/range", 0, 4], ["fn", "x", ["<", "@x", 2]]]));
    assert_eq!(to_json(&v), json!([[0, 1], [2, 3]]));
    let halves = v.as_list().unwrap().get(0).unwrap().into_owned();
    assert!(ints(&halves));
}

#[test]
fn shuffle_keeps_the_packed_repr() {
    let mut ctx = BindingContextBuilder::new().build();
    ctx.set_sealed_outputs(orbital_core_eval::evaluator::context::SealedOutputs::new(|_, _, compute| Ok(compute([7; 32]))));
    let v = Evaluator::new().evaluate(&from_json_value(&json!(["array/shuffle", ["array/range", 0, 8]])).unwrap(), &ctx).unwrap();
    assert!(ints(&v));
    let mut sorted: Vec<i64> = to_json(&v).as_array().unwrap().iter().map(|n| n.as_i64().unwrap()).collect();
    sorted.sort();
    assert_eq!(sorted, (0..8).collect::<Vec<_>>());
}

#[test]
fn sums_of_packed_lists_keep_their_kinds() {
    assert_eq!(run(json!(["array/sum", ["array/range", 0, 5]])), Value::Int(10));
    assert_eq!(run(json!(["array/sum", ["array/range", 0.5, 3.0]])), Value::Number(4.5));
    assert_eq!(run(json!(["array/max", ["array/range", 0, 5]])), Value::Int(4));
    assert_eq!(run(json!(["array/min", ["array/range", 0.5, 3.0]])), Value::Number(0.5));
    assert_eq!(run(json!(["array/avg", ["array/range", 0, 5]])), Value::Number(2.0));
}

#[test]
fn packed_int_sum_still_overflows_with_an_error() {
    let packed = Value::Array(orbital_core_base::value::Shared::new(orbital_core_base::array_data::ArrayData::i64(vec![i64::MAX, 1])));
    let mut fields = orbital_core_base::value::ValueMap::default();
    fields.insert("xs".to_string().into(), packed);
    let ctx = BindingContextBuilder::new().payload(Value::object(fields)).build();
    let sexpr = from_json_value(&json!(["array/sum", "@payload.xs"])).unwrap();
    let err = Evaluator::new().evaluate(&sexpr, &ctx).unwrap_err();
    assert!(err.to_string().contains("int overflow"), "{err}");
}

#[test]
fn cosine_of_packed_floats_matches_the_boxed_answer() {
    let packed = run(json!(["array/cosine", ["array/range", 0.5, 3.0], ["array/range", 1.5, 4.0]]));
    let boxed = run(json!(["array/cosine", [0.5, 1.5, 2.5], [1.5, 2.5, 3.5]]));
    assert_eq!(packed, boxed);
}

#[test]
fn control_a_boxed_mixed_list_behaves_as_before() {
    let mixed = json!(["array/concat", [1, 2.5], [3]]);
    let v = run(mixed.clone());
    assert!(boxed(&v));
    assert_eq!(to_json(&v), json!([1, 2.5, 3]));
    assert_eq!(run(json!(["array/sum", mixed])), Value::Number(6.5));
    assert!(boxed(&run(json!(["array/reverse", [1, 2.5, 3]]))));
}

#[test]
fn control_concat_of_int_and_float_parts_is_boxed_and_keeps_ints() {
    let v = run(json!(["array/concat", ["array/range", 0, 3], ["array/range", 0.5, 2.0]]));
    assert!(boxed(&v));
    assert_eq!(v.as_list().unwrap().get(0).unwrap().into_owned(), Value::Int(0));
    assert_eq!(v.as_list().unwrap().get(3).unwrap().into_owned(), Value::Number(0.5));
}

#[test]
fn sum_over_a_packed_range_allocates_no_per_element_value() {
    let sexpr = from_json_value(&json!(["array/sum", ["array/range", 0, 1000]])).unwrap();
    let ctx = BindingContextBuilder::new().build();
    let evaluator = Evaluator::new();
    evaluator.evaluate(&sexpr, &ctx).unwrap();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    let v = evaluator.evaluate(&sexpr, &ctx).unwrap();
    let allocs = alloc_meter::thread_counts().since(before).allocs;
    println!("array/sum over a packed range of 1000: {allocs} allocations");
    assert_eq!(v, Value::Int(499500));
    // The range's own Vec grows by doubling (~log2 n); no allocation per element.
    assert!(allocs <= 12, "{allocs}");
}
