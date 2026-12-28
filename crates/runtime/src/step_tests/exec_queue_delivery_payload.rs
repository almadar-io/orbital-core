// G-CROSS-335, EXEC-EVAL-10: an emit is checked once, where it is emitted, against its emitter's declaration of it; one
// that contradicts it refuses the dispatch. A listener's declared payload is a view it reads through, not a check.
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::{KernelError, RuntimeKernel};
use orbital_core_runtime::resumable::DispatchError;
use serde_json::{json, Value as Json};

fn kernel(sent: Json) -> std::sync::Arc<RuntimeKernel> {
    kernel_declaring(sent, json!([{ "event": "PING", "payloadSchema": [{ "name": "n", "type": "number" }] }]))
}

fn kernel_declaring(sent: Json, emits: Json) -> std::sync::Arc<RuntimeKernel> {
    kernel_with_types(sent, emits, json!({}))
}

fn kernel_with_types(sent: Json, emits: Json, types: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main", "types": types,
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Sender", "linkedEntity": "Note", "emits": emits, "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", sent]] }]
                } },
                { "name": "Receiver", "linkedEntity": "Note",
                  "listens": [{ "event": "PING", "triggers": "RECEIVE", "source": { "kind": "trait", "trait": "Sender" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                    "events": [{ "key": "RECEIVE", "name": "Receive", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                    "transitions": [{ "from": "idle", "to": "heard", "event": "RECEIVE" }]
                  } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

#[test]
fn an_emit_that_contradicts_its_emitters_declaration_refuses_the_dispatch() {
    let refused = crate::support::door::run(&kernel(json!({ "n": "one" })).program_turn(), "Sender", None, "GO", Value::Null);
    assert!(
        matches!(&refused, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m.contains("Sender emitted") && m.contains("PING")),
        "{refused:?}"
    );
}

#[test]
fn an_emit_whose_payload_fails_to_evaluate_reports_that_failure_not_a_check_of_the_unevaluated_expression() {
    let outcomes = crate::support::door::run(&kernel(json!({ "n": ["+", 1, "x"] })).program_turn(), "Sender", None, "GO", Value::Null);
    let outcomes = outcomes.unwrap_or_else(|e| panic!("the dispatch must carry the evaluation failure, got {e:?}"));
    let failed = outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .find(|er| er.error.as_deref().is_some_and(|e| e.contains("Type mismatch")));
    assert!(failed.is_some(), "{outcomes:?}");
}

#[test]
fn a_listeners_narrower_view_is_not_checked_at_delivery() {
    let outcomes = crate::support::door::run(&kernel_declaring(json!({ "n": "one" }), json!([])).program_turn(), "Sender", None, "GO", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(name, r)| name == "Receiver" && r.new_state == "heard"), "{outcomes:?}");
}

#[test]
fn control_a_delivery_that_fits_reaches_the_receiver() {
    let outcomes = crate::support::door::run(&kernel(json!({ "n": 1 })).program_turn(), "Sender", None, "GO", Value::Null)
        .unwrap();
    assert!(
        outcomes
            .iter()
            .any(|(name, r)| name == "Receiver" && r.new_state == "heard"),
        "{outcomes:?}"
    );
}

/// `Receiver` hears `PING` through a listen holding `with` and `guard`, starting in `initial`, `@config.k` = `k`.
fn mapping_kernel(with: Json, guard: Json, initial: &str, k: i64) -> std::sync::Arc<RuntimeKernel> {
    mapping_kernel_watched(with, guard, initial, k, false)
}

/// [`mapping_kernel`], with `Watch` hearing `Sender`'s `DELIVERY_REJECTED` when `watched`.
fn mapping_kernel_watched(with: Json, guard: Json, initial: &str, k: i64, watched: bool) -> std::sync::Arc<RuntimeKernel> {
    let mut listen = json!({ "event": "PING", "triggers": "RECEIVE", "source": { "kind": "trait", "trait": "Sender" }, "payloadMapping": with });
    if !guard.is_null() {
        listen["guard"] = guard;
    }
    let mut program = json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Sender", "linkedEntity": "Note", "emits": [{ "event": "PING" }], "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", { "n": 1 }]] }]
                } },
                { "name": "Receiver", "linkedEntity": "Note", "listens": [listen],
                  "config": { "k": { "type": "number", "default": k } },
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": initial == "idle" }, { "name": "busy", "isInitial": initial == "busy" }, { "name": "heard" }],
                    "transitions": [{ "from": "idle", "to": "heard", "event": "RECEIVE", "guard": ["=", "@payload.n", 5] }, { "from": "busy", "to": "idle", "event": "FREE" }]
                  } }
            ]
        }]
    });
    if watched {
        program["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!({
            "name": "Watch", "linkedEntity": "Note",
            "listens": [{ "event": "DELIVERY_REJECTED", "triggers": "REFUSED", "source": { "kind": "trait", "trait": "Sender" } }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "refused" }],
                "transitions": [{ "from": "idle", "to": "refused", "event": "REFUSED" }]
            }
        }));
    }
    let schema: OrbitalSchema = from_json_value(&program).unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn go(kernel: &RuntimeKernel) -> Result<(), String> {
    crate::support::door::run(&kernel.program_turn(), "Sender", None, "GO", Value::Null).map(|_| ()).map_err(|error| format!("{error:?}"))
}

