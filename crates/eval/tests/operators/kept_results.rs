// What a pure callback made from an element is answered again in the next run by content (EXEC-EVAL-15). Every case
// checks the run that reuses against the same run with nothing kept: the same value and the same steps charged.

use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::kept_results::KeptResults;
use orbital_core_eval::evaluator::literal_list::ProgramMemo;
use orbital_core_eval::evaluator::steps::StepMeter;
use orbital_core_eval::evaluator::Evaluator;
use serde_json::{json, Value as Json};
use std::sync::Arc;

const BASIS: [u8; 32] = [7; 32];

struct Run {
    out: Json,
    stored: Vec<u8>,
    reused: usize,
    computed: usize,
}

fn eval(expr: &Json, entity: &Json, kept: Option<Arc<KeptResults>>) -> (Json, u64) {
    let entity: Value = serde_json::from_value(entity.clone()).unwrap();
    let mut ctx = BindingContextBuilder::new().entity(entity).build();
    let meter = StepMeter::new();
    ctx.set_step_meter(Arc::clone(&meter));
    ctx.set_program_memo(ProgramMemo::keeping(kept));
    let unit = meter.enter(10_000_000, "Lint", "RUN");
    let out = Evaluator::new().evaluate(&serde_json::from_value(expr.clone()).unwrap(), &ctx).unwrap();
    (serde_json::to_value(out).unwrap(), unit.used())
}

/// `expr` over `entity` in a process of its own that was handed `stored`.
fn run_on(basis: [u8; 32], expr: &Json, entity: &Json, stored: Option<&[u8]>) -> Run {
    let kept = KeptResults::from_store(stored, basis);
    let (out, steps) = eval(expr, entity, Some(Arc::clone(&kept)));
    let (plain, plain_steps) = eval(expr, entity, None);
    assert_eq!(out, plain, "a run that reuses answers what a run that keeps nothing answers");
    assert_eq!(steps, plain_steps, "and charges the same steps");
    let (reused, computed) = kept.counts();
    Run { out, stored: kept.to_store().unwrap(), reused, computed }
}

fn run(expr: &Json, entity: &Json, stored: Option<&[u8]>) -> Run {
    run_on(BASIS, expr, entity, stored)
}

/// Work well above what is worth keeping, over the part `@p`.
fn work(extra: Json) -> Json {
    json!(["array/len", ["array/filter", ["array/range", 0, 900], ["fn", "n", [">", ["+", "@n", "@p.n"], extra]]]])
}

fn over_parts(body: Json) -> Json {
    json!(["array/map", "@entity.parts", ["fn", "p", body]])
}

fn parts(ns: &[i64], bias: i64) -> Json {
    json!({ "parts": ns.iter().map(|n| json!({ "name": format!("part {n}"), "n": n })).collect::<Vec<_>>(), "bias": bias, "other": 1 })
}

#[test]
fn the_next_run_computes_only_the_part_that_changed() {
    let expr = over_parts(work(json!("@entity.bias")));
    let first = run(&expr, &parts(&[1, 2, 3], 10), None);
    assert_eq!((first.reused, first.computed), (0, 3), "control: a first run computes every part");
    let again = run(&expr, &parts(&[1, 2, 3], 10), Some(&first.stored));
    assert_eq!((again.reused, again.computed), (3, 0));
    let edited = run(&expr, &parts(&[1, 9, 3], 10), Some(&again.stored));
    assert_eq!((edited.reused, edited.computed), (2, 1));
    assert_ne!(edited.out, again.out);
}

#[test]
fn a_part_that_moved_is_still_known() {
    let expr = over_parts(work(json!(10)));
    let first = run(&expr, &parts(&[1, 2, 3], 0), None);
    let moved = run(&expr, &parts(&[3, 1, 2], 0), Some(&first.stored));
    assert_eq!((moved.reused, moved.computed), (3, 0));
}

#[test]
fn a_part_whose_place_the_callback_names_is_computed_at_another_place() {
    let expr = json!(["array/map", "@entity.parts", ["fn", ["p", "i"], ["+", "@i", work(json!(10))]]]);
    let first = run(&expr, &parts(&[1, 2, 3], 0), None);
    let moved = run(&expr, &parts(&[3, 2, 1], 0), Some(&first.stored));
    assert_eq!((moved.reused, moved.computed), (1, 2));
}

