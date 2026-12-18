use orbital_core_base::alloc_meter::{self, CountingAlloc};
use orbital_core_base::json_value::program_from_json;
use orbital_core_base::schema::OrbitalSchema;
use serde_json::{json, Value};
use std::alloc::System;

#[global_allocator]
static A: CountingAlloc<System> = CountingAlloc::with_totals(System);

fn body() -> Value {
    let transitions: Vec<Value> = (0..200)
        .map(|i| {
            json!({
                "from": "idle", "to": "idle", "event": format!("EV_{i}"),
                "effects": [["set", "@entity.title", format!("value {i}")], ["emit", format!("OUT_{i}")]]
            })
        })
        .collect();
    json!({
        "name": "Big",
        "linkedEntity": "Item",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "events": (0..200).map(|i| json!({ "key": format!("EV_{i}"), "name": format!("EV_{i}") })).collect::<Vec<_>>(),
            "transitions": transitions
        }
    })
}

fn orbital(i: usize, trait_body: Value) -> Value {
    json!({
        "name": format!("O{i}"),
        "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "title", "type": "string" }] },
        "traits": [trait_body],
        "pages": []
    })
}

fn text(k: usize, shared: bool) -> String {
    let orbitals: Vec<Value> = (0..k)
        .map(|i| {
            let trait_body = match (shared, i) {
                (false, _) => body(),
                (true, 0) => json!({ "$def": 1, "value": body() }),
                (true, _) => json!({ "$def": 1 }),
            };
            orbital(i, trait_body)
        })
        .collect();
    json!({ "name": "App", "version": "1.0.0", "orbitals": orbitals }).to_string()
}

fn allocs(text: &str) -> usize {
    alloc_meter::set_metering(true);
    let before = alloc_meter::totals().allocs;
    let schema: OrbitalSchema = program_from_json(text.as_bytes()).expect("program reads");
    let used = alloc_meter::totals().allocs - before;
    assert_eq!(schema.orbitals.len(), text.matches("\"name\":\"O").count());
    used
}

#[test]
fn g_orbital_core_376_a_shared_trait_body_is_read_once_on_load() {
    let (one, many) = (text(1, true), text(40, true));
    let (plain_one, plain_many) = (text(1, false), text(40, false));
    allocs(&one);
    let shared_one = allocs(&one);
    let shared_many = allocs(&many);
    let separate_one = allocs(&plain_one);
    let separate_many = allocs(&plain_many);
    assert!(separate_many > separate_one * 20, "control: {separate_many} vs {separate_one}");
    assert!(shared_many < shared_one * 5, "shared: 40 orbitals {shared_many} vs 1 orbital {shared_one}");
}

#[test]
fn g_orbital_core_376_b_shared_trait_body_is_one_arc_across_holders() {
    let schema: OrbitalSchema = program_from_json(text(40, true).as_bytes()).expect("program reads");
    let inline = |i: usize| match &schema.orbitals[i].traits[0] {
        orbital_core_base::schema::TraitReference::Inline(td) => td.clone(),
        other => panic!("expected an inline trait, got {other:?}"),
    };
    assert!(std::sync::Arc::ptr_eq(&inline(0), &inline(39)));
}
