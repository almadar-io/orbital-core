//! A registered program's `array/map` answers a packed list when the core type checker types its callback as a number.

use orbital_core_base::json_value::value_to_json;
use orbital_core_base::value::Value;
use serde_json::json;
use crate::support::TestKernel;

struct Background;

static JOBS: std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>> = std::sync::Mutex::new(Vec::new());

impl orbital_core_eval::evaluator::islands::TraitCompiler for Background {
    fn first_run(&self, _: &std::sync::Arc<orbital_core_base::schema::OrbitalSchema>, _: &std::sync::Arc<orbital_core_eval::evaluator::islands::TypingFacts>, _: usize, _: usize) {}

    fn compiled_of(&self, _: &orbital_core_base::schema::OrbitalSchema, _: &orbital_core_eval::evaluator::islands::TypingFacts, _: usize, _: usize) -> Vec<orbital_core_base::ir::step::island::IslandSpec> {
        Vec::new()
    }

    fn background(&self, job: Box<dyn FnOnce() + Send>) {
        JOBS.lock().unwrap().push(job);
    }
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn declare_background() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| orbital_core_eval::evaluator::islands::install_compiler(std::sync::Arc::new(Background)));
}

fn finish_background() {
    let jobs: Vec<_> = JOBS.lock().unwrap().drain(..).collect();
    for job in jobs {
        job();
    }
}

fn field_after_run(item_type: &str, callback: serde_json::Value) -> Value {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    declare_background();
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
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Runner", None, "RUN", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(t, r)| t == "Runner" && r.executed), "control: RUN ran");
    finish_background();
    crate::support::door::run(&kernel.program_turn(), "Runner", None, "RUN", Value::Null).unwrap();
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
fn a_trait_is_handed_to_the_background_once_on_first_use_not_at_load() {
    let _serial = SERIAL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    declare_background();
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
    let kernel = TestKernel::server().register(program);
    crate::support::door::run(&kernel.program_turn(), "LazyRunner", None, "RUN", Value::Null).unwrap();
    crate::support::door::run(&kernel.program_turn(), "LazyRunner", None, "RUN", Value::Null).unwrap();
    finish_background();
    crate::support::door::run(&kernel.program_turn(), "LazyRunner", None, "RUN", Value::Null).unwrap();
    let xs = kernel.program_turn().snapshot_trait("LazyRunner", None).entity.get_path("xs").map(std::borrow::Cow::into_owned).expect("xs");
    assert!(xs.as_list().is_some_and(|l| l.as_f64().is_some()), "typed in the background, the map answers packed");
}

fn boxed_twin() -> Value {
    Value::array(vec![Value::Number(0.0), Value::Number(2.5), Value::Number(5.0), Value::Number(7.5)])
}

#[test]
fn a_packed_list_crosses_the_wire_as_its_boxed_twin() {
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_runtime::embed::wire::IoAnswerWire;
    use orbital_core_runtime::resumable::IoAnswer;
    let packed = field_after_run("number", json!(["fn", "x", ["*", "@x", 2.5]]));
    assert!(packed.as_list().is_some_and(|l| l.as_f64().is_some()), "control: packed");
    let encode = |value: Value| serde_json::to_vec(&IoAnswerWire::from(&IoAnswer::Service(Ok(value)))).expect("serializes");
    let (packed_bytes, boxed_bytes) = (encode(packed.clone()), encode(boxed_twin()));
    assert_eq!(packed_bytes, boxed_bytes);
    let json: serde_json::Value = serde_json::from_slice(&packed_bytes).expect("json");
    let back: IoAnswerWire = from_json_value(&json).expect("parses");
    assert_eq!(IoAnswer::from(back), IoAnswer::Service(Ok(boxed_twin())));
}

#[test]
fn a_packed_list_persists_and_reads_back_equal() {
    use orbital_core_runtime::config::KernelConfig;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_runtime::kernel::RuntimeKernel;
    use orbital_core_runtime::resumable::{BlockingHost, HostAnswered, IoRequest};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::Arc;
    let host = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(HostAnswered), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(crate::support::schema(json!({
        "name": "Saver",
        "typeContractVersion": 1, "orbitals": [{
            "name": "SaverOrbital",
            "entity": { "name": "Bag", "persistence": "persistent", "collection": "bags",
                "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" },
                    { "name": "xs", "type": "array", "items": { "type": "number" }, "default": [] }] },
            "traits": [{ "name": "Saver", "linkedEntity": "Bag",
                "stateMachine": { "states": [{ "name": "on", "isInitial": true }],
                    "transitions": [{ "from": "on", "to": "on", "event": "SAVE", "effects": [
                        ["persist", "upsert", "Bag", { "id": "b1", "xs": ["array/map", ["array/range", 0, 4], ["fn", "x", ["*", "@x", 2.5]]] }]] }] } }]
        }]
    }))).unwrap();
    let _sink = crate::support::hosted(&kernel, {
        let host = Arc::clone(&host);
        Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| BlockingHost { source: &*host, service: None, substrate: None }.answer(request)))
    });
    let outcomes = crate::support::door::run(&kernel.program_turn(), "Saver", None, "SAVE", Value::Null);
    assert!(outcomes.is_ok(), "{outcomes:?}");
    let stored = host.read("bags", "b1").expect("row stored");
    let stored_xs = stored.get_path("xs").map(std::borrow::Cow::into_owned).expect("xs stored");
    assert_eq!(stored_xs, boxed_twin());
    let twin_row: Value = orbital_core_base::json_value::from_json_value(&json!({ "id": "b2", "xs": [0, 2.5, 5, 7.5] })).unwrap();
    host.write("bags", "b2", &twin_row).unwrap();
    let twin = host.read("bags", "b2").expect("twin stored");
    let twin_xs = twin.get_path("xs").map(std::borrow::Cow::into_owned).expect("twin xs");
    assert_eq!(value_to_json(&stored_xs).to_string(), value_to_json(&twin_xs).to_string());
}
