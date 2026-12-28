//! What a host's refused answer means to a client: the one reader every client calls (EXEC-DIST-9, EXEC-DIST-19).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::client::http::BridgeError;
use orbital_core_base::failure::{Refusal, SessionRefusal};
use serde::Serialize;

/// A host's refusal, as a client acts on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRefusal {
    /// The host no longer holds this client's session: the client runs the kernel's reseed plan.
    SessionEnded { reason: String },
    /// The refusal's body is the host's event response (an input the host refuses): the client reads it as the answer.
    Answered,
    /// Any other answer: the client's own failure handling applies.
    Other,
}

/// [`HostRefusal`] as JSON for a host that reads the kernel's answers as text (wasm, the C ABI).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalWire {
    /// The host's text for the session end; absent when the answer ends no session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// The body of this refused answer is an event response the client reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered: Option<bool>,
}

impl From<HostRefusal> for RefusalWire {
    fn from(refusal: HostRefusal) -> Self {
        match refusal {
            HostRefusal::SessionEnded { reason } => Self { ended: Some(reason), answered: None },
            HostRefusal::Answered => Self { ended: None, answered: Some(true) },
            HostRefusal::Other => Self { ended: None, answered: None },
        }
    }
}

/// Reads a host's answer by its HTTP `status` and `body`: a session end is the `(code, status)` of
/// [`SessionRefusal::Ended`] and nothing else (the reserved-id refusal names no client, so it is no session end).
pub fn refusal_of_answer(status: u16, body: &str) -> HostRefusal {
    let ended = SessionRefusal::Ended.refusal();
    let Ok(answer) = orbital_core_base::json_value::from_json_str::<serde_json::Value>(body) else { return HostRefusal::Other };
    // std-http-dispatch answers a refused input 403 with the EventResponse as its body; `success` tells it from `{ error, code }`.
    if status == 403 && answer.get("success").is_some() {
        return HostRefusal::Answered;
    }
    if status != ended.status || answer.get("code").and_then(serde_json::Value::as_str) != Some(ended.code) {
        return HostRefusal::Other;
    }
    let reason = answer.get("error").and_then(serde_json::Value::as_str).unwrap_or("the session ended");
    HostRefusal::SessionEnded { reason: reason.to_string() }
}

/// A posted leg's answer by its HTTP `status` and `body`, the one reading every client transport makes: a session end
/// ([`refusal_of_answer`]) is [`BridgeError::SessionEnded`], any other refusal keeps its body, and a `200` is the
/// host's response.
pub fn answer_of_leg(status: u16, body: &str) -> Result<crate::effects::response::EventResponse, BridgeError> {
    if status >= 400 {
        match refusal_of_answer(status, body) {
            HostRefusal::SessionEnded { reason } => return Err(BridgeError::SessionEnded(reason)),
            HostRefusal::Answered => {}
            HostRefusal::Other => return Err(BridgeError::Refused { status, body: body.to_string() }),
        }
    } else if status != 200 {
        return Err(BridgeError::Server(body.to_string()));
    }
    orbital_core_base::json_value::program_from_json(body.as_bytes()).map_err(|e| BridgeError::Parse(e.to_string()))
}

/// Whether a post got no usable answer, which the person is told with a notice: nothing came back, what came back was
/// unreadable, or the host answered 500, 502, 503 or 504 without stating a refusal of the kernel's own by its `code`.
pub fn got_no_answer(error: &BridgeError) -> bool {
    match error {
        BridgeError::Network(_) | BridgeError::Parse(_) => true,
        BridgeError::Refused { status: status @ (500 | 502..=504), body } => !states_refusal(*status, body),
        _ => false,
    }
}

fn states_refusal(status: u16, body: &str) -> bool {
    let Ok(answer) = orbital_core_base::json_value::from_json_str::<serde_json::Value>(body) else { return false };
    let code = answer.get("code").and_then(serde_json::Value::as_str);
    Refusal::STATED_AT_SERVER_STATUS.iter().any(|stated| stated.status == status && Some(stated.code) == code)
}

/// A host's answer to `POST /api/orbitals/register` by its HTTP `status` and `body`: what it declared, or why it
/// refused. A host with no register route (`404`, `405`) declares nothing, and its circuit state is carried on every
/// leg.
pub fn topology_of_register(status: u16, body: &str) -> Result<crate::client::bridge::HostTopology, BridgeError> {
    if matches!(status, 404 | 405) {
        return Ok(crate::client::bridge::HostTopology::CarriesCircuitState);
    }
    if status >= 400 {
        return Err(BridgeError::Refused { status, body: body.to_string() });
    }
    let answer: serde_json::Value = orbital_core_base::json_value::from_json_str(body).map_err(|e| BridgeError::Parse(e.to_string()))?;
    if answer.get("success").and_then(serde_json::Value::as_bool) == Some(false) {
        return Err(BridgeError::Server(format!("register refused: {answer}")));
    }
    crate::client::bridge::HostTopology::from_register_answer(&answer).map_err(BridgeError::Parse)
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

    // EXEC-DIST-22.
    #[test]
    fn only_a_missing_answer_or_an_unstated_server_fault_is_no_answer() {
        let refused = |status, body: &str| got_no_answer(&BridgeError::Refused { status, body: body.to_string() });
        assert!(got_no_answer(&BridgeError::Network("offline".to_string())));
        for status in [500, 502, 503, 504] {
            assert!(refused(status, ""), "{status}");
        }
        assert!(refused(500, r#"{"code":"EVENT_PROCESSING_ERROR"}"#));
        assert!(!refused(503, r#"{"code":"PROGRAM_REREGISTERED"}"#));
        for status in [403, 404, 409, 429, 501] {
            assert!(!refused(status, ""), "{status}");
        }
        assert!(!got_no_answer(&BridgeError::InvalidRequest("this host has no server".to_string())));
        assert!(!got_no_answer(&BridgeError::SessionEnded("gone".to_string())));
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
    fn a_403_carrying_a_response_is_the_answer_and_one_carrying_an_error_is_not() {
        assert_eq!(refusal_of_answer(403, r#"{"success":false,"transitioned":false}"#), HostRefusal::Answered);
        assert_eq!(refusal_of_answer(403, r#"{"error":"no","code":"FORBIDDEN"}"#), HostRefusal::Other);
    }

    #[test]
    fn the_json_names_the_end_only_when_the_answer_ends_the_session() {
        let json = refusal_of_answer_json(409, r#"{"code":"SESSION_ENDED","error":"gone"}"#).unwrap();
        assert_eq!(json, r#"{"ended":"gone"}"#);
        assert_eq!(refusal_of_answer_json(200, "{}").unwrap(), "{}");
    }
}
