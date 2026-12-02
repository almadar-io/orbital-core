//! What a host's refused answer means to a client: the one reader every client calls (EXEC-DIST-9, EXEC-DIST-19).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::failure::SessionRefusal;
use serde::Serialize;

/// A host's refusal, as a client acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRefusal {
    /// The host no longer holds this client's session: the client runs the kernel's reseed plan.
    SessionEnded { reason: String },
    /// Any other answer: the client's own failure handling applies.
    Other,
}

/// [`HostRefusal`] as JSON for a host that reads the kernel's answers as text (wasm, the C ABI).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalWire {
    pub session_ended: bool,
    /// The host's own text for a session end.
    pub reason: Option<String>,
}

impl From<HostRefusal> for RefusalWire {
    fn from(refusal: HostRefusal) -> Self {
        match refusal {
            HostRefusal::SessionEnded { reason } => Self { session_ended: true, reason: Some(reason) },
            HostRefusal::Other => Self { session_ended: false, reason: None },
        }
    }
}

/// Reads a host's answer by its HTTP `status` and `body`: a session end is the `(code, status)` of
/// [`SessionRefusal::Ended`] and nothing else (the reserved-id refusal names no client, so it is no session end).
pub fn refusal_of_answer(status: u16, body: &str) -> HostRefusal {
    let ended = SessionRefusal::Ended.refusal();
    let Ok(answer) = serde_json::from_str::<serde_json::Value>(body) else { return HostRefusal::Other };
    if status != ended.status || answer.get("code").and_then(serde_json::Value::as_str) != Some(ended.code) {
        return HostRefusal::Other;
    }
    let reason = answer.get("error").and_then(serde_json::Value::as_str).unwrap_or("the session ended");
    HostRefusal::SessionEnded { reason: reason.to_string() }
}

/// [`refusal_of_answer`] as the JSON a text host reads.
pub fn refusal_of_answer_json(status: u16, body: &str) -> Result<String, String> {
    serde_json::to_string(&RefusalWire::from(refusal_of_answer(status, body))).map_err(|e| format!("refusal: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_409_session_ended_is_a_session_end_with_the_hosts_text() {
        let answer = r#"{"code":"SESSION_ENDED","error":"session s1 ended"}"#;
        assert_eq!(refusal_of_answer(409, answer), HostRefusal::SessionEnded { reason: "session s1 ended".to_string() });
        assert_eq!(refusal_of_answer(409, r#"{"code":"SESSION_ENDED"}"#), HostRefusal::SessionEnded { reason: "the session ended".to_string() });
    }

    #[test]
    fn the_reserved_id_refusal_is_not_a_session_end() {
        assert_eq!(refusal_of_answer(400, r#"{"code":"INVALID_REQUEST","error":"reserved"}"#), HostRefusal::Other);
    }

    #[test]
    fn another_409_or_a_wrong_status_or_a_non_json_body_is_other() {
        assert_eq!(refusal_of_answer(409, r#"{"code":"DISPATCH_PARKED"}"#), HostRefusal::Other);
        assert_eq!(refusal_of_answer(500, r#"{"code":"SESSION_ENDED"}"#), HostRefusal::Other);
        assert_eq!(refusal_of_answer(409, "not json"), HostRefusal::Other);
    }

    #[test]
    fn the_json_reads_back_as_camel_case() {
        let json = refusal_of_answer_json(409, r#"{"code":"SESSION_ENDED","error":"gone"}"#).unwrap();
        assert_eq!(json, r#"{"sessionEnded":true,"reason":"gone"}"#);
        assert_eq!(refusal_of_answer_json(200, "{}").unwrap(), r#"{"sessionEnded":false,"reason":null}"#);
    }
}
