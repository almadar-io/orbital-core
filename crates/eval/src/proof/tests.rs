use orbital_core_base::json_value::from_json_value;
use super::*;
use std::sync::Arc;
use orbital_core_base::schema::types::{EntityRef, TraitReference};
use serde_json::{json, Value as J};

/// One orbital: entity `Order`, trait `Checkout -> Order` with the given transitions/ticks, and the given strict
/// spec expectations already merged onto it.
fn program(transitions: J, ticks: J, expects: J) -> OrbitalSchema {
    program_with("persistent", transitions, ticks, expects)
}

fn program_with(persistence: &str, transitions: J, ticks: J, expects: J) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Order", "collection": "orders", "persistence": persistence, "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "total", "type": "number", "required": true },
                { "name": "paid", "type": "number" },
                { "name": "note", "type": "string", "intrinsic": true },
                { "name": "status", "type": "enum", "values": ["open", "paid", "refunded"], "default": "open" }
            ] },
            "expects": expects,
            "traits": [{
                "name": "Checkout",
                "linkedEntity": "Order",
                "stateMachine": {
                    "states": [{ "name": "open", "isInitial": true }, { "name": "paid" }],
                    "events": [
                        { "key": "INIT", "name": "Init" },
                        { "key": "PAY", "name": "Pay", "payloadSchema": [
                            { "name": "amount", "type": "number", "required": true },
                            { "name": "status", "type": "string" },
                            { "name": "tip", "type": "number" }
                        ] },
                        { "key": "ADD", "name": "Add", "payloadSchema": [{ "name": "total", "type": "number", "required": true }] }
                    ],
                    "transitions": transitions
                },
                "ticks": ticks
            }],
            "pages": []
        }]
    }))
    .expect("fixture deserializes")
}

fn row_invariant(expr: J) -> J {
    json!([{ "kind": "entity", "name": "Order", "invariants": [expr], "strict": true }])
}

fn state_holds(state: &str, expr: J) -> J {
    json!([{ "kind": "state", "traitName": "Checkout", "state": state, "holds": expr, "strict": true }])
}

fn verdicts(schema: &OrbitalSchema) -> Vec<(String, Verdict)> {
    prove(schema)
        .into_iter()
        .map(|f| (f.site, f.verdict))
        .collect()
}

fn only(schema: &OrbitalSchema) -> Verdict {
    let v = verdicts(schema);
    assert_eq!(v.len(), 1, "{v:#?}");
    v.into_iter().next().unwrap().1
}

#[test]
fn no_propositions_owe_nothing() {
    let t = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": -1 }]] }]);
    assert!(prove(&program(t, J::Null, J::Null)).is_empty());
}

#[test]
fn record_contract_required_nullable_payload_does_not_prove_a_nonnull_invariant() {
    let transition = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    let invariant = row_invariant(json!(["!=", "@entity.total", null]));
    for (required, nullable, proved) in [
        (false, false, false),
        (true, false, true),
        (false, true, false),
        (true, true, false),
    ] {
        let mut wire =
            serde_json::to_value(program(transition.clone(), J::Null, invariant.clone()))
                .unwrap();
        wire["typeContractVersion"] = json!(1);
        wire["orbitals"][0]["entity"]["fields"][1]["nullable"] = json!(true);
        wire["orbitals"][0]["traits"][0]["stateMachine"]["events"][2]["payloadSchema"][0]
            ["nullable"] = json!(nullable);
        wire["orbitals"][0]["traits"][0]["stateMachine"]["events"][2]["payloadSchema"][0]
            ["required"] = json!(required);
        let schema: OrbitalSchema = from_json_value(&wire).unwrap();
        let verdict = only(&schema);
        if proved {
            assert_eq!(verdict, Verdict::Proved);
        } else if required {
            assert!(
                matches!(verdict, Verdict::Violated { .. }),
                "required nullable payload: {verdict:?}"
            );
        } else {
            assert!(
                !matches!(verdict, Verdict::Proved),
                "optional payload (nullable={nullable}): {verdict:?}"
            );
        }
    }
}

#[test]
fn record_contract_presence_proof_distinguishes_an_absent_field_from_present_null() {
    for (row, expected) in [(json!({"total": null}), true), (json!({}), false)] {
        let transition = json!([{ "from": "open", "to": "open", "event": "ADD",
            "effects": [["persist", "create", "Order", row]] }]);
        let mut wire = serde_json::to_value(program(
            transition,
            J::Null,
            row_invariant(json!(["object/has", "@entity", "total"])),
        ))
        .unwrap();
        wire["typeContractVersion"] = json!(1);
        wire["orbitals"][0]["entity"]["fields"][1]["required"] = json!(false);
        wire["orbitals"][0]["entity"]["fields"][1]["nullable"] = json!(true);
        let schema: OrbitalSchema = from_json_value(&wire).unwrap();
        let verdict = only(&schema);
        if expected {
            assert_eq!(verdict, Verdict::Proved, "present-null is present");
        } else {
            assert!(
                matches!(verdict, Verdict::Violated { .. }),
                "absent field: {verdict:?}"
            );
        }
    }
}

#[test]
fn a_create_is_proved_by_its_guard_and_refuted_without_it() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let guarded = json!([{ "from": "open", "to": "open", "event": "ADD", "guard": [">=", "@payload.total", 0],
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    assert_eq!(
        only(&program(guarded, J::Null, inv.clone())),
        Verdict::Proved
    );
    let bare = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    let Verdict::Violated { counterexample, .. } = only(&program(bare, J::Null, inv)) else {
        panic!()
    };
    assert!(
        counterexample["payload"]["total"].as_f64().unwrap() < 0.0,
        "{counterexample}"
    );
}

#[test]
fn a_violation_carries_the_reason_the_proposition_fails() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let bare = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    let Verdict::Violated { reason, .. } = only(&program(bare, J::Null, inv.clone())) else {
        panic!()
    };
    assert!(reason.contains("(>= @entity.total 0)"), "the reason names the proposition: {reason}");
    assert!(reason.contains("false on the counterexample"), "{reason}");
    let guarded = json!([{ "from": "open", "to": "open", "event": "ADD", "guard": [">=", "@payload.total", -5],
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    let Verdict::Violated { reason: guarded_reason, .. } = only(&program(guarded, J::Null, inv)) else {
        panic!()
    };
    assert!(guarded_reason.contains("1 condition"), "the conditions reaching the site are counted: {guarded_reason}");
    assert!(!reason.contains("condition"), "control: a site no guard reaches names no condition: {reason}");
}

#[test]
fn an_own_row_update_is_proved_from_the_old_row_and_its_guard() {
    let inv = row_invariant(json!(["<=", "@entity.paid", "@entity.total"]));
    let pay = |guard: Option<J>| {
        let mut t = json!({ "from": "open", "to": "paid", "event": "PAY",
            "effects": [["persist", "update", "Order", "@entity.id", { "paid": ["+", "@entity.paid", "@payload.amount"] }]] });
        if let Some(g) = guard {
            t["guard"] = g;
        }
        json!([t])
    };
    let ok = pay(Some(json!([
        "<=",
        ["+", "@entity.paid", "@payload.amount"],
        "@entity.total"
    ])));
    assert_eq!(only(&program(ok, J::Null, inv.clone())), Verdict::Proved);
    let Verdict::Violated { counterexample, .. } = only(&program(pay(None), J::Null, inv)) else {
        panic!()
    };
    let row = &counterexample["row"];
    let paid = row["paid"].as_f64().unwrap_or(0.0)
        + counterexample["payload"]["amount"].as_f64().unwrap();
    assert!(paid > row["total"].as_f64().unwrap(), "{counterexample}");
}

#[test]
fn an_upsert_owes_both_cases_and_delete_owes_nothing() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let t = json!([
        { "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "upsert", "Order", { "id": "x", "total": 5 }]] },
        { "from": "paid", "to": "paid", "event": "ADD", "effects": [["persist", "delete", "Order", "@entity.id"]] }
    ]);
    let v = verdicts(&program(t, J::Null, inv));
    assert_eq!(v.len(), 2, "{v:#?}");
    assert!(
        v.iter().all(|(_, verdict)| *verdict == Verdict::Proved),
        "{v:#?}"
    );
}

#[test]
fn a_batched_create_is_checked_like_a_single_one() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let t = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "batch", [["create", "Order", { "total": -3 }]]]] }]);
    assert!(matches!(
        only(&program(t, J::Null, inv)),
        Verdict::Violated { .. }
    ));
}

#[test]
fn an_intrinsic_field_is_never_stored() {
    let inv = row_invariant(json!(["=", "@entity.note", null]));
    let t = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", { "total": 1, "note": "hi" }]] }]);
    assert_eq!(only(&program(t, J::Null, inv)), Verdict::Proved);
}

// EXEC-PROVE-1: the kernel prover answers one finding per proposition it cannot show kept.
#[test]
fn an_undecidable_atom_is_unproved_and_named() {
    let inv = row_invariant(json!([">", ["math/floor", "@entity.status"], 0]));
    let t = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", { "total": 1, "status": "open" }]] }]);
    let Verdict::Unproved { reason, .. } = only(&program(t, J::Null, inv)) else {
        panic!()
    };
    assert!(reason.contains("math/floor"), "{reason}");
}

#[test]
fn a_state_invariant_follows_the_sets_into_the_state() {
    let holds = state_holds("paid", json!(["=", "@entity.status", "paid"]));
    let to_paid = |status: &str| json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.status", status]] }]);
    assert_eq!(
        only(&program(to_paid("paid"), J::Null, holds.clone())),
        Verdict::Proved
    );
    let Verdict::Violated { .. } = only(&program(to_paid("open"), J::Null, holds)) else {
        panic!()
    };
}

#[test]
fn a_transition_out_of_a_state_assumes_that_states_own_proposition() {
    let into = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.paid", ["+", "@entity.paid", 1]]] }]);
    let both = |source: J| {
        let mut all = state_holds("paid", json!([">=", "@entity.paid", 1]))
            .as_array()
            .unwrap()
            .clone();
        all.extend(source.as_array().unwrap().clone());
        J::Array(all)
    };
    let v = verdicts(&program(
        into.clone(),
        J::Null,
        both(state_holds("open", json!([">=", "@entity.paid", 0]))),
    ));
    let entry = v.iter().find(|(s, _)| s.contains("PAY")).unwrap();
    assert_eq!(entry.1, Verdict::Proved, "{v:#?}");
    let v = verdicts(&program(
        into,
        J::Null,
        state_holds("paid", json!([">=", "@entity.paid", 1])),
    ));
    assert!(
        matches!(
            v.iter().find(|(s, _)| s.contains("PAY")).unwrap().1,
            Verdict::Violated { .. }
        ),
        "{v:#?}"
    );
}

