// The API-boundary payload check is scoped to the traits a request dispatches to: the target when named,
// else the traits whose held state handles the event; each against its own declaration of the event.
// JS twin: `PayloadValidator.validateEventPayload` + `evaluateOrbitalEvent` step 3
// (`payload-validation-scope.test.ts`, `payload-validation-container.test.ts`).

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::{json, Value as Json};
use {
    orbital_core_base::schema::types::OrbitalSchema,
    orbital_core_runtime::effects::response::{EventRequest, EventResponse},
};

fn schema() -> OrbitalSchema {
    let trait_with = |name: &str, field: Json, arms: Json| {
        json!({
            "name": name, "linkedEntity": "Message",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "SEND", "name": "Send", "payloadSchema": [field] }],
                "transitions": arms
            }
        })
    };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "ChatOrbital",
            "entity": { "name": "Message", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                trait_with("ChatComposer", json!({ "name": "value", "type": "string", "required": false }),
                    json!([{ "from": "idle", "to": "idle", "event": "SEND" }])),
                trait_with("InlineRender", json!({ "name": "value", "type": "string", "required": true }), json!([])),
                trait_with("Burst", json!({ "name": "particles", "type": "[object]" }),
                    json!([{ "from": "idle", "to": "idle", "event": "SEND" }]))
            ]
        }]
    }))
    .unwrap()
}

