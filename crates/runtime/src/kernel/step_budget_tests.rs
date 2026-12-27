//! A unit's step budget (EXEC-EVAL-13): a step whose guard or effects evaluate past it fails the way a thrown
//! evaluation error fails it, a render past it keeps its last paint, and the budget is per unit, never per dispatch.
use super::*;
use crate::entity_source::InMemoryEntityCache;
use orbital_core_base::json_value::from_json_value;
use serde_json::json;

fn counter(budget: u64) -> Arc<RuntimeKernel> {
    let map = json!(["array/len", ["array/map", "@payload.items", ["fn", "x", ["+", "@x", 1]]]]);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "StepBudget",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Counting",
            "entity": { "name": "Tally", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Counter",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "counted" }],
                    "transitions": [
                        { "from": "idle", "to": "counted", "event": "GO",
                          "effects": [["set", "@entity.total", map.clone()], ["set", "@entity.after", true]] },
                        { "from": "idle", "to": "counted", "event": "CHECK", "guard": [">", map, 0],
                          "effects": [["set", "@entity.after", true]] },
                        { "from": "idle", "to": "idle", "event": "TICK", "guard": ["<", "@payload.n", 40],
                          "effects": [["set", "@entity.total", "@payload.n"], ["emit", "TICK", { "n": ["+", "@payload.n", 1] }]] }
                    ]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig { step_budget: budget, ..KernelConfig::new(crate::support::SCHEDULER) },
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn items(n: i64) -> Value {
    let items: Vec<i64> = (0..n).collect();
    from_json_value(&json!({ "items": items })).unwrap()
}

fn step(kernel: &RuntimeKernel, event: &str, payload: Value) -> ProcessEventResult {
    kernel
        .program_turn()
        .dispatch("Counter", None, event, payload)
        .unwrap()
        .into_iter()
        .find(|(t, _)| t == "Counter")
        .expect("Counter stepped")
        .1
}

fn row(result: &ProcessEventResult) -> ValueMap {
    result.entity_data.to_value().as_object().cloned().unwrap_or_default()
}

fn state(kernel: &RuntimeKernel) -> String {
    kernel.program_turn().current_state_of("Counter", Some(crate::process_result::RUNTIME_SINGLETON)).expect("Counter is registered")
}

fn peak(kernel: &RuntimeKernel) -> f64 {
    let tables = kernel.tables_fact();
    let rows = tables.as_boxed_list().expect("the tables");
    let row = rows
        .iter()
        .find(|row| row.get_path("table").as_deref().and_then(|t| t.as_str().map(str::to_string)).as_deref() == Some("unitStepsPeak"))
        .expect("the unitStepsPeak row");
    row.get_path("entries").expect("its entries").number().unwrap()
}

#[test]
fn an_effect_that_maps_past_the_budget_fails_its_step_naming_the_trait_and_event() {
    let kernel = counter(1_000);
    let result = step(&kernel, "GO", items(5_000));
    let failure = result.failure.clone().expect("the step failed");
    for named in ["Step budget exceeded", "Counter", "GO", "1000"] {
        assert!(failure.contains(named), "the failure does not name {named}: {failure}");
    }
    let row = row(&result);
    assert!(!row.contains_key("total"), "the failing set wrote: {row:?}");
    assert!(!row.contains_key("after"), "an effect after the failure ran: {row:?}");
    assert_eq!(result.new_state, "counted", "EXEC-STEP-7: the new state stands, as for any thrown effect failure");
    assert_eq!(state(&kernel), "counted");
    assert_eq!(peak(&kernel), 1_000.0);
    let (steps, trait_name, event) = kernel.heaviest_unit();
    assert_eq!((steps, trait_name.as_str(), event.as_str()), (1_000, "Counter", "GO"));
}

#[test]
fn control_the_same_effect_within_the_budget_steps_normally() {
    let kernel = counter(1_000);
    let result = step(&kernel, "GO", items(10));
    assert!(result.failure.is_none(), "{:?}", result.failure);
    let row = row(&result);
    assert_eq!(row.get("total"), Some(&Value::Int(10)), "{row:?}");
    assert_eq!(row.get("after"), Some(&Value::Bool(true)), "{row:?}");
    let peak = peak(&kernel);
    assert!((20.0..1_000.0).contains(&peak), "the highest unit should be the map's 10 callbacks and its call: {peak}");
}

#[test]
fn a_guard_past_the_budget_blocks_its_arm_like_a_guard_that_cannot_evaluate() {
    let kernel = counter(1_000);
    let result = step(&kernel, "CHECK", items(5_000));
    assert!(!result.executed);
    assert_eq!(state(&kernel), "idle");
    assert!(!row(&result).contains_key("after"));
    let error = result.guards.first().and_then(|arm| arm.guard.error.clone()).expect("the guard's error");
    for named in ["Step budget exceeded", "Counter", "CHECK", "1000"] {
        assert!(error.contains(named), "the guard error does not name {named}: {error}");
    }
}

#[test]
fn control_the_same_guard_within_the_budget_fires() {
    let kernel = counter(1_000);
    let result = step(&kernel, "CHECK", items(10));
    let peak = peak(&kernel);
    assert!(peak < 1_000.0, "the guard took {peak} steps");
    assert!(result.executed, "{:?}", result.guards.first().map(|arm| &arm.guard.error));
    assert_eq!(state(&kernel), "counted");
}

fn delivered(budget: u64, n: i64, guard: Option<serde_json::Value>, key: Option<serde_json::Value>) -> Vec<(String, ProcessEventResult)> {
    let mut edge = json!({ "event": "PING", "triggers": "HEAR",
        "source": { "kind": "orbital", "orbital": "SendOrbital", "trait": "Sender" } });
    if let Some(guard) = guard {
        edge["guard"] = guard;
    }
    if let Some(key) = key {
        edge["key"] = key;
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Listening",
        "typeContractVersion": 1, "orbitals": [
            { "name": "SendOrbital",
              "entity": { "name": "Out", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Sender", "linkedEntity": "Out",
                  "listens": [{ "event": "DELIVERY_REJECTED", "triggers": "REJECTED",
                      "source": { "kind": "orbital", "orbital": "SendOrbital", "trait": "Sender" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", { "items": "@payload.items" }]] },
                      { "from": "idle", "to": "idle", "event": "REJECTED", "effects": [["set", "@entity.reason", "@payload.reason"]] }
                  ] } }] },
            { "name": "HearOrbital",
              "entity": { "name": "In", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Hearer", "linkedEntity": "In", "listens": [edge],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "HEAR", "effects": [["set", "@entity.heard", true]] }
                  ] } }] }
        ]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig { step_budget: budget, ..KernelConfig::new(crate::support::SCHEDULER) },
    );
    kernel.register_schema(schema).unwrap();
    kernel.program_turn().dispatch("Sender", None, "GO", items(n)).unwrap()
}