#[test]
fn a_guard_the_prover_cannot_model_never_makes_a_false_goal_proved() {
    let holds = state_holds("paid", json!(["=", "@entity.status", "paid"]));
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY", "guard": ["and", "@config.enabled", [">", ["array/len", "@payload.data"], 0]],
        "effects": [["set", "@entity.status", "open"]] }]);
    assert!(!matches!(
        only(&program(t, J::Null, holds)),
        Verdict::Proved
    ));
}

#[test]
fn max_min_and_nested_ifs_are_proved_only_when_exact() {
    let holds = state_holds("paid", json!([">=", "@entity.paid", 0]));
    let tick = |value: J| json!([{ "name": "drain", "interval": 1000, "appliesTo": ["paid"], "effects": [["set", "@entity.paid", value]] }]);
    let into = json!([{ "from": "open", "to": "paid", "event": "PAY", "guard": [">=", "@payload.amount", 0], "effects": [["set", "@entity.paid", "@payload.amount"]] }]);
    let floored = tick(json!(["math/max", 0, ["-", "@entity.paid", 1]]));
    let v = verdicts(&program(into.clone(), floored, holds.clone()));
    assert!(v.iter().all(|(_, x)| *x == Verdict::Proved), "{v:#?}");
    let unfloored = tick(json!(["-", "@entity.paid", 1]));
    let v = verdicts(&program(into.clone(), unfloored, holds.clone()));
    assert!(
        v.iter()
            .any(|(s, x)| s.contains("tick drain") && matches!(x, Verdict::Violated { .. })),
        "{v:#?}"
    );
    let nullable_operand = tick(json!(["math/max", 0, "@payload.missing"]));
    let v = verdicts(&program(into, nullable_operand, holds));
    assert!(
        v.iter()
            .any(|(s, x)| s.contains("tick drain") && matches!(x, Verdict::Unproved { .. })),
        "{v:#?}"
    );
}

#[test]
fn an_instant_is_never_proved_against_a_number() {
    let inv = row_invariant(json!([">", "@entity.paid", 0]));
    let stamp = |value: J| json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": 1, "paid": value }]] }]);
    for value in [json!(["time/now"]), json!("@now"), json!(["-", ["time/now"], 5])] {
        assert!(!matches!(
            only(&program(stamp(value), J::Null, inv.clone())),
            Verdict::Proved
        ));
    }
}

/// `program` with `Order.note` retyped as an instant, its ADD arm writing it.
fn instant_program(value: J, goal: J) -> OrbitalSchema {
    let t = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["set", "@entity.note", value]], "ensures": [goal] }]);
    let mut wire = serde_json::to_value(program(t, J::Null, J::Null)).unwrap();
    wire["orbitals"][0]["entity"]["fields"][3]["type"] = json!("instant");
    from_json_value(&wire).unwrap()
}

fn later() -> J {
    json!(["time/add", "@now", 1000, "ms"])
}

#[test]
fn a_shifted_instant_is_present_and_after_now() {
    for goal in [
        json!(["!=", "@entity.note", null]),
        json!([">", "@entity.note", "@now"]),
        json!(["<", ["time/now"], "@entity.note"]),
    ] {
        assert_eq!(only(&instant_program(later(), goal.clone())), Verdict::Proved, "{goal}");
    }
}

#[test]
fn control_a_shifted_instant_before_now_is_refuted() {
    let verdict = only(&instant_program(later(), json!(["<", "@entity.note", "@now"])));
    assert!(matches!(verdict, Verdict::Violated { .. }), "{verdict:?}");
}

#[test]
fn an_instant_compared_with_a_number_is_not_proved() {
    for goal in [
        json!([">", "@entity.note", 0]),
        json!(["!=", "@entity.note", 5]),
        json!([">", ["time/now"], "@entity.paid"]),
    ] {
        assert!(
            !matches!(only(&instant_program(later(), goal.clone())), Verdict::Proved),
            "{goal}"
        );
    }
}

#[test]
fn an_appended_array_is_exactly_one_longer() {
    let grown = |by: i64| {
        let ensures = json!([["=", ["array/len", "@entity.note"], ["+", ["array/len", "@fromEntity.note"], by]]]);
        program(
            json!([pay(json!([["set", "@entity.note", ["array/append", "@entity.note", "@payload.amount"]]]), ensures, None)]),
            J::Null,
            J::Null,
        )
    };
    assert_eq!(only(&grown(1)), Verdict::Proved);
    assert!(!matches!(only(&grown(2)), Verdict::Proved));
}

#[test]
fn a_payload_rows_invariant_is_stated_by_a_guard_and_never_assumed() {
    let arm = |guard: Option<J>| {
        let t = json!([pay(
            json!([["persist", "create", "Order", { "total": "@payload.row.total" }]]),
            json!([]),
            guard
        )]);
        let mut wire = serde_json::to_value(program(t, J::Null, row_invariant(json!([">=", "@entity.total", 0])))).unwrap();
        wire["orbitals"][0]["traits"][0]["stateMachine"]["events"][1]["payloadSchema"]
            .as_array_mut()
            .expect("PAY payload")
            .push(json!({ "name": "row", "type": "Order", "required": true }));
        from_json_value::<OrbitalSchema>(&wire).unwrap()
    };
    assert_eq!(only(&arm(Some(json!([">=", "@payload.row.total", 0])))), Verdict::Proved);
    assert!(!matches!(only(&arm(None)), Verdict::Proved));
}

#[test]
fn a_mapped_array_is_exactly_as_long_as_the_one_it_maps() {
    let kept = json!(["array/filter", "@entity.note", ["fn", "x", ["!=", "@x", null]]]);
    let copied = |wanted: J| {
        program(
            json!([pay(
                json!([["set", "@entity.note", ["array/map", "@entity.note", ["fn", "x", "@x"]]]]),
                json!([["=", ["array/len", "@entity.note"], wanted]]),
                None
            )]),
            J::Null,
            J::Null,
        )
    };
    assert_eq!(only(&copied(json!(["array/len", "@fromEntity.note"]))), Verdict::Proved);
    assert!(!matches!(only(&copied(json!(["array/len", kept]))), Verdict::Proved));
}

#[test]
fn a_pattern_guard_is_an_unknown_precondition_of_its_arm() {
    let guard = json!(["validate/pattern", "@payload.status", "^[a-z]+$"]);
    let arm = |goal: J| {
        program(
            json!([pay(json!([["set", "@entity.paid", 1]]), json!([goal]), Some(guard.clone()))]),
            J::Null,
            J::Null,
        )
    };
    assert_eq!(only(&arm(json!(["=", "@entity.paid", 1]))), Verdict::Proved);
    assert!(!matches!(only(&arm(json!(["=", "@entity.paid", 2]))), Verdict::Proved));
}

#[test]
fn an_array_length_is_a_non_negative_number() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let create = |total: J| json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": total }]] }]);
    assert_eq!(
        only(&program(
            create(json!(["array/len", "@payload.rows"])),
            J::Null,
            inv.clone()
        )),
        Verdict::Proved
    );
    assert_eq!(
        only(&program(
            create(json!(["default", ["array/len", "@payload.rows"], 0])),
            J::Null,
            inv.clone()
        )),
        Verdict::Proved
    );
    assert!(!matches!(
        only(&program(
            create(json!(["-", ["array/len", "@payload.rows"], 1])),
            J::Null,
            inv
        )),
        Verdict::Proved
    ));
}

#[test]
fn a_declared_non_negative_operator_result_is_a_non_negative_number() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let create = |total: J| json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": total }]] }]);
    for call in [
        json!(["str/len", "@payload.name"]),
        json!(["array/count", "@payload.rows", ["fn", ["r"], true]]),
    ] {
        assert_eq!(
            only(&program(create(call.clone()), J::Null, inv.clone())),
            Verdict::Proved,
            "{call}"
        );
        assert!(
            !matches!(
                only(&program(create(json!(["-", call, 1])), J::Null, inv.clone())),
                Verdict::Proved
            ),
            "control: one less than a length can be negative"
        );
    }
}

#[test]
fn a_merged_payload_record_is_its_literal_keys_over_the_record() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let create = |over: J| {
        json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", ["object/merge", "@payload", over]]] }])
    };
    assert_eq!(
        only(&program(
            create(json!({ "total": 5 })),
            J::Null,
            inv.clone()
        )),
        Verdict::Proved
    );
    assert!(
        matches!(
            only(&program(create(json!({ "paid": 0 })), J::Null, inv)),
            Verdict::Violated { .. }
        ),
        "control: the record's own total is unconstrained"
    );
}

#[test]
fn a_branching_effect_is_split_per_branch() {
    let holds = state_holds("paid", json!(["=", "@entity.status", "paid"]));
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [
        ["if", [">", "@payload.amount", 0], ["set", "@entity.status", "paid"], ["set", "@entity.status", "refunded"]]
    ] }]);
    let v = verdicts(&program(t.clone(), J::Null, holds.clone()));
    assert_eq!(v.len(), 2, "{v:#?}");
    assert_eq!(
        v.iter()
            .filter(|(_, x)| matches!(x, Verdict::Violated { .. }))
            .count(),
        1,
        "{v:#?}"
    );
    let guarded = json!([{ "from": "open", "to": "paid", "event": "PAY", "guard": [">", "@payload.amount", 0], "effects": t[0]["effects"] }]);
    let v = verdicts(&program(guarded, J::Null, holds));
    assert!(v.iter().all(|(_, x)| *x == Verdict::Proved), "{v:#?}");
}

#[test]
fn a_tick_in_the_state_must_preserve_it() {
    let holds = state_holds("paid", json!([">=", "@entity.paid", 0]));
    let ticks = |delta: f64| {
        json!([{ "name": "accrue", "interval": 1000, "appliesTo": ["paid"],
        "effects": [["set", "@entity.paid", ["+", "@entity.paid", delta]]] }])
    };
    let into = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.paid", "@payload.amount"]], "guard": [">=", "@payload.amount", 0] }]);
    let v = verdicts(&program(into.clone(), ticks(1.0), holds.clone()));
    assert!(v.iter().all(|(_, x)| *x == Verdict::Proved), "{v:#?}");
    let v = verdicts(&program(into, ticks(-1.0), holds));
    assert!(
        v.iter()
            .any(|(s, x)| s.contains("tick accrue") && matches!(x, Verdict::Violated { .. })),
        "{v:#?}"
    );
}