fn send(target: Option<&str>, payload: Json) -> EventResponse {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let request = EventRequest {
        event: "SEND".to_string(),
        target_trait: target.map(str::to_string),
        payload: Some(from_json_value(&payload).unwrap()),
        ..Default::default()
    };
    let mut progress = server.start("ChatOrbital", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| IoReply {
                        id: pending.id,
                        answer: match pending.request {
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
                            other => panic!("the fixture asks for {other:?}"),
                        },
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

#[test]
fn a_payload_string_starting_with_a_dollar_reaches_the_kernel_as_that_string() {
    for text in ["$T", "$", "$name", "a$T"] {
        let response = send(Some("ChatComposer"), json!({"value": text}));
        assert!(response.success, "{text}: {:?}", response.error);
    }
    assert!(!send(Some("ChatComposer"), json!({"value": 1})).success, "control: a number is refused");
}

#[test]
fn a_dispatch_targeted_at_the_optional_trait_ignores_a_siblings_required_field() {
    assert!(send(Some("ChatComposer"), json!({})).success);
}

#[test]
fn the_same_dispatch_targeted_at_the_required_trait_is_rejected() {
    let response = send(Some("InlineRender"), json!({}));
    assert!(!response.success);
    assert!(!response.transitioned);
    assert_eq!(
        response.error.as_deref(),
        Some("Payload validation failed for event 'SEND': value (missing, expected string)")
    );
}

#[test]
fn a_null_required_field_is_reported_as_null() {
    let response = send(Some("InlineRender"), json!({ "value": null }));
    assert_eq!(
        response.error.as_deref(),
        Some("Payload validation failed for event 'SEND': value (null, expected string)")
    );
}

#[test]
fn control_the_required_field_present_passes() {
    assert!(send(Some("InlineRender"), json!({ "value": "hi" })).success);
}

#[test]
fn an_untargeted_dispatch_validates_only_against_the_traits_that_handle_the_event() {
    let response = send(None, json!({ "particles": [] }));
    assert!(response.success, "{:?}", response.error);
}

#[test]
fn a_declared_container_is_enforced() {
    let rejected = send(Some("Burst"), json!({ "particles": { "id": "p" } }));
    assert!(!rejected.success);
    assert_eq!(
        rejected.error.as_deref(),
        Some(
            "Payload validation failed for event 'SEND': particles (wrong-type, expected [object])"
        )
    );
    assert!(send(Some("Burst"), json!({ "particles": [{ "id": "p" }] })).success);
    assert!(
        send(Some("Burst"), json!({})).success,
        "an optional field may be absent"
    );
}

mod kernel_dispatch {
    use super::*;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::value::Value;
    use orbital_core_runtime::entity_source::InMemoryEntityCache;
    use orbital_core_runtime::kernel::{KernelError, RuntimeKernel};
    use orbital_core_runtime::resumable::DispatchError;
    use crate::support::door::run;
    use std::sync::Arc;

    fn kernel(environment: RuntimeEnvironment) -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(
            environment,
            Arc::new(InMemoryEntityCache::new()),
            crate::support::config(),
        );
        kernel.register_schema(schema()).unwrap();
        kernel
    }

    fn payload(value: Json) -> Value {
        from_json_value(&value).unwrap()
    }

    #[test]
    fn a_server_kernel_refuses_a_missing_required_field_before_any_transition() {
        let kernel = kernel(RuntimeEnvironment::Server);
        let refused = run(&kernel.program_turn(), "InlineRender", None, "SEND", payload(json!({})));
        assert!(
            matches!(&refused, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m == "Payload validation failed for event 'SEND': value (missing, expected string)"),
            "{refused:?}"
        );
        let null = run(
            &kernel.program_turn(),
            "InlineRender",
            None,
            "SEND",
            payload(json!({ "value": null })),
        );
        assert!(
            matches!(&null, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m.contains("value (null, expected string)")),
            "{null:?}"
        );
    }

    #[test]
    fn control_a_present_field_and_an_optional_one_dispatch_on_both_kernels() {
        let server = kernel(RuntimeEnvironment::Server);
        assert!(run(&server.program_turn(), "InlineRender", None, "SEND", payload(json!({ "value": "hi" }))).is_ok());
        assert!(run(&server.program_turn(), "ChatComposer", None, "SEND", payload(json!({}))).is_ok());
        let client = kernel(RuntimeEnvironment::Client);
        assert!(run(&client.program_turn(), "InlineRender", None, "SEND", payload(json!({ "value": "hi" }))).is_ok());
        assert!(
            run(&client.program_turn(), "InlineRender", None, "SEND", payload(json!({}))).is_err(),
            "a client kernel refuses a missing required field too (G-CROSS-335)"
        );
    }
}

#[test]
fn dispatch_checks_orbital_aliases_and_entity_rows_through_named_definitions() {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::{entity_source::InMemoryEntityCache, kernel::RuntimeKernel};
    use std::sync::Arc;
    let mut program = serde_json::to_value(schema()).unwrap();
    let orbital = &mut program["orbitals"][0];
    orbital["types"] =
        json!({"Envelope": [{"name": "rows", "type": "[Message]", "required": true}]});
    orbital["traits"][0]["stateMachine"]["events"][0]["payloadSchema"] = json!([
        {"name": "data", "type": "Envelope", "required": true}
    ]);
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()),
        crate::support::config(),
    );
    kernel
        .register_schema(from_json_value(&program).unwrap())
        .unwrap();
    let bad = kernel.payload_rejection(
        [("ChatComposer", "SEND")],
        &from_json_value(&json!({"data": {"rows": [{"id": 42}]}})).unwrap(),
    );
    assert!(
        bad.as_deref()
            .is_some_and(|error| error.contains("data.rows[0].id")),
        "{bad:?}"
    );
    assert!(kernel
        .payload_rejection(
            [("ChatComposer", "SEND")],
            &from_json_value(&json!({"data": {"rows": [{"id": "ok"}]}})).unwrap()
        )
        .is_none());
}

// A payload field typed by an entity (`data : @entity!`) carries that entity's working row (EXEC-EVAL-10): a create form's
// row has no id yet (the store mints it, EXEC-STEP-8), so the entity's own `!` fields are not enforced at the entry
// check, as at every row check; a present field must still fit its declared kind.
fn entity_row_kernel() -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_runtime::{entity_source::InMemoryEntityCache, kernel::RuntimeKernel};
    use std::sync::Arc;
    let mut program = serde_json::to_value(schema()).unwrap();
    let orbital = &mut program["orbitals"][0];
    orbital["entity"]["fields"] = json!([
        {"name": "id", "type": "string", "required": true},
        {"name": "body", "type": "string"}
    ]);
    // A program alias sharing the entity's name (project-friday's `type Budget`) never stands in for the entity's row.
    orbital["types"] = json!({"Message": [
        {"name": "id", "type": "string", "required": true},
        {"name": "body", "type": "string", "required": true}
    ]});
    orbital["traits"][0]["stateMachine"]["events"][0]["payloadSchema"] = json!([
        {"name": "data", "type": "object", "entity": "Message", "required": true, "properties": [
            {"name": "id", "type": "string", "required": true},
            {"name": "body", "type": "string"}
        ]}
    ]);
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::support::config());
    kernel.register_schema(from_json_value(&program).unwrap()).unwrap();
    kernel
}

