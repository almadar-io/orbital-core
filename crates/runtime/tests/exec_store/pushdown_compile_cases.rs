//! The shared compile-decision fixture (`tests/baked/pushdown/compile-cases.json`, mirrored from
//! `tests/baked/pushdown`): each case is one fetch's filter and/or `@read` policy
//! compiled for the entity's required fields, expecting the compiled slots or the interpreted reason.

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_eval::evaluator::BindingContext;
use orbital_core_runtime::row_query::{compile_predicate, PredicateRole};
use orbital_core_base::value::Value;
use serde_json::{json, Map, Value as Json};

fn v(j: &Json) -> Value {
    from_json_value(&j).expect("a value")
}

fn ctx_of(bindings: &Json) -> BindingContext {
    let mut ctx = BindingContext::new();
    if let Some(user) = bindings.get("user") {
        ctx.set_user(v(user));
    }
    if let Some(payload) = bindings.get("payload") {
        ctx.set_payload(v(payload));
    }
    ctx
}

/// JSON with every number as a float: the fixture writes `3` where the serialised predicate writes `3.0`.
fn norm(j: &Json) -> Json {
    match j {
        Json::Number(n) => json!(n.as_f64()),
        Json::Array(a) => Json::Array(a.iter().map(norm).collect()),
        Json::Object(o) => Json::Object(o.iter().map(|(k, x)| (k.clone(), norm(x))).collect()),
        other => other.clone(),
    }
}