#[test]
fn an_initial_state_owes_its_defaults() {
    let holds = |expr: J| state_holds("open", expr);
    let v = verdicts(&program(
        json!([]),
        J::Null,
        holds(json!(["=", "@entity.status", "open"])),
    ));
    let defaults = v.iter().find(|(s, _)| s.contains("defaults")).unwrap();
    assert_eq!(defaults.1, Verdict::Proved);
    let v = verdicts(&program(
        json!([]),
        J::Null,
        holds(json!(["=", "@entity.status", "paid"])),
    ));
    assert!(
        matches!(
            v.iter().find(|(s, _)| s.contains("defaults")).unwrap().1,
            Verdict::Violated { .. }
        ),
        "{v:#?}"
    );
}

// G-ORBITAL-CORE-019: a `set` of a binding that reads nothing stores null, so an optional binding is its value or null.
#[test]
fn a_set_from_an_optional_binding_is_its_value_or_null() {
    let holds = state_holds("paid", json!(["!=", "@entity.status", "refunded"]));
    let optional = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.status", "@payload.status"]] }]);
    assert!(
        matches!(
            only(&program(optional, J::Null, holds.clone())),
            Verdict::Violated { .. }
        ),
        "the payload may carry `refunded`"
    );
    let required = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.paid", "@payload.amount"], ["set", "@entity.status", "paid"]] }]);
    assert_eq!(only(&program(required, J::Null, holds)), Verdict::Proved);
}

#[test]
fn an_equality_over_a_set_from_an_optional_binding_is_proved() {
    let holds = state_holds("paid", json!(["=", "@entity.status", "@payload.status"]));
    let optional = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.status", "@payload.status"]] }]);
    assert_eq!(only(&program(optional, J::Null, holds)), Verdict::Proved);
    let ensures = json!([["=", "@entity.paid", "@payload.tip"]]);
    let t = json!([pay(
        json!([["set", "@entity.paid", "@payload.tip"]]),
        ensures,
        None
    )]);
    assert_eq!(only(&program(t, J::Null, J::Null)), Verdict::Proved);
    let signed = json!([pay(
        json!([["set", "@entity.paid", "@payload.tip"]]),
        json!([[">=", "@entity.paid", 0]]),
        None
    )]);
    assert!(
        matches!(
            only(&program(signed, J::Null, J::Null)),
            Verdict::Violated { .. }
        ),
        "control: an optional tip may be negative"
    );
}

#[test]
fn a_payload_read_in_a_guard_and_a_holds_is_proved_and_its_control_refuted() {
    let holds = state_holds("open", json!(["<", "@entity.paid", "@entity.total"]));
    let raise = |guard: Option<J>| {
        let mut t = json!({ "from": "open", "to": "open", "event": "ADD", "effects": [["set", "@entity.total", "@payload.total"]] });
        if let Some(g) = guard {
            t["guard"] = g;
        }
        json!([t])
    };
    let v = verdicts(&program(
        raise(Some(json!(["<", "@entity.paid", "@payload.total"]))),
        J::Null,
        holds.clone(),
    ));
    assert!(
        v.iter()
            .filter(|(s, _)| s.contains("ADD"))
            .all(|(_, x)| *x == Verdict::Proved),
        "{v:#?}"
    );
    let v = verdicts(&program(raise(None), J::Null, holds));
    assert!(
        v.iter()
            .any(|(s, x)| s.contains("ADD") && matches!(x, Verdict::Violated { .. })),
        "control: without the guard the new total may sit below paid {v:#?}"
    );
}

#[test]
fn an_entity_read_inside_a_set_is_the_pre_state_value() {
    let copy = json!([["set", "@entity.paid", "@entity.total"]]);
    let t = json!([pay(
        copy.clone(),
        json!([["=", "@entity.paid", "@entity.total"]]),
        None
    )]);
    assert_eq!(only(&program(t, J::Null, J::Null)), Verdict::Proved);
    let t = json!([pay(
        copy.clone(),
        json!([["=", "@entity.paid", "@fromEntity.total"]]),
        None
    )]);
    assert_eq!(only(&program(t, J::Null, J::Null)), Verdict::Proved);
    let t = json!([pay(
        copy,
        json!([["=", "@entity.paid", "@fromEntity.paid"]]),
        None
    )]);
    assert!(
        matches!(
            only(&program(t, J::Null, J::Null)),
            Verdict::Violated { .. }
        ),
        "control: the old paid is gone"
    );
    let reset = json!([
        ["set", "@entity.total", 0],
        ["set", "@entity.paid", "@entity.total"]
    ]);
    let t = json!([pay(reset, json!([["=", "@entity.paid", 0]]), None)]);
    assert_eq!(
        only(&program(t, J::Null, J::Null)),
        Verdict::Proved,
        "a later set reads the earlier one"
    );
}

/// The fixture with `Checkout`'s config knobs set to the given fields.
fn configured(transitions: J, knobs: J) -> OrbitalSchema {
    use orbital_core_base::schema::types::ConfigField;
    let mut schema = program(transitions, J::Null, J::Null);
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let td = std::sync::Arc::make_mut(td);
    let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&knobs).unwrap();
    td.config = Some(knobs);
    schema
}

#[test]
fn a_config_knob_is_the_runs_constant() {
    let knobs = json!({ "cap": { "type": "number", "default": 10 }, "on": { "type": "boolean", "default": true } });
    let capped = |effects: J| {
        json!([pay(
            effects,
            json!([["<=", "@entity.paid", "@config.cap"]]),
            None
        )])
    };
    assert_eq!(
        only(&configured(
            capped(json!([["set", "@entity.paid", "@config.cap"]])),
            knobs.clone()
        )),
        Verdict::Proved
    );
    assert!(
        matches!(
            only(&configured(
                capped(json!([["set", "@entity.paid", ["+", "@config.cap", 1]]])),
                knobs.clone()
            )),
            Verdict::Violated { .. }
        ),
        "control: one past the cap"
    );
    let guarded = json!([pay(
        json!([["set", "@entity.paid", ["+", "@entity.paid", 1]]]),
        json!([["<", "@fromEntity.paid", "@config.cap"]]),
        Some(json!(["<", "@entity.paid", "@config.cap"]))
    )]);
    assert_eq!(
        only(&configured(guarded, knobs)),
        Verdict::Proved,
        "a guard reads the knob"
    );
}

#[test]
fn a_count_gated_by_a_config_flag_is_proved_for_both_flags() {
    let count = json!([[
        "when",
        "@config.on",
        ["set", "@entity.paid", ["+", "@entity.paid", 1]]
    ]]);
    let either = json!([[
        "if",
        "@config.on",
        ["=", "@entity.paid", ["+", "@fromEntity.paid", 1]],
        ["=", "@entity.paid", "@fromEntity.paid"]
    ]]);
    let grows = json!([["=", "@entity.paid", ["+", "@fromEntity.paid", 1]]]);
    let flag = |on: bool| json!({ "on": { "type": "boolean", "default": on } });
    let proved = |s: &OrbitalSchema| verdicts(s).iter().all(|(_, v)| *v == Verdict::Proved);
    for on in [true, false] {
        assert!(
            proved(&configured(
                json!([pay(count.clone(), either.clone(), None)]),
                flag(on)
            )),
            "on = {on}"
        );
    }
    let v = verdicts(&configured(json!([pay(count.clone(), grows.clone(), None)]), flag(true)));
    assert!(
        v.iter().any(|(_, x)| matches!(x, Verdict::Violated { .. })),
        "the knob ranges over every value, so a flag that may be off does not always count {v:#?}"
    );
    let v = verdicts(&configured(json!([pay(count, grows, None)]), flag(false)));
    assert!(
        v.iter().any(|(_, x)| matches!(x, Verdict::Violated { .. })),
        "control: a disabled flag counts nothing {v:#?}"
    );
}

#[test]
fn a_config_knob_ranges_over_every_value_of_its_type() {
    let ensures = json!([["=", "@entity.paid", "@config.cap"]]);
    let t = json!([pay(
        json!([["set", "@entity.paid", 3]]),
        ensures.clone(),
        None
    )]);
    let bound = json!({ "cap": { "type": "number", "default": "@user.cap" } });
    assert!(
        matches!(
            only(&configured(t.clone(), bound)),
            Verdict::Violated { .. }
        ),
        "a viewer-bound knob is free"
    );
    let unset = json!({ "cap": { "type": "number" } });
    assert!(
        matches!(
            only(&configured(t, unset.clone())),
            Verdict::Violated { .. }
        ),
        "an unset knob reads null"
    );
    let t = json!([pay(
        json!([["set", "@entity.paid", "@config.cap"]]),
        json!([["=", "@entity.paid", null]]),
        None
    )]);
    assert!(
        !matches!(only(&configured(t, unset)), Verdict::Proved),
        "an unset knob may still be given any value of its type"
    );
}

#[test]
fn a_built_batch_that_never_writes_the_entity_owes_its_invariant_nothing() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let elsewhere = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "batch",
        ["array/concat", [["create", "Ledger", { "n": 1 }]], ["array/map", "@entity.items", ["fn", "i", ["update", "Ledger", "@i.id", { "n": 2 }]]]]]] }]);
    assert!(
        prove(&program(elsewhere, J::Null, inv.clone())).is_empty(),
        "the batch writes only Ledger"
    );
    let here = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "batch",
        ["array/map", "@entity.items", ["fn", "i", ["update", "Order", "@i.id", { "total": "@i.total" }]]]]] }]);
    assert!(
        prove(&program(here, J::Null, inv.clone()))
            .iter()
            .all(|f| matches!(f.verdict, Verdict::Unproved { .. })),
        "it writes Order with data the prover cannot follow"
    );
    let opaque = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "batch", "@payload.ops"]] }]);
    assert!(
        matches!(
            only(&program(opaque.clone(), J::Null, inv)),
            Verdict::Violated { .. }
        ),
        "control: a batch it cannot follow may write any row of the declared shape"
    );
    let shaped = row_invariant(json!(["!=", "@entity.status", "archived"]));
    assert_eq!(
        only(&program(opaque, J::Null, shaped)),
        Verdict::Proved,
        "an invariant the declared enum already guarantees holds for any row"
    );
}

#[test]
fn another_traits_write_is_unproved_not_violated() {
    let mut schema = program(
        json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.status", "paid"]] }]),
        J::Null,
        state_holds("paid", json!([">=", "@entity.total", 0])),
    );
    let refund: orbital_core_base::schema::types::TraitDefinition = from_json_value(&json!({
        "name": "Refund", "linkedEntity": "Order",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "REFUND", "name": "Refund" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "REFUND",
                "effects": [["persist", "update", "Order", "@entity.id", { "total": -1 }]] }] }
    }))
    .unwrap();
    schema.orbitals[0]
        .traits
        .push(orbital_core_base::schema::types::TraitReference::Inline(
            Arc::new(refund),
        ));
    let v = verdicts(&schema);
    let foreign = v
        .iter()
        .find(|(s, _)| s.contains("Refund"))
        .expect("foreign obligation");
    let Verdict::Unproved {
        counterexample: Some(_),
        ..
    } = &foreign.1
    else {
        panic!("{v:#?}")
    };
}

