//! The live stream's items and frames (EXEC-QUEUE-10, EXEC-DIST-9): which items a response makes, and how a client's
//! items are numbered and replayed after a reopen. A host holds the socket and sends what this hands it.

use super::*;
use crate::effects::{EventResponse, LiveBroadcastItem};
use std::collections::VecDeque;

/// Frames a connection was already sent that stay for a reopen naming an earlier one: what a dying socket swallowed.
pub const SENT_KEPT: u64 = 256;

/// The completion a host ran for a deferred call: which trait stepped, on what, for the tab that asked.
pub struct HostRan<'a> {
    pub orbital: Option<String>,
    pub trait_name: &'a str,
    pub event: &'a str,
    pub payload: &'a Value,
    pub entity_id: &'a str,
}

impl RuntimeKernel {
    /// The live items a request's `response` makes for the connection `client_id`: its persisted rows and the emits of
    /// program-wide traits a browser listens to, each for every other connection.
    pub fn live_items_of(&self, response: &EventResponse, client_id: Option<&str>) -> Vec<LiveBroadcastItem> {
        let mut items = LiveBroadcastItem::persisted(response, client_id);
        items.extend(LiveBroadcastItem::program_wide(self.program_wide_emits(response), client_id));
        items
    }

    /// [`Self::live_items_of`] across the JSON boundary: `EventResponse` in, `LiveBroadcastItem[]` out.
    pub fn live_items_json(&self, response_json: &str, client_id: Option<&str>) -> Result<String, String> {
        let response: EventResponse = orbital_core_base::json_value::parse_deep_json(response_json, "response_json")?;
        serde_json::to_string(&self.live_items_of(&response, client_id)).map_err(|e| e.to_string())
    }

    /// [`LiveBroadcastItem::frame_value`] across the JSON boundary: the `program/live` frame of one item.
    pub fn live_frame_json(item_json: &str) -> Result<String, String> {
        let item: LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        serde_json::to_string(&item.frame_value()).map_err(|e| e.to_string())
    }

    /// [`Self::live_items_of`] for a deferred completion: the asking tab also hears the program-wide emits, and gets
    /// the completion as a dispatch it folds when a browser runs a trait it stepped ([`Self::completion_push`]).
    pub fn live_items_of_completion(&self, ran: &HostRan<'_>, response: EventResponse, client_id: Option<&str>) -> Vec<LiveBroadcastItem> {
        let mut items = LiveBroadcastItem::persisted(&response, client_id);
        items.extend(LiveBroadcastItem::program_wide_completion(self.program_wide_emits(&response), client_id));
        items.extend(self.host_dispatch_item(ran, response, client_id));
        items
    }

    /// One live message of a running `call-service` (its site's `emit.onMessage`): `event` stamped as the calling trait
    /// `trait_name`, for the tab that asked only.
    pub fn live_message_item(&self, trait_name: &str, event: &str, payload: Value, client_id: Option<&str>) -> LiveBroadcastItem {
        let mut source = self.emit_source(trait_name);
        source.event_id = self.emit_event_id(trait_name, event);
        source.origin_client_id = client_id.map(str::to_string);
        LiveBroadcastItem {
            event: event.to_string(),
            payload: Some(payload),
            source,
            origin_client_id: client_id.map(str::to_string),
            target: crate::effects::LiveTarget::Origin,
            dispatch: None,
        }
    }

    /// [`Self::live_message_item`] across the JSON boundary: the payload JSON in, the `LiveBroadcastItem` JSON out.
    pub fn live_message_item_json(&self, trait_name: &str, event: &str, payload_json: &str, client_id: Option<&str>) -> Result<String, String> {
        let payload: Value = orbital_core_base::json_value::parse_deep_json(payload_json, "payload_json")?;
        serde_json::to_string(&self.live_message_item(trait_name, event, payload, client_id)).map_err(|e| e.to_string())
    }

    /// The dispatch a completion sends the tab that asked: with no asking tab, a trait of no orbital, or a completion
    /// that stepped nothing a browser runs, none.
    pub fn host_dispatch_item(&self, ran: &HostRan<'_>, response: EventResponse, client_id: Option<&str>) -> Option<LiveBroadcastItem> {
        let orbital = ran.orbital.clone().or_else(|| self.orbital_of_trait(ran.trait_name))?;
        let client_id = client_id?;
        let response = self.completion_push(ran.trait_name, response)?;
        let response = self.client_view(response);
        let payload = self.browser_completion_payload(ran.trait_name, ran.payload);
        Some(LiveBroadcastItem::dispatched(orbital, ran.trait_name, ran.event, &payload, crate::process_result::public_entity_id(ran.entity_id), response, client_id))
    }
}