fn heard(outcomes: &[(String, ProcessEventResult)]) -> bool {
    outcomes.iter().any(|(t, r)| t == "Hearer" && r.executed)
}

fn map_len() -> serde_json::Value {
    json!(["array/len", ["array/map", "@payload.items", ["fn", "x", ["+", "@x", 1]]]])
}

#[test]
fn a_listen_guard_past_the_budget_blocks_the_delivery() {
    assert!(!heard(&delivered(1_000, 5_000, Some(json!([">", map_len(), 0])), None)));
}

#[test]
fn control_the_same_listen_guard_within_the_budget_delivers() {
    assert!(heard(&delivered(1_000, 10, Some(json!([">", map_len(), 0])), None)));
}

#[test]
fn a_per_key_past_the_budget_refuses_the_delivery_like_a_key_that_cannot_evaluate() {
    let outcomes = delivered(1_000, 5_000, None, Some(json!(["if", [">", map_len(), 0], "row-a", "row-b"])));
    assert!(!heard(&outcomes));
    assert!(
        outcomes.iter().any(|(t, r)| t == "Sender" && r.executed && r.event.as_deref() == Some("REJECTED")),
        "the sender did not hear DELIVERY_REJECTED"
    );
}

#[test]
fn control_the_same_per_key_within_the_budget_delivers() {
    assert!(heard(&delivered(1_000, 10, None, Some(json!(["if", [">", map_len(), 0], "row-a", "row-b"])))));
}

