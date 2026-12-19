//! A registered program's `array/map` answers a packed list when the core type checker types its callback as a number.

use orbital_core_base::json_value::value_to_json;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::TurnSteps;
use serde_json::json;
use crate::support::TestKernel;

fn field_after_run(item_type: &str, callback: serde_json::Value) -> Value {
    let kernel = TestKernel::server().build(json!({
        "name": "Mapper",
        "typeContractVersion": 1, "orbitals": [{
            "name": "MapperOrbital",
            "entity": { "name": "Bag", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" },
                    { "name": "xs", "type": "array", "items": { "type": item_type }, "default": [] }] },
            "traits": [{ "name": "Runner", "linkedEntity": "Bag",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                    "transitions": [{ "from": "on", "to": "on", "event": "RUN", "effects": [
                        ["set", "@entity.xs", ["array/map", ["array/range", 0, 4], callback]]] }] } }]
        }]
    }));
    let outcomes = kernel.program_turn().dispatch("Runner", None, "RUN", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Runner" && r.executed), "control: RUN ran");
    let frame = kernel.program_turn().snapshot_trait("Runner", None).entity;
    frame.get_path("xs").map(std::borrow::Cow::into_owned).expect("xs is set")
}

#[test]
fn a_registered_numeric_map_answers_a_packed_list() {
    let xs = field_after_run("number", json!(["fn", "x", ["*", "@x", 2.5]]));
    assert_eq!(xs.as_list().and_then(|l| l.as_f64()), Some(&[0.0, 2.5, 5.0, 7.5][..]));
}

#[test]
fn a_registered_string_map_answers_a_boxed_list() {
    let xs = field_after_run("string", json!(["fn", "x", ["str/concat", "a", "b"]]));
    assert!(xs.as_list().is_some_and(|l| l.as_boxed().is_some()), "{xs:?}");
}

#[test]
fn the_json_of_a_packed_map_is_unchanged() {
    let packed = field_after_run("number", json!(["fn", "x", ["*", "@x", 2.5]]));
    let boxed = Value::array(vec![Value::Number(0.0), Value::Number(2.5), Value::Number(5.0), Value::Number(7.5)]);
    assert_eq!(value_to_json(&packed).to_string(), value_to_json(&boxed).to_string());
}

#[test]
fn a_trait_is_typed_once_on_first_use_not_at_load() {
    use orbital_core_base::schema::TraitReference;
    use orbital_core_eval::evaluator::literal_list::callback_verdict_is_pending;
    let program = crate::support::schema(json!({
        "name": "LazyMapper",
        "typeContractVersion": 1, "orbitals": [{
            "name": "LazyMapperOrbital",
            "entity": { "name": "Bag", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" },
                    { "name": "xs", "type": "array", "items": { "type": "number" }, "default": [] }] },
            "traits": [{ "name": "LazyRunner", "linkedEntity": "Bag",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                    "transitions": [{ "from": "on", "to": "on", "event": "RUN", "effects": [
                        ["set", "@entity.xs", ["array/map", ["array/range", 0, 4], ["fn", "x", ["*", "@x", 2.5]]]]] }] } }]
        }]
    }));
    let TraitReference::Inline(trait_def) = &program.orbitals[0].traits[0] else { panic!("inline") };
    let lists = orbital_core_eval::type_scope::callback_kinds::map_callback_lists(trait_def);
    assert_eq!(lists.len(), 1);
    let kernel = TestKernel::server().register(program);
    assert!(callback_verdict_is_pending(&lists[0]), "loading types nothing");
    kernel.program_turn().dispatch("LazyRunner", None, "RUN", Value::Null).unwrap();
    assert!(!callback_verdict_is_pending(&lists[0]), "the first dispatch typed the trait");
}
