//! A failure is a named end that travels unchanged to whoever waits (EXEC-CALL-1): its class ([`FailureKind`]) and the
//! `(code, status)` a host answers it with ([`Refusal`]), each stated once here.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;
use serde::{Deserialize, Serialize};

/// The class of a failure: the spelling a failure payload carries in its `kind` field. Every per-port kind maps into it.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureKind {
    /// The host cannot do it, here or now (EXEC-STEP-7).
    Unavailable,
    /// The host's I/O or transport broke.
    Io,
    /// The work panicked: its asker hears this once, as an Erlang monitor hears `DOWN`.
    Crashed,
    /// The work ran and failed.
    Failed,
    Denied,
    Cancelled,
    Invalid,
    NotFound,
    Timeout,
    /// The callee, its session or its channel ended before it answered.
    Ended,
}

impl FailureKind {
    pub const ALL: [FailureKind; 10] = [
        FailureKind::Unavailable,
        FailureKind::Io,
        FailureKind::Crashed,
        FailureKind::Failed,
        FailureKind::Denied,
        FailureKind::Cancelled,
        FailureKind::Invalid,
        FailureKind::NotFound,
        FailureKind::Timeout,
        FailureKind::Ended,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FailureKind::Unavailable => "unavailable",
            FailureKind::Io => "io",
            FailureKind::Crashed => "crashed",
            FailureKind::Failed => "failed",
            FailureKind::Denied => "denied",
            FailureKind::Cancelled => "cancelled",
            FailureKind::Invalid => "invalid",
            FailureKind::NotFound => "not-found",
            FailureKind::Timeout => "timeout",
            FailureKind::Ended => "ended",
        }
    }

    /// The inverse of [`Self::as_str`]; `None` for a spelling no host sends.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

/// The `(code, status)` a host answers a refused or failed request with, the same on every host for the same failure.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    pub status: u16,
}

impl Refusal {
    const fn new(code: &'static str, status: u16) -> Self {
        Self { code, status }
    }

    /// A failure with no more specific name.
    pub const EVENT_PROCESSING_ERROR: Refusal = Refusal::new("EVENT_PROCESSING_ERROR", 500);
    pub const TRAIT_NOT_FOUND: Refusal = Refusal::new("TRAIT_NOT_FOUND", 404);
    pub const PAYLOAD_INVALID: Refusal = Refusal::new("PAYLOAD_INVALID", 400);
    /// A request malformed at its own protocol: the caller's fault.
    pub const INVALID_REQUEST: Refusal = Refusal::new("INVALID_REQUEST", 400);
    pub const SESSION_ENDED: Refusal = Refusal::new("SESSION_ENDED", 409);
    /// An access policy refused the request's own write.
    pub const DENIED: Refusal = Refusal::new("DENIED", 403);
    pub const PROGRAM_UNRESOLVED: Refusal = Refusal::new("PROGRAM_UNRESOLVED", 500);
    pub const LAZY_LOAD_FAILED: Refusal = Refusal::new("LAZY_LOAD_FAILED", 500);
    pub const LANGUAGE_DATA_UNAVAILABLE: Refusal = Refusal::new("LANGUAGE_DATA_UNAVAILABLE", 500);
    pub const NESTED_CROSSING: Refusal = Refusal::new("NESTED_CROSSING", 500);
    pub const LOAD_REFUSED: Refusal = Refusal::new("LOAD_REFUSED", 500);
    /// A host's answers do not resume the dispatch they were sent for: the host's fault, not the kernel's.
    pub const RESUME_REFUSED: Refusal = Refusal::new("RESUME_REFUSED", 400);
    pub const DISPATCH_CRASHED: Refusal = Refusal::new("DISPATCH_CRASHED", 500);
    pub const DISPATCH_ENDED: Refusal = Refusal::new("DISPATCH_ENDED", 503);
    pub const DISPATCH_REFUSED: Refusal = Refusal::new("DISPATCH_REFUSED", 503);
    pub const DISPATCH_CANCELLED: Refusal = Refusal::new("DISPATCH_CANCELLED", 499);
    pub const DISPATCH_TIMEOUT: Refusal = Refusal::new("DISPATCH_TIMEOUT", 504);
    pub const DISPATCH_NO_REPLY: Refusal = Refusal::new("DISPATCH_NO_REPLY", 500);
    pub const PROGRAM_REREGISTERED: Refusal = Refusal::new("PROGRAM_REREGISTERED", 503);
    /// A server's answer the program cannot take: it names what the program does not declare or breaks a declared shape.
    pub const INVALID_RESPONSE: Refusal = Refusal::new("INVALID_RESPONSE", 502);
    pub const TICK_NOT_FOUND: Refusal = Refusal::new("TICK_NOT_FOUND", 404);
    pub const PROCESS_NOT_FOUND: Refusal = Refusal::new("PROCESS_NOT_FOUND", 404);

    /// The 5xx refusals that state why the request was refused. [`Self::EVENT_PROCESSING_ERROR`] and
    /// [`Self::DISPATCH_CRASHED`] are not among them: they are the host's own fault.
    pub const STATED_AT_SERVER_STATUS: [Refusal; 11] = [
        Self::PROGRAM_UNRESOLVED,
        Self::LAZY_LOAD_FAILED,
        Self::LANGUAGE_DATA_UNAVAILABLE,
        Self::NESTED_CROSSING,
        Self::LOAD_REFUSED,
        Self::DISPATCH_ENDED,
        Self::DISPATCH_REFUSED,
        Self::DISPATCH_TIMEOUT,
        Self::DISPATCH_NO_REPLY,
        Self::PROGRAM_REREGISTERED,
        Self::INVALID_RESPONSE,
    ];
}

/// Why a request is refused at its session (EXEC-DIST-9, EXEC-DIST-19): the code and status every producer and every
/// client parser agrees on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRefusal {
    /// The session ended: the client mounts again with the frames it holds.
    Ended,
    /// The session id is reserved: it names no client.
    Reserved,
}

impl SessionRefusal {
    pub const fn of(reserved: bool) -> Self {
        if reserved { SessionRefusal::Reserved } else { SessionRefusal::Ended }
    }

    pub const fn refusal(self) -> Refusal {
        match self {
            SessionRefusal::Ended => Refusal::SESSION_ENDED,
            SessionRefusal::Reserved => Refusal::INVALID_REQUEST,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_names_itself_once_and_reads_back() {
        for kind in FailureKind::ALL {
            assert_eq!(FailureKind::from_name(kind.as_str()), Some(kind));
        }
        assert_eq!(FailureKind::from_name("tls"), None);
    }

    #[test]
    fn an_ended_session_is_409_and_a_reserved_id_is_400() {
        assert_eq!(SessionRefusal::of(false).refusal(), Refusal { code: "SESSION_ENDED", status: 409 });
        assert_eq!(SessionRefusal::of(true).refusal(), Refusal { code: "INVALID_REQUEST", status: 400 });
    }
}
