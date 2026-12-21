// A literal list with no binding in it is built once and shared by every read: the compiler writes a composer-set
// config list at each read site, so trait-wars' map paint rebuilt a 4,096-tile list once per cell (168 MB a paint).

use orbital_core_base::alloc_meter;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::{BindingContext, BindingContextBuilder};
use orbital_core_eval::evaluator::literal_list::ProgramMemo;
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
    let mut ctx = BindingContextBuilder::new()
        .local("t", Value::array(tiles))
        .build();
    ctx.set_program_memo(ProgramMemo::new());
    ctx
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

fn list_of(json: Json) -> orbital_core_base::value::Shared<Vec<orbital_core_base::schema::sexpr::SExpression>> {
    match from_json_value(&json).unwrap() {
        orbital_core_base::schema::sexpr::SExpression::Array(items) => items,
        other => panic!("{other:?}"),
    }
}

#[test]
fn one_plan_holds_the_list_plan_and_the_parsed_effect_for_one_list() {
    use std::cell::Cell;
    let memo = ProgramMemo::new();
    let items = list_of(json!(["list", "plan-once", 1]));
    let runs = Cell::new(0);
    let first = memo.effect_of(&items, || {
        runs.set(runs.get() + 1);
        None
    });
    let second = memo.effect_of(&items, || {
        runs.set(runs.get() + 1);
        None
    });
    assert_eq!((first.is_none(), second.is_none(), runs.get()), (true, true, 1), "the second read ran the closure");
    let walks = Cell::new(0);
    for _ in 0..2 {
        memo.credential_operands_of(&items, || {
            walks.set(walks.get() + 1);
            Vec::new()
        });
    }
    assert_eq!(walks.get(), 1, "the credential operands were walked twice");
}

#[test]
fn a_replaced_program_drops_every_kept_plan() {
    use std::cell::Cell;
    let memo = ProgramMemo::new();
    let items = list_of(json!(["list", "epoch-drop", 2]));
    let runs = Cell::new(0);
    let read = || {
        memo.effect_of(&items, || {
            runs.set(runs.get() + 1);
            None
        })
    };
    read();
    read();
    assert_eq!(runs.get(), 1, "control: the same program keeps the plan");
    memo.forget_plans();
    read();
    assert_eq!(runs.get(), 2, "a replaced program kept the old plan");
}

#[test]
fn a_plan_belongs_to_its_memo_on_the_same_thread() {
    use std::cell::Cell;
    let items = list_of(json!(["list", "two-programs", 4]));
    let runs = Cell::new(0);
    let (one, other) = (ProgramMemo::new(), ProgramMemo::new());
    for memo in [&one, &other, &one] {
        memo.effect_of(&items, || {
            runs.set(runs.get() + 1);
            None
        });
    }
    assert_eq!(runs.get(), 2, "each memo parses once; the first kept its plan across the second's read");
}

#[test]
fn an_equal_but_distinct_list_gets_its_own_plan() {
    use std::cell::Cell;
    let memo = ProgramMemo::new();
    let one = list_of(json!(["list", "twin", 3]));
    let other = list_of(json!(["list", "twin", 3]));
    let runs = Cell::new(0);
    for items in [&one, &other] {
        memo.effect_of(items, || {
            runs.set(runs.get() + 1);
            None
        });
    }
    assert_eq!(runs.get(), 2, "an equal list shared the plan of another allocation");
}

fn error_text(expr: &Json, ctx: &BindingContext) -> String {
    let sexpr = from_json_value(expr).unwrap();
    Evaluator::new().evaluate(&sexpr, ctx).unwrap_err().to_string()
}

#[test]
fn an_unknown_operator_errors_the_same_on_every_call() {
    let expr = json!(["no/such-op", 1]);
    let ctx = BindingContext::default();
    let first = error_text(&expr, &ctx);
    assert!(first.contains("no/such-op"), "{first}");
    assert_eq!(first, error_text(&expr, &ctx));
}

#[test]
fn an_arity_breach_errors_the_same_on_every_call() {
    let expr = json!(["base64/encode", "a", "b"]);
    let ctx = BindingContext::default();
    let first = error_text(&expr, &ctx);
    assert!(first.contains("base64/encode"), "{first}");
    assert_eq!(first, error_text(&expr, &ctx));
}

#[test]
fn a_data_list_evaluates_its_elements_every_call() {
    let expr = json!(["list", "@x"]);
    let at = |n: i64| run(&expr, &BindingContextBuilder::new().local("x", Value::Int(n)).build()).0;
    assert_eq!(at(1), Value::array(vec![Value::Int(1)]));
    assert_eq!(at(2), Value::array(vec![Value::Int(2)]));
}

#[test]
fn the_island_fingerprint_is_computed_once_per_list() {
    use std::cell::Cell;
    let memo = ProgramMemo::new();
    let items = list_of(json!(["list", "fingerprint-once", 3]));
    let runs = Cell::new(0);
    for _ in 0..2 {
        let got = memo.fingerprint_of(&items, || {
            runs.set(runs.get() + 1);
            Some("k".to_string())
        });
        assert_eq!(got.as_deref(), Some("k"));
    }
    assert_eq!(runs.get(), 1, "the fingerprint was computed twice");
}