#[test]
fn every_compile_case_matches_the_shared_decision() {
    let path = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
        .join("tests/baked/pushdown/compile-cases.json");
    let f: Json = from_json_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let required: Vec<String> = f["requiredFields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect();
    let is_required = |field: &str| required.iter().any(|r| r == field);
    let mut disagreements = Vec::new();
    for case in f["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let ctx = ctx_of(&case["bindings"]);
        let mut got = Map::new();
        let mut interpreted: Option<&'static str> = None;
        for (slot, role) in [
            ("readPolicy", PredicateRole::Policy),
            ("filter", PredicateRole::Filter),
        ] {
            let Some(expr) = case["sexpr"].get(slot) else {
                continue;
            };
            match compile_predicate(&v(expr), &ctx, role, &is_required) {
                Ok(p) => {
                    let key = if slot == "readPolicy" {
                        "policy"
                    } else {
                        "filter"
                    };
                    got.insert(key.to_string(), serde_json::to_value(&p).unwrap());
                }
                Err(why) => interpreted = Some(why.reason()),
            }
        }
        let got = match interpreted {
            Some(reason) => json!({ "interpreted": reason }),
            None => json!({ "compiled": Json::Object(got) }),
        };
        if norm(&got) != norm(&case["expect"]) {
            disagreements.push(format!("{name}: expected {} got {got}", case["expect"]));
        }
    }
    assert!(disagreements.is_empty(), "{}", disagreements.join("\n"));
}

// Project Friday's ClientAccount @read, as prod's owners read it: their identity row has no clientId and no permissions.
#[test]
fn a_policy_arm_naming_a_viewer_field_the_row_lacks_does_not_hide_every_row() {
    let policy = json!(["or", ["=", ["object/get", "@entity", "id"], "@user.clientId"],
        ["and", ["!=", "@user.role", "anonymous"],
            ["or", ["and", ["=", "@user.permissions", null], ["and", ["!=", "@user.role", "external_contractor"], ["!=", "@user.role", "client"]]],
                ["array/includes", ["default", "@user.permissions", []], "clients:view"]]]]);
    let owner = ctx_of(&json!({ "user": { "id": "u1", "role": "owner", "name": "Ana" } }));
    let compiled = compile_predicate(&v(&policy), &owner, PredicateRole::Policy, &|_| false);
    let shown = serde_json::to_value(compiled.as_ref().ok()).unwrap();
    assert_eq!(shown, json!({ "kind": "const", "value": true }), "an owner sees every client, as the evaluator decides");
    let client = ctx_of(&json!({ "user": { "id": "u2", "role": "client", "name": "Tina", "clientId": "ClientAccount Id 1" } }));
    let compiled = compile_predicate(&v(&policy), &client, PredicateRole::Policy, &|_| false);
    assert_eq!(serde_json::to_value(compiled.ok()).unwrap(), json!({ "kind": "compare", "field": "id", "op": "==", "value": "ClientAccount Id 1" }), "control: a client sees only its own account");
    let stranger = ctx_of(&json!({ "user": { "id": "u3", "role": "client", "name": "Nobody" } }));
    let compiled = compile_predicate(&v(&policy), &stranger, PredicateRole::Policy, &|_| false);
    assert_eq!(serde_json::to_value(compiled.ok()).unwrap(), json!({ "kind": "isNull", "field": "id", "isNull": true }), "control: a client with no account sees only rows with no id, i.e. none");
}

// G-ORB-648: the guard for an optional date field compiles to a store predicate, not an in-process scan.
fn period_filter(guard: Json) -> Json {
    json!(["and", guard, [">=", ["object/get", "@entity", "day"], "2026-01-01"], ["<", ["object/get", "@entity", "day"], "2027-01-01"]])
}

#[test]
fn a_required_guard_before_a_date_ordering_compiles_to_not_null_and_not_empty() {
    let required = json!(["validate/required", ["object/get", "@entity", "day"]]);
    let compiled = compile_predicate(&v(&period_filter(required)), &BindingContext::new(), PredicateRole::Filter, &|_| false)
        .expect("the period filter compiles");
    let shown = serde_json::to_value(&compiled).unwrap().to_string();
    assert!(shown.contains(r#""isNull":false"#) && shown.contains(r#""value":"""#), "{shown}");
}

#[test]
fn control_a_required_guard_next_to_an_equality_only_still_falls_back() {
    let filter = json!(["and", ["validate/required", ["object/get", "@entity", "day"]], ["==", ["object/get", "@entity", "day"], "2026-01-01"]]);
    assert!(compile_predicate(&v(&filter), &BindingContext::new(), PredicateRole::Filter, &|_| false).is_err());
}

#[test]
fn edge_a_date_ordering_with_no_guard_still_falls_back() {
    let ordering = json!([">=", ["object/get", "@entity", "day"], "2026-01-01"]);
    assert!(compile_predicate(&v(&ordering), &BindingContext::new(), PredicateRole::Filter, &|_| false).is_err());
}

#[test]
fn a_literal_with_an_at_sign_inside_is_data_and_pushes_down() {
    let filter = json!(["==", ["object/get", "@entity", "email"], "ann@example.com"]);
    let compiled = compile_predicate(&v(&filter), &BindingContext::new(), PredicateRole::Filter, &|_| false)
        .expect("an email literal compiles");
    assert_eq!(serde_json::to_value(compiled).unwrap(), json!({ "kind": "compare", "field": "email", "op": "==", "value": "ann@example.com" }));
    let control = json!(["==", ["object/get", "@entity", "email"], "ann"]);
    assert!(compile_predicate(&v(&control), &BindingContext::new(), PredicateRole::Filter, &|_| false).is_ok());
}

#[test]
fn control_a_literal_embedding_a_row_binding_still_falls_back() {
    let filter = json!(["==", ["object/get", "@entity", "email"], "x @entity.name"]);
    assert!(compile_predicate(&v(&filter), &BindingContext::new(), PredicateRole::Filter, &|_| false).is_err());
}

#[test]
fn an_equality_over_a_defaulted_row_field_compiles_to_equal_or_null() {
    let filter = json!(["=", ["default", ["object/get", "@entity", "parentId"], ""], ""]);
    let compiled = compile_predicate(&v(&filter), &BindingContext::new(), PredicateRole::Filter, &|_| false)
        .expect("the defaulted equality compiles");
    assert_eq!(
        serde_json::to_value(compiled).unwrap(),
        json!({ "kind": "any", "of": [
            { "kind": "compare", "field": "parentId", "op": "==", "value": "" },
            { "kind": "isNull", "field": "parentId", "isNull": true }
        ] })
    );
}

#[test]
fn control_a_defaulted_equality_to_another_value_is_a_plain_comparison() {
    let filter = json!(["=", ["default", ["object/get", "@entity", "parentId"], ""], "p1"]);
    let compiled = compile_predicate(&v(&filter), &BindingContext::new(), PredicateRole::Filter, &|_| false)
        .expect("compiles");
    assert_eq!(serde_json::to_value(compiled).unwrap(), json!({ "kind": "compare", "field": "parentId", "op": "==", "value": "p1" }));
}

// G-CROSS-1077: std-reminder-scheduler's date rule is one predicate over the date field and constants, whatever the
// threshold branch says, because the row-free rule test decides the chain before the threshold branch compiles.
fn reminder_filter() -> Json {
    let date = |field: &str| json!(["object/get", "@entity", field]);
    let threshold = json!(["and", ["=", "@config.guardOp", "present"], [">", ["array/len", ["default", date("@config.guardField"), []]], 0]]);
    json!(["and",
        ["==", date("@config.markField"), null],
        ["or",
            ["and", ["=", "@config.rule", "threshold"], threshold],
            ["and", ["!=", "@config.rule", "threshold"],
                ["or",
                    ["and", ["=", "@config.direction", "future"], ["validate/required", date("@config.dateField")],
                        [">", date("@config.dateField"), "@now"], ["<", date("@config.dateField"), ["time/add", "@now", "@config.offsetHours", "hour"]]],
                    ["and", ["=", "@config.direction", "past"], ["validate/required", date("@config.dateField")],
                        ["<", date("@config.dateField"), ["time/subtract", "@now", "@config.offsetHours", "hour"]]]]]]])
}

fn reminder_ctx(rule: &str) -> BindingContext {
    orbital_core_eval::evaluator::BindingContextBuilder::new()
        .config(v(&json!({ "rule": rule, "direction": "future", "dateField": "dueAt", "markField": "remindedAt", "guardField": "items", "guardOp": "present", "offsetHours": 24 })))
        .now(1_700_000_000_000.0)
        .build()
}

#[test]
fn a_date_rule_reminder_filter_compiles_to_store_predicates() {
    let compiled = compile_predicate(&v(&reminder_filter()), &reminder_ctx("date"), PredicateRole::Filter, &|f| f == "dueAt");
    let shown = serde_json::to_value(compiled.expect("the date rule compiles")).unwrap().to_string();
    assert!(shown.contains("dueAt") && shown.contains("remindedAt") && !shown.contains("items"), "{shown}");
}

#[test]
fn control_a_threshold_rule_reminder_filter_still_falls_back() {
    assert!(compile_predicate(&v(&reminder_filter()), &reminder_ctx("threshold"), PredicateRole::Filter, &|_| false).is_err());
}

/// `(and (validate/required @entity.f) (> @entity.f constant))` compiled with no declared-required field.
fn guarded_ordering(constant: Json) -> Json {
    let filter = json!(["and", ["validate/required", "@entity.f"], [">", "@entity.f", constant]]);
    let compiled = compile_predicate(&v(&filter), &BindingContext::new(), PredicateRole::Filter, &|_| false)
        .expect("the guarded ordering compiles");
    norm(&serde_json::to_value(compiled).unwrap())
}

#[test]
fn an_ordering_against_a_number_makes_the_required_guard_a_null_check() {
    assert_eq!(
        guarded_ordering(json!(3)),
        norm(&json!({ "kind": "all", "of": [
            { "kind": "isNull", "field": "f", "isNull": false },
            { "kind": "compare", "field": "f", "op": ">", "value": 3 }
        ] }))
    );
}

#[test]
fn an_ordering_against_text_makes_the_required_guard_null_and_empty_checks() {
    assert_eq!(
        guarded_ordering(json!("m")),
        norm(&json!({ "kind": "all", "of": [
            { "kind": "all", "of": [
                { "kind": "isNull", "field": "f", "isNull": false },
                { "kind": "compare", "field": "f", "op": "!=", "value": "" }
            ] },
            { "kind": "compare", "field": "f", "op": ">", "value": "m" }
        ] }))
    );
}