#[test]
fn another_value_of_what_the_callback_reads_computes_every_part() {
    let expr = over_parts(work(json!("@entity.bias")));
    let first = run(&expr, &parts(&[1, 2], 10), None);
    let other = run(&expr, &parts(&[1, 2], 11), Some(&first.stored));
    assert_eq!((other.reused, other.computed), (0, 2));
    let mut unread = parts(&[1, 2], 10);
    unread["other"] = json!(2);
    let same = run(&expr, &unread, Some(&first.stored));
    assert_eq!((same.reused, same.computed), (2, 0), "control: a field the callback does not read changes nothing");
}

#[test]
fn another_callback_computes_every_part() {
    let first = run(&over_parts(work(json!(10))), &parts(&[1, 2], 0), None);
    let other = run(&over_parts(work(json!(11))), &parts(&[1, 2], 0), Some(&first.stored));
    assert_eq!((other.reused, other.computed), (0, 2));
}

#[test]
fn results_made_by_another_program_or_operator_table_are_not_used() {
    let expr = over_parts(work(json!(10)));
    let first = run(&expr, &parts(&[1, 2], 0), None);
    let other = run_on([8; 32], &expr, &parts(&[1, 2], 0), Some(&first.stored));
    assert_eq!((other.reused, other.computed), (0, 2));
    let broken = run(&expr, &parts(&[1, 2], 0), Some(b"{ not json"));
    assert_eq!((broken.reused, broken.computed), (0, 2));
}

#[test]
fn an_operator_not_declared_pure_keeps_nothing() {
    let expr = over_parts(json!(["+", ["array/len", ["list", ["time/now"]]], work(json!(10))]));
    let first = run(&expr, &parts(&[1, 2], 0), None);
    assert_eq!((first.reused, first.computed), (0, 0));
}

#[test]
fn a_result_cheaper_than_its_lookup_is_not_kept() {
    let expr = over_parts(json!(["+", "@p.n", 1]));
    let first = run(&expr, &parts(&[1, 2], 0), None);
    let again = run(&expr, &parts(&[1, 2], 0), Some(&first.stored));
    assert_eq!((again.reused, again.computed), (0, 2));
}

#[test]
fn what_a_run_did_not_ask_for_is_dropped() {
    let expr = over_parts(work(json!(10)));
    let first = run(&expr, &parts(&[1, 2, 3], 0), None);
    let fewer = run(&expr, &parts(&[1], 0), Some(&first.stored));
    assert!(fewer.stored.len() < first.stored.len());
    let back = run(&expr, &parts(&[1, 2, 3], 0), Some(&fewer.stored));
    assert_eq!((back.reused, back.computed), (1, 2));
}

#[test]
fn whole_and_broken_numbers_come_back_as_they_were() {
    let expr = over_parts(json!({ "whole": ["+", "@p.n", 0], "broken": ["/", "@p.n", 2], "text": "@p.name", "work": work(json!(10)) }));
    let first = run(&expr, &parts(&[1, 2], 0), None);
    let again = run(&expr, &parts(&[1, 2], 0), Some(&first.stored));
    assert_eq!((again.reused, again.out.to_string()), (2, first.out.to_string()));
}

#[test]
fn a_result_that_is_mostly_copied_text_is_not_kept() {
    let long = "x".repeat(20_000);
    let bulky = over_parts(json!({ "work": work(json!(10)), "text": long }));
    let first = run(&bulky, &parts(&[1, 2], 0), None);
    let again = run(&bulky, &parts(&[1, 2], 0), Some(&first.stored));
    assert_eq!((again.reused, again.computed), (0, 2));
    let small = over_parts(json!({ "work": work(json!(10)), "text": "x" }));
    let first = run(&small, &parts(&[1, 2], 0), None);
    let again = run(&small, &parts(&[1, 2], 0), Some(&first.stored));
    assert_eq!((again.reused, again.computed), (2, 0), "control: the same work in a short result");
}