#[test]
fn the_budget_is_per_unit_so_a_cascade_far_past_it_in_total_succeeds() {
    let kernel = counter(20);
    let outcomes = kernel.program_turn().dispatch("Counter", None, "TICK", from_json_value(&json!({ "n": 0 })).unwrap()).unwrap();
    let ran = outcomes.iter().filter(|(t, r)| t == "Counter" && r.executed).count();
    assert_eq!(ran, 40, "forty units of at least one step each, against a budget of 20");
    assert!(outcomes.iter().all(|(_, r)| r.failure.is_none()));
    let last = outcomes.iter().rev().find(|(_, r)| r.executed).expect("a unit ran");
    assert_eq!(row(&last.1).get("total").and_then(|total| total.number().ok()), Some(39.0));
    let peak = peak(&kernel);
    assert!(peak >= 1.0 && peak < 20.0, "{peak}");
}

fn spender(config: KernelConfig) -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Spend",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Spending",
            "entity": { "name": "Spent", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Spender", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SPEND",
                    "effects": [["set", "@entity.len", ["str/len", ["str/repeat", "x", "@payload.n"]]]] }]
            } }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(schema).unwrap();
    kernel
}

fn spend(config: KernelConfig, n: i64) -> Option<String> {
    spender(config)
        .program_turn()
        .dispatch("Spender", None, "SPEND", from_json_value(&json!({ "n": n })).unwrap())
        .unwrap()
        .into_iter()
        .find(|(t, _)| t == "Spender")
        .expect("Spender stepped")
        .1
        .failure
}

fn served() -> KernelConfig {
    KernelConfig::for_role(crate::config::KernelRole::Served, crate::support::SCHEDULER)
}

#[test]
fn a_served_kernel_fails_a_unit_past_ten_million_steps() {
    let failure = spend(served(), 10_000_001).expect("the unit failed");
    assert!(failure.contains("Step budget exceeded") && failure.contains("10000000"), "{failure}");
}

#[test]
fn control_a_served_kernel_runs_a_unit_under_ten_million_steps() {
    assert_eq!(spend(served(), 9_000_000), None);
}

#[test]
fn control_a_default_kernel_runs_the_unit_a_served_one_fails() {
    assert_eq!(KernelConfig::new(crate::support::SCHEDULER).step_budget, crate::config::COMMAND_LINE_STEP_BUDGET);
    assert_eq!(KernelConfig::for_role(crate::config::KernelRole::CommandLine, crate::support::SCHEDULER).step_budget, KernelConfig::new(crate::support::SCHEDULER).step_budget);
    assert_eq!(spend(KernelConfig::new(crate::support::SCHEDULER), 10_000_001), None);
}

fn tally_page(budget: u64) -> Arc<RuntimeKernel> {
    let schema = from_json_value(&json!({ "name": "pages", "typeContractVersion": 1, "orbitals": [{
        "name": "Home",
        "entity": { "name": "View", "persistence": "runtime",
            "fields": [{ "name": "id", "type": "string" }, { "name": "items", "type": "array", "items": { "type": "number" } }] },
        "traits": [{ "name": "Page", "linkedEntity": "View",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }], "transitions": [
                { "from": "idle", "to": "shown", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography",
                    "content": ["array/len", ["array/map", "@entity.items", ["fn", "x", ["+", "@x", 1]]]] }]] }] } }],
        "pages": [{ "name": "HomePage", "path": "/", "traits": [{ "ref": "Page" }] }] }] }))
    .unwrap();
    let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store, KernelConfig { step_budget: budget, ..KernelConfig::new(crate::support::SCHEDULER) });
    kernel.register_schema(schema).unwrap();
    write_items(&kernel, 3);
    kernel
}