#[test]
fn a_config_bound_target_is_resolved_and_an_unknown_one_is_unproved() {
    use orbital_core_base::schema::types::{ConfigField, TraitReference};
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let with_target = |default: J, effects: J| {
        let mut schema = program(
            json!([{ "from": "open", "to": "open", "event": "ADD", "effects": effects }]),
            J::Null,
            inv.clone(),
        );
        if let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] {
            let td = std::sync::Arc::make_mut(td);
            let field: ConfigField =
                from_json_value(&json!({ "type": "entity", "default": default }))
                    .unwrap();
            td.config = Some(<orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
                "target".to_string(),
                field,
            )]));
        }
        schema
    };
    let create = json!([["persist", "create", "@config.target", { "total": -1 }]]);
    assert!(matches!(
        only(&with_target(json!("Order"), create.clone())),
        Verdict::Violated { .. }
    ));
    let dynamic = with_target(json!("@config.elsewhere"), create);
    let found = prove(&dynamic);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(matches!(found[0].verdict, Verdict::Violated { .. }), "{found:#?}");
    assert!(
        found[0].site.contains("Order row through a target chosen at run time"),
        "{}",
        found[0].site
    );
    let guarded = json!([["persist", "create", "@config.target", { "total": 1 }]]);
    assert!(
        matches!(
            only(&with_target(json!("@config.elsewhere"), guarded)),
            Verdict::Violated { .. }
        ),
        "the row is free, whatever the literal the seed writes"
    );
    let computed = json!([["persist", "batch", ["array/concat", "@payload.ops", []]]]);
    assert!(matches!(
        only(&with_target(json!("Order"), computed)),
        Verdict::Violated { .. }
    ));
    let other = json!([["persist", "create", "@config.target", { "total": -1 }]]);
    assert!(
        prove(&with_target(json!("Invoice"), other)).is_empty(),
        "control: a resolved target that is another entity owes nothing"
    );
}

/// Soundness against the evaluator: every implication the solver proves holds on seeded random ground values
/// (nulls included), evaluated by the real evaluator.
#[test]
fn every_proved_implication_holds_in_the_evaluator() {
    use super::decide::{decide, Model, ModelValue, Outcome};
    use super::formula::{Formula, Sort, Translator, VarInfo, Vars};
    use super::rat::Rat;
    use orbital_core_base::schema::sexpr::SExpression;
    let var = |sort: Sort, nullable: bool| VarInfo { sort, nullable };
    let status = Sort::Str(Some(vec!["open".into(), "paid".into()]));
    let vars: Vars = [
        ("@entity.a".to_string(), var(Sort::Num, true)),
        ("@entity.b".to_string(), var(Sort::Num, false)),
        ("@payload.c".to_string(), var(Sort::Num, true)),
        ("@entity.s".to_string(), var(status, true)),
        ("@entity.t".to_string(), var(Sort::Str(None), true)),
        ("@entity.f".to_string(), var(Sort::Bool, true)),
    ]
    .into_iter()
    .collect();
    let cases: Vec<(J, J)> = vec![
        (
            json!(["<=", "@entity.a", "@entity.b"]),
            json!(["<=", ["-", "@entity.a", 1], "@entity.b"]),
        ),
        (
            json!([
                "and",
                ["<=", ["+", "@entity.a", "@payload.c"], "@entity.b"],
                [">=", "@payload.c", 0]
            ]),
            json!(["<=", "@entity.a", "@entity.b"]),
        ),
        (
            json!(["=", "@entity.a", null]),
            json!([">=", "@entity.a", 0]),
        ),
        (
            json!(["=", "@entity.a", null]),
            json!(["!=", "@entity.a", 0]),
        ),
        (
            json!(["!=", "@entity.s", "open"]),
            json!(["or", ["=", "@entity.s", "paid"], ["=", "@entity.s", null]]),
        ),
        (
            json!(["=", "@entity.t", "@entity.s"]),
            json!(["or", ["=", "@entity.t", null], ["!=", "@entity.t", "x"]]),
        ),
        (json!("@entity.f"), json!(["=", "@entity.f", true])),
        (
            json!(["not", "@entity.f"]),
            json!(["or", ["=", "@entity.f", false], ["=", "@entity.f", null]]),
        ),
        (
            json!(["and", [">", "@entity.a", 1], ["<", "@entity.a", 3]]),
            json!(["!=", ["*", 2, "@entity.a"], 7]),
        ),
        (
            json!([
                "if",
                [">", "@payload.c", 0],
                ["=", "@entity.b", 1],
                ["=", "@entity.b", 2]
            ]),
            json!(["and", [">=", "@entity.b", 1], ["<=", "@entity.b", 2]]),
        ),
        (
            json!(["let", [["d", ["+", "@entity.b", 2]]], [">", "@d", 4]]),
            json!([">", "@entity.b", 2]),
        ),
        (
            json!(true),
            json!([">=", ["if", [">", "@entity.a", 0], "@entity.a", 0], 0]),
        ),
        (
            json!([">", "@entity.b", 0]),
            json!(["=", ["if", [">", "@entity.b", 0], "x", "y"], "x"]),
        ),
        (
            json!([">=", "@entity.a", 0]),
            json!([">=", ["default", "@entity.a", 7], 0]),
        ),
        (
            json!(true),
            json!([">=", ["math/max", 0, ["-", "@entity.b", 100]], 0]),
        ),
        (json!(true), json!(["<=", ["math/min", 5, "@entity.b"], 5])),
        (
            json!(true),
            json!([">=", ["math/abs", ["-", "@entity.b", 3]], 0]),
        ),
        (
            json!([">", "@entity.b", 3]),
            json!([
                "=",
                ["math/abs", ["-", "@entity.b", 3]],
                ["-", "@entity.b", 3]
            ]),
        ),
        (
            json!([">", "@entity.b", 2]),
            json!([">=", ["math/max", "@entity.b", 3], 3]),
        ),
        (
            json!(true),
            json!([
                "<=",
                [
                    "+",
                    ["if", [">", "@entity.b", 0], 1, 0],
                    ["if", ["<", "@entity.b", 5], 1, 0]
                ],
                2
            ]),
        ),
        (
            json!(["and", [">", "@entity.b", 0], ["<", "@entity.b", 5]]),
            json!([
                "=",
                [
                    "+",
                    ["if", [">", "@entity.b", 0], 1, 0],
                    ["if", ["<", "@entity.b", 5], 1, 0]
                ],
                2
            ]),
        ),
    ];
    let mut seed: u64 = 0x5eed;
    let mut next = |n: usize| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 33) as usize) % n
    };
    let nums = [
        None,
        Some(-2.0),
        Some(-1.0),
        Some(0.0),
        Some(0.5),
        Some(1.0),
        Some(2.0),
        Some(3.0),
        Some(3.5),
        Some(4.0),
        Some(5.0),
    ];
    let strs = [None, Some("open"), Some("paid"), Some("x"), Some("")];
    let bools = [None, Some(true), Some(false)];
    for (assume, goal) in cases {
        let (assume, goal): (SExpression, SExpression) = (
            from_json_value(&assume).unwrap(),
            from_json_value(&goal).unwrap(),
        );
        let mut t = Translator::new(&vars);
        let f = Formula::and(vec![
            t.truthy(&assume).unwrap(),
            t.falsy(&goal).unwrap(),
        ]);
        assert_eq!(
            decide(&f, &vars),
            Outcome::Unsat,
            "{assume:?} => {goal:?} should be proved"
        );
        for _ in 0..2000 {
            let mut model = Model::default();
            for (name, info) in &vars {
                let value = match &info.sort {
                    Sort::Num => match nums[next(nums.len())] {
                        Some(n) => ModelValue::Num(Rat::from_f64(n).unwrap()),
                        None if info.nullable => ModelValue::Null,
                        None => ModelValue::Num(Rat::ZERO),
                    },
                    Sort::Str(domain) => match strs[next(strs.len())] {
                        Some(v) if domain.as_ref().is_none_or(|d| d.iter().any(|x| x == v)) => {
                            ModelValue::Str(v.to_string())
                        }
                        _ if info.nullable => ModelValue::Null,
                        _ => ModelValue::Str("open".to_string()),
                    },
                    Sort::Instant => ModelValue::Instant(Rat::ZERO),
                    Sort::Bool => match bools[next(bools.len())] {
                        Some(b) => ModelValue::Bool(b),
                        None => ModelValue::Null,
                    },
                };
                model.values.insert(name.clone(), value);
            }
            assert!(
                !confirm::confirms(&model, std::slice::from_ref(&assume), &goal),
                "unsound: {assume:?} => {goal:?} fails on {model:?}"
            );
        }
    }
}

/// The findings of one proposition kind only.
fn of_kind(schema: &OrbitalSchema, transition: bool) -> Vec<(String, Verdict)> {
    prove(schema)
        .into_iter()
        .filter(|f| matches!(f.proposition, Proposition::Transition { .. }) == transition)
        .map(|f| (f.site, f.verdict))
        .collect()
}

fn pay(effects: J, ensures: J, guard: Option<J>) -> J {
    let mut t = json!({ "from": "open", "to": "paid", "event": "PAY", "effects": effects, "ensures": ensures });
    if let Some(g) = guard {
        t["guard"] = g;
    }
    t
}

#[test]
fn an_ensures_relating_the_new_row_to_the_old_one_is_proved() {
    let ensures = json!([[
        "=",
        "@entity.paid",
        ["+", "@fromEntity.paid", "@payload.amount"]
    ]]);
    let t = json!([pay(
        json!([[
            "set",
            "@entity.paid",
            ["+", "@entity.paid", "@payload.amount"]
        ]]),
        ensures,
        None
    )]);
    assert_eq!(only(&program(t, J::Null, J::Null)), Verdict::Proved);
}

#[test]
fn an_off_by_one_write_breaks_the_ensures_with_a_confirmed_counterexample() {
    let ensures = json!([[
        "=",
        "@entity.paid",
        ["+", "@fromEntity.paid", "@payload.amount"]
    ]]);
    let t = json!([pay(
        json!([[
            "set",
            "@entity.paid",
            ["+", ["+", "@entity.paid", "@payload.amount"], 1]
        ]]),
        ensures,
        None
    )]);
    // `x + 1 = x` fails for every input, so any row is a counterexample.
    assert!(matches!(
        only(&program(t, J::Null, J::Null)),
        Verdict::Violated { .. }
    ));
}

