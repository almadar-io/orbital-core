// EXEC-LOAD-3 (K2-0, K2-1): a program is checked once, when it is registered. Report mode logs and counts each
// finding and registers the program; Enforce refuses a program with a finding and loads nothing of it.

use crate::support::{schema, TestKernel};
use orbital_core_runtime::config::{KernelConfig, LoadCheck};
use orbital_core_runtime::kernel::load_check::{self, LoadRefusal};
use orbital_core_runtime::kernel::{KernelError, RuntimeKernel};
use serde_json::{json, Value as Json};

fn program(fields: Json, transitions: Json) -> orbital_core_base::schema::types::OrbitalSchema {
    schema(json!({
        "name": "Loaded", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": fields },
            "traits": [{ "name": "Flow", "linkedEntity": "Note", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": transitions
            } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Flow" }] }]
        }]
    }))
}

fn id_only() -> Json {
    json!([{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }])
}

fn on_go(effects: Json) -> Json {
    json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": effects }])
}

fn guarded(guard: Json) -> Json {
    json!([{ "from": "idle", "to": "idle", "event": "GO", "guard": guard, "effects": [["set", "@entity.n", 1]] }])
}

fn table(kernel: &RuntimeKernel, name: &str) -> f64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == name).unwrap_or_else(|| panic!("no {name} table"))["entries"].as_f64().unwrap()
}

fn kernel(mode: LoadCheck) -> std::sync::Arc<RuntimeKernel> {
    RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new()),
        { let mut c = KernelConfig::new(crate::support::SCHEDULER); c.load_check = mode; c },
    )
}

/// The refusal an Enforce registration of `program` answers.
fn refused(program: orbital_core_base::schema::types::OrbitalSchema) -> LoadRefusal {
    let kernel = kernel(LoadCheck::Enforce);
    match kernel.register_schema(program) {
        Err(KernelError::LoadRefused(refusal)) => {
            assert!(kernel.registered_schema("Loaded").is_none(), "a refused program is not loaded");
            *refusal
        }
        other => panic!("expected LoadRefused, got {other:?}"),
    }
}

fn registers_under_enforce(program: orbital_core_base::schema::types::OrbitalSchema) {
    let kernel = kernel(LoadCheck::Enforce);
    kernel.register_schema(program).expect("a clean program registers under Enforce");
    assert!(kernel.registered_schema("Loaded").is_some());
}

fn codes(refusal: &LoadRefusal) -> Vec<&str> {
    refusal.findings.iter().map(|finding| finding.code.as_str()).collect()
}

#[test]
fn the_default_is_enforce_mode() {
    assert_eq!(KernelConfig::new(crate::support::SCHEDULER).load_check, LoadCheck::Enforce);
}

#[test]
fn a_program_with_a_finding_is_refused_by_default_and_report_can_still_be_asked_for() {
    let defaulted = kernel(KernelConfig::new(crate::support::SCHEDULER).load_check);
    match defaulted.register_schema(program(id_only(), on_go(json!([["emit"]])))) {
        Err(KernelError::LoadRefused(refusal)) => assert_eq!(codes(&refusal), [load_check::EFFECT_UNPARSEABLE]),
        other => panic!("expected LoadRefused by default, got {other:?}"),
    }
    assert!(defaulted.registered_schema("Loaded").is_none(), "nothing of a refused program is loaded");
    let reported = kernel(LoadCheck::Report);
    reported.register_schema(program(id_only(), on_go(json!([["emit"]])))).expect("Report registers");
    assert_eq!(table(&reported, "loadCheckFindings"), 1.0);
}

#[test]
fn a_report_mode_registration_counts_one_finding_and_still_registers() {
    let report = || TestKernel::server().config({ let mut c = KernelConfig::new(crate::support::SCHEDULER); c.load_check = LoadCheck::Report; c });
    let kernel = report().register(program(id_only(), on_go(json!([["emit"]]))));
    assert!(kernel.registered_schema("Loaded").is_some(), "report mode registers the program");
    assert_eq!(table(&kernel, "loadCheckFindings"), 1.0);
    let clean = report().register(program(id_only(), on_go(json!([["emit", "DONE"]]))));
    assert_eq!(table(&clean, "loadCheckFindings"), 0.0, "control: a clean program reports none");
}

#[test]
fn a_report_kernel_registers_a_flawed_program_and_counts_it() {
    let flawed = kernel(LoadCheck::Report);
    flawed.register_schema(program(id_only(), on_go(json!([["emit"]])))).expect("report registers");
    assert_eq!(table(&flawed, "loadCheckFindings"), 1.0);
    let clean = kernel(LoadCheck::Report);
    clean.register_schema(program(id_only(), on_go(json!([["emit", "DONE"]])))).expect("a clean program registers");
    assert_eq!(table(&clean, "loadCheckFindings"), 0.0, "control: a clean program counts none");
}