#[test]
fn an_entity_typed_payload_is_its_working_row_so_a_create_without_an_id_is_admitted() {
    let kernel = entity_row_kernel();
    let rejection = kernel.payload_rejection(
        [("ChatComposer", "SEND")],
        &from_json_value(&json!({"data": {"body": "hello"}})).unwrap(),
    );
    assert!(rejection.is_none(), "{rejection:?}");
}

#[test]
fn control_an_entity_typed_payload_still_refuses_a_field_of_the_wrong_kind() {
    let kernel = entity_row_kernel();
    let rejection = kernel.payload_rejection(
        [("ChatComposer", "SEND")],
        &from_json_value(&json!({"data": {"body": 7}})).unwrap(),
    );
    assert!(rejection.as_deref().is_some_and(|error| error.contains("data.body")), "{rejection:?}");
    assert!(
        kernel.payload_rejection([("ChatComposer", "SEND")], &from_json_value(&json!({})).unwrap()).is_some(),
        "control: the required `data` itself must be present"
    );
}

mod native_record_event_admission {
    use super::*;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::value::Value;
    use orbital_core_runtime::entity_source::InMemoryEntityCache;
    use orbital_core_runtime::kernel::{EntryError, KernelError, RuntimeKernel};
    use orbital_core_runtime::resumable::DispatchError;
    use crate::support::door::run;
    use std::sync::Arc;

    fn program(version: Option<u32>, field: Json) -> Json {
        let mut program = serde_json::to_value(schema()).unwrap();
        match version {
            Some(version) => program["typeContractVersion"] = json!(version),
            None => {
                program.as_object_mut().unwrap().remove("typeContractVersion");
            }
        }
        program["orbitals"][0]["traits"][0]["stateMachine"]["events"][0]["payloadSchema"] =
            json!([field]);
        program
    }

