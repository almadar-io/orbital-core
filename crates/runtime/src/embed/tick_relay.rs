//! The coalesced relay of tick-stamped dispatches to the other clients (a live-item policy, T6): between flushes the
//! newest item per (origin client, orbital, event) wins, so peers receive positions at snapshot rate, never one per
//! emission. The kernel decides what is kept and when a flush is due; the window's close is an instant on the kernel's
//! clock (P-058 step 11 W10), so a host keeps no relay timer.

use crate::effects::response::EventRequest;
use crate::effects::{LiveBroadcastItem, LiveTarget};
use orbital_core_base::bus_event::BusEventSource;

/// How long a window stays open before its items are due (ms): ≈20 Hz.
pub const DEFAULT_TICK_RELAY_INTERVAL_MS: u64 = 50;

type Key = (Option<String>, String, String);

pub(super) struct TickRelay {
    interval_ms: u64,
    pending: Vec<(Key, LiveBroadcastItem)>,
    /// The monotonic instant the open window closes.
    due_at_ms: Option<u64>,
}

impl Default for TickRelay {
    fn default() -> Self {
        Self {
            interval_ms: DEFAULT_TICK_RELAY_INTERVAL_MS,
            pending: Vec::new(),
            due_at_ms: None,
        }
    }
}

impl TickRelay {
    pub(super) fn set_interval(&mut self, interval_ms: u64) {
        self.interval_ms = interval_ms;
    }

    /// Queue the tick-stamped dispatch `request` of `orbital` at monotonic `now_ms`; `false` when it carries no tick.
    /// The first item opens a window that closes one interval later; items queued while it is open join it.
    pub(super) fn queue(&mut self, orbital: &str, request: &EventRequest, now_ms: u64) -> bool {
        let Some(tick) = request.tick.as_ref() else { return false };
        let item = LiveBroadcastItem {
            event: request.event.clone(),
            payload: request.payload.clone(),
            source: BusEventSource {
                orbital: Some(orbital.to_string()),
                r#trait: request.source_trait.clone(),
                tick: Some(tick.clone()),
                ..Default::default()
            },
            origin_client_id: request.client_id.clone(),
            target: LiveTarget::Peers,
            dispatch: None,
        };
        let key = (
            request.client_id.clone(),
            orbital.to_string(),
            request.event.clone(),
        );
        if self.pending.is_empty() {
            self.due_at_ms = Some(now_ms + self.interval_ms);
        }
        match self.pending.iter_mut().find(|(held, _)| *held == key) {
            Some((_, slot)) => *slot = item,
            None => self.pending.push((key, item)),
        }
        true
    }

    /// How long after monotonic `now_ms` the open window closes; `None` with no window open.
    pub(super) fn due_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.due_at_ms.map(|due| due.saturating_sub(now_ms))
    }

    /// The window's items at monotonic `now_ms` once it has closed, in the order each key first arrived; nothing
    /// before then.
    pub(super) fn flush_due(&mut self, now_ms: u64) -> Vec<LiveBroadcastItem> {
        match self.due_at_ms {
            Some(due) if due <= now_ms => self.flush(),
            _ => Vec::new(),
        }
    }

    fn flush(&mut self) -> Vec<LiveBroadcastItem> {
        self.due_at_ms = None;
        std::mem::take(&mut self.pending)
            .into_iter()
            .map(|(_, item)| item)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::value::Value;

    fn tick(client: Option<&str>, event: &str, x: f64) -> EventRequest {
        EventRequest {
            event: event.to_string(),
            payload: Some(Value::Number(x)),
            client_id: client.map(str::to_string),
            tick: Some("beat".to_string()),
            source_trait: Some("Mover".to_string()),
            ..Default::default()
        }
    }

    // EXEC-TICK-7: the kernel coalesces the peer relay, newest per (client, orbital, event).
    #[test]
    fn newest_per_key_wins_and_the_first_item_opens_the_window() {
        let mut relay = TickRelay::default();
        assert!(relay.queue("World", &tick(Some("a"), "MOVED", 1.0), 100));
        assert_eq!(relay.due_in_ms(100), Some(50));
        assert!(relay.queue("World", &tick(Some("a"), "MOVED", 2.0), 120));
        assert!(relay.queue("World", &tick(Some("b"), "MOVED", 9.0), 130));
        assert_eq!(relay.due_in_ms(130), Some(20), "a joining item keeps the window's close");
        assert!(relay.flush_due(149).is_empty(), "nothing before the window closes");
        let items = relay.flush_due(150);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].payload, Some(Value::Number(2.0)));
        assert_eq!(items[0].origin_client_id.as_deref(), Some("a"));
        assert_eq!(items[0].source.tick.as_deref(), Some("beat"));
        assert_eq!(items[0].source.orbital.as_deref(), Some("World"));
        assert_eq!(items[1].payload, Some(Value::Number(9.0)));
        assert_eq!(items[0].target, LiveTarget::Peers);
    }

    #[test]
    fn control_a_request_without_a_tick_is_not_relayed_and_a_flushed_window_reopens() {
        let mut relay = TickRelay::default();
        let mut plain = tick(Some("a"), "MOVED", 1.0);
        plain.tick = None;
        assert!(!relay.queue("World", &plain, 0));
        assert_eq!(relay.due_in_ms(0), None, "no window open, no wake");
        assert!(relay.flush_due(1_000).is_empty());
        relay.set_interval(80);
        assert!(relay.queue("World", &tick(None, "MOVED", 1.0), 0));
        assert_eq!(relay.flush_due(80).len(), 1);
        assert_eq!(relay.due_in_ms(80), None, "a flushed window is closed");
        assert!(relay.queue("World", &tick(None, "MOVED", 3.0), 200));
        assert_eq!(relay.due_in_ms(200), Some(80));
        assert!(relay.flush_due(280)[0].origin_client_id.is_none());
    }

    #[test]
    fn different_events_and_orbitals_are_different_keys() {
        let mut relay = TickRelay::default();
        relay.queue("World", &tick(Some("a"), "MOVED", 1.0), 0);
        relay.queue("World", &tick(Some("a"), "TURNED", 1.0), 0);
        relay.queue("Other", &tick(Some("a"), "MOVED", 1.0), 0);
        assert_eq!(relay.flush_due(50).len(), 3);
    }
}
