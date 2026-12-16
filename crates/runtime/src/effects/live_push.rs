//! SSE wire items — the Rust mirror of the TS runtime's two push channels
//! (`groovy-inventing-cloud.md` Program A, §156):
//!
//! - [`StreamItem`]: `POST /api/orbitals/:orbital/events?stream=true` incremental item
//!   sequence, mirroring `OrbitalServerRuntime.ts`'s `onPush`/`sendSSEEvent` shapes
//!   (`{type:'event'|'effect'|'complete'|'error', data, timestamp}`).
//! - [`LiveBroadcastItem`]: the persistent `GET /api/events` channel's payload
//!   (`OrbitalServerRuntime.ts:344-356`), fanned out to every OTHER connected client.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::{Deserialize, Serialize};

use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
use orbital_core_base::client_effect::ClientEffect;
use crate::effects::response::EventResponse;
use orbital_core_base::value::Value;

/// `{ message: string }` — the `data` payload of a `type: "error"` stream item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamErrorData {
    pub message: String,
}

/// The `{type, data}` half of a [`StreamItem`] — adjacently tagged so the wire reads
/// `{"type":"event","data":{...}}`, matching `sendSSEEvent`'s `ev` argument exactly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "lowercase")]
pub enum StreamItemPayload {
    /// One entry of `emittedEvents`, pushed as it fires (`onPush({type:'event', ...})`).
    Event(EmittedEvent),
    /// One `clientEffects` entry, pushed as it fires.
    Effect(ClientEffect),
    /// The full response, sent once processing finishes successfully.
    Complete(Box<EventResponse>),
    /// Sent instead of `complete` when processing throws.
    Error(StreamErrorData),
}

/// One SSE frame on the `?stream=true` branch of `POST /api/orbitals/:orbital/events`.
/// `timestamp` sits alongside `type`/`data` (never nested under `data`) — mirrors
/// `sendSSEEvent(res, { type, data, timestamp: Date.now() })` byte for byte.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamItem {
    #[serde(flatten)]
    pub payload: StreamItemPayload,
    /// Milliseconds since the Unix epoch (`Date.now()` on the TS side).
    pub timestamp: i64,
}

impl StreamItem {
    pub fn of_outcomes(outcomes: &[(String, crate::ProcessEventResult)]) -> Vec<Self> {
        let mut items = Vec::new();
        for (trait_name, result) in outcomes {
            for effect_result in &result.effect_results {
                if let Some(effect) = ClientEffect::from_result_in(effect_result, Some((trait_name.as_str(), crate::process_result::frame_row(&result.entity_id)))) {
                    items.push(Self::effect(effect));
                } else if let orbital_core_base::effect_types::Effect::Emit { event, payload } = &effect_result.effect {
                    items.push(Self::event(EmittedEvent {
                        event: event.clone(),
                        payload: (!payload.is_null()).then(|| payload.clone()),
                        source: Some(result.emit_source.clone()),
                    }));
                }
            }
        }
        items
    }

    pub fn event(event: EmittedEvent) -> Self {
        Self {
            payload: StreamItemPayload::Event(event),
            timestamp: orbital_core_base::time_util::now_millis(),
        }
    }

    pub fn effect(effect: ClientEffect) -> Self {
        Self {
            payload: StreamItemPayload::Effect(effect),
            timestamp: orbital_core_base::time_util::now_millis(),
        }
    }

    pub fn complete(response: EventResponse) -> Self {
        Self {
            payload: StreamItemPayload::Complete(Box::new(response)),
            timestamp: orbital_core_base::time_util::now_millis(),
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            payload: StreamItemPayload::Error(StreamErrorData {
                message: message.into(),
            }),
            timestamp: orbital_core_base::time_util::now_millis(),
        }
    }
}

/// Who a live item goes to (`target` of the JS `LiveBroadcastItem`): `Peers`, every other connection whose viewer may read
/// the item's row; `Origin`, only the connection of the request that made it (a running call's live message).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveTarget {
    #[default]
    Peers,
    Origin,
}

impl LiveTarget {
    fn is_peers(&self) -> bool {
        *self == LiveTarget::Peers
    }
}

