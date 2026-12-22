//! The live stream's items and frames (EXEC-QUEUE-10, EXEC-DIST-9): which items a response makes, and how a client's
//! items are numbered and replayed after a reopen. A host holds the socket and sends what this hands it.

use super::*;
use crate::effects::{EventResponse, LiveBroadcastItem};
use orbital_core_base::value_serialize::ValueSerializeError;
use std::collections::VecDeque;

/// Frames a connection was already sent that stay for a reopen naming an earlier one: what a dying socket swallowed.
pub const SENT_KEPT: u64 = 256;

/// The completion a host ran for a deferred call: which trait stepped, on what, for the tab that asked.
pub struct HostRan<'a> {
    pub orbital: Option<String>,
    pub trait_name: &'a str,
    pub event: &'a str,
    pub payload: &'a Value,
    pub entity_id: Option<&'a str>,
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

    /// `item` as a `program/live` stream value, stamped by the dispatch clock ([`LiveBroadcastItem::stream_value`]).
    pub fn live_stream_value(&self, item: &LiveBroadcastItem) -> Value {
        item.stream_value(self.clock_now())
    }

    /// The stream value that tells a client that fell behind to reseed (`{ type: resync }`), stamped by the dispatch clock.
    pub fn live_resync_value(&self) -> Value {
        resync_stream_value(self.clock_now())
    }

    /// [`Self::live_stream_value`] across the JSON boundary: the `program/live` value of one item, with its feed text.
    pub fn live_frame_json(&self, item_json: &str) -> Result<String, String> {
        let item: LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        serde_json::to_string(&self.live_stream_value(&item)).map_err(|e| e.to_string())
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
        let response = self.client_view_for(response, client_id);
        let payload = self.browser_completion_payload(ran.trait_name, ran.payload);
        Some(LiveBroadcastItem::dispatched(orbital, ran.trait_name, ran.event, &payload, crate::process_result::public_entity_id(ran.entity_id.unwrap_or(crate::process_result::RUNTIME_SINGLETON)), response, client_id))
    }
}

/// Frames a client's window keeps unsent before the oldest is dropped.
pub const LIVE_FRAME_CAPACITY: usize = 4096;

/// The boot a kernel's frame ids carry: a frame id of another boot names nothing this kernel numbered.
pub fn live_boot_id() -> String {
    static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| format!("{:x}", orbital_core_base::time_util::now_millis())).clone()
}

/// One open live stream of a client (EXEC-DIST-9): while it is open the client's session lives, and it reads the
/// client's numbered frames from after the one it resumed at.
pub struct LiveStream {
    client: Arc<str>,
    cursor: u64,
    _session: session_life::SessionStream,
}

/// One frame a live stream sends: its id (`<boot>-<n>`) and the item.
pub struct LiveFrame {
    pub id: String,
    pub item: LiveBroadcastItem,
}

impl LiveFrame {
    /// The `program/live` frame `client` receives at `now_ms`: the item's [`LiveBroadcastItem::stream_value`] with
    /// its `id`.
    pub fn value(&self, client: &str, now_ms: f64) -> Value {
        let written = self.item.written_stream_value(now_ms);
        let frame = or_resync(written, Some(&self.id), Some(client), || resync_stream_value(now_ms));
        let Value::Object(fields) = frame else { return frame };
        let mut fields = orbital_core_base::value::ValueMap::clone(&fields);
        fields.insert("id".to_string().into(), Value::string(self.id.clone()));
        Value::object(fields)
    }
}

impl LiveBroadcastItem {
    /// The item as a `program/live` stream value at `now_ms`: its [`Self::frame_value`] (`{ type: resync }` for a
    /// resync), and `text`, the frame std-live-feed sends: `{ type, …, timestamp }` with `timestamp` the ISO instant
    /// `now_ms`, written by the kernel's one codec, so a list or record it holds more than once is written once
    /// (`$def`, G-CROSS-1204) and the client's feed reader reads it back.
    pub fn stream_value(&self, now_ms: f64) -> Value {
        or_resync(self.written_stream_value(now_ms), None, None, || resync_stream_value(now_ms))
    }

    /// The item as a guest-host wire item ([`Self::written_host_item`]); `{ kind: resync, type: resync }` in its place
    /// when it cannot be written.
    pub fn host_item_value(&self) -> Option<Value> {
        or_resync(self.written_host_item(), None, self.origin_client_id.as_deref(), || Some(Self::host_resync()))
    }

    /// The guest-host wire item that tells the host's reader to reseed: `{ kind: resync, type: resync }`.
    pub fn host_resync() -> Value {
        Value::object(orbital_core_base::value::ValueMap::from_iter([("kind".into(), Value::string("resync")), ("type".into(), Value::string("resync"))]))
    }