#[test]
fn a_nullable_ensures_is_proved_by_a_presence_guard_and_refuted_only_by_present_values() {
    let ensures = json!([[">=", "@entity.paid", 0]]);
    let keep = json!([["set", "@entity.status", "paid"]]);
    let guarded = pay(
        keep.clone(),
        ensures.clone(),
        Some(json!([">=", "@entity.paid", 0])),
    );
    assert_eq!(
        only(&program(json!([guarded]), J::Null, J::Null)),
        Verdict::Proved
    );
    let bare = json!([pay(keep.clone(), ensures.clone(), None)]);
    let Verdict::Violated { counterexample, .. } = only(&program(bare, J::Null, J::Null)) else {
        panic!("without the guard a negative paid breaks the ensures")
    };
    let paids: Vec<&J> = counterexample
        .as_object()
        .unwrap()
        .values()
        .filter_map(|root| root.get("paid"))
        .collect();
    assert!(
        !paids.is_empty() && paids.iter().all(|p| p.as_f64().is_some_and(|n| n < 0.0)),
        "a null paid raises instead of violating: {counterexample}"
    );
    let null_only = pay(keep, ensures, Some(json!(["=", "@entity.paid", null])));
    assert_eq!(
        only(&program(json!([null_only]), J::Null, J::Null)),
        Verdict::Proved,
        "an ordering over a null raises: the ensures never evaluates to false"
    );
}

fn restated(set: J, ensures_value: J) -> OrbitalSchema {
    let t = json!([pay(
        json!([["set", "@entity.paid", set]]),
        json!([["=", "@entity.paid", ensures_value]]),
        None
    )]);
    program(t, J::Null, J::Null)
}

#[test]
fn an_ensures_restating_a_set_stamped_term_outside_the_fragment_is_proved() {
    let term = json!(["time/add", "@now", 60000, "ms"]);
    assert_eq!(only(&restated(term.clone(), term)), Verdict::Proved);
}

#[test]
fn restating_a_different_stamped_term_is_not_proved() {
    let set = json!(["time/add", "@now", 60000, "ms"]);
    let other = json!(["time/add", "@now", 1, "ms"]);
    assert!(!matches!(only(&restated(set, other)), Verdict::Proved));
}

#[test]
fn restating_a_term_that_draws_randomness_is_not_proved() {
    for term in [
        json!(["prob/uniform", 0, 1]),
        json!(["math/random"]),
        json!(["+", 1, ["math/randomInt", 0, 9]]),
    ] {
        assert!(
            !matches!(only(&restated(term.clone(), term.clone())), Verdict::Proved),
            "{term}"
        );
    }
}

#[test]
fn restating_a_term_the_transition_did_not_set_keeps_its_verdict() {
    let term = json!(["math/floor", "@entity.paid"]);
    let t = json!([pay(
        json!([["set", "@entity.total", 1]]),
        json!([["=", term.clone(), term]]),
        None
    )]);
    assert!(!matches!(
        only(&program(t, J::Null, J::Null)),
        Verdict::Proved
    ));
}

#[test]
fn only_entropy_operators_are_marked_as_drawing_it_in_the_operator_table() {
    use orbital_core_base::language::registry::try_get_operator;
    for name in ["prob/flip", "prob/seed", "prob/posterior", "math/random", "math/randomInt", "array/shuffle"] {
        assert!(try_get_operator(name).expect(name).draws_entropy, "{name}");
    }
    for name in ["time/add", "time/now", "+", "if", "math/abs", "array/sort"] {
        assert!(!try_get_operator(name).expect(name).draws_entropy, "{name}");
    }
}

#[test]
fn a_set_in_one_branch_proves_the_restatement_only_on_that_branch() {
    let term = json!(["time/add", "@now", 60000, "ms"]);
    let t = json!([pay(
        json!([["if", ["=", "@payload.amount", 1], ["set", "@entity.paid", term.clone()]]]),
        json!([["=", "@entity.paid", term]]),
        None
    )]);
    let all = verdicts(&program(t, J::Null, J::Null));
    assert_eq!(all.len(), 2, "{all:#?}");
    assert!(all.iter().any(|(_, v)| *v == Verdict::Proved), "{all:#?}");
    assert!(all.iter().any(|(_, v)| *v != Verdict::Proved), "the branch that skips the set: {all:#?}");
}

#[test]
fn an_opaque_write_leaves_the_ensures_unproved_never_passed() {
    let ensures = json!([[">=", "@entity.paid", 0]]);
    let t = json!([pay(
        json!([["set", "@entity.paid", ["math/floor", "@payload.status"]]]),
        ensures,
        None
    )]);
    let Verdict::Unproved { reason, .. } = only(&program(t, J::Null, J::Null)) else {
        panic!()
    };
    assert!(reason.contains("math/floor"), "{reason}");
}

#[test]
fn an_own_row_update_is_what_the_ensures_reads_and_its_control_fails() {
    let write = json!([["persist", "update", "Order", "@entity.id", { "paid": ["+", "@entity.paid", "@payload.amount"] }]]);
    let grows = json!([[
        "=",
        "@entity.paid",
        ["+", "@fromEntity.paid", "@payload.amount"]
    ]]);
    assert_eq!(
        only(&program(
            json!([pay(write.clone(), grows, None)]),
            J::Null,
            J::Null
        )),
        Verdict::Proved
    );
    let unchanged = json!([["=", "@entity.paid", "@fromEntity.paid"]]);
    assert!(matches!(
        only(&program(
            json!([pay(write, unchanged, None)]),
            J::Null,
            J::Null
        )),
        Verdict::Violated { .. }
    ));
}

#[test]
fn the_ensures_assumes_the_guard_and_the_source_states_holds() {
    let ensures = json!([[">=", "@entity.paid", 0]]);
    let spend = json!([[
        "set",
        "@entity.paid",
        ["+", "@entity.paid", "@payload.amount"]
    ]]);
    let guard = json!([">=", "@payload.amount", 0]);
    let mut schema = program(
        json!([pay(spend.clone(), ensures.clone(), Some(guard.clone()))]),
        J::Null,
        J::Null,
    );
    assert!(
        matches!(of_kind(&schema, true)[..], [(_, Verdict::Violated { .. })]),
        "without the source state's @holds the old row may be negative"
    );
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let td = std::sync::Arc::make_mut(td);
    td.state_machine.states[0].holds =
        Some(from_json_value(&json!([">=", "@entity.paid", 0])).unwrap());
    assert_eq!(
        of_kind(&schema, true),
        vec![(of_kind(&schema, true)[0].0.clone(), Verdict::Proved)]
    );
    let unguarded = program(json!([pay(spend, ensures, None)]), J::Null, J::Null);
    assert!(
        matches!(
            of_kind(&unguarded, true)[..],
            [(_, Verdict::Violated { .. })]
        ),
        "control: the guard is what keeps it"
    );
}

#[test]
fn a_spec_ensures_and_the_same_body_ensures_owe_one_obligation() {
    let ensures = json!([[
        "=",
        "@entity.paid",
        ["+", "@fromEntity.paid", "@payload.amount"]
    ]]);
    let spec = json!([{ "kind": "transition", "traitName": "Checkout", "from": "open", "event": "PAY", "to": "paid", "ensures": ensures, "strict": true }]);
    let t = json!([pay(
        json!([[
            "set",
            "@entity.paid",
            ["+", "@entity.paid", "@payload.amount"]
        ]]),
        ensures,
        None
    )]);
    assert_eq!(only(&program(t, J::Null, spec.clone())), Verdict::Proved);
    let bare = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.paid", 0]] }]);
    assert!(
        matches!(
            only(&program(bare, J::Null, spec)),
            Verdict::Violated { .. }
        ),
        "a spec ensures binds a body without one"
    );
}

#[test]
fn a_body_invariant_and_a_body_holds_are_owed_like_spec_ones() {
    let t = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    let mut schema = program(t, J::Null, J::Null);
    let EntityRef::Inline(def) = &mut schema.orbitals[0].entity else {
        panic!()
    };
    def.invariants = Some(vec![from_json_value(&json!([
        ">=",
        "@entity.total",
        0
    ]))
    .unwrap()]);
    assert!(matches!(only(&schema), Verdict::Violated { .. }));
    let control = program(
        json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]),
        J::Null,
        J::Null,
    );
    assert!(
        prove(&control).is_empty(),
        "control: no proposition, no obligation"
    );
}

#[test]
fn a_transition_that_does_not_carry_the_ensures_owes_nothing() {
    let ensures = json!([["=", "@entity.paid", 0]]);
    let t = json!([
        pay(json!([["set", "@entity.paid", 0]]), ensures, None),
        { "from": "open", "to": "open", "event": "ADD", "effects": [["set", "@entity.paid", 7]] }
    ]);
    let v = verdicts(&program(t, J::Null, J::Null));
    assert_eq!(v.len(), 1, "{v:#?}");
    assert!(v[0].0.contains("PAY"), "{v:#?}");
}

// G-ORB-535: std-lifecycle's two `ScanRecordsLoaded` arms share from/event/to; under `action: delete` the status arm's
// `@ensures` was checked against the live delete arm.
#[test]
fn an_arms_ensures_binds_that_arm_not_a_sibling_sharing_its_event() {
    let action = json!({ "action": { "type": "string", "default": "delete" } });
    let status_arm = pay(
        json!([["set", "@entity.paid", 3]]),
        json!([["=", "@entity.paid", 3]]),
        Some(json!(["=", "@config.action", "status"])),
    );
    let mut delete_arm = pay(json!([["set", "@entity.paid", 0]]), json!(null), Some(json!(["=", "@config.action", "delete"])));
    delete_arm.as_object_mut().unwrap().remove("ensures");
    assert_eq!(only(&configured(json!([status_arm, delete_arm]), action)), Verdict::Proved);
}

#[test]
fn control_an_expected_transition_still_binds_every_arm_with_its_event() {
    let ensures = json!([["=", "@entity.paid", 3]]);
    let arms = json!([
        { "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.paid", 3]] },
        { "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.paid", 0]] }
    ]);
    let spec = json!([{ "kind": "transition", "traitName": "Checkout", "from": "open", "event": "PAY", "to": "paid", "ensures": ensures, "strict": true }]);
    let v = verdicts(&program(arms, J::Null, spec));
    assert!(v.iter().any(|(_, x)| matches!(x, Verdict::Violated { .. })), "{v:#?}");
}

// G-ORB-376: a knob is proved over every value, so a closed default does not fix it.
#[test]
fn an_ensures_that_needs_a_knob_on_is_violated_when_the_knob_is_off_whatever_its_default() {
    let enabled = json!({ "enabled": { "type": "boolean", "default": [">", 30, 0] } });
    let t = json!([pay(
        json!([["set", "@entity.paid", 3]]),
        json!([["and", "@config.enabled", ["=", "@entity.paid", 3]]]),
        None
    )]);
    assert!(matches!(only(&configured(t, enabled)), Verdict::Violated { .. }));
}