#[test]
fn an_unparseable_effect_is_refused_at_registration() {
    let refusal = refused(program(id_only(), on_go(json!([["emit"]]))));
    assert_eq!(codes(&refusal), [load_check::EFFECT_UNPARSEABLE]);
    assert_eq!(refusal.findings[0].path, "Main.Flow.transitions[0].effects[0]");
    assert!(refusal.to_string().contains(load_check::EFFECT_UNPARSEABLE), "the error names the finding: {refusal}");
    registers_under_enforce(program(id_only(), on_go(json!([["emit", "DONE"]]))));
}

#[test]
fn a_literal_null_effect_is_no_effect_and_any_other_non_effect_is_still_refused() {
    registers_under_enforce(program(id_only(), on_go(json!([["if", ["=", "@entity.n", 0], ["emit", "ZERO"], null]]))));
    registers_under_enforce(program(id_only(), on_go(json!([null, ["do", ["set", "@entity.n", 1], null]]))));
    let number = refused(program(id_only(), on_go(json!([["if", ["=", "@entity.n", 0], ["emit", "ZERO"], 0]]))));
    assert_eq!(codes(&number), [load_check::EFFECT_UNPARSEABLE], "control: a number is not an effect");
    assert_eq!(number.findings[0].path, "Main.Flow.transitions[0].effects[0][3]");
    let text = refused(program(id_only(), on_go(json!([["when", true, "null"]]))));
    assert_eq!(codes(&text), [load_check::EFFECT_UNPARSEABLE], "control: the text \"null\" is not the literal");
}

#[test]
fn an_as_with_an_inline_shape_is_refused_at_registration() {
    let refusal = refused(program(id_only(), on_go(json!([["set", "@entity.n", ["as", "@payload.n", ["number"]]]]))));
    assert_eq!(codes(&refusal), [load_check::SHAPE_TEXT]);
    let unreadable = refused(program(id_only(), on_go(json!([["set", "@entity.n", ["as", "@payload.n", "{ n: number }"]]]))));
    assert_eq!(codes(&unreadable), [load_check::SHAPE_TEXT], "declared-shape text that is not a type");
    registers_under_enforce(program(id_only(), on_go(json!([["set", "@entity.n", ["as", "@payload.n", "number"]]]))));
}

#[test]
fn an_instant_field_with_a_numeric_default_is_refused() {
    let numeric = json!([{ "name": "id", "type": "string" }, { "name": "at", "type": "instant", "default": 0 }]);
    let refusal = refused(program(numeric, json!([])));
    assert_eq!(codes(&refusal), [load_check::DEFAULT_MISFIT]);
    assert_eq!((refusal.findings[0].entity.as_deref(), refusal.findings[0].field.as_deref()), (Some("Note"), Some("at")));
    let stamped = json!([{ "name": "id", "type": "string" }, { "name": "at", "type": "instant", "default": "1970-01-01T00:00:00Z" }]);
    registers_under_enforce(program(stamped, json!([])));
}

#[test]
fn a_now_default_is_judged_by_the_type_of_its_field() {
    for ty in ["datetime", "instant", "timestamp", "date", "number", "string"] {
        let seen = json!([{ "name": "id", "type": "string" }, { "name": "seenAt", "type": ty, "default": "@now" }]);
        registers_under_enforce(program(seen, json!([])));
    }
    let created = json!([{ "name": "id", "type": "string" }, { "name": "createdAt", "type": "datetime", "default": "@now" }]);
    registers_under_enforce(program(created, json!([])));
    let flag = json!([{ "name": "id", "type": "string" }, { "name": "seenAt", "type": "boolean", "default": "@now" }]);
    let refusal = refused(program(flag, json!([])));
    assert_eq!(codes(&refusal), [load_check::DEFAULT_MISFIT], "an instant cannot be a boolean");
    assert_eq!(refusal.findings[0].field.as_deref(), Some("seenAt"));
    let literal = json!([{ "name": "id", "type": "string" }, { "name": "seenAt", "type": "datetime", "default": "1970-01-01T00:00:00Z" }]);
    registers_under_enforce(program(literal, json!([])));
}

