//! The text a guest's client host ask travels in (EXEC-ENDPOINT-3a). The guest kernel writes the ask, a viewer relays it
//! with `program/host-ask`, the viewer's host answers it and writes its outcome as text, and
//! `program/dispatch { ask, answer } { guest }` fires the ask's declared route inside the guest. `.lolo` only moves the
//! two strings, so no value crosses the relay untyped.
use crate::json_value::from_json_str;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};

use crate::client_effect::HostAskCompletion;
use crate::failure::FailureKind;
use crate::value::{Value, ValueMap};

/// One client host ask a guest made: the op, its resolved arguments and where its answer returns in the guest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayedAsk {
    pub op: String,
    #[serde(default)]
    pub args: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<HostAskCompletion>,
}

/// The outcome a viewer's host reached for a relayed ask: `{ ok }` with the op's success payload, `{ error, kind }`, or
/// `{ unprovided }` naming the op when the host has no action for it (the kernel words that refusal, see
/// [`RelayedAnswer::refuse_unprovided`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RelayedAnswer {
    Ok { ok: Value },
    Refused { error: String, kind: String },
    Unprovided { unprovided: String },
    Cancelled { cancelled: bool },
}

impl RelayedAnswer {
    /// A host's answer for an ask it has no action for.
    pub fn for_unanswered(op: &str) -> RelayedAnswer {
        RelayedAnswer::Unprovided { unprovided: op.to_string() }
    }

    /// An `Unprovided` answer as the `unavailable` refusal `message` words for its op; any other answer unchanged.
    pub fn refuse_unprovided(self, message: impl FnOnce(&str) -> String) -> RelayedAnswer {
        match self {
            RelayedAnswer::Unprovided { unprovided } => RelayedAnswer::Refused { error: message(&unprovided), kind: FailureKind::Unavailable.as_str().to_string() },
            other => other,
        }
    }
}