fn write_items(kernel: &RuntimeKernel, n: i64) {
    let id = crate::process_result::store_row_id(crate::process_result::RUNTIME_SINGLETON);
    let items: Vec<i64> = (0..n).collect();
    kernel.entity_source().write("View", id, &from_json_value(&json!({ "id": id, "items": items })).unwrap()).unwrap();
}

fn painted(kernel: &RuntimeKernel) -> Value {
    let turn = kernel.host_turn(Some("ana"));
    kernel.renders.kept("Page", &turn.session_eid(crate::process_result::RUNTIME_SINGLETON), "main").expect("the page is painted").1
}

fn repaint(kernel: &RuntimeKernel) -> Vec<Rerender> {
    let turn = kernel.host_turn(Some("ana"));
    turn.rerender_stale()
}

fn mounted(budget: u64) -> Arc<RuntimeKernel> {
    let kernel = tally_page(budget);
    {
        let turn = kernel.host_turn(Some("ana"));
        turn.dispatch("Page", None, "INIT", from_json_value(&json!({})).unwrap()).unwrap();
    }
    kernel.set_runs_client_traits(true);
    assert!(repaint(&kernel).is_empty(), "control: nothing changed since the page painted");
    kernel
}

#[test]
fn a_repaint_past_the_budget_keeps_the_last_paint_and_reports_a_fault() {
    let kernel = mounted(200);
    let before = painted(&kernel);
    write_items(&kernel, 5_000);
    let rerenders = repaint(&kernel);
    assert_eq!(rerenders.len(), 1, "{rerenders:?}");
    assert!(rerenders[0].effects.is_empty(), "a repaint past the budget painted: {:?}", rerenders[0].effects);
    let fault = rerenders[0].faults.first().expect("the repaint's fault");
    assert!(fault.error.contains("Step budget exceeded"), "{}", fault.error);
    assert_eq!(painted(&kernel), before, "the slot lost its last paint");
}

#[test]
fn control_a_repaint_within_the_budget_paints() {
    let kernel = mounted(200);
    let before = painted(&kernel);
    write_items(&kernel, 5);
    let rerenders = repaint(&kernel);
    assert_eq!(rerenders.len(), 1, "{rerenders:?}");
    assert!(rerenders[0].faults.is_empty(), "{:?}", rerenders[0].faults);
    assert_eq!(rerenders[0].effects.len(), 1);
    assert_ne!(painted(&kernel), before);
}

static COMPILER_SLOT: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Counts first runs, and notes the hash the facts of each asked trait answer. Every ask hands them another program, so
/// two asks read the same hash only when the second got facts the first had already filled.
#[derive(Default)]
struct CountingCompiler(std::sync::atomic::AtomicUsize, std::sync::Mutex<Vec<[u8; 32]>>);

