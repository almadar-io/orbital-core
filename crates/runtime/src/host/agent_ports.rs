//! The host half of `program/dispatch` (EXEC-AGENT-1): what a dispatch answers a tool-calling model. A host that
//! dispatches the declared input the kernel asked for, as the dispatch's viewer, through its ordinary input
//! channel, turns that response into the answer with [`dispatch_outcome`].
//! The kernel is its one owner.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::effects::response::{EventResponse, TransitionRejectionCode};
use orbital_core_base::value::{Value, ValueMap};
pub use orbital_core_base::agent_ports::{inputs_reads, plan_inputs, InputsReads};

fn spelled<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|json| json.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Why a dispatch did not take effect, or `None` when it did.
pub fn dispatch_failure(response: &EventResponse) -> Option<String> {
    let rejections: Vec<_> = response.rejections.iter().flatten().filter(|r| !r.is_downstream_refusal()).collect();
    if !rejections.is_empty() {
        if rejections.iter().all(|r| r.code == TransitionRejectionCode::NoMatchingTransition) {
            return Some("no transition".to_string());
        }
        return Some(
            rejections
                .iter()
                .map(|r| spelled(&r.code))
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if !response.success {
        return Some(
            response
                .error
                .clone()
                .unwrap_or_else(|| "dispatch failed".to_string()),
        );
    }
    if let Some(failed) = response
        .effect_results
        .iter()
        .flatten()
        .find(|r| !r.success)
    {
        return Some(
            failed
                .error
                .clone()
                .unwrap_or_else(|| format!("{} failed", spelled(&failed.effect))),
        );
    }
    if !response.transitioned {
        return Some("no transition".to_string());
    }
    None
}

/// What a dispatch answers the model: `{ ok: true, emitted: [{ event, payload? }] }`, or `{ ok: false, error }`.
/// An event its trait declares `-> external` carries `external: true`; a tool answer reads only those (G-ORBITAL-CORE-290).
pub fn dispatch_outcome(response: &EventResponse) -> Value {
    let mut map = ValueMap::default();
    match dispatch_failure(response) {
        Some(error) => {
            map.insert("ok".into(), Value::Bool(false));
            map.insert("error".into(), Value::string(error));
        }
        None => {
            let emitted = response
                .emitted_events
                .iter()
                .map(|e| {
                    let mut event = ValueMap::default();
                    event.insert("event".into(), Value::string(e.event.clone()));
                    if let Some(payload) = &e.payload {
                        event.insert("payload".into(), payload.clone());
                    }
                    if e.external == Some(true) {
                        event.insert("external".into(), Value::Bool(true));
                    }
                    Value::object(event)
                })
                .collect();
            map.insert("ok".into(), Value::Bool(true));
            map.insert("emitted".into(), Value::Array(emitted));
        }
    }
    Value::object(map)
}

/// A `program/*` answer as its asker reads it, answered in place or deferred alike: a `program/dispatch` declared
/// input or event request answers the dispatch outcome ([`dispatch_outcome`]); a `wire` request answers the whole response, plus `failure` (the text [`dispatch_failure`] gives) when the
/// dispatch did not take effect, and an inbound delivery answers what the host answered, as does every other op. `args` is the ask the host was given.
pub fn program_answer(op: &str, args: &[Value], answer: Value) -> Result<Value, crate::effects::executor::SubstrateFailure> {
    let raw = op != "program/dispatch"
        || matches!(args, [Value::Object(_)])
        || matches!(args.get(2), Some(Value::Object(options)) if options.get("wire") == Some(&Value::Bool(true)));
    if raw {
        let wire = op == "program/dispatch" && matches!(args.get(2), Some(Value::Object(options)) if options.get("wire") == Some(&Value::Bool(true)));
        if wire {
            if let Ok(response) = orbital_core_base::value_deserialize::from_value::<EventResponse>(&answer) {
                if let (Some(failure), Value::Object(mut map)) = (dispatch_failure(&response), answer.clone()) {
                    map.insert("failure".into(), Value::string(failure));
                    return Ok(Value::Object(map));
                }
            }
        }
        return Ok(answer);
    }
    let response: EventResponse = orbital_core_base::value_deserialize::from_value(&answer).map_err(|e| {
        crate::effects::executor::SubstrateFailure { message: format!("program/dispatch: the host answered no event response: {e}"), errors: Vec::new() }
    })?;
    let mut outcome = dispatch_outcome(&response);
    // A keyed call that waited (`options.reply`) carries the answer it got as `reply { event, payload }`.
    if let (Value::Object(fields), Some(reply)) = (&mut outcome, answer.get("reply")) {
        fields.insert("reply".into(), reply.clone());
    }
    Ok(outcome)
}

/// The failure payload of every substrate, program or guest op, keyed or not: `{ error, kind?, errors? }`, `kind` the
/// first typed issue's, the issues kept so a coded refusal (`SESSION_ENDED`) reaches the asker.
pub fn failure_payload(failure: &crate::effects::executor::SubstrateFailure) -> Value {
    let mut payload = ValueMap::default();
    payload.insert("error".into(), Value::string(failure.message.clone()));
    if let Some(kind) = guest_failure_kind(&failure.errors) {
        payload.insert("kind".into(), kind);
    }
    if !failure.errors.is_empty() {
        payload.insert("errors".into(), Value::array(failure.errors.clone()));
    }
    Value::object(payload)
}

/// A refused or failed guest dispatch: the message, and one typed issue `{ kind, message }` naming why (`invalid`,
/// `denied`, `unsupported`, `io`), the `kind` the failure completion carries.
pub fn guest_failure(kind: orbital_core_base::os::OsErrorKind, message: impl Into<String>) -> crate::effects::executor::SubstrateFailure {
    let message = message.into();
    let mut issue = ValueMap::default();
    issue.insert("kind".into(), Value::string(kind.as_str().to_string()));
    issue.insert("message".into(), Value::string(message.clone()));
    crate::effects::executor::SubstrateFailure { message, errors: vec![Value::object(issue)] }
}

/// The failure of an ask the kernel found no host for (EXEC-STEP-7): its typed issue names kind `unavailable`, the
/// spelling a host's own refusal uses for "the host has no such action" (EXEC-DIST-13).
pub fn no_host_failure(message: impl Into<String>) -> crate::effects::executor::SubstrateFailure {
    let message = message.into();
    let mut issue = ValueMap::default();
    issue.insert("kind".into(), Value::string("unavailable".to_string()));
    issue.insert("message".into(), Value::string(message.clone()));
    crate::effects::executor::SubstrateFailure { message, errors: vec![Value::object(issue)] }
}

/// The `kind` a [`guest_failure`] names, from its typed issues.
pub fn guest_failure_kind(errors: &[Value]) -> Option<Value> {
    errors.first().and_then(|issue| issue.get("kind")).filter(|kind| kind.as_str().is_some()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use serde_json::Value as Json;

    const VECTORS: &str = include_str!("../../tests/fixtures/agent-ports/vectors.json");

    fn norm(json: Json) -> Json {
        match json {
            Json::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => Json::from(f as i64),
                _ => Json::Number(n),
            },
            Json::Array(items) => Json::Array(items.into_iter().map(norm).collect()),
            Json::Object(map) => Json::Object(map.into_iter().map(|(k, v)| (k, norm(v))).collect()),
            other => other,
        }
    }

    #[test]
    fn a_response_answers_the_model_the_same_way_for_every_shared_vector() {
        let fixture: Json = from_json_str(VECTORS).expect("the shared vectors parse");
        let vectors = fixture["dispatchOutcomes"]
            .as_array()
            .expect("dispatchOutcomes");
        assert!(
            vectors.len() >= 10,
            "the corpus carries the whole failure ladder"
        );
        for vector in vectors {
            let name = vector["name"].as_str().unwrap_or_default();
            let response: EventResponse =
                from_json_value(&vector["response"]).expect("a response");
            let outcome =
                norm(serde_json::to_value(dispatch_outcome(&response)).expect("serializes"));
            assert_eq!(outcome, norm(vector["outcome"].clone()), "{name}");
        }
    }

    #[test]
    fn a_dispatch_answer_is_shaped_by_its_ask_whether_answered_in_place_or_deferred() {
        let response = || from_json_value::<Value>(&(serde_json::to_value(EventResponse { success: true, transitioned: true, ..EventResponse::default() }).unwrap())).unwrap();
        let text = |s: &str| Value::string(s.to_string());
        let object = |json: Json| from_json_value::<Value>(&json).unwrap();
        let shaped = |args: Vec<Value>| program_answer("program/dispatch", &args, response()).map(|v| norm(serde_json::to_value(&v).unwrap()));
        let shaped_from = |answer: Result<Value, crate::effects::executor::SubstrateFailure>| norm(serde_json::to_value(answer.expect("shaped")).unwrap());
        let outcome = serde_json::json!({ "ok": true, "emitted": [] });
        assert_eq!(shaped(vec![text("O.T.GO"), object(serde_json::json!({})), object(serde_json::json!({ "orbital": "O", "event": "GO", "viewer": null }))]).unwrap(), outcome, "an event request");
        assert_eq!(shaped(vec![text("O.T.GO"), object(serde_json::json!({}))]).unwrap(), outcome, "a declared input");
        let raw = norm(serde_json::to_value(response()).unwrap());
        assert_eq!(shaped(vec![text("O.T.GO"), object(serde_json::json!({})), object(serde_json::json!({ "orbital": "O", "event": "GO", "wire": true }))]).unwrap(), raw, "control: a wire request answers the whole response");
        let hook = object(serde_json::json!({ "status": 200, "body": "{}" }));
        let inbound = program_answer("program/dispatch", &[object(serde_json::json!({ "inbound": "h", "body": "", "headers": {} }))], hook.clone()).unwrap();
        assert_eq!(inbound, hook, "control: an inbound delivery answers the handler's status and body");
        assert_eq!(program_answer("program/read", &[text("x")], text("y")).unwrap(), text("y"), "control: another op is not reshaped");
        assert!(program_answer("program/dispatch", &[text("O.T.GO"), object(serde_json::json!({}))], text("no response")).is_err(), "edge: a host that answers no event response fails");
        let mut counted = ValueMap::default();
        counted.insert("trait".into(), text("T"));
        counted.insert("from".into(), text("idle"));
        counted.insert("to".into(), text("idle"));
        counted.insert("event".into(), text("GO"));
        counted.insert("owner".into(), text("session"));
        counted.insert("crossing".into(), Value::Bool(false));
        counted.insert("firedArm".into(), Value::Number(1.0));
        counted.insert("effects".into(), Value::array(Vec::new()));
        let Value::Object(mut with_arm) = response() else { panic!("a response is a record") };
        with_arm.insert("transitions".into(), Value::array(vec![Value::Object(counted.into())]));
        assert_eq!(
            shaped_from(program_answer("program/dispatch", &[text("O.T.GO"), object(serde_json::json!({}))], Value::Object(with_arm))),
            outcome,
            "edge: a whole number the host answers as the kernel holds numbers (1.0) still reads as an event response"
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_wire_answer_of_a_refused_dispatch_carries_the_failure_text() {
        let text = |s: &str| Value::string(s.to_string());
        let object = |json: Json| from_json_value::<Value>(&json).unwrap();
        let kernel = crate::kernel::RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            std::sync::Arc::new(crate::entity_source::InMemoryEntityCache::new()) as std::sync::Arc<dyn crate::entity_source::EntitySource>,
            crate::support::config(),
        );
        let program = serde_json::json!({ "name": "p", "typeContractVersion": 1, "orbitals": [{
            "name": "O",
            "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Row", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "guard": ["=", 1, 2] }] } }]
        }] });
        kernel.register_schema(from_json_value(&program).expect("the program reads")).expect("the program registers");
        let outcomes = kernel.program_turn().dispatch("T", None, "GO", Value::Null).expect("GO dispatches");
        let refused = EventResponse::from_process_results(&outcomes, "T", "GO");
        let answer = from_json_value::<Value>(&serde_json::to_value(&refused).unwrap()).unwrap();
        let args = vec![text("O.T.GO"), object(serde_json::json!({})), object(serde_json::json!({ "orbital": "O", "event": "GO", "wire": true }))];
        let shaped = program_answer("program/dispatch", &args, answer).unwrap();
        assert_eq!(shaped.get("failure").and_then(Value::as_str), Some("guard-rejected"), "{shaped:?}");
        assert!(shaped.get("emittedEvents").is_some(), "the whole response is kept: {shaped:?}");
    }

    #[test]
    fn control_a_wire_answer_of_a_dispatch_that_took_effect_carries_no_failure() {
        let object = |json: Json| from_json_value::<Value>(&json).unwrap();
        let taken = EventResponse { success: true, transitioned: true, ..EventResponse::default() };
        let answer = from_json_value::<Value>(&serde_json::to_value(&taken).unwrap()).unwrap();
        let args = vec![Value::string("O.T.GO".to_string()), object(serde_json::json!({})), object(serde_json::json!({ "orbital": "O", "event": "GO", "wire": true }))];
        let shaped = program_answer("program/dispatch", &args, answer.clone()).unwrap();
        assert!(shaped.get("failure").is_none(), "{shaped:?}");
        assert_eq!(shaped, answer);
    }

    #[test]
    fn control_a_scripted_response_with_no_failure_is_not_reported_as_one() {
        let response = EventResponse {
            success: true,
            transitioned: true,
            ..EventResponse::default()
        };
        assert_eq!(dispatch_failure(&response), None);
    }

    #[test]
    fn a_host_answered_failure_names_its_first_issues_kind_as_an_in_place_failure_does() {
        let failure = guest_failure(orbital_core_base::os::OsErrorKind::Denied, "no".to_string());
        let payload = failure_payload(&failure);
        assert_eq!(payload.get("kind").and_then(Value::as_str), Some("denied"), "{payload:?}");
        assert_eq!(payload.get("error").and_then(Value::as_str), Some("no"));
        assert!(payload.get("errors").is_some(), "the issues are kept: {payload:?}");
    }

    #[test]
    fn control_a_failure_with_no_typed_issue_names_no_kind() {
        let payload = failure_payload(&crate::effects::executor::SubstrateFailure { message: "bad".to_string(), errors: Vec::new() });
        assert!(payload.get("kind").is_none() && payload.get("errors").is_none(), "{payload:?}");
    }
}