#[test]
fn a_part_nested_too_deep_is_computed_and_costs_the_others_nothing() {
    let deep = (0..300).fold(json!(1), |inner, _| json!([inner]));
    let mut some = parts(&[1, 2], 0);
    some["parts"][0]["deep"] = deep;
    let expr = over_parts(work(json!(10)));
    let first = run(&expr, &some, None);
    let again = run(&expr, &some, Some(&first.stored));
    assert_eq!((again.reused, again.computed), (1, 1));
}

#[test]
fn a_callback_that_is_never_worth_keeping_is_soon_left_alone() {
    let many: Vec<i64> = (0..500).collect();
    let cheap = run(&over_parts(json!(["+", "@p.n", 1])), &parts(&many, 0), None);
    assert_eq!((cheap.reused, cheap.computed), (0, 64));
    let dear = run(&over_parts(work(json!(10))), &parts(&many, 0), None);
    assert_eq!((dear.reused, dear.computed), (0, 500), "control: one that is worth it is looked at every time");
}

#[test]
fn a_record_whose_key_is_spelled_like_a_shared_node_comes_back_as_it_was() {
    let expr = over_parts(json!(["object/fromEntries", ["list", ["list", "$def", "@p.n"], ["list", "$$def", "@p.name"], ["list", "work", work(json!(10))]]]));
    let first = run(&expr, &parts(&[1, 2], 0), None);
    let again = run(&expr, &parts(&[1, 2], 0), Some(&first.stored));
    let third = run(&expr, &parts(&[1, 2], 0), Some(&again.stored));
    assert_eq!((again.reused, third.reused), (2, 2));
    assert_eq!((again.out, third.out), (first.out.clone(), first.out));
}

#[test]
fn a_parameter_named_like_a_root_does_not_hide_what_the_callback_reads() {
    let expr = json!(["array/map", "@entity.parts", ["fn", ["p", "entity"], work(json!("@entity.bias"))]]);
    let first = run(&expr, &parts(&[1, 2], 10), None);
    let other = run(&expr, &parts(&[1, 2], 200), Some(&first.stored));
    assert_eq!((other.reused, other.computed), (0, 2));
}

#[test]
fn a_parallel_map_keeps_what_a_map_keeps() {
    let of = |op: &str| json!([op, "@entity.parts", ["fn", "p", work(json!(10))]]);
    let (each, parallel) = (of("array/map"), of("array/pmap"));
    let many: Vec<i64> = (0..40).collect();
    let first = run(&parallel, &parts(&many, 0), None);
    assert_eq!((first.reused, first.computed), (0, 40));
    let again = run(&parallel, &parts(&many, 0), Some(&first.stored));
    assert_eq!((again.reused, again.computed), (40, 0));
    let apart = run(&each, &parts(&many, 0), Some(&first.stored));
    assert_eq!((apart.reused, apart.out), (40, first.out), "one callback over one element is one result, whichever map asks");
}

#[test]
fn a_part_that_maps_in_parallel_itself_charges_what_it_took() {
    let inner = json!(["array/pmap", ["array/map", ["array/range", 0, 20], ["fn", "k", { "n": ["+", "@k", "@p.n"] }]], ["fn", "p", work(json!(10))]]);
    for outer in ["array/map", "array/pmap"] {
        let expr = json!([outer, "@entity.parts", ["fn", "p", inner]]);
        let first = run(&expr, &parts(&[1, 2, 3], 0), None);
        run(&expr, &parts(&[1, 2, 3], 0), Some(&first.stored));
        run(&expr, &parts(&[1, 9, 3], 0), Some(&first.stored));
    }
}

#[test]
fn a_result_that_repeats_one_part_is_measured_as_it_is_written() {
    let long = "y".repeat(3_000);
    let expr = json!(["array/map", "@entity.parts", ["fn", "p", ["let", [["one", ["list", long]]], { "work": work(json!(10)), "many": ["array/map", ["array/range", 0, 50], ["fn", "k", "@one"]] }]]]);
    let first = run(&expr, &parts(&[1, 2], 0), None);
    assert!(first.stored.len() < 1_000, "{} bytes", first.stored.len());
}
