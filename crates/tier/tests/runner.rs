use orbital_core_base::ir::step::island::{IslandSpec, Machine};
use orbital_core_eval::evaluator::islands::IslandRunner;
use orbital_core_tier::WasmtimeRunner;

#[test]
fn empty_specs_answer_none() {
    let runner = WasmtimeRunner::new(&[]).expect("an engine");
    assert!(runner.run("missing", &[], 1_000).is_none());
}

#[test]
fn invalid_wasm_names_its_key() {
    let spec = IslandSpec {
        key: "bad-island".to_string(),
        head: "+".to_string(),
        arity: 2,
        inputs: Vec::new(),
        output: Machine::Float,
        wasm: vec![1, 2, 3],
        calls: Vec::new(),
    };
    let error = WasmtimeRunner::new(&[spec]).err().expect("a refusal");
    assert!(error.contains("bad-island"), "{error}");
}

#[test]
fn publishing_a_program_without_loops_publishes_none() {
    let schema = orbital_core_base::schema::parse_schema(r#"{"name":"empty","orbitals":[]}"#)
        .expect("a schema");
    assert_eq!(orbital_core_tier::publish_program(&schema), Ok(0));
}