/// Frames a client's window keeps unsent before the oldest is dropped.
pub const LIVE_FRAME_CAPACITY: usize = 4096;

/// The boot a kernel's frame ids carry: a frame id of another boot names nothing this kernel numbered.
pub fn live_boot_id() -> String {
    static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| {
        let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        format!("{millis:x}")
    })
    .clone()
}

impl RuntimeKernel {
    /// The cursor of a stream `client` opens after the frame `since` names; the client's window is made here when it has
    /// none. The window is part of the client's session record, so the session's end drops it (EXEC-DIST-9).
    pub fn live_resume(&self, client: &str, since: Option<&str>) -> Option<u64> {
        let key = dispatch_scope::table_key(Some(client))?;
        Some(self.records.write(&key, |record| record.live.get_or_insert_with(|| Box::new(LiveFrames::new(&live_boot_id(), LIVE_FRAME_CAPACITY))).resume(client, since)))
    }

    /// Number `item` as `client`'s next frame; false when the client has no window (it never opened a stream, or its
    /// session ended).
    pub fn live_admit(&self, client: &str, item: LiveBroadcastItem) -> bool {
        let Some(key) = dispatch_scope::table_key(Some(client)) else { return false };
        self.records.write_existing(dispatch_scope::KeyRef::of(&key), |record| record.live.as_mut().map(|frames| frames.admit(item))).flatten().is_some()
    }

    /// The first frame of `client` after `cursor` as `(n, id, item)`.
    pub fn live_next(&self, client: &str, cursor: u64) -> Option<(u64, String, LiveBroadcastItem)> {
        let key = dispatch_scope::table_key(Some(client))?;
        self.records.write_existing(dispatch_scope::KeyRef::of(&key), |record| record.live.as_mut().and_then(|frames| frames.next_after(client, cursor))).flatten()
    }

    /// How many frames `client`'s window keeps.
    pub fn live_kept(&self, client: &str) -> usize {
        let Some(key) = dispatch_scope::table_key(Some(client)) else { return 0 };
        self.records.read(&key, |record| record.live.as_deref().map_or(0, LiveFrames::kept)).unwrap_or(0)
    }

    /// [`Self::live_admit`] across the JSON boundary.
    pub fn live_admit_json(&self, client: &str, item_json: &str) -> Result<bool, String> {
        let item: LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        Ok(self.live_admit(client, item))
    }

    /// [`Self::live_next`] across the JSON boundary: `{ n, id, item }` or `null`.
    pub fn live_next_json(&self, client: &str, cursor: u64) -> Result<String, String> {
        match self.live_next(client, cursor) {
            Some((n, id, item)) => serde_json::to_string(&serde_json::json!({ "n": n, "id": id, "item": item })).map_err(|e| e.to_string()),
            None => Ok("null".to_string()),
        }
    }
}

/// One client's numbered live frames. It outlives the client's streams, so a frame made while no stream is open, or
/// written to a stream that was already gone, is sent when the client reopens after the last frame it applied.
pub struct LiveFrames {
    boot: String,
    capacity: usize,
    last: u64,
    sent: u64,
    frames: VecDeque<(u64, LiveBroadcastItem)>,
}

impl LiveFrames {
    pub fn new(boot: &str, capacity: usize) -> Self {
        Self { boot: boot.to_string(), capacity, last: 0, sent: 0, frames: VecDeque::new() }
    }

    /// Number `item` as the client's next frame.
    pub fn admit(&mut self, item: LiveBroadcastItem) {
        self.last += 1;
        self.frames.push_back((self.last, item));
    }

    /// The cursor of a stream `client` opens: after the frame `since` names (`<boot>-<n>`, the id of the last frame the
    /// client applied); with none, or one of another boot, after the last frame any of its streams was sent.
    pub fn resume(&mut self, client: &str, since: Option<&str>) -> u64 {
        let named = since.and_then(|since| since.rsplit_once('-')).and_then(|(boot, n)| Some((boot, n.parse::<u64>().ok()?)));
        match named {
            Some((boot, n)) if boot == self.boot && n <= self.last => {
                let oldest = self.frames.front().map_or(self.last + 1, |frame| frame.0);
                if n + 1 < oldest {
                    tracing::error!(target: orbital_core_base::logging::ns::SERVER_DATA, session = client, since = n, oldest, "session live stream resumed past its kept frames: items were dropped");
                }
                while self.frames.front().is_some_and(|frame| frame.0 <= n) {
                    self.frames.pop_front();
                }
                n
            }
            _ => self.sent,
        }
    }