/// One persist-envelope success emit, handed to the live-broadcast sink. Mirror of
/// `LiveBroadcastItem` (`OrbitalServerRuntime.ts:344-356`) — fanned out to every OTHER
/// connected client on `GET /api/events`, excluding `originClientId`'s own connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveBroadcastItem {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    pub source: BusEventSource,
    /// `clientId` of the request that produced this emit; excluded from delivery by the
    /// transport (never re-delivered to its own origin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "LiveTarget::is_peers")]
    pub target: LiveTarget,
    /// Set when the item is a dispatch the host ran on its own (the JS `HostDispatchItem`): the client folds its
    /// response and never runs it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<HostDispatch>,
}

/// A dispatch the host ran on its own, as the `{ type: dispatch }` `/api/events` frame carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostDispatch {
    pub orbital_name: String,
    pub request: Value,
    pub response: Box<EventResponse>,
}

impl LiveBroadcastItem {
    /// The rows a viewer's `@read` judges for this item: the written row and the row as it was for a `before: true`
    /// persist (its payload is the `{ data, before }` envelope, marked by `source.persist_before`), else the payload.
    pub fn judged_rows(&self) -> Vec<Value> {
        match (&self.payload, self.source.persist_before) {
            (Some(Value::Object(envelope)), Some(true)) => ["data", "before"].iter().filter_map(|key| envelope.get(*key).cloned()).collect(),
            (Some(Value::Object(fields)), _) => vec![Value::Object(fields.clone())],
            _ => vec![Value::object(orbital_core_base::value::ValueMap::default())],
        }
    }

    /// The emits of program-wide traits a browser listens to ([`crate::kernel::RuntimeKernel::program_wide_emits`]): each
    /// goes to every connection but the request's own (EXEC-DIST-9).
    pub fn program_wide(emitted: Vec<EmittedEvent>, client_id: Option<&str>) -> Vec<Self> {
        emitted
            .into_iter()
            .map(|emitted| Self {
                event: emitted.event,
                payload: emitted.payload,
                source: emitted.source.unwrap_or_default(),
                origin_client_id: client_id.map(str::to_string),
                target: LiveTarget::Peers,
                dispatch: None,
            })
            .collect()
    }

    /// [`Self::program_wide`] for a deferred completion: no browser runs the program-wide trait and no request answer
    /// carries its emits, so the client that asked receives each one too (EXEC-DIST-9). With no asking client each goes
    /// to every connection once.
    pub fn program_wide_completion(emitted: Vec<EmittedEvent>, client_id: Option<&str>) -> Vec<Self> {
        let peers = Self::program_wide(emitted, client_id);
        let Some(client_id) = client_id else { return peers };
        let origin: Vec<Self> = peers
            .iter()
            .map(|item| Self { target: LiveTarget::Origin, origin_client_id: Some(client_id.to_string()), ..item.clone() })
            .collect();
        peers.into_iter().chain(origin).collect()
    }

    /// The `persist` effect's success emits of `response`: each goes to every connection but the request's own.
    pub fn persisted(response: &EventResponse, client_id: Option<&str>) -> Vec<Self> {
        response
            .emitted_events
            .iter()
            .filter_map(|emitted| {
                let source = emitted.source.as_ref().filter(|s| s.persist_success == Some(true))?;
                Some(Self {
                    event: emitted.event.clone(),
                    payload: emitted.payload.clone(),
                    source: BusEventSource { persist_success: None, ..source.clone() },
                    origin_client_id: client_id.map(str::to_string),
                    target: LiveTarget::Peers,
                    dispatch: None,
                })
            })
            .collect()
    }

    /// A deferred completion's dispatch (EXEC-QUEUE-10): it goes to the connection whose request deferred the key,
    /// which folds the response the way it folds its own request's. `request` is the `{ event, payload?, targetTrait,
    /// entityId? }` the completion ran as.
    pub fn dispatched(
        orbital_name: String,
        trait_name: &str,
        event: &str,
        payload: &Value,
        entity_id: &str,
        response: EventResponse,
        client_id: &str,
    ) -> Self {
        let mut request = orbital_core_base::value::ValueMap::new();
        request.insert("event".into(), Value::string(event.to_string()));
        if !matches!(payload, Value::Null) {
            request.insert("payload".into(), payload.clone());
        }
        request.insert("targetTrait".into(), Value::string(trait_name.to_string()));
        request.insert("entityId".into(), Value::string(entity_id.to_string()));
        Self {
            event: event.to_string(),
            payload: None,
            source: BusEventSource::from_trait(trait_name.to_string()),
            origin_client_id: Some(client_id.to_string()),
            target: LiveTarget::Origin,
            dispatch: Some(HostDispatch { orbital_name, request: Value::object(request), response: Box::new(response) }),
        }
    }