#[test]
fn control_a_default_bound_at_run_time_is_also_a_free_knob() {
    let enabled = json!({ "enabled": { "type": "boolean", "default": [">", "@user.level", 0] } });
    let t = json!([pay(
        json!([["set", "@entity.paid", 3]]),
        json!([["and", "@config.enabled", ["=", "@entity.paid", 3]]]),
        None
    )]);
    assert!(matches!(only(&configured(t, enabled)), Verdict::Violated { .. }));
}

#[test]
fn a_verdict_is_a_pure_function_of_the_program() {
    let stamped = json!(["time/add", "@now", 60000, "ms"]);
    let transitions = vec![
        pay(
            json!([["set", "@entity.paid", stamped.clone()]]),
            json!([["=", "@entity.paid", stamped.clone()]]),
            None,
        ),
        pay(
            json!([["if", [">", "@payload.amount", 0], ["set", "@entity.paid", "@payload.amount"]]]),
            json!([[">=", "@entity.paid", 0]]),
            None,
        ),
        json!({ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }),
    ];
    let invariant = row_invariant(json!([">=", "@entity.total", 0]));
    let keyed = |ts: Vec<J>| -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = verdicts(&program(J::Array(ts), J::Null, invariant.clone()))
            .into_iter()
            .map(|(site, v)| (site, format!("{v:?}")))
            .collect();
        out.sort();
        out
    };
    let forward = keyed(transitions.clone());
    assert!(forward.len() >= 3, "{forward:#?}");
    assert_eq!(forward, keyed(transitions.clone()), "the same program twice");
    let mut reversed = transitions;
    reversed.reverse();
    assert_eq!(forward, keyed(reversed), "the same program with its transitions reordered");
}

#[test]
fn the_ticketer_expiry_ensures_gets_one_verdict_whatever_surrounds_it() {
    let stamp = json!(["time/add", "@now", 60000, "ms"]);
    let ticket = pay(
        json!([["set", "@entity.paid", stamp.clone()]]),
        json!([["=", "@entity.paid", stamp.clone()]]),
        None,
    );
    let decoys = [
        pay(json!([["set", "@entity.total", 1]]), json!([[">=", "@entity.total", 0]]), None),
        json!({ "from": "open", "to": "open", "event": "ADD", "effects": [["set", "@entity.paid", ["time/add", "@now", 1, "ms"]]] }),
    ];
    let site_of_ticket = |ts: Vec<J>| -> Vec<Verdict> {
        let all = verdicts(&program(J::Array(ts), J::Null, J::Null));
        all.into_iter().filter(|(_, v)| *v == Verdict::Proved).map(|(_, v)| v).collect()
    };
    let alone = site_of_ticket(vec![ticket.clone()]);
    assert_eq!(alone, vec![Verdict::Proved], "the ticketer shape alone");
    for _ in 0..3 {
        assert_eq!(site_of_ticket(vec![ticket.clone()]), alone, "repeated");
    }
    let mut first = vec![ticket.clone()];
    first.extend(decoys.iter().cloned());
    let mut last: Vec<J> = decoys.to_vec();
    last.push(ticket.clone());
    assert!(site_of_ticket(first).contains(&Verdict::Proved), "ticket first among decoys");
    assert!(site_of_ticket(last).contains(&Verdict::Proved), "ticket last among decoys");
    let other = pay(
        json!([["set", "@entity.paid", stamp]]),
        json!([["=", "@entity.paid", ["time/add", "@now", 1, "ms"]]]),
        None,
    );
    assert!(site_of_ticket(vec![other]).is_empty(), "control: a different stamp stays unproved");
}

#[test]
fn the_prove_report_prints_a_violated_row_proposition_with_its_counterexample_and_omits_the_proved() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let bare = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    let report = serde_json::to_value(prove_report(&program(bare, J::Null, inv.clone()))).unwrap();
    let finding = &report["findings"][0];
    assert_eq!(finding["verdict"], "violated", "{report}");
    assert_eq!(finding["proposition"]["kind"], "row", "{report}");
    assert_eq!(finding["proposition"]["entity"], "Order", "{report}");
    assert_eq!(finding["proposition"]["expr"], json!([">=", "@entity.total", 0]), "{report}");
    assert!(finding["counterexample"]["payload"]["total"].as_f64().unwrap() < 0.0, "{report}");
    assert_eq!(from_json_value::<ProveReport>(&report).unwrap(), prove_report(&program(
        json!([{ "from": "open", "to": "open", "event": "ADD",
            "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]), J::Null, inv.clone())), "the report decodes to what was printed");
    let guarded = json!([{ "from": "open", "to": "open", "event": "ADD", "guard": [">=", "@payload.total", 0],
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    assert_eq!(
        serde_json::to_value(prove_report(&program(guarded, J::Null, inv))).unwrap(),
        json!({ "findings": [] }),
        "control: a proved proposition is no finding"
    );
}

#[test]
fn the_prove_report_names_the_trait_of_a_state_proposition_and_an_unproved_one_has_no_counterexample() {
    let undecidable = program(J::Array(vec![]), J::Null, state_holds("open", json!(["str/contains", "@entity.note", "x"])));
    let report = serde_json::to_value(prove_report(&undecidable)).unwrap();
    let finding = &report["findings"][0];
    assert_eq!(finding["verdict"], "unproved", "{report}");
    assert_eq!(finding["proposition"]["kind"], "state", "{report}");
    assert_eq!(finding["proposition"]["trait"], "Checkout", "{report}");
    assert_eq!(finding["proposition"]["state"], "open", "{report}");
    assert!(finding.get("counterexample").is_none(), "control: an absent counterexample is an absent key: {report}");
}

fn with_heavy_trait(mut schema: OrbitalSchema, target: J) -> OrbitalSchema {
    let ifs: Vec<J> = (0..7)
        .map(|i| json!(["if", [">", "@payload.n", i], ["persist", "update", target, "@payload.id", { "n": i }]]))
        .collect();
    let heavy: orbital_core_base::schema::types::TraitDefinition = from_json_value(&json!({
        "name": "Heavy",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "GO", "name": "Go", "payloadSchema": [
                { "name": "n", "type": "number", "required": true },
                { "name": "id", "type": "string", "required": true },
                { "name": "e", "type": "string" }
            ] }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": ifs }] }
    }))
    .unwrap();
    schema.orbitals[0]
        .traits
        .push(TraitReference::Inline(Arc::new(heavy)));
    schema
}

fn effect_path_limit_findings(schema: &OrbitalSchema) -> usize {
    prove(schema)
        .iter()
        .filter(|f| matches!(&f.verdict, Verdict::Unproved { reason, .. } if reason.contains("effect paths")))
        .count()
}

#[test]
fn a_transition_that_cannot_write_the_entity_never_makes_its_invariant_unprovable() {
    let state = program(J::Array(vec![]), J::Null, state_holds("paid", json!([">=", "@entity.total", 0])));
    assert!(prove(&with_heavy_trait(state, json!("Ledger"))).is_empty());
    let row = program(J::Array(vec![]), J::Null, row_invariant(json!([">=", "@entity.total", 0])));
    assert!(prove(&with_heavy_trait(row, json!("Ledger"))).is_empty());
}

#[test]
fn control_a_many_path_transition_that_writes_the_entity_stays_unproved() {
    let state = program(J::Array(vec![]), J::Null, state_holds("paid", json!([">=", "@entity.total", 0])));
    assert_eq!(effect_path_limit_findings(&with_heavy_trait(state, json!("Order"))), 1);
    let row = program(J::Array(vec![]), J::Null, row_invariant(json!([">=", "@entity.total", 0])));
    assert_eq!(effect_path_limit_findings(&with_heavy_trait(row, json!("Order"))), 1);
}

#[test]
fn control_a_write_whose_target_is_not_statically_known_is_relevant() {
    let state = program(J::Array(vec![]), J::Null, state_holds("paid", json!([">=", "@entity.total", 0])));
    assert_eq!(effect_path_limit_findings(&with_heavy_trait(state, json!("@payload.e"))), 1);
    let row = program(J::Array(vec![]), J::Null, row_invariant(json!([">=", "@entity.total", 0])));
    assert_eq!(effect_path_limit_findings(&with_heavy_trait(row, json!("@payload.e"))), 1);
}

// EXEC-INVARIANT-1: a kernel-owned `[runtime]` entity's `@invariant` is proved over its own traits' writes only.
#[test]
fn a_persist_into_a_runtime_entity_owes_its_invariant_nothing() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let dynamic = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "batch", "@payload.ops"]] }]);
    let mapped = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "batch",
        ["array/map", "@entity.items", ["fn", "i", ["update", "Order", "@i.id", { "total": "@i.total" }]]]]] }]);
    let stat = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "create", "Order", { "total": -3 }]] }]);
    let literal_batch = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [["persist", "batch", [["create", "Order", { "total": -3 }]]]] }]);
    for (name, t) in [("dynamic", dynamic), ("mapped", mapped), ("static", stat), ("literal batch", literal_batch)] {
        assert!(
            prove(&program_with("runtime", t.clone(), J::Null, inv.clone())).is_empty(),
            "runtime: {name}"
        );
        assert!(
            !prove(&program_with("persistent", t, J::Null, inv.clone())).is_empty(),
            "control, persistent: {name}"
        );
    }
}

#[test]
fn a_runtime_entitys_own_trait_set_owes_its_row_invariant() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let set = |guard: Option<J>, value: J| {
        let mut t = json!({ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.total", value]] });
        if let Some(g) = guard {
            t["guard"] = g;
        }
        json!([t])
    };
    assert!(matches!(
        only(&program_with("runtime", set(None, json!(-1)), J::Null, inv.clone())),
        Verdict::Violated { .. }
    ));
    assert_eq!(
        only(&program_with(
            "runtime",
            set(Some(json!([">=", "@payload.amount", 0])), json!("@payload.amount")),
            J::Null,
            inv.clone()
        )),
        Verdict::Proved
    );
    assert!(
        matches!(
            only(&program_with("runtime", set(None, json!("@payload.amount")), J::Null, inv)),
            Verdict::Violated { .. }
        ),
        "control: unguarded payload"
    );
}

fn tool_names_valid_expr() -> J {
    json!(["array/every", "@config.tools", ["fn", "t",
        ["if", ["object/has", "@t", "read"],
            ["validate/pattern", ["str/concat", "read__", ["object/get", "@t", "read"]], "^[a-zA-Z0-9_-]{1,64}$"],
            ["if", ["object/has", "@t", "event"],
                ["validate/pattern", ["str/replaceAll", ["object/get", "@t", "event"], ".", "__"], "^[a-zA-Z0-9_-]{1,64}$"],
                true]]]])
}

fn tool_loop(tools: J, holds: J) -> OrbitalSchema {
    use orbital_core_base::schema::types::ConfigField;
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY" }]);
    let mut schema = program(t, J::Null, state_holds("paid", holds));
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let td = std::sync::Arc::make_mut(td);
    let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "tools": { "type": "array", "default": tools } })).unwrap();
    td.config = Some(knobs);
    schema
}