#[test]
fn an_unknown_head_is_refused() {
    let refusal = refused(program(id_only(), guarded(json!(["nope/never", "@entity.n"]))));
    assert_eq!(codes(&refusal), [load_check::HEAD_UNKNOWN]);
    assert_eq!(refusal.findings[0].path, "Main.Flow.transitions[0].guard");
    let concat = refused(program(id_only(), guarded(json!(["=", ["concat", "a", "b"], "ab"]))));
    assert_eq!(codes(&concat), [load_check::HEAD_UNKNOWN], "bare concat is refused by the evaluator");
    registers_under_enforce(program(id_only(), on_go(json!([["set", "@entity.n", ["array/len", ["alpha", "beta"]]]]))));
}

#[test]
fn a_call_outside_its_declared_arity_is_refused() {
    let refusal = refused(program(id_only(), guarded(json!(["not", true, false]))));
    assert_eq!(codes(&refusal), [load_check::ARITY]);
    let short = refused(program(id_only(), guarded(json!(["=", ["+", 1], 1]))));
    assert_eq!(codes(&short), [load_check::ARITY]);
    registers_under_enforce(program(id_only(), guarded(json!(["not", ["=", ["+", 1, 2], 4]]))));
}

#[test]
fn an_effect_is_held_to_its_declared_arity_beside_its_options_record() {
    let routes = || json!({ "emit": { "success": "UP", "failure": "DOWN" } });
    let found = |effect: Json| -> Vec<String> { load_check::check(&program(id_only(), on_go(json!([effect])))).into_iter().map(|finding| finding.code).collect() };
    assert!(!found(json!(["os/tcp-connect", "example.com", 443, routes()])).contains(&load_check::ARITY.to_string()), "the envelope is no operand");
    let crowded = found(json!(["os/tcp-connect", "a", 1, "b", "c", "d", "e", "f", routes()]));
    assert_eq!(crowded, [load_check::EFFECT_UNPARSEABLE], "control: value operands past the op's own count are refused at load, as an effect the kernel cannot read");
}

#[test]
fn a_let_binding_is_a_pair_in_the_bindings_list_and_the_flat_bracket_form_is_refused() {
    let pair = refused(program(id_only(), on_go(json!([["let", [["hit", ["nope/never", 1]]], ["set", "@entity.n", 1]]]))));
    assert_eq!(codes(&pair), [load_check::HEAD_UNKNOWN], "control: the pair's value is walked");
    let flat = refused(program(id_only(), on_go(json!([["let", ["hit", ["nope/never", 1]], ["set", "@entity.n", 1]]]))));
    assert_eq!(codes(&flat)[0], load_check::EFFECT_UNPARSEABLE, "{flat}");
    assert_eq!(flat.findings[0].path, "Main.Flow.transitions[0].effects[0][1][0]");
    registers_under_enforce(program(id_only(), on_go(json!([["let", [["hit", 1]], ["set", "@entity.n", "@hit"]]]))));
}

#[test]
fn an_entity_whose_row_shape_cannot_be_built_is_refused_naming_the_field() {
    let shapeless = json!([{ "name": "id", "type": "string" }, { "name": "meta", "type": "object" }]);
    let refusal = refused(program(shapeless, json!([])));
    assert_eq!(codes(&refusal), [load_check::ROW_SHAPE]);
    assert_eq!(refusal.findings[0].field.as_deref(), Some("meta"));
    let shaped = json!([{ "name": "id", "type": "string" }, { "name": "meta", "type": "object", "properties": { "tag": { "type": "string" } } }]);
    registers_under_enforce(program(shaped, json!([])));
}

#[test]
fn a_literal_record_with_a_field_its_closed_parameter_does_not_declare_is_refused() {
    let refusal = refused(program(id_only(), on_go(json!([["set", "@entity.n", ["format/number", 3, { "decimals": 2, "bogus": 1 }]]]))));
    assert_eq!(codes(&refusal), [load_check::OPTION_SHAPE]);
    registers_under_enforce(program(id_only(), on_go(json!([["set", "@entity.n", ["format/number", 3, { "decimals": 2 }]]]))));
}

#[test]
fn every_finding_of_a_program_is_reported_in_one_pass_in_program_order() {
    let effects = json!([["emit"], ["set", "@entity.n", ["nope/never"]], ["set", "@entity.n", ["not"]]]);
    let refusal = refused(program(id_only(), on_go(effects)));
    assert_eq!(codes(&refusal), [load_check::EFFECT_UNPARSEABLE, load_check::HEAD_UNKNOWN, load_check::ARITY]);
    assert_eq!(load_check::check(&program(id_only(), on_go(json!([["emit"], ["set", "@entity.n", ["nope/never"]], ["set", "@entity.n", ["not"]]])))).len(), 3, "the pure walk finds what registration finds");
}

