#[cfg(not(feature = "std"))]
use std::prelude::v1::*;
use crate::identity::{EventId, OrbitalId, TraitId};
use crate::value::Value;
use serde::Deserialize;
use serde::Serialize;


/// The `@event.source` keys of [`BusEventSource`] (core's `deliveryRecordValue`); the wire struct
/// also carries `pendingKey`, `persistSuccess`, `persistBefore` and `rows`, which a delivery record's value leaves out.
pub const BUS_EVENT_SOURCE_FIELDS: [&str; 11] = [
    "orbital",
    "orbitalId",
    "trait",
    "traitId",
    "eventId",
    "transition",
    "tick",
    "fromBridge",
    "dispatched",
    "originClientId",
    "instanceKey",
];

/// What a persist-success payload's rows are: rows of one entity, or a batch result whose operations each name theirs.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RowTag {
    Entity(String),
    Batch,
}

/// Mirror of `BusEventSource` (`bus.ts`). Identifies the origin of an emitted event —
/// cross-trait listeners filter on `orbital`/`trait`; the rest are debugging/dedup aids
/// the client-side bridge uses and the Rust kernel does not populate yet.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BusEventSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orbital: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "OrbitalId"))]
    pub orbital_id: Option<OrbitalId>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "trait")]
    pub r#trait: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "TraitId"))]
    pub trait_id: Option<TraitId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "EventId"))]
    pub event_id: Option<EventId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_bridge: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_client_id: Option<String>,
    /// Per-activation key a UI control stamps on the event it emits; never set by the kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_key: Option<Box<str>>,
    /// Set on a `persist` effect's `emit.success` envelope: the emit a live-push host fans out to the
    /// other connected clients. On the wire, not an `@event.source` binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_success: Option<bool>,
    /// Set beside `persist_success` when the persist declared `before: true`: the payload is its `{ data, before }`
    /// envelope, so the rows the push is about are `data` and `before`, not the payload itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_before: Option<bool>,
    /// Set beside `persist_success`: which entity's rows the payload carries, so each recipient's `@read` judges them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<RowTag>,
    /// The row of the emitting trait's entity that made the emit, when the trait's rows are addressed by a `per`
    /// listener (EXEC-STEP-1a). A listener with a `per` clause evaluates its own key; one without ignores this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_key: Option<String>,
    /// The emitting trait's declared emits, shared with the program (G-ORBITAL-CORE-290): what marks an emit external.
    #[serde(skip)]
    #[cfg_attr(feature = "ts-export", ts(skip))]
    pub declared_emits: Option<crate::value::Shared<Vec<crate::schema::types::EmitDefinition>>>,
}

impl BusEventSource {
    /// Whether the emitting trait declares `event` `-> external`: one of its outputs, not an internal step.
    pub fn declares_external(&self, event: &str) -> bool {
        self.declared_emits.as_ref().is_some_and(|emits| {
            emits.iter().any(|d| d.event == event && d.scope == Some(crate::schema::types::EventScope::External))
        })
    }
    /// The common case: a bare `{ trait: ... }` source (the emitting trait).
    pub fn from_trait(trait_name: impl Into<String>) -> Self {
        Self {
            r#trait: Some(trait_name.into()),
            ..Default::default()
        }
    }
}

/// One event a transition's effects emitted, carried back to the client to re-dispatch
/// in order. Mirror of `EmittedEvent` (`bus.ts`).
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmittedEvent {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "crate::held_values::serialize_held")]
    #[cfg_attr(feature = "ts-export", ts(type = "EventPayload"))]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<BusEventSource>,
    /// `true` when the emitting trait declares this event `-> external` (G-ORBITAL-CORE-290); the declared outputs an agent tool loop may hand its model; the kernel drops no emit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<bool>,
}


/// `ServerEffectResult.code` — mirror of core's `"not-found" | "no-row-key" | "duplicate-id" | "denied" | "derived-failed"`.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServerEffectCode {
    NotFound,
    NoRowKey,
    DuplicateId,
    /// A declared access policy refused a persist (`AccessDenied`, or the host's `RowWriteOutcome::Refused`); the
    /// result also reports `denied: true`. Set from that typed fact only, never from message text.
    Denied,
    /// A `@derived` field's expression could not be computed on the row being written, so nothing was written
    /// (EXEC-STEP-8).
    DerivedFailed,
    /// A write named an entity the program does not declare; nothing was written.
    UndeclaredEntity,
}

impl ServerEffectCode {
    /// The kebab-case spelling a failure payload and the wire carry.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not-found",
            Self::NoRowKey => "no-row-key",
            Self::DuplicateId => "duplicate-id",
            Self::Denied => "denied",
            Self::DerivedFailed => "derived-failed",
            Self::UndeclaredEntity => "undeclared-entity",
        }
    }
}

/// The event that releases a mounted trait on its host (`UNMOUNT_EVENT` in `@almadar/core`).
pub const UNMOUNT_EVENT: &str = "$UNMOUNT";

/// The event a monitored process's end or crash delivers to each monitor: `{ id, reason: "ended" | "crashed", error? }`.
pub const PROC_DOWN_EVENT: &str = "$PROC_DOWN";

/// The event a session's end delivers once to each program-wide trait that listens for it: `{ clientId }` (EXEC-DIST-20).
pub const SESSION_FREED_EVENT: &str = "$SESSION_FREED";

/// The event a tick firing carries on the wire (a `runTick` leg's `event`). Twin of
/// `@almadar/runtime` `tickEventKey`.
pub fn tick_event_key(tick: &str) -> String {
    ["$TICK_", tick].concat()
}
#[cfg(test)]
mod kernel_produced_tests {
    use super::PROC_DOWN_EVENT;

    #[test]
    fn the_kernel_produced_events_of_the_operator_table_include_proc_down() {
        assert!(crate::events::kernel_produced_events().iter().any(|e| e == PROC_DOWN_EVENT));
        assert!(!crate::events::kernel_produced_events().iter().any(|e| e == "$FOO"), "control: an unknown event is not kernel-produced");
    }
}