#[test]
fn a_config_only_proposition_is_decided_by_the_evaluator_over_the_folded_config() {
    let holds = tool_names_valid_expr();
    assert_eq!(only(&tool_loop(json!([]), holds.clone())), Verdict::Proved, "empty array is vacuously true");
    assert_eq!(
        only(&tool_loop(json!([{ "event": "Short.Pinger.PING", "roles": ["member"] }]), holds.clone())),
        Verdict::Proved
    );
    assert_eq!(only(&tool_loop(json!([{ "read": "a_b" }]), holds.clone())), Verdict::Proved);
    let long = format!("{}.{}.{}", "A".repeat(30), "B".repeat(30), "C".repeat(30));
    let Verdict::Violated { reason, .. } = only(&tool_loop(json!([{ "event": long }]), holds.clone())) else {
        panic!("a 97-char address is violated")
    };
    assert!(reason.starts_with("`(array/every @config.tools"), "{reason}");
    let Verdict::Violated { .. } = only(&tool_loop(json!([{ "read": "x".repeat(60) }]), holds)) else {
        panic!("read__ + 60 chars is 66, violated")
    };
}

#[test]
fn a_proposition_with_a_non_config_free_read_keeps_the_solver_path() {
    let mixed = json!(["and", tool_names_valid_expr(), [">=", "@entity.total", 0]]);
    let v = only(&tool_loop(json!([]), mixed));
    assert!(matches!(v, Verdict::Unproved { .. } | Verdict::Violated { .. }), "{v:?}");
}

fn tools_have_no_read_expr() -> J {
    json!(["array/every", "@config.tools", ["fn", "t", ["not", ["object/has", "@t", "read"]]]])
}

#[test]
fn a_key_presence_claim_over_records_with_a_run_time_value_is_decided_by_the_keys() {
    let tools = json!([{ "scope": "declared", "fireAndForget": true, "roles": "@config.toolRoles" }]);
    assert_eq!(only(&tool_loop(tools, tools_have_no_read_expr())), Verdict::Proved);
}

#[test]
fn control_a_key_presence_claim_stays_unproved_when_the_key_set_is_dynamic() {
    let tools = json!(["object/merge", { "scope": "declared" }, "@config.extra"]);
    let v = only(&tool_loop(tools, tools_have_no_read_expr()));
    assert!(!matches!(v, Verdict::Proved), "{v:?}");
}

#[test]
fn control_a_claim_comparing_a_member_value_stays_unproved() {
    let tools = json!([{ "scope": "declared", "roles": "@config.toolRoles" }]);
    let holds = json!(["array/every", "@config.tools", ["fn", "t", ["=", ["object/get", "@t", "roles"], "x"]]]);
    let v = only(&tool_loop(tools, holds));
    assert!(!matches!(v, Verdict::Proved), "{v:?}");
}

fn real_tool_loop_claim() -> J {
    json!(["array/every", "@config.tools", ["fn", "t",
        ["if", ["object/has", "@t", "read"],
            ["validate/pattern", ["str/concat", "read__", ["object/get", "@t", "read"]], "^[a-zA-Z0-9_-]{1,64}$"],
            ["if", ["object/has", "@t", "event"],
                ["validate/pattern", ["str/replaceAll", ["object/get", "@t", "event"], ".", "__"], "^[a-zA-Z0-9_-]{1,64}$"],
                true]]]])
}

#[test]
fn the_tool_loop_claim_is_proved_over_tools_whose_only_run_time_value_is_roles() {
    let tools = json!([{ "scope": "declared", "fireAndForget": true, "roles": "@config.toolRoles" }]);
    assert_eq!(only(&tool_loop(tools, real_tool_loop_claim())), Verdict::Proved);
}

#[test]
fn control_the_tool_loop_claim_stays_unproved_when_a_read_value_is_run_time_bound() {
    let tools = json!([{ "read": "@config.toolRead", "roles": "@config.toolRoles" }]);
    let v = only(&tool_loop(tools, real_tool_loop_claim()));
    assert!(!matches!(v, Verdict::Proved), "{v:?}");
}

fn with_foreign_writer(mut schema: OrbitalSchema, effects: J) -> OrbitalSchema {
    let writer: orbital_core_base::schema::types::TraitDefinition = from_json_value(&json!({
        "name": "Seeder",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "GO", "name": "Go", "payloadSchema": [{ "name": "ops", "type": "string" }] }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": effects }] }
    }))
    .unwrap();
    schema.orbitals[0].traits.push(TraitReference::Inline(Arc::new(writer)));
    schema
}

// EXEC-INVARIANT-1: a persist from a trait that is not linked to a `[runtime]` entity owes that entity nothing.
#[test]
fn a_foreign_traits_persist_into_a_runtime_entity_owes_its_invariant_nothing() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let benign = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [] }]);
    let writes = [
        ("dynamic batch", json!([["persist", "batch", "@payload.ops"]])),
        ("literal create", json!([["persist", "create", "Order", { "total": -3 }]])),
        ("literal batch", json!([["persist", "batch", [["create", "Order", { "total": -3 }]]]])),
        ("unknown target", json!([["persist", "create", "@payload.ops", { "total": -3 }]])),
    ];
    for (name, effects) in writes {
        let runtime = with_foreign_writer(program_with("runtime", benign.clone(), J::Null, inv.clone()), effects.clone());
        assert!(prove(&runtime).is_empty(), "runtime: {name}: {:#?}", verdicts(&runtime));
        let persistent = with_foreign_writer(program_with("persistent", benign.clone(), J::Null, inv.clone()), effects);
        assert!(!prove(&persistent).is_empty(), "control, persistent: {name}");
    }
}

#[test]
fn a_runtime_entitys_own_violating_set_is_reported_beside_a_foreign_persist() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let own = json!([{ "from": "open", "to": "paid", "event": "PAY", "effects": [["set", "@entity.total", -1]] }]);
    let schema = with_foreign_writer(program_with("runtime", own, J::Null, inv), json!([["persist", "batch", "@payload.ops"]]));
    assert!(matches!(only(&schema), Verdict::Violated { .. }));
}

#[test]
fn an_unconfirmed_model_names_the_calls_known_only_by_their_sign() {
    let create = json!([{ "from": "open", "to": "open", "event": "ADD", "guard": [">=", "@payload.total", 0],
        "effects": [["persist", "create", "Order", { "total": "@payload.total" }]] }]);
    let verdict = only(&program(create.clone(), J::Null, row_invariant(json!([">", ["str/len", "@entity.status"], 0]))));
    let Verdict::Unproved { reason, .. } = &verdict else { panic!("a length known only to be non-negative cannot be proved positive: {verdict:?}") };
    assert!(reason.contains("str/len"), "the reason names the call the prover sees only by its sign: {reason}");
    assert_eq!(
        only(&program(create, J::Null, row_invariant(json!([">=", ["str/len", "@entity.status"], 0])))),
        Verdict::Proved,
        "control: its sign alone proves it non-negative"
    );
}

#[test]
fn a_run_time_batch_owes_only_the_entities_its_targets_declare() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let elsewhere = program(
        json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [
            ["persist", "batch", ["array/concat", "@payload.ops", []], { "targets": ["Invoice"] }]
        ] }]),
        J::Null,
        inv.clone(),
    );
    assert!(verdicts(&elsewhere).is_empty(), "{:#?}", verdicts(&elsewhere));
    let listed = program(
        json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [
            ["persist", "batch", ["array/concat", "@payload.ops", []], { "targets": ["Invoice", "Order"] }]
        ] }]),
        J::Null,
        inv,
    );
    let owed = verdicts(&listed);
    assert!(!owed.is_empty() && owed.iter().all(|(_, v)| matches!(v, Verdict::Unproved { .. })), "a listed target is still owed, as any row a built batch writes: {owed:#?}");
}

#[test]
fn control_a_run_time_batch_without_targets_owes_every_entity() {
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let schema = program(
        json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [
            ["persist", "batch", ["array/concat", "@payload.ops", []], { "emit": { "success": "INIT" } }]
        ] }]),
        J::Null,
        inv,
    );
    assert!(matches!(only(&schema), Verdict::Violated { .. }));
}

/// A mapped batch whose op names its entity at run time, over an `Order` invariant.
fn run_time_entity_batch(options: J) -> OrbitalSchema {
    program(
        json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [
            ["persist", "batch", ["array/map", "@payload.ops", ["fn", "h", ["create", ["object/get", "@h", "entity"], ["object/get", "@h", "row"]]]], options]
        ] }]),
        J::Null,
        row_invariant(json!([">=", "@entity.total", 0])),
    )
}

#[test]
fn a_run_time_entity_batch_owes_only_the_entities_its_targets_declare() {
    let schema = run_time_entity_batch(json!({ "targets": ["Invoice", "Payment"] }));
    assert!(verdicts(&schema).is_empty(), "{:#?}", verdicts(&schema));
}

#[test]
fn control_a_run_time_entity_batch_still_owes_a_listed_target() {
    let owed = verdicts(&run_time_entity_batch(json!({ "targets": ["Invoice", "Payment", "Order"] })));
    assert!(!owed.is_empty() && owed.iter().all(|(_, v)| matches!(v, Verdict::Unproved { .. })), "{owed:#?}");
}

#[test]
fn control_a_run_time_entity_batch_without_targets_owes_every_entity() {
    let schema = run_time_entity_batch(json!({ "emit": { "success": "INIT" } }));
    assert!(matches!(only(&schema), Verdict::Violated { .. }));
}

#[test]
fn a_run_time_batch_reads_its_targets_through_a_config_knob() {
    use orbital_core_base::schema::types::ConfigField;
    let batch = json!([{ "from": "open", "to": "open", "event": "ADD", "effects": [
        ["persist", "batch", ["array/concat", "@payload.ops", []], { "targets": "@config.seedTargets" }]
    ] }]);
    let with_knob = |entities: J| {
        let mut schema = program(batch.clone(), J::Null, row_invariant(json!([">=", "@entity.total", 0])));
        let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else { panic!() };
        let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
            from_json_value(&json!({ "seedTargets": { "type": "array", "default": entities } })).unwrap();
        std::sync::Arc::make_mut(td).config = Some(knobs);
        schema
    };
    let elsewhere = with_knob(json!(["Invoice"]));
    assert!(verdicts(&elsewhere).is_empty(), "{:#?}", verdicts(&elsewhere));
    let listed = with_knob(json!(["Invoice", "Order"]));
    assert!(!verdicts(&listed).is_empty(), "control: a knob that lists the entity still owes it");
}