/// `Receiver`'s state; empty while nothing has stepped it.
fn receiver(kernel: &RuntimeKernel) -> String {
    kernel.program_turn().snapshot_trait("Receiver", None).state.to_string()
}

#[test]
fn a_failing_with_refuses_the_delivery_by_name() {
    let kernel = mapping_kernel(json!({ "n": ["+", 1, "x"] }), Json::Null, "idle", 5);
    let refused = go(&kernel).unwrap_err();
    assert!(refused.contains("mapping-failed") && refused.contains("`n`"), "{refused}");
    assert_eq!(receiver(&kernel), "");
}

#[test]
fn control_a_guard_that_refuses_refuses_no_mapping() {
    let kernel = mapping_kernel(json!({ "n": ["+", 1, "x"] }), json!(["=", "@payload.n", 2]), "idle", 5);
    go(&kernel).unwrap();
    assert_eq!(receiver(&kernel), "");
}

#[test]
fn a_delivery_its_state_has_no_arm_for_waits_before_its_mapping_is_judged() {
    let kernel = mapping_kernel(json!({ "n": ["+", 1, "x"] }), Json::Null, "busy", 5);
    go(&kernel).unwrap();
    assert_eq!(receiver(&kernel), "busy");
}

fn state_of(kernel: &RuntimeKernel, name: &str) -> String {
    kernel.program_turn().snapshot_trait(name, None).state.to_string()
}

#[test]
fn a_delivery_rejected_listener_hears_a_failing_with() {
    let kernel = mapping_kernel_watched(json!({ "n": ["+", 1, "x"] }), Json::Null, "idle", 5, true);
    go(&kernel).unwrap();
    assert_eq!((receiver(&kernel).as_str(), state_of(&kernel, "Watch").as_str()), ("", "refused"));
}

#[test]
fn a_postponed_delivery_is_judged_when_it_is_released() {
    let kernel = mapping_kernel_watched(json!({ "n": ["+", 1, "x"] }), Json::Null, "busy", 5, true);
    go(&kernel).unwrap();
    assert_eq!(state_of(&kernel, "Watch"), "", "it waits, so nothing is refused yet");
    crate::support::door::run(&kernel.program_turn(), "Receiver", None, "FREE", Value::Null).unwrap();
    assert_eq!((receiver(&kernel).as_str(), state_of(&kernel, "Watch").as_str()), ("idle", "refused"));
}

#[test]
fn a_with_reads_the_listening_traits_config() {
    let kernel = mapping_kernel(json!({ "n": "@config.k" }), Json::Null, "idle", 5);
    go(&kernel).unwrap();
    assert_eq!(receiver(&kernel), "heard");
}