    fn kernel(program: Json) -> Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()),
            crate::support::config(),
        );
        kernel
            .register_schema(from_json_value(&program).unwrap())
            .unwrap();
        kernel
    }

    fn dispatch(kernel: &RuntimeKernel, payload: Json, accepted: bool) {
        let payload: Value = from_json_value(&payload).unwrap();
        let outcome = run(&kernel.program_turn(), "ChatComposer", None, "SEND", payload);
        if accepted {
            let outcome = outcome.expect("a contract-admitted payload executes");
            assert!(outcome.iter().any(|(_, result)| result.executed));
        } else {
            assert!(
                matches!(&outcome, Err(DispatchError::Kernel(KernelError::PayloadInvalid(_)))),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn native_record_event_admission_takes_null_as_missing_for_a_member_without_bang_in_all_four_forms() {
        for (required, nullable) in [(false, false), (true, false), (false, true), (true, true)] {
            let kernel = kernel(program(
                Some(1),
                json!({
                    "name": "value", "type": "string", "required": required, "nullable": nullable
                }),
            ));
            dispatch(&kernel, json!({}), !required);
            dispatch(&kernel, json!({"value": null}), nullable || !required);
            dispatch(&kernel, json!({"value": "ok"}), true);
            dispatch(&kernel, json!({"value": 42}), false);
        }
    }

    #[test]
    fn an_unstamped_program_is_refused_where_the_kernel_registers_it_and_a_stamped_one_registers() {
        let field = json!({"name": "value", "type": "string", "required": false});
        let unstamped = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()),
            crate::support::config(),
        );
        let refused = unstamped
            .register_schema(from_json_value(&(program(None, field.clone()))).unwrap());
        assert!(
            matches!(&refused, Err(KernelError::UnresolvedProgram { program }) if program == "App"),
            "{refused:?}"
        );
        assert!(refused.unwrap_err().to_string().contains("resolve it again from source"));
        let _ = kernel(program(Some(1), field));
    }

    #[test]
    fn every_entry_that_runs_a_program_refuses_an_unstamped_one_and_runs_the_stamped_control() {
        use orbital_core_runtime::client::bridge::KernelBridge;
        use orbital_core_runtime::client::runtime::OrbitalClientRuntime;
        use crate::support::client::Client;
        use orbital_core_runtime::embed::EmbeddedKernel;
        let field = json!({"name": "value", "type": "string", "required": false});
        let build = |stamp: Option<u32>| -> OrbitalSchema {
            from_json_value(&(program(stamp, field.clone()))).unwrap()
        };
        let refusal = |error: Option<EntryError>| {
            assert!(
                matches!(&error, Some(EntryError::Register(KernelError::UnresolvedProgram { program })) if program == "App"),
                "{error:?}"
            );
        };
        refusal(EmbeddedServer::new(build(None), crate::support::SCHEDULER).err());
        refusal(EmbeddedKernel::new(build(None), "c", crate::support::SCHEDULER).err());
        refusal(KernelBridge::new(build(None), crate::support::SCHEDULER).err());
        refusal(Client::new(build(None), None).err());
        let runtime = OrbitalClientRuntime::new(crate::support::SCHEDULER);
        assert!(matches!(
            runtime.register_schema(build(None)),
            Err(KernelError::UnresolvedProgram { program }) if program == "App"
        ));
        let stamped = EmbeddedServer::new(build(Some(1)), crate::support::SCHEDULER).expect("a stamped program runs");
        let control = |stamp: Option<u32>| -> OrbitalSchema {
            let mut p = json!({
                "name": "Control",
                "orbitals": [{
                    "name": "ControlOrbital",
                    "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{
                        "name": "NoteTrait", "linkedEntity": "Note",
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] }
                    }]
                }]
            });
            if let Some(stamp) = stamp {
                p["typeContractVersion"] = json!(stamp);
            }
            from_json_value(&p).unwrap()
        };
        assert!(matches!(
            stamped.fork_program(control(None)).err(),
            Some(EntryError::ForkProgram(KernelError::UnresolvedProgram { .. }))
        ));
        assert!(stamped.fork_program(control(Some(1))).is_ok());
        assert!(EmbeddedKernel::new(build(Some(1)), "c", crate::support::SCHEDULER).is_ok());
        assert!(KernelBridge::new(build(Some(1)), crate::support::SCHEDULER).is_ok());
        assert!(Client::new(build(Some(1)), None).is_ok());
        assert!(OrbitalClientRuntime::new(crate::support::SCHEDULER).register_schema(build(Some(1))).is_ok());
    }

    #[test]
    fn native_record_event_admission_checks_root_aliases_and_nested_values() {
        let mut program = program(
            Some(1),
            json!({
                "name": "data", "type": "Envelope", "required": true, "nullable": false
            }),
        );
        program["types"] = json!({"Envelope": [{
            "name": "nested", "type": "object", "required": true, "nullable": false,
            "properties": [{"name": "value", "type": "string", "required": true, "nullable": false}]
        }]});
        let kernel = kernel(program);
        dispatch(&kernel, json!({"data": {"nested": {"value": "ok"}}}), true);
        let bad: Value =
            from_json_value(&json!({"data": {"nested": {"value": 42}}})).unwrap();
        let rejection = kernel.payload_rejection([("ChatComposer", "SEND")], &bad);
        assert!(
            rejection
                .as_deref()
                .is_some_and(|message| message.contains("data.nested.value")),
            "{rejection:?}"
        );
        dispatch(&kernel, json!({"data": {"nested": {"value": 42}}}), false);
        dispatch(&kernel, json!({"data": {"nested": {"value": null}}}), false);
        dispatch(&kernel, json!({"data": {"nested": {}}}), false);
    }

    #[test]
    fn native_record_event_admission_local_aliases_override_root_aliases() {
        let mut program = program(
            Some(1),
            json!({
                "name": "data", "type": "Envelope", "required": true, "nullable": false
            }),
        );
        program["types"] = json!({"Envelope": [{
            "name": "value", "type": "string", "required": true, "nullable": false
        }]});
        program["orbitals"][0]["types"] = json!({"Envelope": [{
            "name": "value", "type": "number", "required": true, "nullable": false
        }]});
        let kernel = kernel(program);
        dispatch(&kernel, json!({"data": {"value": 42}}), true);
        dispatch(&kernel, json!({"data": {"value": "root-only"}}), false);
    }
}

mod declared_input_admission {
    use super::*;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::value::Value;
    use orbital_core_runtime::entity_source::InMemoryEntityCache;
    use orbital_core_runtime::kernel::{KernelError, RuntimeKernel};
    use orbital_core_runtime::resumable::DispatchError;
    use crate::support::door::run;
    use std::sync::Arc;

