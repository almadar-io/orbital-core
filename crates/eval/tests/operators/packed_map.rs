// P-086 E3: a map whose callback list declares its result kind builds a packed list when every result matches.

use orbital_core_base::alloc_meter;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::context::BindingContext;
use orbital_core_eval::evaluator::literal_list::{ListKind, ProgramMemo};
use std::sync::Arc;
use orbital_core_eval::evaluator::Evaluator;
use serde_json::{json, Value as Json};

fn parse(callback: Json) -> SExpression {
    from_json_value(&json!(["array/map", ["array/range", 0, 4], callback])).unwrap()
}

fn ctx_of(memo: &Arc<ProgramMemo>) -> BindingContext {
    let mut ctx = BindingContextBuilder::new().build();
    ctx.set_program_memo(Arc::clone(memo));
    ctx
}

fn run(memo: &Arc<ProgramMemo>, expr: &SExpression) -> Value {
    Evaluator::new().evaluate(expr, &ctx_of(memo)).unwrap()
}

fn declare(memo: &ProgramMemo, expr: &SExpression, kind: ListKind) {
    let SExpression::Array(items) = expr else { panic!("a call") };
    let SExpression::Array(callback) = &items[2] else { panic!("a fn list") };
    memo.declare_callback_kinds([(callback.clone(), kind)]);
}

#[test]
fn a_number_callback_builds_packed_floats() {
    let expr = parse(json!(["fn", "x", ["*", "@x", 2.5]]));
    let memo = ProgramMemo::new();
    declare(&memo, &expr, ListKind::Number);
    let got = run(&memo, &expr);
    assert!(got.as_list().unwrap().as_f64().is_some());
    assert_eq!(serde_json::to_value(&got).unwrap(), json!([0.0, 2.5, 5.0, 7.5]));
}

#[test]
fn an_int_callback_builds_packed_ints() {
    let expr = parse(json!(["fn", "x", ["+", "@x", 1]]));
    let memo = ProgramMemo::new();
    declare(&memo, &expr, ListKind::Int);
    let got = run(&memo, &expr);
    assert!(got.as_list().unwrap().as_i64().is_some());
    assert_eq!(serde_json::to_value(&got).unwrap(), json!([1, 2, 3, 4]));
}

#[test]
fn a_kind_the_values_break_stays_boxed() {
    let expr = parse(json!(["fn", "x", ["+", "@x", 1]]));
    let memo = ProgramMemo::new();
    declare(&memo, &expr, ListKind::Number);
    let got = run(&memo, &expr);
    assert!(got.as_list().unwrap().as_boxed().is_some());
    assert_eq!(serde_json::to_value(&got).unwrap(), json!([1, 2, 3, 4]));
}

#[test]
fn an_undeclared_callback_stays_boxed() {
    let expr = parse(json!(["fn", "x", ["*", "@x", 2.5]]));
    let got = run(&ProgramMemo::new(), &expr);
    assert!(got.as_list().unwrap().as_boxed().is_some());
}

fn first_fn(expr: &SExpression) -> Option<orbital_core_base::value::Shared<Vec<SExpression>>> {
    let SExpression::Array(items) = expr else { return None };
    if matches!(items.first(), Some(SExpression::String(head)) if head.as_str() == "fn") {
        return Some(items.clone());
    }
    items.iter().find_map(first_fn)
}

fn declared(memo: &ProgramMemo, source: Json, kind: ListKind) -> SExpression {
    let expr: SExpression = from_json_value(&source).unwrap();
    memo.declare_callback_kinds([(first_fn(&expr).expect("a fn list"), kind)]);
    expr
}

fn allocations(memo: &Arc<ProgramMemo>, expr: &SExpression) -> usize {
    let ctx = ctx_of(memo);
    let evaluator = Evaluator::new();
    evaluator.evaluate(expr, &ctx).unwrap();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    evaluator.evaluate(expr, &ctx).unwrap();
    alloc_meter::thread_counts().since(before).allocs
}