    /// A running call's live message (`emit.onMessage`): it goes to the connection of the request that made the call.
    pub fn call_message(event: String, payload: Value, trait_name: String, client_id: Option<String>) -> Self {
        Self {
            event,
            payload: Some(payload),
            source: BusEventSource::from_trait(trait_name),
            origin_client_id: client_id,
            target: LiveTarget::Origin,
            dispatch: None,
        }
    }

    /// Whether the connection `client_id` receives this item: an `Origin` item only the connection that made the
    /// request; a `Peers` item every other connection whose viewer `readable` admits (the JS twin: `liveRecipients`).
    pub fn delivered_to(&self, client_id: Option<&str>, readable: impl FnOnce(&Self) -> bool) -> bool {
        match self.target {
            LiveTarget::Origin => client_id.is_some() && self.origin_client_id.as_deref() == client_id,
            LiveTarget::Peers => {
                if client_id.is_some() && self.origin_client_id.as_deref() == client_id {
                    return false;
                }
                readable(self)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_str;

    fn item(target: LiveTarget, origin: Option<&str>) -> LiveBroadcastItem {
        LiveBroadcastItem {
            event: "E".to_string(),
            payload: None,
            source: BusEventSource::from_trait("T"),
            origin_client_id: origin.map(str::to_string),
            target,
            dispatch: None,
        }
    }

    fn emitted(event: &str) -> EmittedEvent {
        EmittedEvent { event: event.to_string(), payload: None, source: Some(BusEventSource::from_trait("Lister")) }
    }

    // EXEC-DIST-9: a completion routed to a program-wide trait runs in the program session, and the client that asked
    // still receives its result: no browser runs that trait, so its emits reach the asker as well as the peers.
    #[test]
    fn a_program_wide_emit_made_in_a_completion_reaches_the_client_that_asked_and_its_peers() {
        let items = LiveBroadcastItem::program_wide_completion(vec![emitted("ANSWERED")], Some("a"));
        assert!(items.iter().any(|i| i.event == "ANSWERED" && i.delivered_to(Some("a"), |_| true)), "the asker hears the answer");
        assert!(items.iter().any(|i| i.event == "ANSWERED" && i.delivered_to(Some("b"), |_| true)), "a peer hears it too");
        assert_eq!(items.iter().filter(|i| i.delivered_to(Some("a"), |_| true)).count(), 1, "the asker hears it once");
    }

    #[test]
    fn control_a_program_wide_emit_made_in_a_request_reaches_only_the_peers() {
        let items = LiveBroadcastItem::program_wide(vec![emitted("ANSWERED")], Some("a"));
        assert!(!items.iter().any(|i| i.delivered_to(Some("a"), |_| true)), "the request's own answer carries it");
        assert!(items.iter().any(|i| i.delivered_to(Some("b"), |_| true)));
    }

    #[test]
    fn edge_a_program_wide_completion_no_client_asked_for_reaches_every_connection_once() {
        let items = LiveBroadcastItem::program_wide_completion(vec![emitted("TICKED")], None);
        assert_eq!(items.iter().filter(|i| i.delivered_to(Some("a"), |_| true)).count(), 1);
    }

    #[test]
    fn an_origin_item_reaches_only_the_requesting_connection() {
        let live = item(LiveTarget::Origin, Some("a"));
        assert!(live.delivered_to(Some("a"), |_| panic!("an origin item is not read-filtered")));
        assert!(!live.delivered_to(Some("b"), |_| true));
        assert!(!live.delivered_to(None, |_| true), "control: a connection with no client id is nobody's origin");
        assert!(!item(LiveTarget::Origin, None).delivered_to(None, |_| true));
    }

    #[test]
    fn a_peers_item_skips_its_own_connection_and_obeys_the_viewers_read_policy() {
        let shared = item(LiveTarget::Peers, Some("a"));
        assert!(!shared.delivered_to(Some("a"), |_| true));
        assert!(shared.delivered_to(Some("b"), |_| true));
        assert!(shared.delivered_to(None, |_| true));
        assert!(!shared.delivered_to(Some("b"), |_| false), "control: a viewer who may not read the row is skipped");
    }

    #[test]
    fn a_deferred_completion_reaches_only_the_client_that_asked_as_a_dispatch_to_fold() {
        let mut response = EventResponse::success("idle");
        response.emitted_events = vec![EmittedEvent { event: "FILE_READ".to_string(), payload: None, source: Some(BusEventSource::from_trait("Reader")) }];
        let payload = Value::object(orbital_core_base::value::ValueMap::from_iter([("key".into(), Value::String(("r1".to_string()).into()))]));
        let item = LiveBroadcastItem::dispatched("Files".to_string(), "Reader", "READ_DONE", &payload, "singleton", response.clone(), "tab-1");
        assert!(item.delivered_to(Some("tab-1"), |_| false));
        assert!(!item.delivered_to(Some("tab-2"), |_| true), "control: another tab does not get it");
        let wire = serde_json::to_value(&item).unwrap();
        assert_eq!(wire["dispatch"]["orbitalName"], "Files");
        assert_eq!(wire["dispatch"]["request"], serde_json::json!({ "event": "READ_DONE", "payload": { "key": "r1" }, "targetTrait": "Reader", "entityId": "singleton" }));
        assert_eq!(wire["dispatch"]["response"]["emittedEvents"][0]["event"], "FILE_READ");
    }

    #[test]
    fn control_a_bus_item_carries_no_dispatch() {
        let wire = serde_json::to_value(item(LiveTarget::Peers, Some("a"))).unwrap();
        assert!(wire.get("dispatch").is_none(), "{wire}");
    }

    #[test]
    fn stream_item_event_shape() {
        let item = StreamItem::event(EmittedEvent {
            event: "DRAFT_CREATED".to_string(),
            payload: None,
            source: Some(BusEventSource::from_trait("NotePersistor")),
        });
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json.get("type"), Some(&serde_json::json!("event")));
        assert_eq!(
            json.get("data").and_then(|d| d.get("event")),
            Some(&serde_json::json!("DRAFT_CREATED"))
        );
        assert!(json.get("timestamp").is_some());
    }

    #[test]
    fn stream_item_complete_shape() {
        let item = StreamItem::complete(EventResponse::success("idle"));
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json.get("type"), Some(&serde_json::json!("complete")));
        assert!(json.get("data").and_then(|d| d.get("success")).is_some());
    }

    #[test]
    fn stream_item_error_shape() {
        let item = StreamItem::error("boom");
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json.get("type"), Some(&serde_json::json!("error")));
        assert_eq!(
            json.get("data").and_then(|d| d.get("message")),
            Some(&serde_json::json!("boom"))
        );
    }