    fn written_stream_value(&self, now_ms: f64) -> Result<Value, ValueSerializeError> {
        if self.event == LIVE_RESYNC_EVENT && self.dispatch.is_none() {
            return Ok(resync_stream_value(now_ms));
        }
        Ok(self.with_feed_text(self.frame_value()?, false, now_ms))
    }

    fn with_feed_text(&self, frame: Value, resync: bool, now_ms: f64) -> Value {
        let Value::Object(fields) = frame else { return frame };
        let mut fields = orbital_core_base::value::ValueMap::clone(&fields);
        fields.insert("text".to_string().into(), Value::string(self.feed_text(resync, &crate::mock_random::iso_from_ms(now_ms))));
        Value::object(fields)
    }

    fn feed_text(&self, resync: bool, timestamp: &str) -> String {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Dispatch<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            orbital_name: &'a str,
            request: &'a crate::effects::response::EventRequest,
            response: &'a EventResponse,
            timestamp: &'a str,
        }
        #[derive(serde::Serialize)]
        struct Bus<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            event: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            payload: Option<&'a Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            source: Option<&'a orbital_core_base::bus_event::BusEventSource>,
            timestamp: &'a str,
        }
        let bytes = match &self.dispatch {
            Some(d) => orbital_core_base::json_value::js_json_bytes_with_repeats(&Dispatch {
                kind: "dispatch",
                orbital_name: &d.orbital_name,
                request: &d.request,
                response: &d.response,
                timestamp,
            }),
            None if resync => orbital_core_base::json_value::js_json_bytes_with_repeats(&Bus { kind: "resync", event: None, payload: None, source: None, timestamp }),
            None => orbital_core_base::json_value::js_json_bytes_with_repeats(&Bus {
                kind: "bus",
                event: Some(&self.event),
                payload: self.payload.as_ref().filter(|p| !p.is_null()),
                source: Some(&self.source),
                timestamp,
            }),
        };
        String::from_utf8(bytes).expect("JSON text is UTF-8")
    }
}

impl LiveStream {
    pub fn client(&self) -> &str {
        &self.client
    }

    /// [`Self::client`] for a reader that outlives the stream's borrow.
    pub(crate) fn client_held(&self) -> Arc<str> {
        Arc::clone(&self.client)
    }

    /// The client's next frame after the last this stream sent; `None` until another is published.
    pub fn next(&mut self, kernel: &RuntimeKernel) -> Option<LiveFrame> {
        let (n, id, item) = kernel.live_next(&self.client, self.cursor)?;
        self.cursor = n;
        Some(LiveFrame { id, item })
    }
}

impl RuntimeKernel {
    /// Open a live stream of `client`, resumed after the frame `since` names (the last the client applied). The client's
    /// window is made by its first stream or by the first frame addressed to it, and kept with its session record, so frames published while it has no stream
    /// open are sent on the next one; the session's end drops it, and a stream does not overtake an end already asked
    /// for, as a mount does not (EXEC-DIST-9). `None` for a reserved session id, or when an asked end could not run.
    pub fn open_live_stream(&self, client: &str, since: Option<&str>) -> Option<LiveStream> {
        let key = dispatch_scope::table_key(Some(client))?;
        if self.session_lives.end_asked(client) && !self.program_turn().await_session_end(client) {
            return None;
        }
        let session = self.open_session_stream(client);
        let (now, window) = self.live_window_now();
        let kept = if self.session_ended(client) { None } else { self.records.take_ended_live(client, now, window) };
        let cursor = self.records.resume_live(&key, kept, &live_boot_id(), LIVE_FRAME_CAPACITY, client, since);
        Some(LiveStream { client: client.into(), cursor, _session: session })
    }

    /// The kernel clock and the reconnect window (ms): what an ended session's kept frames are measured against.
    fn live_window_now(&self) -> (f64, f64) {
        (self.clock_now(), self.config().live_reconnect_window_ms as f64)
    }

    /// Number `item` as the next frame of every client holding a window that it reaches: addressed to the client, and
    /// its entity's `@read` admits the identity bound to the client's session. A session whose end is asked holds none,
    /// though its record is dropped only when the end runs (EXEC-DIST-9). Answers those clients.
    pub fn live_publish(&self, item: &LiveBroadcastItem) -> Vec<String> {
        let (now, window) = self.live_window_now();
        self.records.sweep_ended_live(now, window);
        if let (crate::effects::LiveTarget::Origin, Some(client)) = (item.target, item.origin_client_id.as_deref()) {
            self.hold_live_window(client);
        }
        let mut holders = Vec::new();
        self.records.each(|key, record| {
            if let (process::ProcessKey::Session(viewer), Some(_)) = (key, record.live.as_ref()) {
                holders.push(viewer.as_str().to_string());
            }
        });
        holders.retain(|client| !self.session_lives.end_asked(client) && self.live_reaches(item, client));
        holders.retain(|client| self.live_item_for(item, client).is_some_and(|item| self.live_admit(client, item)));
        holders
    }