#[test]
fn a_result_of_another_kind_midway_answers_the_boxed_list_in_order() {
    let memo = ProgramMemo::new();
    let expr = declared(&memo, json!(["array/map", ["array/range", 0, 4], ["fn", "x", ["if", [">", "@x", 1], ["*", "@x", 1.5], "@x"]]]), ListKind::Int);
    let got = run(&memo, &expr);
    assert!(got.as_list().unwrap().as_boxed().is_some());
    assert_eq!(serde_json::to_value(&got).unwrap(), json!([0, 1, 3.0, 4.5]));
}

#[test]
fn a_declared_map_over_a_packed_range_reuses_the_ranges_buffer() {
    let source = |n| json!(["array/map", ["array/range", 0, n], ["fn", "x", ["*", "@x", 2.5]]]);
    let memo = ProgramMemo::new();
    let declared_map = declared(&memo, source(64), ListKind::Number);
    let undeclared_map: SExpression = from_json_value(&source(64)).unwrap();
    let (reused, copied) = (allocations(&memo, &declared_map), allocations(&memo, &undeclared_map));
    assert!(reused < copied, "declared {reused} vs undeclared {copied}");
}

#[test]
fn a_list_another_binding_holds_is_never_rewritten_in_place() {
    let memo = ProgramMemo::new();
    let expr = declared(
        &memo,
        json!(["let", [["xs", ["array/range", 0, 4]]], ["array/concat", ["array/map", "@xs", ["fn", "x", ["*", "@x", 2.5]]], "@xs"]]),
        ListKind::Number,
    );
    assert_eq!(serde_json::to_value(run(&memo, &expr)).unwrap(), json!([0.0, 2.5, 5.0, 7.5, 0, 1, 2, 3]));
}

struct Recorder(std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>>);

impl orbital_core_eval::evaluator::islands::TraitCompiler for Recorder {
    fn first_run(&self, _: &std::sync::Arc<orbital_core_base::schema::OrbitalSchema>, _: &std::sync::Arc<orbital_core_eval::evaluator::islands::TypingFacts>, _: usize, _: usize) {}

    fn compiled_of(&self, _: &orbital_core_base::schema::OrbitalSchema, _: &orbital_core_eval::evaluator::islands::TypingFacts, _: usize, _: usize) -> Vec<orbital_core_base::ir::step::island::IslandSpec> {
        Vec::new()
    }

    fn background(&self, job: Box<dyn FnOnce() + Send>) {
        self.0.lock().unwrap().push(job);
    }
}

#[test]
fn a_pending_callback_answers_boxed_at_once_and_is_typed_in_the_background_once() {
    use orbital_core_eval::evaluator::literal_list::PendingTraitTypes;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let recorder = Arc::new(Recorder(std::sync::Mutex::new(Vec::new())));
    orbital_core_eval::evaluator::islands::install_compiler(recorder.clone());
    let expr = parse(json!(["fn", "x", ["*", "@x", 2.5]]));
    let SExpression::Array(items) = &expr else { panic!("a call") };
    let SExpression::Array(callback) = &items[2] else { panic!("a fn list") };
    let runs = Arc::new(AtomicUsize::new(0));
    let (counter, typed) = (runs.clone(), callback.clone());
    let memo = ProgramMemo::new();
    memo.mark_pending_callbacks([callback.clone()], PendingTraitTypes::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        vec![(typed, ListKind::Number)]
    }));
    for _ in 0..3 {
        let got = run(&memo, &expr);
        assert!(got.as_list().unwrap().as_boxed().is_some());
        assert_eq!(serde_json::to_value(&got).unwrap(), json!([0.0, 2.5, 5.0, 7.5]));
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "the typer did not run inline");
    let jobs: Vec<_> = recorder.0.lock().unwrap().drain(..).collect();
    assert_eq!(jobs.len(), 1, "one job however many maps read the list");
    for job in jobs {
        job();
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(run(&memo, &expr).as_list().unwrap().as_f64().is_some(), "typed, the next map answers packed");
}
