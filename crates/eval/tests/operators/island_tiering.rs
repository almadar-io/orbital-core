//! E5.9: a list walks until its counted work proves it hot; only then does its island answer. A cheap list never does.

use orbital_core_base::ir::step::island::{IslandSpec, Machine, ANSWER};
use orbital_core_base::schema::{expression_fingerprint, SExpression};
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::islands::{install, uninstall, IslandRunner};
use orbital_core_eval::evaluator::literal_list::ProgramMemo;
use orbital_core_eval::evaluator::steps;
use orbital_core_eval::evaluator::Evaluator;
use serde_json::json;
use std::cell::Cell;
use std::rc::Rc;

struct Answering {
    answer: f64,
    used: u64,
    runs: Rc<Cell<usize>>,
}

impl IslandRunner for Answering {
    fn run(&self, _key: &str, _input: &[u8], _steps_left: u64, _meter: Option<&std::sync::Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Option<(Vec<u8>, u64)> {
        self.runs.set(self.runs.get() + 1);
        let mut memory = vec![0u8; 64];
        memory[ANSWER as usize..ANSWER as usize + 4].copy_from_slice(&32u32.to_le_bytes());
        memory[32..40].copy_from_slice(&self.answer.to_le_bytes());
        Some((memory, self.used))
    }
}

fn parse(json: serde_json::Value) -> SExpression {
    serde_json::from_value(json).expect("expression")
}

fn tiny() -> SExpression {
    parse(json!(["+", 1, 2]))
}

fn loop_expr() -> SExpression {
    parse(json!(["*", 1.5, ["array/len", ["array/map", ["array/range", 0, 200], ["fn", "x", ["+", "@x", 1]]]]]))
}

fn used_by(expr: &SExpression, memo: &std::sync::Arc<ProgramMemo>) -> (Value, u64) {
    let mut ctx = BindingContextBuilder::new().build();
    ctx.set_program_memo(std::sync::Arc::clone(memo));
    let meter = steps::StepMeter::new();
    ctx.set_step_meter(std::sync::Arc::clone(&meter));
    let unit = meter.enter(1_000_000, "t", "e");
    let value = Evaluator::new().evaluate(expr, &ctx).expect("evaluates");
    (value, unit.used())
}

fn spec_of(expr: &SExpression, head: &str, arity: usize) -> IslandSpec {
    IslandSpec {
        table: orbital_core_base::language::registry::operator_table_identity().unwrap_or_default().to_string(),
        key: expression_fingerprint(expr).expect("fingerprint"),
        head: head.to_string(),
        arity,
        inputs: Vec::new(),
        output: Machine::Float,
        wasm: Vec::new(),
        calls: Vec::new(),
    }
}

fn install_runner(expr: &SExpression, head: &str, arity: usize, answer: f64, used: u64) -> Rc<Cell<usize>> {
    let runs = Rc::new(Cell::new(0));
    install(&[spec_of(expr, head, arity)], Box::new(Answering { answer, used, runs: runs.clone() })).expect("install");
    runs
}

#[test]
fn a_trivial_guard_run_ten_thousand_times_never_enters_its_island() {
    std::thread::spawn(|| {
        let expr = tiny();
        let memo = ProgramMemo::new();
        uninstall();
        let (walked, _) = used_by(&expr, &memo);
        let runs = install_runner(&expr, "+", 3, 3.0, 3);
        for _ in 0..10_000 {
            assert_eq!(used_by(&expr, &memo).0, walked);
        }
        uninstall();
        assert_eq!(runs.get(), 0);
    })
    .join()
    .expect("thread");
}

#[test]
fn a_loop_enters_its_island_once_its_budget_is_spent() {
    std::thread::spawn(|| {
        let expr = loop_expr();
        let memo = ProgramMemo::new();
        uninstall();
        let (walked, walker_steps) = used_by(&expr, &memo);
        assert_eq!(walked, Value::from(300.0));
        let runs = install_runner(&expr, "*", 3, 300.0, walker_steps);
        let mut evaluations = 0;
        while runs.get() == 0 {
            assert_eq!(used_by(&expr, &memo).0, walked);
            evaluations += 1;
            assert!(evaluations < 1000, "the loop never tiered");
        }
        assert!(evaluations > 1, "the island did not answer on the first run");
        assert_eq!(used_by(&expr, &memo).0, walked);
        assert_eq!(runs.get(), 2);
        uninstall();
    })
    .join()
    .expect("thread");
}

#[test]
fn a_cold_node_is_never_rechecked() {
    std::thread::spawn(|| {
        let expr = tiny();
        let memo = ProgramMemo::new();
        uninstall();
        let first = install_runner(&expr, "+", 3, 3.0, 3);
        for _ in 0..5_000 {
            used_by(&expr, &memo);
        }
        uninstall();
        let second = install_runner(&expr, "+", 3, 3.0, 3);
        for _ in 0..1_000 {
            used_by(&expr, &memo);
        }
        uninstall();
        assert_eq!((first.get(), second.get()), (0, 0));
    })
    .join()
    .expect("thread");
}

#[test]
fn control_steps_charged_are_equal_on_a_counting_and_a_hot_node() {
    std::thread::spawn(|| {
        let expr = loop_expr();
        let memo = ProgramMemo::new();
        uninstall();
        let (_, walker_steps) = used_by(&expr, &memo);
        let runs = install_runner(&expr, "*", 3, 300.0, walker_steps);
        let (_, counting) = used_by(&expr, &memo);
        while runs.get() == 0 {
            used_by(&expr, &memo);
        }
        let (_, hot) = used_by(&expr, &memo);
        uninstall();
        assert_eq!(counting, walker_steps);
        assert_eq!(hot, walker_steps);
    })
    .join()
    .expect("thread");
}