    /// Publish `item` in its session's frame-version order (EXEC-DIST-9): answers the items now released, in seal
    /// order, each already published to the clients' windows. A push whose earlier versions are not out yet is held
    /// and answered later, by the release or [`Self::live_direct_answered`] that completes them. An item with no
    /// versioned frames is released at once.
    pub fn live_release(&self, item: LiveBroadcastItem) -> Vec<LiveBroadcastItem> {
        self.live_release_reaching(item).0
    }

    /// [`Self::live_release`] with the clients each released item was published to (every item's, in release order).
    pub fn live_release_reaching(&self, item: LiveBroadcastItem) -> (Vec<LiveBroadcastItem>, Vec<String>) {
        let Some(span) = FrameSpan::of_item(&item) else {
            let clients = self.live_publish(&item);
            return (vec![item], clients);
        };
        let mut orders = self.live_order.lock();
        let released = orders.entry(span.session.clone()).or_default().admit(item, &span);
        let clients = released.iter().flat_map(|item| self.live_publish(item)).collect();
        (released, clients)
    }

    /// A response was answered straight to its asking tab: its version span is out, so the session's pushes waiting
    /// behind it go. Answers the items freed, in seal order, each already published to the clients' windows.
    pub fn live_direct_answered(&self, delta: &crate::effects::FrameDelta) -> Vec<LiveBroadcastItem> {
        let Some(span) = FrameSpan::of_delta(delta) else { return Vec::new() };
        let mut orders = self.live_order.lock();
        let freed = orders.entry(span.session.clone()).or_default().note_out(span.epoch, span.from, span.to);
        for item in &freed {
            self.live_publish(item);
        }
        freed
    }

    /// Whether the page of `client` lacks `trait_name`: a browser-run trait of the program that the client's mount seeds
    /// never named. A client that mounted nothing has told the kernel nothing of its page, so it lacks none.
    fn page_lacks(&self, client: &str, trait_name: &str) -> bool {
        let Some(process) = dispatch_scope::table_key(Some(client)) else { return false };
        let ledger = self.mount_ledger.read();
        ledger.knows_page_of(&process)
            && !ledger.mounted_by(&process, trait_name)
            && self.program().trait_definitions.contains_key(trait_name)
            && self.browser_runs(trait_name)
    }

    /// `response` as the page of `client` can use it: [`Self::client_view`] with the emits and frame entries of traits that
    /// page does not mount dropped (G-ORBITAL-SHELL-TYPESCRIPT-162).
    pub fn client_view_for(&self, response: EventResponse, client: &str) -> EventResponse {
        let mut response = self.client_view(response);
        self.drop_unmounted(&mut response, client);
        response
    }

