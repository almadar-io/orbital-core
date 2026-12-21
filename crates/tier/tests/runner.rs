use orbital_core_base::ir::step::island::{IslandSpec, Machine};
use orbital_core_tier::WasmtimeRunner;

#[test]
fn empty_specs_answer_none() {
    let runner = WasmtimeRunner::new(&[]).expect("an engine");
    assert!(runner.run("missing", &[], 1_000, None).is_none());
}

#[test]
fn invalid_wasm_names_its_key() {
    let spec = IslandSpec {
        table: orbital_core_base::language::registry::operator_table_identity().unwrap_or_default().to_string(),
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
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    published_islands_reach_fresh_threads_and_own_installs_win();
    let schema = orbital_core_base::schema::parse_schema(r#"{"name":"empty","orbitals":[]}"#)
        .expect("a schema");
    assert_eq!(orbital_core_tier::publish_program(&schema), Ok(0));
    background_compiler_publishes_a_run_trait_once_caches_it_and_skips_the_rest();
}

fn two_trait_schema() -> Arc<orbital_core_base::schema::OrbitalSchema> {
    let trait_of = |name: &str| {
        serde_json::json!({
            "name": name,
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO",
                    "effects": [["set", "@entity.n", ["let", [["x", 2]], ["+", "@x", 1]]]] }]
            }
        })
    };
    let schema = serde_json::json!({
        "name": "BackgroundCompiled",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Counting",
            "entity": { "name": "Tally", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [trait_of("Runs"), trait_of("Sleeps")]
        }]
    });
    Arc::new(orbital_core_base::schema::parse_schema(&schema.to_string()).expect("a schema"))
}

fn background_compiler_publishes_a_run_trait_once_caches_it_and_skips_the_rest() {
    use orbital_core_eval::evaluator::islands::TraitCompiler;
    let dir = std::env::temp_dir().join(format!("islands-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let schema = two_trait_schema();

    let first = orbital_core_tier::BackgroundCompiler::new(Some(dir.clone()));
    first.idle();
    assert!(first.compiled_of(&schema, 0, 0).is_empty(), "nothing is compiled before the trait runs");
    assert_eq!(first.typings(), 0, "a trait that never runs compiles nothing");
    first.first_run(&schema, 0, 0);
    first.first_run(&schema, 0, 0);
    first.idle();
    assert_eq!(first.typings(), 1, "one typing for a trait body, however many first runs");
    assert!(!first.compiled_of(&schema, 0, 0).is_empty(), "the compiled islands of the trait are answered");
    assert!(first.compiled_of(&schema, 0, 1).is_empty(), "a trait that never ran has none");
    let files = std::fs::read_dir(&dir).expect("cache dir").count();
    assert_eq!(files, 1);
    let answered = orbital_core_eval::evaluator::islands::stage(5);
    let value = std::thread::spawn(|| {
        let expr: SExpression = serde_json::from_value(serde_json::json!(["let", [["x", 2]], ["+", "@x", 1]])).expect("expression");
        Evaluator::new().evaluate(&expr, &BindingContextBuilder::new().build()).expect("evaluates")
    })
    .join()
    .expect("thread");
    assert_eq!(value, Value::Int(3));
    assert!(orbital_core_eval::evaluator::islands::stage(5) > answered, "the run trait's island answered on a fresh thread");

    let second = orbital_core_tier::BackgroundCompiler::new(Some(dir.clone()));
    second.first_run(&schema, 0, 0);
    second.idle();
    assert_eq!(second.typings(), 0, "a second compiler on the same cache types nothing");
    assert!(!second.compiled_of(&schema, 0, 0).is_empty(), "a cache hit answers its islands too");
    let _ = std::fs::remove_dir_all(&dir);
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
    fn run(&self, _key: &str, _input: &[u8], _steps_left: u64, _meter: Option<&std::sync::Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Option<(Vec<u8>, u64)> {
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
        table: orbital_core_base::language::registry::operator_table_identity().unwrap_or_default().to_string(),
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

    let kept = own.clone();
    std::thread::spawn(move || {
        let mut more = spec();
        more.key = "more".into();
        orbital_core_eval::evaluator::islands::install_more(&[more.clone()]).expect("no own install: nothing happens");
        install(&[spec()], Box::new(Counting(kept))).expect("install");
        orbital_core_eval::evaluator::islands::install_more(&[more]).expect("adds to the own install");
        evaluate();
    })
    .join()
    .expect("thread");
    assert_eq!(own.load(Ordering::Relaxed), 2, "the own install keeps its runner after an addition");
}

