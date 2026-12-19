//! Published islands reach threads that never installed; a thread's own install is never replaced.

use orbital_core_base::ir::step::island::{IslandSpec, Machine};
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

#[test]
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