#[test]
fn control_another_config_value_does_not_pass_the_arm() {
    let kernel = mapping_kernel(json!({ "n": "@config.k" }), Json::Null, "idle", 6);
    go(&kernel).unwrap();
    assert_eq!(receiver(&kernel), "idle");
}

fn envelope(id: &str, payload: Json) -> orbital_core_base::envelope::Envelope {
    use orbital_core_base::envelope::{Envelope, InstanceRef};
    Envelope {
        id: id.into(),
        from: InstanceRef {
            instance: "api".into(),
            orbital: "Remote".into(),
            trait_name: None,
        },
        to: InstanceRef {
            instance: "web".into(),
            orbital: "Main".into(),
            trait_name: Some("Receiver".into()),
        },
        event: "RECEIVE".into(),
        payload: from_json_value(&payload).unwrap(),
        causal_id: "c".into(),
        hop: 1,
        seq: 0,
        listen: None,
    }
}

#[test]
fn an_inbound_envelope_whose_payload_contradicts_the_event_is_rejected_as_payload_invalid() {
    use orbital_core_base::envelope::{DeliverRefusal, DeliverRefusalKind, EnvelopeVerdict};
    let kernel = kernel(json!({ "n": 1 }));
    assert_eq!(
        kernel.post_envelope(envelope("e1", json!({ "n": "one" }))).wait(),
        EnvelopeVerdict::Rejected(DeliverRefusal {
            kind: DeliverRefusalKind::PayloadInvalid,
            id: "e1".into()
        })
    );
    assert_ne!(
        kernel.program_turn().snapshot_trait("Receiver", None).state,
        "heard",
        "the refused envelope ran nothing"
    );
    assert_eq!(
        kernel.post_envelope(envelope("e1", json!({ "n": 1 }))).wait(),
        EnvelopeVerdict::Accepted,
        "control: a fitting payload under the refused id runs, the refusal was not journaled"
    );
    assert_eq!(kernel.program_turn().snapshot_trait("Receiver", None).state, "heard");
}

fn qualified_badge_kernel(sent: Json) -> std::sync::Arc<RuntimeKernel> {
    kernel_with_types(
        sent,
        json!([{ "event": "PING", "payloadSchema": [{ "name": "b", "type": "Atom::Badge" }] }]),
        json!({ "Atom::Badge": [{ "name": "id", "type": "string", "required": true }] }),
    )
}

#[test]
fn an_emit_naming_a_qualified_type_is_checked_against_that_types_shape() {
    let refused = crate::support::door::run(&qualified_badge_kernel(json!({ "b": { "id": 1 } })).program_turn(), "Sender", None, "GO", Value::Null);
    assert!(matches!(&refused, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m.contains("PING")), "{refused:?}");
}

#[test]
fn control_an_emit_fitting_a_qualified_type_is_delivered() {
    let outcomes = crate::support::door::run(&qualified_badge_kernel(json!({ "b": { "id": "x" } })).program_turn(), "Sender", None, "GO", Value::Null).unwrap();
    assert!(outcomes.iter().any(|(name, _)| name == "Sender"), "{outcomes:?}");
}

fn completing_kernel(sent: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note",
                  "emits": [{ "event": "PING", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "events": [
                        { "key": "DONE", "name": "Done", "payloadSchema": [{ "name": "n", "type": "number" }] },
                        { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "kind", "type": "string" }, { "name": "key", "type": "string" }] }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "done", "event": "DONE", "effects": [["emit", "PING", sent]] },
                        { "from": "idle", "to": "failed", "event": "FAILED" }
                    ]
                } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn completing_site() -> orbital_core_runtime::resumable::CallSite {
    orbital_core_runtime::resumable::CallSite {
        orbital: None,
        trait_name: "Asker".to_string(),
        follow_on: false,
        entity_id: orbital_core_runtime::process_result::RUNTIME_SINGLETON.to_string(),
        emit: orbital_core_runtime::resumable::CallRoutes {
            success: Some("DONE".to_string()),
            failure: Some("FAILED".to_string()),
            ..orbital_core_runtime::resumable::CallRoutes::default()
        },
    }
}