    /// The first frame after `cursor` as `(id, item)`; sending it moves the sent mark and drops the frames sent long ago.
    pub fn next_after(&mut self, client: &str, cursor: u64) -> Option<(u64, String, LiveBroadcastItem)> {
        while self.frames.len() > self.capacity {
            if let Some((n, _)) = self.frames.pop_front() {
                if n > self.sent {
                    tracing::error!(target: orbital_core_base::logging::ns::SERVER_DATA, frame = n, session = client, "session live mailbox is full: an unsent item was dropped");
                }
            }
        }
        let at = self.frames.partition_point(|frame| frame.0 <= cursor);
        let (n, item) = self.frames.get(at).cloned()?;
        self.sent = self.sent.max(n);
        let sent = self.sent;
        while self.frames.front().is_some_and(|frame| frame.0 + SENT_KEPT <= sent) {
            self.frames.pop_front();
        }
        Some((n, format!("{}-{n}", self.boot), item))
    }

    pub fn kept(&self) -> usize {
        self.frames.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> RuntimeKernel {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default())
    }

    #[test]
    fn ending_a_session_drops_its_clients_live_window_and_no_other() {
        let kernel = kernel();
        let ana = kernel.open_session_stream("ana");
        let _ben = kernel.open_session_stream("ben");
        for client in ["ana", "ben"] {
            kernel.live_resume(client, None).unwrap();
            assert!(kernel.live_admit(client, item("ONE")));
        }
        assert_eq!((kernel.live_kept("ana"), kernel.live_kept("ben")), (1, 1), "control: both windows hold their frame");
        drop(ana);
        assert!(kernel.session_ended("ana"));
        assert_eq!(kernel.live_kept("ana"), 0);
        assert!(kernel.live_next("ana", 0).is_none());
        assert!(!kernel.live_admit("ana", item("TWO")), "an ended session's window is not made again by an admit");
        assert_eq!(kernel.live_kept("ben"), 1, "control: another client keeps its own window");
        assert_eq!(kernel.live_next("ben", 0).map(|frame| frame.2.event).as_deref(), Some("ONE"));
    }

    fn item(event: &str) -> LiveBroadcastItem {
        LiveBroadcastItem::call_message(event.to_string(), Value::Null, "Feed".to_string(), Some("c1".to_string()))
    }

    fn take(frames: &mut LiveFrames, cursor: &mut u64) -> Option<(String, String)> {
        let (n, id, item) = frames.next_after("c1", *cursor)?;
        *cursor = n;
        Some((id, item.event))
    }

    #[test]
    fn a_reopen_naming_the_last_applied_frame_gets_only_what_came_after_it() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        let mut cursor = frames.resume("c1", None);
        let (id, _) = take(&mut frames, &mut cursor).unwrap();
        frames.admit(item("TWO"));
        let mut again = frames.resume("c1", Some(&id));
        assert_eq!(take(&mut frames, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
        assert!(take(&mut frames, &mut again).is_none());
    }

    #[test]
    fn control_a_reopen_naming_no_frame_starts_after_the_last_frame_sent() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        let mut cursor = frames.resume("c1", None);
        take(&mut frames, &mut cursor).unwrap();
        frames.admit(item("TWO"));
        let mut again = frames.resume("c1", None);
        assert_eq!(take(&mut frames, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_a_frame_id_of_another_boot_resumes_like_no_id() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        let mut cursor = frames.resume("c1", None);
        take(&mut frames, &mut cursor).unwrap();
        frames.admit(item("TWO"));
        let mut again = frames.resume("c1", Some("other-7"));
        assert_eq!(take(&mut frames, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_sent_frames_beyond_the_kept_window_are_dropped_and_unsent_ones_stay() {
        let mut frames = LiveFrames::new("b", 1024);
        let mut cursor = 0;
        for n in 0..(SENT_KEPT + 40) {
            frames.admit(item(&format!("E{n}")));
            assert!(take(&mut frames, &mut cursor).is_some());
        }
        assert_eq!(frames.kept() as u64, SENT_KEPT);
        frames.admit(item("UNSENT"));
        assert_eq!(frames.kept() as u64, SENT_KEPT + 1);
    }

    #[test]
    fn frame_ids_number_from_one_under_the_boot() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        assert_eq!(frames.next_after("c1", 0).map(|f| f.1).as_deref(), Some("b-1"));
    }
}
