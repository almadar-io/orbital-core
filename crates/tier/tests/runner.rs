use orbital_core_base::ir::step::island::{IslandSpec, Machine};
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

/// Publication is process-wide, so every publishing case runs in this one test, in order.
#[test]
fn publication_reaches_fresh_threads_own_installs_win_and_an_empty_program_publishes_none() {
    published_islands_reach_fresh_threads_and_own_installs_win();
    let schema = orbital_core_base::schema::parse_schema(r#"{"name":"empty","orbitals":[]}"#)
        .expect("a schema");
    assert_eq!(orbital_core_tier::publish_program(&schema), Ok(0));
}

use orbital_core_base::schema::{expression_fingerprint, SExpression};
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::islands::{install, publish, IslandRunner, IslandRunnerFactory};
use orbital_core_eval::evaluator::Evaluator;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct Counting(Arc<AtomicUsize>);

impl IslandRunner for Counting {
    fn run(&self, _key: &str, _input: &[u8], _steps_left: u64) -> Option<(Vec<u8>, u64)> {
        self.0.fetch_add(1, Ordering::Relaxed);
        None
    }
}

struct Factory(Arc<AtomicUsize>);

impl IslandRunnerFactory for Factory {
    fn runner(&self) -> Box<dyn IslandRunner> {
        Box::new(Counting(self.0.clone()))
    }
}

fn expr() -> SExpression {
    serde_json::from_value(serde_json::json!(["+", 1, 2])).expect("expression")
}

fn spec() -> IslandSpec {
    IslandSpec {
        key: expression_fingerprint(&expr()).expect("fingerprint"),
        head: "+".to_string(),
        arity: 3,
        inputs: Vec::new(),
        output: Machine::Float,
        wasm: Vec::new(),
        calls: Vec::new(),
    }
}

fn evaluate() -> Value {
    let ctx = BindingContextBuilder::new().build();
    Evaluator::new().evaluate(&expr(), &ctx).expect("walks")
}

fn published_islands_reach_fresh_threads_and_own_installs_win() {
    let published = Arc::new(AtomicUsize::new(0));
    let own = Arc::new(AtomicUsize::new(0));

    std::thread::spawn(evaluate).join().expect("thread");
    assert_eq!(published.load(Ordering::Relaxed), 0);

    publish(&[spec()], Arc::new(Factory(published.clone()))).expect("publish");
    let answer = std::thread::spawn(evaluate).join().expect("thread");
    assert_eq!(answer, Value::from(3.0));
    assert_eq!(published.load(Ordering::Relaxed), 1);

    let mine = own.clone();
    let republished = published.clone();
    std::thread::spawn(move || {
        install(&[spec()], Box::new(Counting(mine))).expect("install");
        publish(&[spec()], Arc::new(Factory(republished))).expect("publish");
        evaluate();
    })
    .join()
    .expect("thread");
    assert_eq!(own.load(Ordering::Relaxed), 1);
    assert_eq!(published.load(Ordering::Relaxed), 1);
}