#[test]
fn a_transition_behind_a_default_off_knob_is_proved_over_every_knob_value() {
    let knobs = json!({ "on": { "type": "boolean", "default": false } });
    let arm = |ensures: i64| {
        configured(
            json!([pay(
                json!([["set", "@entity.paid", 1]]),
                json!([["=", "@entity.paid", ensures]]),
                Some(json!("@config.on"))
            )]),
            knobs.clone(),
        )
    };
    assert_eq!(only(&arm(1)), Verdict::Proved);
    assert!(
        matches!(only(&arm(2)), Verdict::Violated { .. }),
        "control: the arm is live when the knob is on, so a false ensures is refused"
    );
}

#[test]
fn an_entity_typed_payload_record_is_assumed_to_satisfy_the_entitys_invariants() {
    let create = json!([{ "from": "open", "to": "open", "event": "ADD",
        "effects": [["persist", "create", "Order", "@payload.row"]] }]);
    let build = |invariants: bool| {
        let mut wire = serde_json::to_value(program(create.clone(), J::Null, J::Null)).unwrap();
        wire["typeContractVersion"] = json!(1);
        wire["orbitals"][0]["entity"]["invariants"] = json!([[">=", "@entity.total", 0]]);
        wire["orbitals"][0]["traits"][0]["stateMachine"]["events"][2]["payloadSchema"] =
            json!([{ "name": "row", "type": if invariants { "Order" } else { "object" }, "required": true }]);
        from_json_value::<OrbitalSchema>(&wire).unwrap()
    };
    assert_eq!(only(&build(true)), Verdict::Proved);
    assert!(
        verdicts(&build(false)).iter().all(|(_, v)| *v != Verdict::Proved),
        "control: a record that is not typed as the entity is not assumed to satisfy it"
    );
}

#[test]
fn a_transition_behind_a_record_knob_field_is_checked_for_every_value() {
    let opts = json!({ "opts": { "type": "object", "properties": { "on": { "type": "boolean" } }, "default": { "on": false } } });
    let arm = |effect: J| pay(effect, json!([["=", "@entity.paid", 3]]), Some(json!("@config.opts.on")));
    assert!(
        matches!(only(&configured(json!([arm(json!([["set", "@entity.paid", 0]]))]), opts.clone())), Verdict::Violated { .. }),
        "the arm is live for on = true, whatever the default"
    );
    assert_eq!(only(&configured(json!([arm(json!([["set", "@entity.paid", 3]]))]), opts)), Verdict::Proved);
}

fn knob_ensures_violated(knobs: J, read: &str) {
    let t = json!([pay(
        json!([["set", "@entity.paid", 1]]),
        json!([["=", "@entity.paid", read]]),
        None
    )]);
    assert!(matches!(only(&configured(t, knobs)), Verdict::Violated { .. }), "{read}");
}

// G-ORB-376: record, nested record, union, map and array knobs are free too.
#[test]
fn a_nested_record_knobs_scalar_is_free_whatever_its_default() {
    let knobs = json!({ "cfg": { "type": "object", "default": { "inner": { "n": 1 } }, "properties": {
        "inner": { "type": "object", "properties": { "n": { "type": "number", "required": true } } } } } });
    knob_ensures_violated(knobs, "@config.cfg.inner.n");
}

#[test]
fn a_union_knobs_variant_field_is_free_whatever_its_default() {
    let knobs = json!({ "u": { "type": "object", "union": true, "values": ["A", "B"], "default": { "kind": "a", "n": 1 },
        "properties": {
            "A": { "type": "object", "properties": { "kind": { "type": "enum", "values": ["a"] }, "n": { "type": "number" } } },
            "B": { "type": "object", "properties": { "kind": { "type": "enum", "values": ["b"] }, "m": { "type": "number" } } } } } });
    knob_ensures_violated(knobs.clone(), "@config.u.n");
    knob_ensures_violated(knobs, "@config.u.m");
}

#[test]
fn a_map_knobs_entry_is_free_whatever_its_default() {
    let knobs = json!({ "m": { "type": "object", "default": { "x": 1 }, "additionalProperties": { "type": "number" } } });
    knob_ensures_violated(knobs, "@config.m.x");
}

#[test]
fn an_array_knobs_read_is_free_whatever_its_default() {
    let knobs = json!({ "a": { "type": "array", "default": [1], "items": { "type": "number" } } });
    knob_ensures_violated(knobs, "@config.a.first");
}

#[test]
fn a_guard_that_relies_on_a_union_knobs_tag_field_correlation_is_proved() {
    let knobs = json!({ "u": { "type": "object", "union": true, "values": ["A", "B"],
        "properties": {
            "A": { "type": "object", "properties": { "kind": { "type": "enum", "values": ["a"] }, "n": { "type": "number", "required": true } } },
            "B": { "type": "object", "properties": { "kind": { "type": "enum", "values": ["b"] }, "m": { "type": "number", "required": true } } } } } });
    let t = json!([pay(
        json!([["set", "@entity.paid", 1]]),
        json!([["=", "@config.u.m", null]]),
        Some(json!(["=", "@config.u.kind", "a"]))
    )]);
    assert_eq!(only(&configured(t, knobs)), Verdict::Proved);
}

// G-ORB-376: a batch op chosen by `(if c A B)` owes both branches, each resolved to its own target, never "any entity".
#[test]
fn a_batch_ops_if_branches_resolve_their_config_bound_target() {
    use orbital_core_base::schema::types::{ConfigField, TraitReference};
    let inv = row_invariant(json!([">=", "@entity.total", 0]));
    let batch = |total: i64| {
        let effects = json!([["persist", "batch", [["if", ["=", "@config.mode", "update"],
            ["update", "@config.target", "o1", { "total": total }],
            ["create", "@config.target", { "id": "o1", "total": total }]]]]]);
        let mut schema = program(json!([{ "from": "open", "to": "open", "event": "ADD", "effects": effects }]), J::Null, inv.clone());
        if let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] {
            let td = std::sync::Arc::make_mut(td);
            let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> = from_json_value(&json!({
                "target": { "type": "entity", "default": "Order" },
                "mode": { "type": "enum", "values": ["create", "update"], "default": "create" } })).unwrap();
            td.config = Some(knobs);
        }
        schema
    };
    let found = prove(&batch(1));
    assert!(found.iter().all(|f| !f.site.contains("chosen at run time")), "{found:#?}");
    assert!(found.iter().all(|f| matches!(f.verdict, Verdict::Proved)), "{found:#?}");
    assert!(prove(&batch(-1)).iter().any(|f| matches!(f.verdict, Verdict::Violated { .. })));
}

// G-ORB-376: a claim that reads only config is judged at the configured value, and so are the guards that reach it.
#[test]
fn a_config_only_holds_behind_a_config_guard_is_judged_in_one_configured_world() {
    use orbital_core_base::schema::types::ConfigField;
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY", "guard": "@config.enabled" }]);
    let mut schema = program(t, J::Null, state_holds("paid", json!("@config.enabled")));
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let td = std::sync::Arc::make_mut(td);
    let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "enabled": { "type": "boolean", "default": false } })).unwrap();
    td.config = Some(knobs);
    assert_eq!(only(&schema), Verdict::Proved);
}

#[test]
fn a_config_only_holds_behind_a_guard_mixing_config_and_payload_is_judged_in_the_same_configured_world() {
    use orbital_core_base::schema::types::ConfigField;
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY", "guard": ["and", "@config.enabled", [">", "@payload.n", 0]] }]);
    let mut schema = program(t, J::Null, state_holds("paid", json!("@config.enabled")));
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let td = std::sync::Arc::make_mut(td);
    let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "enabled": { "type": "boolean", "default": false } })).unwrap();
    td.config = Some(knobs);
    assert_eq!(only(&schema), Verdict::Proved);
}

#[test]
fn a_config_only_holds_over_a_list_knob_is_judged_at_its_declared_list() {
    use orbital_core_base::schema::types::ConfigField;
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY" }]);
    let holds = json!(["array/every", "@config.tools", ["fn", "t", ["validate/pattern", ["object/get", "@t", "name"], "^[a-z]+$"]]]);
    let mut schema = program(t, J::Null, state_holds("paid", holds));
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let td = std::sync::Arc::make_mut(td);
    let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "tools": { "type": "array", "default": [{ "name": "search" }, { "name": "lookup" }] } })).unwrap();
    td.config = Some(knobs);
    assert_eq!(only(&schema), Verdict::Proved);
}

#[test]
fn a_trait_knob_forwarding_its_orbitals_knob_is_judged_at_the_orbitals_declared_value() {
    use orbital_core_base::schema::types::ConfigField;
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY" }]);
    let holds = json!(["array/every", "@config.tools", ["fn", "t", ["validate/pattern", ["object/get", "@t", "name"], "^[a-z]+$"]]]);
    let mut schema = program(t, J::Null, state_holds("paid", holds));
    let outer: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "tools": { "type": "array", "default": [{ "name": "search" }] } })).unwrap();
    schema.orbitals[0].config = Some(outer);
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "tools": { "type": "array", "default": "@config.tools" } })).unwrap();
    std::sync::Arc::make_mut(td).config = Some(knobs);
    assert_eq!(only(&schema), Verdict::Proved);
}

#[test]
fn a_trait_knob_literal_holding_an_orbital_knob_forward_is_judged_at_the_orbitals_declared_value() {
    use orbital_core_base::schema::types::ConfigField;
    let t = json!([{ "from": "open", "to": "paid", "event": "PAY" }]);
    let holds = json!(["array/every", "@config.tools", ["fn", "t", ["validate/pattern", ["object/get", "@t", "name"], "^[a-z]+$"]]]);
    let mut schema = program(t, J::Null, state_holds("paid", holds));
    let outer: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "roles": { "type": "array", "default": [] } })).unwrap();
    schema.orbitals[0].config = Some(outer);
    let TraitReference::Inline(td) = &mut schema.orbitals[0].traits[0] else {
        panic!()
    };
    let knobs: orbital_core_base::collections::IndexMap<String, ConfigField> =
        from_json_value(&json!({ "tools": { "type": "array", "default": [{ "name": "search", "roles": "@config.roles" }] } })).unwrap();
    std::sync::Arc::make_mut(td).config = Some(knobs);
    assert_eq!(only(&schema), Verdict::Proved);
}
