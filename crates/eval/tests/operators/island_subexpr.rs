//! An island of a sub-expression answers where the walker reaches it, inside a larger expression, at the walker's steps.

use orbital_core_base::ir::step::island::{IslandSpec, Machine, ANSWER};
use orbital_core_base::schema::{expression_fingerprint, SExpression};
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::islands::{install, uninstall, IslandRunner};
use orbital_core_eval::evaluator::steps;
use orbital_core_eval::evaluator::Evaluator;
use std::cell::Cell;
use std::rc::Rc;

struct Answering {
    used: u64,
    runs: Rc<Cell<usize>>,
}

impl IslandRunner for Answering {
    fn run(&self, _key: &str, _input: &[u8], _steps_left: u64, _meter: Option<&std::sync::Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Option<(Vec<u8>, u64)> {
        self.runs.set(self.runs.get() + 1);
        let mut memory = vec![0u8; 64];
        memory[ANSWER as usize..ANSWER as usize + 4].copy_from_slice(&32u32.to_le_bytes());
        memory[32..40].copy_from_slice(&300.0f64.to_le_bytes());
        Some((memory, self.used))
    }
}

fn parse(json: serde_json::Value) -> SExpression {
    serde_json::from_value(json).expect("expression")
}

fn inner_json() -> serde_json::Value {
    serde_json::json!(["*", 1.5, ["array/len", ["array/map", ["array/range", 0, 200], ["fn", "x", ["+", "@x", 1]]]]])
}

/// `expr` evaluated in a context of the one program `memo` is the memo of: its lists tier across evaluations.
fn used_by(expr: &SExpression, memo: &std::sync::Arc<orbital_core_eval::evaluator::literal_list::ProgramMemo>) -> (Value, u64) {
    let mut ctx = BindingContextBuilder::new().build();
    ctx.set_program_memo(std::sync::Arc::clone(memo));
    let meter = steps::StepMeter::new();
    ctx.set_step_meter(std::sync::Arc::clone(&meter));
    let unit = meter.enter(1_000_000, "t", "e");
    let value = Evaluator::new().evaluate(expr, &ctx).expect("evaluates");
    (value, unit.used())
}

// EXEC-EVAL-14: a compiled run answers and charges exactly what the walker does.
#[test]
fn an_island_of_a_sub_expression_answers_inside_the_larger_expression_at_the_walkers_steps() {
    std::thread::spawn(|| {
        let inner = parse(inner_json());
        let outer = parse(serde_json::json!(["*", inner_json(), 2]));
        uninstall();
        let memo = orbital_core_eval::evaluator::literal_list::ProgramMemo::new();
        let (walked, walker_steps) = used_by(&outer, &memo);
        let (_, inner_steps) = used_by(&inner, &memo);
        assert_eq!(walked, Value::from(600.0));

        let runs = Rc::new(Cell::new(0));
        let spec = IslandSpec {
            table: orbital_core_base::language::registry::operator_table_identity().unwrap_or_default().to_string(),
            key: expression_fingerprint(&inner).expect("fingerprint"),
            head: "*".to_string(),
            arity: 3,
            inputs: Vec::new(),
            output: Machine::Float,
            wasm: Vec::new(),
            calls: Vec::new(),
        };
        install(&[spec], Box::new(Answering { used: inner_steps, runs: runs.clone() })).expect("install");
        while runs.get() == 0 {
            used_by(&outer, &memo);
        }
        runs.set(0);
        let (answered, island_steps) = used_by(&outer, &memo);
        uninstall();
        assert_eq!(runs.get(), 1, "the island of the inner call ran");
        assert_eq!(answered, walked);
        assert_eq!(island_steps, walker_steps);
    })
    .join()
    .expect("thread");
}

fn stamped_spec(inner: &SExpression, table: String) -> IslandSpec {
    IslandSpec {
        table,
        key: expression_fingerprint(inner).expect("fingerprint"),
        head: "*".to_string(),
        arity: 3,
        inputs: Vec::new(),
        output: Machine::Float,
        wasm: Vec::new(),
        calls: Vec::new(),
    }
}

#[test]
fn an_island_set_stamped_with_another_operator_table_is_refused_and_the_walker_answers() {
    std::thread::spawn(|| {
        let inner = parse(inner_json());
        uninstall();
        let memo = orbital_core_eval::evaluator::literal_list::ProgramMemo::new();
        let (walked, _) = used_by(&inner, &memo);
        let runs = Rc::new(Cell::new(0));
        let spec = stamped_spec(&inner, "another-table".to_string());
        let error = install(&[spec], Box::new(Answering { used: 1, runs: runs.clone() })).expect_err("refused");
        assert!(error.contains("another-table"), "{error}");
        let running = orbital_core_base::language::registry::operator_table_identity().expect("table");
        assert!(error.contains(running), "{error}");
        let (answered, _) = used_by(&inner, &memo);
        uninstall();
        assert_eq!(runs.get(), 0, "no island ran");
        assert_eq!(answered, walked);
    })
    .join()
    .expect("thread");
}

#[test]
fn control_an_island_set_stamped_with_the_running_operator_table_installs() {
    std::thread::spawn(|| {
        let inner = parse(inner_json());
        uninstall();
        let table = orbital_core_base::language::registry::operator_table_identity().expect("table").to_string();
        let spec = stamped_spec(&inner, table);
        install(&[spec], Box::new(Answering { used: 1, runs: Rc::new(Cell::new(0)) })).expect("installs");
        uninstall();
    })
    .join()
    .expect("thread");
}