impl orbital_core_eval::evaluator::islands::TraitCompiler for CountingCompiler {
    fn first_run(&self, schema: &Arc<OrbitalSchema>, _: &Arc<orbital_core_eval::evaluator::islands::TypingFacts>, _orbital: usize, _trait_index: usize) {
        if schema.name == "FirstStep" {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn compiled_of(&self, schema: &OrbitalSchema, facts: &orbital_core_eval::evaluator::islands::TypingFacts, _orbital: usize, _trait_index: usize) -> Vec<orbital_core_base::ir::step::island::IslandSpec> {
        if schema.name == "IslandsServed" {
            let mut read = self.1.lock().unwrap();
            let mut other = schema.clone();
            other.orbitals.truncate(usize::from(read.is_empty()));
            read.push(facts.digest(&other).expect("facts hash"));
        }
        match schema.name.as_str() {
            "IslandsServed" => vec![served_spec()],
            _ => Vec::new(),
        }
    }

    fn background(&self, _job: Box<dyn FnOnce() + Send>) {}
}

#[test]
fn a_trait_is_handed_to_the_island_compiler_once_on_its_first_step_and_registration_hands_it_nothing() {
    let _slot = COMPILER_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    let compiler = Arc::new(CountingCompiler::default());
    orbital_core_eval::evaluator::islands::install_compiler(compiler.clone());
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "FirstStep",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Stepping",
            "entity": { "name": "Beat", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Stepper",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.n", 1]] }]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    assert_eq!(compiler.0.load(std::sync::atomic::Ordering::SeqCst), 0, "registration compiles nothing");
    for _ in 0..2 {
        kernel.program_turn().dispatch("Stepper", None, "GO", from_json_value(&json!({})).unwrap()).unwrap();
    }
    assert_eq!(compiler.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

fn served_spec() -> orbital_core_base::ir::step::island::IslandSpec {
    orbital_core_base::ir::step::island::IslandSpec {
        table: orbital_core_base::language::registry::operator_table_identity().unwrap_or_default().to_string(),
        key: "served".into(),
        head: "+".into(),
        arity: 3,
        inputs: Vec::new(),
        output: orbital_core_base::ir::step::island::Machine::Float,
        wasm: vec![0, 97, 115, 109],
        calls: Vec::new(),
    }
}

#[test]
fn a_client_program_is_served_the_compiled_islands_of_its_traits_once_and_none_when_nothing_is_compiled() {
    let _slot = COMPILER_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    let compiler = Arc::new(CountingCompiler::default());
    orbital_core_eval::evaluator::islands::install_compiler(compiler.clone());
    let trait_of = |name: &str| json!({ "name": name, "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } });
    let program = |name: &str| -> OrbitalSchema {
        from_json_value(&json!({
            "name": name,
            "typeContractVersion": 1,
            "orbitals": [{ "name": "Page", "entity": { "name": "Beat", "fields": [{ "name": "id", "type": "string" }] }, "traits": [trait_of("Stepper"), trait_of("Other")] }]
        }))
        .unwrap()
    };
    let client: Value = from_json_value(&json!({ "orbitals": [{ "traits": [{ "name": "Stepper" }, { "name": "Other" }] }] })).unwrap();
    let served = super::guests::client_islands(&program("IslandsServed"), &client).expect("islands serialize");
    let listed = served.as_boxed_list().expect("a list of islands");
    assert_eq!(listed.len(), 1, "one island, however many carried traits hold it");
    assert_eq!(listed[0].get("key").and_then(Value::as_str), Some("served"));
    let facts = compiler.1.lock().unwrap().clone();
    assert_eq!(facts.len(), 2, "both carried traits are asked for");
    assert_eq!(facts[0], facts[1], "the traits of one program share its facts, so the program is hashed once");
    assert_eq!(super::guests::client_islands(&program("Uncompiled"), &client).expect("islands serialize"), Value::Null);
}

#[test]
fn a_listen_mapping_context_carries_the_runs_meter_and_a_mapping_past_the_unit_budget_fails() {
    let kernel = counter(100);
    let turn = kernel.program_turn();
    let ctx = turn.listen_mapping_context(&items(5_000), None);
    assert!(ctx.step_meter().is_some_and(|meter| Arc::ptr_eq(meter, &turn.steps())), "the context holds the run's meter");
    let expr: orbital_core_base::schema::sexpr::SExpression = from_json_value(&json!(["array/len", ["array/map", "@payload.items", ["fn", "x", ["+", "@x", 1]]]])).unwrap();
    {
        let _unit = turn.enter_unit_steps("Counter", "GO", "");
        assert!(orbital_core_eval::evaluator::Evaluator::new().evaluate(&expr, &ctx).is_err(), "a mapping that runs past the unit's budget fails");
    }
    let _next = turn.enter_unit_steps("Counter", "GO", "");
    assert!(orbital_core_eval::evaluator::Evaluator::new().evaluate(&expr, &turn.listen_mapping_context(&items(2), None)).is_ok(), "control: a mapping within it answers");
}