    fn kernel(environment: RuntimeEnvironment) -> Arc<RuntimeKernel> {
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "GoOrbital",
                "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "Go", "linkedEntity": "Row",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{
                            "key": "GO", "name": "Go", "input": true,
                            "payloadSchema": [
                                { "name": "project", "type": "string", "nullable": false, "required": true },
                                { "name": "note", "type": "string", "nullable": true }
                            ]
                        }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }]
                    }
                }]
            }]
        }))
        .unwrap();
        let kernel = RuntimeKernel::new(environment, Arc::new(InMemoryEntityCache::new()), crate::support::config());
        kernel.register_schema(schema).unwrap();
        kernel
    }

    fn payload(value: Json) -> Value {
        from_json_value(&value).unwrap()
    }

    #[test]
    fn a_declared_input_omitting_a_required_field_or_sending_null_is_refused_on_both_kernels() {
        for environment in [RuntimeEnvironment::Server, RuntimeEnvironment::Client] {
            let missing = run(&kernel(environment).program_turn(), "Go", None, "GO", payload(json!({})));
            assert!(
                matches!(&missing, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m == "Payload validation failed for event 'GO': project (missing, expected string)"),
                "{missing:?}"
            );
            let null = run(&kernel(environment).program_turn(), "Go", None, "GO", payload(json!({ "project": null })));
            assert!(matches!(&null, Err(DispatchError::Kernel(KernelError::PayloadInvalid(m))) if m.contains("project (null")), "{null:?}");
        }
    }

    #[test]
    fn control_a_supplied_field_passes_and_an_optional_one_may_be_omitted_or_null() {
        for environment in [RuntimeEnvironment::Server, RuntimeEnvironment::Client] {
            assert!(run(&kernel(environment).program_turn(), "Go", None, "GO", payload(json!({ "project": "p" }))).is_ok());
            assert!(run(&kernel(environment).program_turn(), "Go", None, "GO", payload(json!({ "project": "p", "note": null }))).is_ok());
            assert!(run(&kernel(environment).program_turn(), "Go", None, "GO", payload(json!({ "project": "p", "note": "n" }))).is_ok());
        }
    }
}

#[test]
fn an_entity_typed_payload_row_that_breaks_its_invariant_is_refused_at_intake() {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ledger",
            "entity": { "name": "Budget", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "hours", "type": "number" }],
                        "invariants": [[">=", "@entity.hours", 0]] },
            "traits": [{
                "name": "Spend", "linkedEntity": "Budget",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "SPEND", "name": "Spend", "payloadSchema": [{ "name": "row", "type": "Budget", "required": true }, { "name": "rows", "type": "[Budget]" }] }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SPEND" }]
                }
            }]
        }]
    }))
    .unwrap();
    let run = |hours: i64| {
        let server = EmbeddedServer::new(schema.clone(), crate::support::SCHEDULER).unwrap();
        let request = EventRequest {
            event: "SPEND".to_string(),
            target_trait: Some("Spend".to_string()),
            payload: Some(from_json_value(&json!({ "row": { "id": "b", "hours": hours } })).unwrap()),
            ..Default::default()
        };
        match server.start("Ledger", request).unwrap() {
            ServerProgress::Done(response) => response,
            _ => panic!("the fixture asks for no I/O"),
        }
    };
    let refused = run(-1);
    assert!(!refused.success);
    assert!(format!("{:?}", refused.error).contains("ORB_PAYLOAD_ROW_INVARIANT"), "{:?}", refused.error);
    assert!(run(3).success, "control: a row that keeps the invariant is admitted");
    let listed = |second: i64| {
        let server = EmbeddedServer::new(schema.clone(), crate::support::SCHEDULER).unwrap();
        let request = EventRequest {
            event: "SPEND".to_string(),
            target_trait: Some("Spend".to_string()),
            payload: Some(from_json_value(&json!({ "row": { "id": "b", "hours": 1 }, "rows": [{ "id": "a", "hours": 1 }, { "id": "c", "hours": second }] })).unwrap()),
            ..Default::default()
        };
        match server.start("Ledger", request).unwrap() {
            ServerProgress::Done(response) => response,
            _ => panic!("the fixture asks for no I/O"),
        }
    };
    let refused = listed(-2);
    assert!(!refused.success);
    assert!(format!("{:?}", refused.error).contains("rows[1]"), "{:?}", refused.error);
    assert!(listed(2).success);
}