#[test]
fn an_effects_trailing_emit_and_key_are_not_its_last_parameter() {
    let none = Vec::<(String, String)>::new;
    let options = || json!({ "key": "connect", "emit": { "success": "UP", "failure": "DOWN" } });
    let codes = |effect: Json| -> Vec<(String, String)> {
        load_check::check(&program(id_only(), on_go(json!([effect])))).into_iter().map(|finding| (finding.code, finding.path)).collect()
    };
    assert_eq!(codes(json!(["os/tcp-connect", "example.com", 443, options()])), none(), "an os envelope of key and emit alone is no TLS record");
    assert_eq!(codes(json!(["os/tcp-connect", "example.com", 443, { "serverName": "example.com" }, options()])), none(), "control: a TLS record beside the envelope");
    assert_eq!(
        codes(json!(["os/tcp-connect", "example.com", 443, { "ca": "PEM roots" }, options()])),
        [(load_check::OPTION_SHAPE.to_string(), "Main.Flow.transitions[0].effects[0][3]".to_string())],
        "the TLS record is still checked"
    );
    let read = |record: Json| codes(json!(["program/read", "", record]));
    assert_eq!(read(json!({ "resolve": true, "key": "r", "emit": { "success": "UP", "failure": "DOWN" } })), none(), "a custom effect's emit and key are taken off its options");
    let bogus = read(json!({ "bogus": true, "key": "r", "emit": { "success": "UP", "failure": "DOWN" } }));
    assert_eq!(bogus.iter().map(|(code, _)| code.as_str()).collect::<Vec<_>>(), [load_check::OPTION_SHAPE], "what remains beside emit and key is still checked");
}

#[test]
fn a_literal_list_at_an_effects_declared_list_field_is_data_and_anywhere_else_still_a_call() {
    let codes = |effect: Json| -> Vec<String> {
        load_check::check(&program(id_only(), on_go(json!([effect])))).into_iter().map(|finding| finding.code).collect()
    };
    let routes = || json!({ "emit": { "success": "UP", "failure": "DOWN" } });
    let offer = json!({ "serverName": "localhost", "alpn": ["http/1.1"] });
    assert!(codes(json!(["os/tls-upgrade", 5, offer.clone(), routes()])).is_empty(), "the step resolves an effect's alpn list as data");
    assert!(codes(json!(["os/tcp-connect", "localhost", 443, offer, routes()])).is_empty(), "the same list in the connect record");
    let not_a_list = json!({ "serverName": "localhost", "ca": ["nope/never", 1] });
    assert_eq!(codes(json!(["os/tls-upgrade", 5, not_a_list, routes()])), [load_check::HEAD_UNKNOWN], "control: a list where no list is declared is a call");
    assert_eq!(codes(json!(["set", "@entity.n", ["array/len", ["nope/never", 1]]])), [load_check::HEAD_UNKNOWN], "control: an expression still refuses the head");
}

// One global capturing subscriber: a scoped one misses events whose callsite a sibling thread registered first.
thread_local! {
    static CAPTURED: std::cell::RefCell<Option<Vec<(String, tracing::Level)>>> = const { std::cell::RefCell::new(None) };
}

struct Lines;

impl tracing::Subscriber for Lines {
    fn register_callsite(&self, _: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        CAPTURED.with(|captured| captured.borrow().is_some())
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        CAPTURED.with(|captured| {
            if let Some(lines) = captured.borrow_mut().as_mut() {
                lines.push((event.metadata().target().to_string(), *event.metadata().level()));
            }
        });
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn capture_lines(body: impl FnOnce()) -> Vec<(String, tracing::Level)> {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| tracing::subscriber::set_global_default(Lines).expect("no other global subscriber in this binary"));
    CAPTURED.with(|captured| *captured.borrow_mut() = Some(Vec::new()));
    body();
    CAPTURED.with(|captured| captured.borrow_mut().take()).unwrap_or_default()
}

#[test]
fn a_report_mode_finding_logs_at_debug_in_its_own_namespace_and_nothing_at_warn() {
    let lines = capture_lines(|| {
        kernel(LoadCheck::Report).register_schema(program(id_only(), on_go(json!([["emit"]])))).expect("report registers");
    });
    let warned: Vec<_> = lines.iter().filter(|(target, level)| target == orbital_core_base::logging::ns::RUNTIME_KERNEL && *level <= tracing::Level::WARN).collect();
    assert!(warned.is_empty(), "nothing at warn in the kernel namespace: {warned:?}");
    let found: Vec<_> = lines.iter().filter(|(target, _)| target == load_check::LOG_NS).collect();
    assert_eq!(found, [&(load_check::LOG_NS.to_string(), tracing::Level::DEBUG)], "the one finding, at debug in its own namespace: {lines:?}");
}