fn row_asks(request: &orbital_core_runtime::resumable::IoRequest) -> orbital_core_runtime::resumable::IoAnswer {
    match request {
        orbital_core_runtime::resumable::IoRequest::ReadRow { .. } => orbital_core_runtime::resumable::IoAnswer::Row(Ok(Value::Null)),
        other => panic!("the completion asks only for its row, got {other:?}"),
    }
}

// G-CROSS-581 (owner 2026-11-12): a refusal its cascade raises also reaches the asker's failure route.
#[test]
fn a_completion_whose_cascade_emits_a_refused_payload_is_rerouted_to_its_failure_route() {
    let k = completing_kernel(json!({ "n": "one" }));
    let delivered = k.program_turn().dispatch_route(&completing_site(), "k1", "DONE".to_string(), from_json_value::<Value>(&json!({ "n": 1 })).unwrap(), false, &row_asks);
    assert_eq!((delivered.event.as_str(), delivered.failed), ("FAILED", true));
    assert!(delivered.result.is_ok(), "{:?}", delivered.result.as_ref().err());
    let error = delivered.payload.get_path("error").as_deref().and_then(Value::as_str).unwrap_or_default().to_string();
    assert!(error.contains("PING"), "the failure names the refused emit: {error}");
}

#[test]
fn control_a_completion_whose_own_payload_breaks_its_route_fires_the_failure_route() {
    let k = completing_kernel(json!({ "n": 1 }));
    let delivered = k.program_turn().dispatch_route(&completing_site(), "k1", "DONE".to_string(), from_json_value::<Value>(&json!({ "n": "one" })).unwrap(), false, &row_asks);
    assert_eq!((delivered.event.as_str(), delivered.failed), ("FAILED", true));
    assert!(delivered.result.is_ok(), "{:?}", delivered.result.as_ref().err());
}

fn completing_kernel_running(done_effects: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "events": [
                        { "key": "DONE", "name": "Done", "payloadSchema": [{ "name": "n", "type": "number" }] },
                        { "key": "FAILED", "name": "Failed", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "kind", "type": "string" }, { "name": "key", "type": "string" }] }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "done", "event": "DONE", "effects": done_effects },
                        { "from": "idle", "to": "failed", "event": "FAILED" }
                    ]
                } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

// G-STD-360 (owner 2026-11-12): a success step whose effect cannot evaluate is undone and the asker hears its failure route.
#[test]
fn a_completion_whose_step_effect_fails_is_undone_and_rerouted_to_its_failure_route() {
    let k = completing_kernel_running(json!([["set", "@entity.n", ["+", 1, "x"]]]));
    let delivered = k.program_turn().dispatch_route(&completing_site(), "k1", "DONE".to_string(), from_json_value::<Value>(&json!({ "n": 1 })).unwrap(), false, &row_asks);
    assert_eq!((delivered.event.as_str(), delivered.failed), ("FAILED", true));
    let error = delivered.payload.get_path("error").as_deref().and_then(Value::as_str).unwrap_or_default().to_string();
    assert!(error.contains("DONE"), "the failure names the failed step: {error}");
    let snapshot = k.program_turn().snapshot_trait("Asker", Some(orbital_core_runtime::process_result::RUNTIME_SINGLETON));
    assert_eq!(snapshot.state, "failed", "the failure route ran from the waiting state");
}

#[test]
fn control_a_completion_whose_step_effects_run_stays_on_its_success_route() {
    let k = completing_kernel_running(json!([["set", "@entity.n", ["+", 1, 2]]]));
    let delivered = k.program_turn().dispatch_route(&completing_site(), "k1", "DONE".to_string(), from_json_value::<Value>(&json!({ "n": 1 })).unwrap(), false, &row_asks);
    assert_eq!((delivered.event.as_str(), delivered.failed), ("DONE", false));
    let snapshot = k.program_turn().snapshot_trait("Asker", Some(orbital_core_runtime::process_result::RUNTIME_SINGLETON));
    assert_eq!(snapshot.state, "done");
}