    // P5: a host that hands the kernel the item as JSON (the TS host's liveItemDelivered) judges the same rows.
    #[test]
    fn a_before_persists_item_judges_its_written_and_prior_rows_after_a_json_round_trip() {
        let payload = from_json_str::<Value>(r#"{"data":{"id":"n1","assignee":"bob"},"before":{"id":"n1","assignee":"amy"}}"#).unwrap();
        let response = EventResponse {
            emitted_events: vec![EmittedEvent {
                event: "SAVED".to_string(),
                payload: Some(payload),
                source: Some(BusEventSource { persist_success: Some(true), persist_before: Some(true), ..BusEventSource::from_trait("Notes") }),
            }],
            ..Default::default()
        };
        let items = LiveBroadcastItem::persisted(&response, Some("tab-1"));
        let back: LiveBroadcastItem = from_json_str(&serde_json::to_string(&items[0]).unwrap()).unwrap();
        let assignees: Vec<String> = back.judged_rows().iter().map(|row| row.get_path("assignee").and_then(|v| v.as_str()).unwrap_or_default().to_string()).collect();
        assert_eq!(assignees, ["bob", "amy"]);
        assert_eq!(back.source.persist_success, None, "the persist mark is not carried to peers");
    }

    #[test]
    fn control_a_plain_items_judged_row_is_its_payload() {
        let mut item = item(LiveTarget::Peers, None);
        item.payload = Some(from_json_str::<Value>(r#"{"id":"n1","assignee":"bob"}"#).unwrap());
        assert_eq!(item.judged_rows().len(), 1);
        assert_eq!(item.judged_rows()[0].get_path("assignee").and_then(|v| v.as_str()), Some("bob"));
    }

    #[test]
    fn live_broadcast_item_round_trip() {
        let item = LiveBroadcastItem {
            event: "NoteCreated".to_string(),
            payload: None,
            source: BusEventSource::from_trait("NotePersistor"),
            origin_client_id: Some("client-1".to_string()),
            target: LiveTarget::Peers,
            dispatch: None,
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: LiveBroadcastItem = from_json_str(&json).unwrap();
        assert_eq!(back, item);
    }
}