    fn drop_unmounted(&self, response: &mut EventResponse, client: &str) {
        use crate::effects::FrameOp;
        let lacks = |frame: &str| self.page_lacks(client, frame.split(['#', '\u{1e}']).next().unwrap_or(frame));
        if let Some(delta) = response.frames.as_mut() {
            delta.ops.retain_mut(|op| match op {
                FrameOp::Put { frame, .. } | FrameOp::Del { frame } | FrameOp::State { frame, .. } => !lacks(frame),
                FrameOp::Set { frames } => {
                    frames.retain(|(frame, _)| !lacks(frame));
                    !frames.is_empty()
                }
                FrameOp::Clear => true,
            });
        }
        response.emitted_events.retain(|emitted| !emitted.source.as_ref().and_then(|source| source.r#trait.as_deref()).is_some_and(|emitter| self.page_lacks(client, emitter)));
    }

    /// `item` as `client` receives it: `None` when its emitter or the trait it dispatched is not on that client's page,
    /// else the item with its response's emits and frames cut to that page.
    pub fn live_item_for(&self, item: &LiveBroadcastItem, client: &str) -> Option<LiveBroadcastItem> {
        if item.source.r#trait.as_deref().is_some_and(|emitter| self.page_lacks(client, emitter)) {
            return None;
        }
        let mut item = item.clone();
        if let Some(dispatch) = item.dispatch.as_mut() {
            if dispatch.request.target_trait.as_deref().is_some_and(|target| self.page_lacks(client, target)) {
                return None;
            }
            self.drop_unmounted(&mut dispatch.response, client);
        }
        Some(item)
    }

    /// Give a live session its window before it opens a stream: a frame addressed to it (a completion of an ask its
    /// page made) is kept there and sent on the stream it opens next.
    fn hold_live_window(&self, client: &str) {
        let Some(key) = dispatch_scope::table_key(Some(client)) else { return };
        self.records.open_live_window(dispatch_scope::KeyRef::of(&key), &live_boot_id(), LIVE_FRAME_CAPACITY);
    }

    /// Whether `item` was published to `client`'s window.
    pub fn live_item_reaches(&self, item: &LiveBroadcastItem, client: &str) -> bool {
        !self.session_lives.end_asked(client) && self.live_reaches(item, client) && self.live_item_for(item, client).is_some()
    }

    fn live_reaches(&self, item: &LiveBroadcastItem, client: &str) -> bool {
        let turn = self.host_turn(Some(client));
        turn.session_viewer().is_ok_and(|viewer| item.delivered_to(Some(client), |item| self.live_item_visible_to(item, &viewer)))
    }

    fn live_admit(&self, client: &str, item: LiveBroadcastItem) -> bool {
        let Some(key) = dispatch_scope::table_key(Some(client)) else { return false };
        self.records.admit_live(dispatch_scope::KeyRef::of(&key), item)
    }

    fn live_next(&self, client: &str, cursor: u64) -> Option<(u64, String, LiveBroadcastItem)> {
        let key = dispatch_scope::table_key(Some(client))?;
        self.records.next_live(dispatch_scope::KeyRef::of(&key), client, cursor)
    }

    /// How many frames `client`'s window keeps.
    pub fn live_kept(&self, client: &str) -> usize {
        let Some(key) = dispatch_scope::table_key(Some(client)) else { return 0 };
        self.records.read(&key, |record| record.live.as_deref().map_or(0, LiveFrames::kept)).unwrap_or(0)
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
    /// An unsent frame was dropped to the capacity: the next frame sent is a resync.
    lagged: bool,
}

/// The versioned frame span a dispatch push or a direct response carries: its session, epoch and `from`/`to`.
pub struct FrameSpan {
    pub session: String,
    pub epoch: Option<(u64, u32)>,
    pub from: u64,
    pub to: u64,
}

impl FrameSpan {
    /// `None` for an unversioned delta (no session).
    pub fn of_delta(delta: &crate::effects::FrameDelta) -> Option<Self> {
        let session = delta.session.clone()?;
        Some(Self { session, epoch: delta.epoch.as_deref().map(|e| (e.boot, e.life)), from: delta.from, to: delta.to })
    }

    /// `None` for an item that is no dispatch or whose frames are unversioned.
    pub fn of_item(item: &LiveBroadcastItem) -> Option<Self> {
        Self::of_delta(item.dispatch.as_ref()?.response.frames.as_ref()?)
    }
}

/// One session's frame-version order: the versions its tab holds through everything released or answered, the spans
/// answered directly ahead of that mark, and the pushes that came ahead of the versions before them. The kernel sealed
/// every version, so a push waits only for a version still to be published to this window.
#[derive(Default)]
pub(super) struct SessionOrder {
    seen: Option<Option<(u64, u32)>>,
    released: u64,
    directs: Vec<(u64, u64)>,
    held: Vec<LiveBroadcastItem>,
}

impl SessionOrder {
    /// `item` with `span` published: it and whatever it frees, in order; or held, and nothing.
    pub(super) fn admit(&mut self, item: LiveBroadcastItem, span: &FrameSpan) -> Vec<LiveBroadcastItem> {
        if !self.ready(span) {
            self.held.push(item);
            return Vec::new();
        }
        self.note_push(span.epoch, span.to);
        let mut released = vec![item];
        released.extend(self.drain());
        released
    }

    /// A span of the session's versions went out as a direct response: what it frees, in order.
    pub(super) fn note_out(&mut self, epoch: Option<(u64, u32)>, from: u64, to: u64) -> Vec<LiveBroadcastItem> {
        self.note_span(epoch, from, to);
        self.drain()
    }

    fn drain(&mut self) -> Vec<LiveBroadcastItem> {
        std::iter::from_fn(|| self.take_ready()).collect()
    }

    fn restarts(&self, epoch: Option<(u64, u32)>) -> bool {
        self.seen != Some(epoch)
    }

    fn note_push(&mut self, epoch: Option<(u64, u32)>, to: u64) {
        if self.restarts(epoch) {
            self.seen = Some(epoch);
            self.released = to;
            self.directs.clear();
        } else {
            self.released = self.released.max(to);
        }
    }

    fn note_span(&mut self, epoch: Option<(u64, u32)>, from: u64, to: u64) {
        if self.restarts(epoch) || from <= self.released {
            self.note_push(epoch, to);
        } else {
            self.directs.push((from, to));
        }
    }

    fn ready(&self, span: &FrameSpan) -> bool {
        self.restarts(span.epoch) || span.from <= self.released
    }

    fn take_ready(&mut self) -> Option<LiveBroadcastItem> {
        while let Some(at) = self.directs.iter().position(|(from, _)| *from <= self.released) {
            let (_, to) = self.directs.remove(at);
            self.released = self.released.max(to);
        }
        let at = self
            .held
            .iter()
            .enumerate()
            .filter_map(|(at, item)| FrameSpan::of_item(item).map(|span| (at, span)))
            .filter(|(_, span)| self.ready(span))
            .min_by_key(|(_, span)| span.from)
            .map(|(at, _)| at)?;
        let item = self.held.remove(at);
        if let Some(span) = FrameSpan::of_item(&item) {
            self.note_push(span.epoch, span.to);
        }
        Some(item)
    }
}

/// The event of the frame that tells a client that fell behind to reseed: its `program/live` value is `{ type: resync }`.
pub const LIVE_RESYNC_EVENT: &str = "$RESYNC";

fn resync_item() -> LiveBroadcastItem {
    LiveBroadcastItem {
        event: LIVE_RESYNC_EVENT.to_string(),
        payload: None,
        source: orbital_core_base::bus_event::BusEventSource::default(),
        origin_client_id: None,
        target: crate::effects::LiveTarget::Origin,
        dispatch: None,
    }
}

fn resync_stream_value(now_ms: f64) -> Value {
    let frame = Value::object(orbital_core_base::value::ValueMap::from_iter([("type".into(), Value::string("resync"))]));
    resync_item().with_feed_text(frame, true, now_ms)
}

/// What a host receives: what was written, or the kernel's resync in its place, so no host chooses the recovery.
fn or_resync<T>(written: Result<T, ValueSerializeError>, id: Option<&str>, session: Option<&str>, resync: impl FnOnce() -> T) -> T {
    written.unwrap_or_else(|error| {
        tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, frame = ?id, session = ?session, %error, "live item not written; the reader reseeds");
        resync()
    })
}

impl LiveFrames {
    pub fn new(boot: &str, capacity: usize) -> Self {
        Self { boot: boot.to_string(), capacity, last: 0, sent: 0, frames: VecDeque::new(), lagged: false }
    }

