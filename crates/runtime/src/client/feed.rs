//! A client's live stream as the kernel reads it, whatever transport carries it: a numbered frame's id, the replays a
//! reopened stream drops, and what one frame's `data` holds. The client port and the native HTTP feed read frames here.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::client::http::{FeedItem, PushedDispatch};
use crate::effects::response::{EventRequest, EventResponse};
use orbital_core_base::value::Value;

/// A numbered frame's id, `<server boot>-<n>`: a reopened stream resumes after the last one applied.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FrameNumber {
    boot: String,
    n: u64,
}

fn parse_frame_number(id: &str) -> Option<FrameNumber> {
    let dash = id.rfind('-').filter(|dash| *dash > 0)?;
    Some(FrameNumber { boot: id[..dash].to_string(), n: id[dash + 1..].parse().ok()? })
}

/// The last numbered frame a client applied.
#[derive(Debug, Default)]
pub(crate) struct Seen(Option<FrameNumber>);

impl Seen {
    /// Whether the frame numbered `id` is new; a frame of the held boot not past the last one is a replay. A new numbered
    /// frame becomes the last one; a frame with no number is always new and moves nothing.
    pub(crate) fn fresh(&mut self, id: Option<&str>) -> bool {
        let Some(number) = id.and_then(parse_frame_number) else {
            return true;
        };
        if self.0.as_ref().is_some_and(|last| last.boot == number.boot && number.n <= last.n) {
            return false;
        }
        self.0 = Some(number);
        true
    }

    /// The `since` a reopened stream asks with: the last frame applied.
    pub(crate) fn since(&self) -> Option<String> {
        self.0.as_ref().map(|last| format!("{}-{}", last.boot, last.n))
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum FeedFrame {
    #[serde(rename_all = "camelCase")]
    Dispatch { orbital_name: String, request: EventRequest, response: EventResponse },
    Bus {
        event: String,
        #[serde(default)]
        payload: Option<Value>,
        #[serde(default)]
        source: Option<orbital_core_base::bus_event::BusEventSource>,
        #[serde(default)]
        target: crate::effects::LiveTarget,
    },
    Resync,
    #[serde(other)]
    Other,
}

/// What one frame's `data` carries: a dispatch the host ran on its own, a peer's persist, or nothing this client folds.
pub(crate) fn item_of_frame(data: &str) -> Result<Option<FeedItem>, String> {
    match orbital_core_base::json_value::from_json_str::<FeedFrame>(data).map_err(|e| e.to_string())? {
        FeedFrame::Dispatch { orbital_name, request, response } => {
            Ok(Some(FeedItem::Dispatch(PushedDispatch { orbital_name, request, response })))
        }
        FeedFrame::Bus { event, payload, source, target } => {
            let emitted = orbital_core_base::bus_event::EmittedEvent { event, payload, source };
            Ok(Some(match target {
                crate::effects::LiveTarget::Peers => FeedItem::Peer(emitted),
                crate::effects::LiveTarget::Origin => FeedItem::Origin(emitted),
            }))
        }
        FeedFrame::Resync => Ok(Some(FeedItem::Resync)),
        FeedFrame::Other => Ok(None),
    }
}
