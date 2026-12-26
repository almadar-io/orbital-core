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

thread_local! {
    static CAPTURED: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

struct Lines;

impl tracing::Subscriber for Lines {
    fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == orbital_core_base::logging::ns::RUNTIME_KERNEL && CAPTURED.with(|c| c.borrow().is_some())
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {}={:?}", field.name(), value));
            }
        }
        let mut fields = Fields(format!("{}", event.metadata().level()));
        event.record(&mut fields);
        CAPTURED.with(|c| {
            if let Some(lines) = c.borrow_mut().as_mut() {
                lines.push(fields.0);
            }
        });
    }
}

/// The kernel reports `body` makes on this thread.
fn reports(body: impl FnOnce()) -> Vec<String> {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        tracing::subscriber::set_global_default(Lines).expect("no other global subscriber in this binary")
    });
    CAPTURED.with(|c| *c.borrow_mut() = Some(Vec::new()));
    body();
    CAPTURED.with(|c| c.borrow_mut().take()).expect("capturing")
}

/// `(module (memory 1) (global $heap (mut i32) 8) (global $steps_left (mut i64) 0) (func (param i32) (result i32) BODY))`
/// exporting `memory`, `run`, `heap`, `steps_left`.
fn module_running(body: &[u8]) -> Vec<u8> {
    assemble(&[1, 6, 1, 0x60, 1, 0x7f, 1, 0x7f], 0, body)
}

/// [`module_running`] that also imports `kernel.call` as function 0.
fn module_calling(body: &[u8]) -> Vec<u8> {
    let mut head = vec![1, 12, 2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 2, 0x7f, 0x7f, 1, 0x7f];
    head.extend([2, 15, 1]);
    head.extend(b"\x06kernel\x04call\0\x01");
    assemble(&head, 1, body)
}

/// `head` is the type and import sections; `run` is the module's function at index `run`.
fn assemble(head: &[u8], run: u8, body: &[u8]) -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    wasm.extend(head);
    wasm.extend([3, 2, 1, 0]);
    wasm.extend([5, 3, 1, 0, 1]);
    wasm.extend([6, 11, 2, 0x7f, 1, 0x41, 8, 0x0b, 0x7e, 1, 0x42, 0, 0x0b]);
    wasm.extend([7, 36, 4]);
    wasm.extend(b"\x06memory\x02\0\x03run\0");
    wasm.push(run);
    wasm.extend(b"\x04heap\x03\0\x0asteps_left\x03\x01");
    let len = body.len() as u8;
    wasm.extend([10, len + 2, 1, len]);
    wasm.extend(body);
    wasm
}

fn runner_of(key: &str, wasm: Vec<u8>) -> WasmtimeRunner {
    let spec = IslandSpec {
        table: String::new(),
        key: key.to_string(),
        head: "+".to_string(),
        arity: 2,
        inputs: Vec::new(),
        output: Machine::Float,
        wasm,
        calls: Vec::new(),
    };
    WasmtimeRunner::new(&[spec]).expect("compiles")
}

#[test]
fn a_failed_island_run_is_reported_once_with_its_key() {
    let three_runs = |runner: &WasmtimeRunner, key: &str| {
        reports(|| {
            for _ in 0..3 {
                assert!(runner.run(key, &[], 1_000, None).is_none());
            }
        })
    };
    let exportless = runner_of("no-exports", b"\0asm\x01\0\0\0".to_vec());
    let lines = three_runs(&exportless, "no-exports");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("WARN") && lines[0].contains("no-exports") && lines[0].contains("no memory export"), "{lines:?}");

    let dividing = runner_of("divides", module_running(&[0, 0x41, 1, 0x41, 0, 0x6d, 0x0b]));
    let lines = three_runs(&dividing, "divides");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("WARN") && lines[0].contains("divides"), "{lines:?}");
}

#[test]
fn a_failed_host_call_is_reported_once() {
    let calling = runner_of("calls", module_calling(&[0, 0x41, 5, 0x41, 0, 0x10, 0, 0x1a, 0x00, 0x0b]));
    let lines = reports(|| {
        for _ in 0..3 {
            assert!(calling.run("calls", &[], 1_000, None).is_none());
        }
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("WARN") && lines[0].contains("calls") && lines[0].contains("no call 5"), "{lines:?}");
}

#[test]
fn a_bail_out_to_the_walker_is_not_reported() {
    let bailing = runner_of("bails", module_running(&[0, 0x00, 0x0b]));
    let lines = reports(|| {
        for _ in 0..3 {
            assert!(bailing.run("bails", &[], 1_000, None).is_none());
        }
    });
    assert!(lines.is_empty(), "{lines:?}");
}

#[test]
fn a_run_island_reports_nothing() {
    let runner = runner_of("runs", module_running(&[0, 0x20, 0, 0x0b]));
    let mut answer = None;
    let lines = reports(|| answer = runner.run("runs", &[], 1_000, None));
    assert_eq!(answer, Some((vec![0; 8], 0)));
    assert!(lines.is_empty(), "{lines:?}");
}

/// Publication is process-wide, so every publishing case runs in this one test, in order.
#[test]
fn publication_reaches_fresh_threads_own_installs_win_and_an_empty_program_publishes_none() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    published_islands_reach_a_run_and_own_installs_win();
    let schema = orbital_core_base::schema::parse_schema(r#"{"name":"empty","orbitals":[]}"#)
        .expect("a schema");
    assert_eq!(orbital_core_tier::publish_program(&schema), Ok(0));
    island_compiler_publishes_a_run_trait_once_caches_it_and_skips_the_rest();
}

fn two_trait_schema(counted: &str) -> Arc<orbital_core_base::schema::OrbitalSchema> {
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
        "name": "IslandCompiled",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Counting",
            "entity": { "name": "Tally", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": counted }] },
            "traits": [trait_of("Runs"), trait_of("Sleeps")]
        }]
    });
    Arc::new(orbital_core_base::schema::parse_schema(&schema.to_string()).expect("a schema"))
}