    /// Number `item` as the client's next frame. Past the capacity the oldest frame goes; one never sent marks the
    /// client lagged, and its next frame is a resync.
    pub fn admit(&mut self, item: LiveBroadcastItem) {
        self.last += 1;
        self.frames.push_back((self.last, item));
        while self.frames.len() > self.capacity {
            if let Some((n, _)) = self.frames.pop_front() {
                if n > self.sent {
                    self.lagged = true;
                }
            }
        }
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
    pub fn next_after(&mut self, _client: &str, cursor: u64) -> Option<(u64, String, LiveBroadcastItem)> {
        if self.lagged {
            self.lagged = false;
            let before_oldest = self.frames.front().map_or(self.last, |frame| frame.0 - 1);
            let n = cursor.max(before_oldest);
            self.sent = self.sent.max(n);
            return Some((n, format!("{}-{n}", self.boot), resync_item()));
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

    /// Whether a frame was numbered that no stream has sent.
    pub fn has_unsent(&self) -> bool {
        self.frames.back().is_some_and(|frame| frame.0 > self.sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_base::effect_types::RuntimeEnvironment;

    fn kernel() -> Arc<RuntimeKernel> {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        RuntimeKernel::new(RuntimeEnvironment::Server, store, Default::default())
    }

    fn repeating_dispatch() -> (LiveBroadcastItem, EventResponse) {
        let mut record = orbital_core_base::value::ValueMap::default();
        record.insert("orbitals".into(), Value::array((0..2000).map(|n| Value::string(format!("orbital {n}"))).collect::<Vec<_>>()));
        let record = Value::object(record);
        let mut payload = orbital_core_base::value::ValueMap::default();
        payload.insert("program".into(), Value::array(vec![record; 400]));
        let response = EventResponse {
            emitted_events: vec![orbital_core_base::bus_event::EmittedEvent { external: None,
                event: "GUEST_CLIENT".to_string(),
                payload: Some(Value::object(payload)),
                source: Some(orbital_core_base::bus_event::BusEventSource::from_trait("GuestSession")),
            }],
            ..EventResponse::default()
        };
        let item = LiveBroadcastItem::dispatched("Guest".to_string(), "GuestSession", "GUEST_TICKED", &Value::Null, "g1", response.clone(), "tab-1");
        (item, response)
    }

    fn text_of(value: &Value) -> String {
        value.get("text").and_then(Value::as_str).expect("a stream value carries its text").to_string()
    }

    /// G-CROSS-1204: a record a dispatch item holds many times rides the live feed once, so the feed's text stays the
    /// size of what the item holds, and reads back as the plain frame.
    #[test]
    fn a_record_a_dispatch_item_holds_many_times_rides_the_feed_once_and_reads_back_plain() {
        let (item, response) = repeating_dispatch();
        let text = text_of(&item.stream_value(0.0));
        let read: serde_json::Value = orbital_core_base::json_value::program_from_json(text.as_bytes()).unwrap();
        let plain = serde_json::to_string(&read).unwrap();
        assert!(text.len() * 50 < plain.len(), "written once: {} bytes against {} plain", text.len(), plain.len());
        assert_eq!(read["type"], "dispatch");
        assert_eq!(read["orbitalName"], "Guest");
        assert_eq!(read["timestamp"], "1970-01-01T00:00:00.000Z");
        assert_eq!(read["response"], serde_json::to_value(&response).unwrap());
    }

    #[test]
    fn control_a_bus_item_that_repeats_nothing_is_the_text_the_feed_always_sent() {
        let item = LiveBroadcastItem {
            event: "SAVED".to_string(),
            payload: Some(Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::string("n1"))]))),
            source: orbital_core_base::bus_event::BusEventSource::from_trait("Saver"),
            origin_client_id: None,
            target: crate::effects::LiveTarget::Peers,
            dispatch: None,
        };
        let source = serde_json::to_string(&item.source).unwrap();
        assert_eq!(
            text_of(&item.stream_value(1_700_000_000_000.0)),
            format!(r#"{{"type":"bus","event":"SAVED","payload":{{"id":"n1"}},"source":{source},"timestamp":"2023-11-14T22:13:20.000Z"}}"#)
        );
    }

    /// The old feed text was `json/stringify` over the item's frame fields; a dispatch that repeats nothing is written the same.
    #[test]
    fn control_a_dispatch_item_that_repeats_nothing_is_the_text_json_stringify_wrote() {
        let response = EventResponse { success: true, ..EventResponse::default() };
        let item = LiveBroadcastItem::dispatched("Desk".to_string(), "Desk", "DONE", &Value::from(1.5), "d1", response, "tab-1");
        let Ok(Value::Object(frame)) = item.frame_value() else { panic!("an object frame") };
        let mut old = orbital_core_base::value::ValueMap::default();
        for key in ["type", "orbitalName", "request", "response"] {
            old.insert(key.into(), frame.get(key).cloned().unwrap_or(Value::Null));
        }
        old.insert("timestamp".into(), Value::string("1970-01-01T00:00:00.000Z"));
        assert_eq!(text_of(&item.stream_value(0.0)), orbital_core_base::json_value::js_json_string(&Value::object(old)));
    }

    #[test]
    fn edge_a_resync_is_written_as_a_resync_the_feed_reader_knows() {
        let text = text_of(&resync_item().stream_value(0.0));
        assert_eq!(text, r#"{"type":"resync","timestamp":"1970-01-01T00:00:00.000Z"}"#);
    }

    #[test]
    fn ending_a_session_drops_its_clients_live_window_and_no_other() {
        let kernel = kernel();
        let ana = kernel.open_live_stream("ana", None).unwrap();
        let mut ben = kernel.open_live_stream("ben", None).unwrap();
        assert_eq!(kernel.live_publish(&LiveBroadcastItem::call_message("ONE".to_string(), Value::Null, "Feed".to_string(), None)).len(), 0, "control: an item for the asking tab with no tab reaches no window");
        for client in ["ana", "ben"] {
            assert_eq!(kernel.live_publish(&item_for("ONE", client)), vec![client.to_string()]);
        }
        assert_eq!((kernel.live_kept("ana"), kernel.live_kept("ben")), (1, 1), "control: both windows hold their frame");
        drop(ana);
        assert!(kernel.session_ended("ana"));
        assert_eq!(kernel.live_kept("ana"), 0);
        assert!(kernel.live_publish(&item_for("TWO", "ana")).is_empty(), "an ended session's window is not made again by a publish");
        assert_eq!(kernel.live_kept("ana"), 0);
        assert_eq!(kernel.live_kept("ben"), 1, "control: another client keeps its own window");
        assert_eq!(ben.next(&kernel).map(|frame| frame.item.event).as_deref(), Some("ONE"));
    }

    fn item(event: &str) -> LiveBroadcastItem {
        item_for(event, "c1")
    }

    fn item_for(event: &str, client: &str) -> LiveBroadcastItem {
        LiveBroadcastItem::call_message(event.to_string(), Value::Null, "Feed".to_string(), Some(client.to_string()))
    }

    fn sent(kernel: &RuntimeKernel, stream: &mut LiveStream) -> Option<(String, String)> {
        stream.next(kernel).map(|frame| (frame.id, frame.item.event))
    }

    #[test]
    fn g_cross_853_a_frame_made_while_no_stream_is_open_is_sent_when_the_client_reopens() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        let (id, event) = sent(&kernel, &mut first).expect("the open stream carries it");
        assert_eq!(event, "ONE");
        drop(first);
        assert_eq!(kernel.live_publish(&item("TWO")), vec!["c1".to_string()], "the window outlives its streams");
        let mut again = kernel.open_live_stream("c1", Some(&id)).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"), "the frame made while closed arrives after the reopen");
        assert!(sent(&kernel, &mut again).is_none(), "and the frame the client applied is not sent again");
    }

    #[test]
    fn a_frame_written_to_a_stream_that_was_gone_is_sent_again_after_the_frame_the_client_names() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        kernel.live_publish(&item("TWO"));
        let (applied, _) = sent(&kernel, &mut first).expect("one");
        assert_eq!(sent(&kernel, &mut first).map(|f| f.1).as_deref(), Some("TWO"), "written, never applied by the client");
        drop(first);
        let mut again = kernel.open_live_stream("c1", Some(&applied)).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn control_a_reopen_naming_no_frame_starts_after_the_last_frame_sent() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        assert!(sent(&kernel, &mut first).is_some());
        drop(first);
        kernel.live_publish(&item("TWO"));
        let mut again = kernel.open_live_stream("c1", None).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
        assert!(sent(&kernel, &mut again).is_none());
    }

    #[test]
    fn edge_a_frame_id_of_another_boot_resumes_like_no_id() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        let mut first = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        assert!(sent(&kernel, &mut first).is_some());
        drop(first);
        kernel.live_publish(&item("TWO"));
        let mut again = kernel.open_live_stream("c1", Some("otherboot-7")).unwrap();
        assert_eq!(sent(&kernel, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_an_item_not_delivered_to_the_client_takes_no_number() {
        let kernel = kernel();
        let mut stream = kernel.open_live_stream("c1", None).unwrap();
        assert!(kernel.live_publish(&item_for("ELSEWHERE", "c2")).is_empty());
        assert_eq!(kernel.live_publish(&item("SHOWN")), vec!["c1".to_string()]);
        let (id, event) = sent(&kernel, &mut stream).expect("a frame");
        assert_eq!(event, "SHOWN");
        assert!(id.ends_with("-1"), "{id}");
    }

    #[test]
    fn control_a_client_that_never_opened_a_stream_has_no_window() {
        let kernel = kernel();
        let _tab = kernel.open_session_stream("c1");
        assert!(kernel.live_publish(&item("ONE")).is_empty());
        assert_eq!(kernel.live_kept("c1"), 0);
    }

    #[test]
    fn edge_sent_frames_beyond_the_kept_window_are_dropped_through_the_stream() {
        let kernel = kernel();
        let mut stream = kernel.open_live_stream("c1", None).unwrap();
        for n in 0..(SENT_KEPT + 40) {
            kernel.live_publish(&item(&format!("E{n}")));
            assert!(sent(&kernel, &mut stream).is_some());
        }
        assert_eq!(kernel.live_kept("c1") as u64, SENT_KEPT);
    }

    #[test]
    fn a_stream_frame_value_carries_its_id() {
        let kernel = kernel();
        let mut stream = kernel.open_live_stream("c1", None).unwrap();
        kernel.live_publish(&item("ONE"));
        let frame = stream.next(&kernel).unwrap();
        let Value::Object(fields) = frame.value("c1", 0.0) else { panic!("an object frame") };
        assert_eq!(fields.get("id").and_then(Value::as_str), Some(frame.id.as_str()));
        assert_eq!(fields.get("event").and_then(Value::as_str), Some("ONE"));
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
    fn control_a_window_resumed_naming_no_frame_starts_after_the_last_frame_sent() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        let mut cursor = frames.resume("c1", None);
        take(&mut frames, &mut cursor).unwrap();
        frames.admit(item("TWO"));
        let mut again = frames.resume("c1", None);
        assert_eq!(take(&mut frames, &mut again).map(|f| f.1).as_deref(), Some("TWO"));
    }

    #[test]
    fn edge_a_window_resumed_at_a_frame_id_of_another_boot_resumes_like_no_id() {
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
    fn a_reader_5000_frames_behind_receives_one_resync_frame_then_the_kept_frames() {
        let mut frames = LiveFrames::new("b", LIVE_FRAME_CAPACITY);
        for n in 0..5000 {
            frames.admit(item(&format!("E{n}")));
        }
        let mut cursor = 0;
        let (n, id, first) = frames.next_after("c1", cursor).expect("a frame");
        assert_eq!(first.event, LIVE_RESYNC_EVENT, "the resync comes before any kept frame");
        assert_eq!(id, format!("b-{n}"));
        cursor = n;
        let mut events = Vec::new();
        while let Some((n, _, kept)) = frames.next_after("c1", cursor) {
            cursor = n;
            events.push(kept.event);
        }
        assert_eq!(events.len(), LIVE_FRAME_CAPACITY, "every kept frame follows");
        assert_eq!(events.first().map(String::as_str), Some("E904"));
        assert_eq!(events.last().map(String::as_str), Some("E4999"));
        assert!(!events.iter().any(|event| event == LIVE_RESYNC_EVENT), "and the resync is sent once");
        assert!(frames.next_after("c1", cursor).is_none());
    }

    #[test]
    fn control_a_reader_inside_the_window_receives_every_frame_and_no_resync() {
        let mut frames = LiveFrames::new("b", 16);
        for n in 0..16 {
            frames.admit(item(&format!("E{n}")));
        }
        let mut cursor = 0;
        let mut events = Vec::new();
        while let Some((n, _, kept)) = frames.next_after("c1", cursor) {
            cursor = n;
            events.push(kept.event);
        }
        assert_eq!(events, (0..16).map(|n| format!("E{n}")).collect::<Vec<_>>());
    }

    #[test]
    fn frames_made_while_the_stream_is_closed_survive_the_sessions_end_inside_the_reconnect_window() {
        let records = dispatch_scope::ProcessRecords::default();
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("MADE_WHILE_CLOSED"));
        assert!(frames.has_unsent());
        records.keep_ended_live("c1", frames, 1_000.0);
        let mut kept = records.take_ended_live("c1", 1_000.0 + 29_999.0, 30_000.0).expect("kept inside the window");
        let cursor = kept.resume("c1", None);
        assert_eq!(kept.next_after("c1", cursor).map(|f| f.2.event).as_deref(), Some("MADE_WHILE_CLOSED"));
        assert!(records.take_ended_live("c1", 1_000.0, 30_000.0).is_none(), "adopted once");
    }

    #[test]
    fn control_frames_of_an_ended_session_are_dropped_after_the_window() {
        let records = dispatch_scope::ProcessRecords::default();
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("LATE"));
        records.keep_ended_live("c1", frames, 1_000.0);
        assert!(records.take_ended_live("c1", 1_000.0 + 30_001.0, 30_000.0).is_none());
        let mut sent = LiveFrames::new("b", 16);
        sent.admit(item("SENT"));
        let cursor = sent.resume("c1", None);
        sent.next_after("c1", cursor);
        assert!(!sent.has_unsent(), "a session whose frames were all sent keeps none");
    }

    #[test]
    fn a_resync_frame_value_is_a_resync_typed_frame_with_its_id() {
        let mut frames = LiveFrames::new("b", 2);
        for n in 0..3 {
            frames.admit(item(&format!("E{n}")));
        }
        let (_, id, resync) = frames.next_after("c1", 0).expect("the resync");
        let Value::Object(fields) = (LiveFrame { id: id.clone(), item: resync }).value("c1", 0.0) else { panic!("an object frame") };
        assert_eq!(fields.get("type").and_then(Value::as_str), Some("resync"));
        assert_eq!(fields.get("id").and_then(Value::as_str), Some(id.as_str()));
    }

    #[test]
    fn an_unwritable_frame_becomes_the_kernels_resync_with_its_id() {
        let unwritable = Err(<ValueSerializeError as serde::ser::Error>::custom("unwritable"));
        let value = or_resync(unwritable, Some("b-7"), Some("c1"), || resync_stream_value(0.0));
        assert_eq!(value, resync_item().stream_value(0.0));
        assert_eq!(value.get("type").and_then(Value::as_str), Some("resync"));
    }

    #[test]
    fn control_a_written_frame_passes_through_unchanged() {
        let written = Value::string("frame");
        assert_eq!(or_resync(Ok(written.clone()), Some("b-7"), Some("c1"), || resync_stream_value(0.0)), written);
    }

    #[test]
    fn frame_ids_number_from_one_under_the_boot() {
        let mut frames = LiveFrames::new("b", 16);
        frames.admit(item("ONE"));
        assert_eq!(frames.next_after("c1", 0).map(|f| f.1).as_deref(), Some("b-1"));
    }
}