fn refused(kernel: &RuntimeKernel, table: &str) -> f64 {
    let tables = orbital_core_base::json_value::value_to_json(&kernel.tables_fact());
    tables.as_array().unwrap().iter().find(|t| t["table"] == table).unwrap_or_else(|| panic!("no table {table}: {tables}"))["entries"]
        .as_f64()
        .unwrap()
}

// I8: a refusal at a declared boundary is counted by kind in the kernel's tables, so a corpus run censuses it.
#[test]
fn refusal_census_a_misfit_emit_counts_one_emit_payload_refusal() {
    let kernel = kernel(json!({ "n": "one" }));
    assert!(crate::support::door::run(&kernel.program_turn(), "Sender", None, "GO", Value::Null).is_err());
    assert_eq!(refused(&kernel, "refusedEmitPayloads"), 1.0);
}

#[test]
fn refusal_census_a_misfit_entry_payload_counts_one_entry_refusal() {
    let kernel = kernel(json!({ "n": 1 }));
    let payload: Value = from_json_value(&json!({ "n": "one" })).unwrap();
    assert!(crate::support::door::run(&kernel.program_turn(), "Receiver", None, "RECEIVE", payload).is_err());
    assert_eq!(refused(&kernel, "refusedEntryPayloads"), 1.0);
}

#[test]
fn refusal_census_control_a_fitting_run_counts_no_refusal() {
    let kernel = kernel(json!({ "n": 1 }));
    crate::support::door::run(&kernel.program_turn(), "Sender", None, "GO", Value::Null).unwrap();
    for table in ["refusedEmitPayloads", "refusedEntryPayloads", "refusedNullFields"] {
        assert_eq!(refused(&kernel, table), 0.0, "{table}");
    }
}
// G-CROSS-1154, EXEC-EVAL-9a: in a payload, a member declared without `!` admits null, an entity row's member too.
fn row_kernel(sent: Json) -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Line", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "total", "type": "number" }
            ] },
            "traits": [
                { "name": "Sender", "linkedEntity": "Line",
                  "emits": [{ "event": "ROW", "payloadSchema": [{ "name": "data", "type": "object", "entity": "Line", "required": true }] }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "ROW", sent]] }]
                } },
                { "name": "Receiver", "linkedEntity": "Line",
                  "listens": [{ "event": "ROW", "triggers": "RECEIVE", "source": { "kind": "trait", "trait": "Sender" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                    "transitions": [{ "from": "idle", "to": "heard", "event": "RECEIVE" }]
                  } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn row_heard(sent: Json) -> bool {
    let outcomes = crate::support::door::run(&row_kernel(sent).program_turn(), "Sender", None, "GO", Value::Null);
    let outcomes = outcomes.unwrap_or_else(|e| panic!("the emit must be delivered, got {e:?}"));
    outcomes.iter().any(|(name, r)| name == "Receiver" && r.new_state == "heard")
}

#[test]
fn an_entity_row_member_without_bang_set_to_null_is_delivered() {
    assert!(row_heard(json!({ "data": { "id": "a", "total": null } })));
}

#[test]
fn control_an_entity_row_member_without_bang_left_out_or_set_is_delivered() {
    assert!(row_heard(json!({ "data": { "id": "a" } })));
    assert!(row_heard(json!({ "data": { "id": "a", "total": 3 } })));
}

#[test]
fn an_entity_row_member_with_bang_set_to_null_is_still_refused() {
    let refused = crate::support::door::run(&row_kernel(json!({ "data": { "id": null, "total": 3 } })).program_turn(), "Sender", None, "GO", Value::Null);
    assert!(
        matches!(&refused, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m.contains("data.id")),
        "{refused:?}"
    );
}

#[test]
fn an_entity_row_member_without_bang_of_the_wrong_kind_is_still_refused() {
    let refused = crate::support::door::run(&row_kernel(json!({ "data": { "id": "a", "total": "three" } })).program_turn(), "Sender", None, "GO", Value::Null);
    assert!(
        matches!(&refused, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m.contains("data.total")),
        "{refused:?}"
    );
}

