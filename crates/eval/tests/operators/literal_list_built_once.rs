// A literal list with no binding in it is built once and shared by every read: the compiler writes a composer-set
// config list at each read site, so trait-wars' map paint rebuilt a 4,096-tile list once per cell (168 MB a paint).

use orbital_core_base::alloc_meter;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::{BindingContext, BindingContextBuilder};
use orbital_core_eval::evaluator::Evaluator;
use serde_json::{json, Value as Json};

const TILES: usize = 4096;
const CELLS: i64 = 1500;

fn tile_names() -> Vec<Json> {
    (0..TILES).map(|i| json!(format!("tile-{i}"))).collect()
}

fn listed() -> Json {
    let mut call = vec![json!("list")];
    call.extend(tile_names());
    Json::Array(call)
}

fn run(expr: &Json, ctx: &BindingContext) -> (Value, usize) {
    let sexpr = from_json_value(expr).unwrap();
    let evaluator = Evaluator::new();
    evaluator.evaluate(&sexpr, ctx).unwrap();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    let got = evaluator.evaluate(&sexpr, ctx).unwrap();
    (got, alloc_meter::thread_counts().since(before).bytes)
}

fn per_cell(read: Json) -> Json {
    json!([
        "array/map",
        ["array/range", CELLS],
        ["fn", "c", ["array/nth", read, "@c"]]
    ])
}

fn tiles_local() -> BindingContext {
    let tiles: Vec<Value> = (0..TILES)
        .map(|i| Value::string(format!("tile-{i}")))
        .collect();
    BindingContextBuilder::new()
        .local("t", Value::array(tiles))
        .build()
}

#[test]
fn a_literal_list_read_per_item_is_not_rebuilt_per_item() {
    let ctx = tiles_local();
    let (held, held_bytes) = run(&per_cell(json!("@t")), &ctx);
    for literal in [listed(), Json::Array(tile_names())] {
        let (got, bytes) = run(&per_cell(literal), &ctx);
        assert_eq!(got, held);
        assert!(
            bytes < held_bytes * 2,
            "a literal list read per item allocated {bytes} bytes; a held list, {held_bytes}"
        );
    }
}

#[test]
fn control_a_list_with_a_binding_is_built_each_time_from_its_binding() {
    let expr = json!([
        "array/map",
        ["array/range", 3],
        ["fn", "c", ["list", "a", "@c"]]
    ]);
    let (got, _) = run(&expr, &BindingContext::default());
    let row = |n: i64| Value::array(vec![Value::string("a".to_string()), Value::Int(n)]);
    assert_eq!(got, Value::array(vec![row(0), row(1), row(2)]));
}

#[test]
fn edge_nested_literals_and_records_answer_as_written() {
    let expr = json!(["list", 1, "b", ["list", 2, null], {"k": ["list", true]}, [3, "x"]]);
    let (got, _) = run(&expr, &BindingContext::default());
    let want =
        from_json_value::<Value>(&json!([1, "b", [2, null], {"k": [true]}, [3, "x"]])).unwrap();
    assert_eq!(got, want);
}

#[test]
fn edge_a_record_holding_a_binding_is_never_shared() {
    let ctx = BindingContextBuilder::new()
        .local("v", Value::Int(7))
        .build();
    let (got, _) = run(&json!(["list", {"k": "@v"}]), &ctx);
    assert_eq!(got, from_json_value::<Value>(&json!([{"k": 7}])).unwrap());
}

#[test]
fn edge_a_dropped_list_never_answers_for_a_new_one() {
    for n in 0..200 {
        let expr = json!(["list", "first", n]);
        let (got, _) = run(&expr, &BindingContext::default());
        assert_eq!(got, from_json_value::<Value>(&json!(["first", n])).unwrap());
    }
}