fn island_compiler_publishes_a_run_trait_once_caches_it_and_skips_the_rest() {
    use orbital_core_eval::evaluator::islands::{TraitCompiler, TypingFacts};
    let dir = std::env::temp_dir().join(format!("islands-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let schema = two_trait_schema("number");
    let facts = Arc::<TypingFacts>::default();

    let first = orbital_core_tier::IslandCompiler::new(Some(dir.clone()));
    assert!(first.compiled_of(&schema, &facts, 0, 0).is_empty(), "nothing is compiled before the trait runs");
    assert_eq!(first.typings(), 0, "a trait that never runs compiles nothing");
    let unread = TypingFacts::default();
    assert!(first.compiled_of(&schema, &unread, 0, 0).is_empty());
    let other = two_trait_schema("string");
    assert_eq!(unread.digest(&other), TypingFacts::default().digest(&other), "a compiler holding no island takes no key: the facts are still unread");
    let lines = reports(|| {
        first.first_run(&schema, &facts, 0, 0);
        first.first_run(&schema, &facts, 0, 0);
    });
    assert!(lines.is_empty(), "an absent cache file is not a failure: {lines:?}");
    assert_eq!(first.typings(), 1, "one typing for a trait body, however many first runs");
    assert!(!first.compiled_of(&schema, &facts, 0, 0).is_empty(), "the compiled islands of the trait are answered");
    assert!(!first.compiled_of(&schema, &TypingFacts::default(), 0, 0).is_empty(), "facts taken again for the same program answer them too");
    assert!(first.compiled_of(&schema, &facts, 0, 1).is_empty(), "a trait that never ran has none");
    let retyped = two_trait_schema("string");
    assert!(first.compiled_of(&retyped, &TypingFacts::default(), 0, 0).is_empty(), "the same trait beside another entity is another key");
    let files = std::fs::read_dir(&dir).expect("cache dir").count();
    assert_eq!(files, 1);
    let answered = orbital_core_eval::evaluator::islands::stage(5);
    let value = std::thread::spawn(|| {
        let expr: SExpression = serde_json::from_value(serde_json::json!(["let", [["x", 2]], ["+", "@x", 1]])).expect("expression");
        let mut ctx = BindingContextBuilder::new().build();
        ctx.set_islands(orbital_core_eval::evaluator::islands::RunIslands::published().expect("the trait's islands are published"));
        Evaluator::new().evaluate(&expr, &ctx).expect("evaluates")
    })
    .join()
    .expect("thread");
    assert_eq!(value, Value::Int(3));
    assert!(orbital_core_eval::evaluator::islands::stage(5) > answered, "the run trait's island answered a run that took the publication");

    let second = orbital_core_tier::IslandCompiler::new(Some(dir.clone()));
    second.first_run(&schema, &facts, 0, 0);
    assert_eq!(second.typings(), 0, "a second compiler on the same cache types nothing");
    assert!(!second.compiled_of(&schema, &facts, 0, 0).is_empty(), "a cache hit answers its islands too");

    for entry in std::fs::read_dir(&dir).expect("cache dir") {
        std::fs::write(entry.expect("entry").path(), b"not islands").expect("breaks the cache file");
    }
    let third = orbital_core_tier::IslandCompiler::new(Some(dir.clone()));
    let lines = reports(|| third.first_run(&schema, &facts, 0, 0));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("WARN") && lines[0].contains("islands not read from cache"), "{lines:?}");
    assert_eq!(third.typings(), 1, "a broken cache file is typed again");
    let _ = std::fs::remove_dir_all(&dir);
}

use orbital_core_base::schema::{expression_fingerprint, SExpression};
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::islands::{publish, IslandRunner, IslandRunnerFactory, RunIslands};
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

fn evaluate(islands: Option<RunIslands>) -> Value {
    let mut ctx = BindingContextBuilder::new().build();
    if let Some(islands) = islands {
        ctx.set_islands(islands);
    }
    Evaluator::new().evaluate(&expr(), &ctx).expect("walks")
}

fn published_islands_reach_a_run_and_own_installs_win() {
    let published = Arc::new(AtomicUsize::new(0));
    let own = Arc::new(AtomicUsize::new(0));

    assert!(RunIslands::published().is_none(), "nothing published: a run carries none");
    evaluate(None);
    assert_eq!(published.load(Ordering::Relaxed), 0);

    publish(&[spec()], Arc::new(Factory(published.clone()))).expect("publish");
    let answer = evaluate(RunIslands::published());
    assert_eq!(answer, Value::from(3.0));
    assert_eq!(published.load(Ordering::Relaxed), 1);

    let mine = RunIslands::own(&[spec()], Box::new(Counting(own.clone()))).expect("install");
    publish(&[spec()], Arc::new(Factory(published.clone()))).expect("publish");
    evaluate(Some(mine.clone()));
    assert_eq!(own.load(Ordering::Relaxed), 1);
    assert_eq!(published.load(Ordering::Relaxed), 1);

    let mut more = spec();
    more.key = "more".into();
    let grown = mine.with_more(&[more]).expect("adds to the own install");
    evaluate(Some(grown));
    assert_eq!(own.load(Ordering::Relaxed), 2, "the own install keeps its runner after an addition");
}