/// The text of a base64 `data:` URL, which is the bytes the picked file holds; `None` for any other text.
fn base64_data_url_body(content: &str) -> Option<&str> {
    let (head, body) = content.strip_prefix("data:")?.split_once(',')?;
    if !head.ends_with(";base64") {
        return None;
    }
    let digits = body.trim_end_matches('=');
    let padding = body.len() - digits.len();
    (padding <= 2 && digits.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')).then_some(body)
}

/// `browser/read-file`: the bytes of a picked file value as the standard base64 of its data-URL content, `{ data, name,
/// size, type }`; the host reads nothing else and does not interpret the content.
pub fn picked_file(args: &[Value]) -> Result<Value, (FailureKind, &'static str)> {
    let [file] = args else {
        return Err((FailureKind::Invalid, "browser/read-file takes one picked file value"));
    };
    let Some(file) = file.as_object() else {
        return Err((FailureKind::Invalid, "browser/read-file takes one picked file value"));
    };
    let text = |field: &str| file.get(field).and_then(Value::as_str).map(str::to_string);
    let size = file.get("size").and_then(|size| match size {
        Value::Int(whole) => Some(Value::Int(*whole)),
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 => Some(Value::Int(*n as i64)),
        Value::Number(n) if n.is_finite() => Some(Value::Number(*n)),
        _ => None,
    });
    let (Some(name), Some(size), Some(kind), Some(content)) = (text("name"), size, text("type"), text("content")) else {
        return Err((FailureKind::Invalid, "browser/read-file: the value is not a picked file (name, size, type and content)"));
    };
    let Some(data) = base64_data_url_body(&content) else {
        return Err((FailureKind::Unavailable, "browser/read-file: the file content is not a base64 data URL, so it holds no bytes"));
    };
    let mut answer = ValueMap::default();
    answer.insert("data".into(), Value::string(data.to_string()));
    answer.insert("name".into(), Value::string(name));
    answer.insert("size".into(), size);
    answer.insert("type".into(), Value::string(kind));
    Ok(Value::object(answer))
}

/// [`picked_file`] as a host's answer to the ask.
pub fn read_picked_file(args: &[Value]) -> RelayedAnswer {
    match picked_file(args) {
        Ok(ok) => RelayedAnswer::Ok { ok },
        Err((kind, error)) => RelayedAnswer::Refused { error: error.to_string(), kind: kind.as_str().to_string() },
    }
}

/// The ask as the text a guest answer carries.
pub fn write(op: &str, args: &[Value], completion: Option<&HostAskCompletion>) -> String {
    let ask = RelayedAsk { op: op.to_string(), args: args.to_vec(), completion: completion.cloned() };
    serde_json::to_string(&ask).unwrap_or_default()
}

/// Read a relayed ask's text; refused unless it names a client host ask other than an identity ask or another relay.
pub fn relayed(arg: Option<&Value>, sites: &std::collections::BTreeMap<String, crate::runs_on::RunsOn>) -> Result<RelayedAsk, String> {
    let Some(text) = arg.and_then(Value::as_str) else {
        return Err("program/host-ask takes the ask text a guest answer carries".to_string());
    };
    let ask: RelayedAsk = from_json_str(text).map_err(|e| format!("program/host-ask: the ask is not one a guest wrote: {e}"))?;
    if ask.op == "program/host-ask" || crate::runs_on::is_identity_ask(&ask.op) {
        return Err(format!("program/host-ask: {} is not an ask a viewer answers for a guest", ask.op));
    }
    if crate::runs_on::runs_on_known(&ask.op, sites) != Some(crate::runs_on::RunsOn::Client) {
        return Err(format!("program/host-ask: {} is not a client host ask", ask.op));
    }
    Ok(ask)
}

/// Read a host's answer text.
pub fn answer(text: &str) -> Result<RelayedAnswer, String> {
    from_json_str(text).map_err(|e| format!("program/dispatch: the answer is not one a host wrote: {e}"))
}

/// The route event and payload the asking trait receives, as a browser host returns a host ask (EXEC-DIST-13): the
/// success route with the answer's fields and `key`, or the failure route with `{ error, kind, key }`. `None` when the
/// ask declared no route for that outcome, so nothing fires. An `Unprovided` answer is worded and refused first by the
/// kernel (`refuse_unprovided`); it has no route here.
pub fn route(ask: &RelayedAsk, outcome: &RelayedAnswer) -> Option<(String, Value)> {
    return_route(ask.completion.as_ref()?, outcome)
}

/// [`route`] for a host that holds the ask's return address itself (a native or terminal host answering its own
/// kernel's ask): the one place a host-ask outcome becomes its route event and payload.
pub fn return_route(completion: &HostAskCompletion, outcome: &RelayedAnswer) -> Option<(String, Value)> {
    let mut payload = ValueMap::default();
    let event = match outcome {
        RelayedAnswer::Ok { ok } => {
            if completion.os_answer == Some(true) {
                if !matches!(ok, Value::Null) {
                    payload.insert(crate::emit_contract::ANSWER_FIELD.into(), ok.clone());
                }
            } else if let Value::Object(fields) = ok {
                for (name, value) in fields.iter() {
                    payload.insert(name.clone(), value.clone());
                }
            }
            completion.success.clone()?
        }
        RelayedAnswer::Unprovided { .. } => return None,
        RelayedAnswer::Cancelled { .. } => completion.cancelled.clone()?,
        RelayedAnswer::Refused { error, kind } => {
            payload.insert("error".into(), Value::string(error.clone()));
            payload.insert("kind".into(), Value::string(kind.clone()));
            completion.failure.clone()?
        }
    };
    if let Some(key) = &completion.key {
        payload.insert("key".into(), Value::string(key.clone()));
    }
    Some((event, Value::object(payload)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(success: Option<&str>, failure: Option<&str>, key: Option<&str>) -> RelayedAsk {
        RelayedAsk {
            op: "audio/clock".into(),
            args: vec![],
            completion: Some(HostAskCompletion {
                trait_name: "Clock".into(),
                success: success.map(str::to_string),
                failure: failure.map(str::to_string),
                key: key.map(str::to_string),
                ..HostAskCompletion::default()
            }),
        }
    }

    fn field(payload: &Value, name: &str) -> Option<Value> {
        match payload {
            Value::Object(fields) => fields.get(name).cloned(),
            _ => None,
        }
    }

    #[test]
    fn an_answer_fires_the_success_route_with_its_fields_and_the_key() {
        let outcome = answer(r#"{"ok":{"audio":5,"wall":9}}"#).unwrap();
        let (event, payload) = route(&ask(Some("TICKED"), Some("FAILED"), Some("k1")), &outcome).unwrap();
        assert_eq!(event, "TICKED");
        assert_eq!(field(&payload, "audio"), Some(Value::from(5)));
        assert_eq!(field(&payload, "key"), Some(Value::string("k1".to_string())));
    }

    #[test]
    fn an_os_answer_reaches_its_route_under_value_beside_the_key() {
        let mut routed = ask(Some("READ"), None, Some("theme"));
        routed.completion.as_mut().unwrap().os_answer = Some(true);
        let outcome = answer(r#"{"ok":{"found":true}}"#).unwrap();
        let (_, payload) = route(&routed, &outcome).unwrap();
        let value = field(&payload, "value").expect("the answer");
        assert_eq!(field(&value, "found"), Some(Value::Bool(true)));
        assert_eq!(field(&payload, "found"), None);
        assert_eq!(field(&payload, "key"), Some(Value::string("theme".to_string())));
    }

    #[test]
    fn control_a_device_ask_answer_keeps_its_fields_flat() {
        let outcome = answer(r#"{"ok":{"found":true}}"#).unwrap();
        let (_, payload) = route(&ask(Some("READ"), None, None), &outcome).unwrap();
        assert_eq!(field(&payload, "found"), Some(Value::Bool(true)));
        assert_eq!(field(&payload, "value"), None);
    }

    #[test]
    fn a_refusal_fires_the_failure_route_with_error_and_kind() {
        let outcome = answer(r#"{"error":"no AudioContext","kind":"unavailable"}"#).unwrap();
        let (event, payload) = route(&ask(Some("TICKED"), Some("FAILED"), None), &outcome).unwrap();
        assert_eq!(event, "FAILED");
        assert_eq!(field(&payload, "kind"), Some(Value::string("unavailable".to_string())));
        assert_eq!(field(&payload, "key"), None, "edge: no key declared, none added");
    }

    #[test]
    fn a_cancelled_answer_fires_the_cancelled_route_with_the_key() {
        let mut routed = ask(Some("TAKEN"), Some("FAILED"), Some("k1"));
        routed.completion.as_mut().unwrap().cancelled = Some("DISMISSED".into());
        let outcome = answer(r#"{"cancelled":true}"#).unwrap();
        let (event, payload) = route(&routed, &outcome).unwrap();
        assert_eq!(event, "DISMISSED");
        assert_eq!(field(&payload, "key"), Some(Value::string("k1".to_string())));
    }

    #[test]
    fn control_a_cancelled_answer_with_no_cancelled_route_fires_nothing() {
        let outcome = answer(r#"{"cancelled":true}"#).unwrap();
        assert_eq!(route(&ask(Some("TAKEN"), Some("FAILED"), None), &outcome), None);
    }

    #[test]
    fn control_an_outcome_whose_route_the_ask_did_not_declare_fires_nothing() {
        let refused = answer(r#"{"error":"x","kind":"invalid"}"#).unwrap();
        assert!(route(&ask(Some("TICKED"), None, None), &refused).is_none());
        assert!(route(&RelayedAsk { op: "audio/clock".into(), args: vec![], completion: None }, &refused).is_none());
    }

    #[test]
    fn g_cross_1286_for_unanswered_is_unprovided_for_every_op() {
        for op in ["host/ask", "audio/clock"] {
            assert_eq!(RelayedAnswer::for_unanswered(op), RelayedAnswer::Unprovided { unprovided: op.into() });
        }
    }

    #[test]
    fn an_unprovided_answer_is_refused_as_unavailable() {
        let refused = RelayedAnswer::for_unanswered("audio/clock").refuse_unprovided(|op| format!("no {op}"));
        assert_eq!(refused, RelayedAnswer::Refused { error: "no audio/clock".into(), kind: FailureKind::Unavailable.as_str().into() });
        let answered = answer(r#"{"ok":1}"#).unwrap();
        assert_eq!(answered.clone().refuse_unprovided(|_| "x".into()), answered, "control: an answer is unchanged");
    }

    fn picked() -> serde_json::Value {
        serde_json::json!({ "name": "kick.wav", "size": 4, "type": "audio/wav", "content": "data:audio/wav;base64,AQIDBA==" })
    }

    fn value(json: serde_json::Value) -> Value {
        from_json_str(&json.to_string()).unwrap()
    }

    fn refusal_kind(args: &[Value]) -> Option<String> {
        match read_picked_file(args) {
            RelayedAnswer::Refused { kind, .. } => Some(kind),
            _ => None,
        }
    }

    #[test]
    fn browser_read_file_answers_the_base64_content_with_its_name_size_and_type() {
        let RelayedAnswer::Ok { ok } = read_picked_file(&[value(picked())]) else { panic!("an answer") };
        assert_eq!(
            crate::json_value::value_to_json(&ok),
            serde_json::json!({ "data": "AQIDBA==", "name": "kick.wav", "size": 4, "type": "audio/wav" })
        );
    }

    #[test]
    fn control_browser_read_file_refuses_a_value_that_is_not_a_picked_file_as_invalid() {
        let mut bad_size = picked();
        bad_size["size"] = serde_json::json!("big");
        let mut no_content = picked();
        no_content.as_object_mut().map(|fields| fields.remove("content"));
        for args in [vec![], vec![value(picked()), value(picked())], vec![Value::string("kick.wav".to_string())], vec![value(no_content)], vec![value(bad_size)]] {
            assert_eq!(refusal_kind(&args).as_deref(), Some("invalid"));
        }
    }

    #[test]
    fn control_browser_read_file_answers_unavailable_when_the_content_holds_no_bytes() {
        let mut text = picked();
        text["content"] = serde_json::json!("plain text");
        assert_eq!(refusal_kind(&[value(text)]).as_deref(), Some("unavailable"));
        let mut not_base64 = picked();
        not_base64["content"] = serde_json::json!("data:audio/wav;base64,AQ*DBA==");
        assert_eq!(refusal_kind(&[value(not_base64)]).as_deref(), Some("unavailable"));
    }

    #[test]
    fn an_ask_round_trips_through_its_text() {
        let text = write("audio/play-sound", &[Value::string("step".to_string())], ask(Some("A"), None, None).completion.as_ref());
        let back: RelayedAsk = from_json_str(&text).unwrap();
        assert_eq!(back.op, "audio/play-sound");
        assert_eq!(back.args, vec![Value::string("step".to_string())]);
        assert!(answer("not an answer").is_err(), "edge: text no host wrote is refused");
    }
}
