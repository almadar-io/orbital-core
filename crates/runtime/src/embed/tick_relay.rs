//! The coalesced relay of tick-stamped dispatches to the other clients (a live-item policy, T6): between flushes the
//! newest item per (origin client, orbital, event) wins, so peers receive positions at snapshot rate, never one per
//! emission. The kernel decides what is kept and when a flush is due; the window's close is an instant on the kernel's
//! clock (P-058 step 11 W10), so a host keeps no relay timer.

use crate::effects::LiveBroadcastItem;

/// How long a window stays open before its items are due (ms): ≈20 Hz.
pub const DEFAULT_TICK_RELAY_INTERVAL_MS: u64 = 50;

type Key = (Option<String>, String, String);

pub(crate) struct TickRelay {
    interval_ms: u64,
    pending: Vec<(Key, LiveBroadcastItem)>,
    /// The monotonic instant the open window closes; unset until the clock is first asked about queued items.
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
    /// The length of a window that items wait for and no ask has opened.
    pub(crate) fn unasked_window_ms(&self) -> Option<u64> {
        (!self.pending.is_empty() && self.due_at_ms.is_none()).then_some(self.interval_ms)
    }

    pub(crate) fn set_interval(&mut self, interval_ms: u64) {
        self.interval_ms = interval_ms;
    }

    /// Queue `item` of `orbital`. Items queued while a window is open join it.
    pub(crate) fn queue(&mut self, orbital: &str, item: LiveBroadcastItem) {
        let key = (
            item.origin_client_id.clone(),
            orbital.to_string(),
            item.event.clone(),
        );
        match self.pending.iter_mut().find(|(held, _)| *held == key) {
            Some((_, slot)) => *slot = item,
            None => self.pending.push((key, item)),
        }
    }

    /// How long after monotonic `now_ms` the window closes; `None` with nothing queued. The first ask after the
    /// first queued item opens the window, one interval long.
    pub(crate) fn due_in_ms(&mut self, now_ms: u64) -> Option<u64> {
        if self.pending.is_empty() {
            return None;
        }
        let due = *self.due_at_ms.get_or_insert(now_ms + self.interval_ms);
        Some(due.saturating_sub(now_ms))
    }

    /// The window's items at monotonic `now_ms` once it has closed, in the order each key first arrived; nothing
    /// before then.
    pub(crate) fn flush_due(&mut self, now_ms: u64) -> Vec<LiveBroadcastItem> {
        self.due_in_ms(now_ms);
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
    use crate::effects::LiveTarget;
    use orbital_core_base::bus_event::BusEventSource;
    use orbital_core_base::value::Value;

    fn tick(client: Option<&str>, event: &str, x: f64) -> LiveBroadcastItem {
        LiveBroadcastItem {
            event: event.to_string(),
            payload: Some(Value::Number(x)),
            source: BusEventSource::from_trait("Mover"),
            origin_client_id: client.map(str::to_string),
            target: LiveTarget::Peers,
            dispatch: None,
            ran_as_ref: None,
        }
    }

    // EXEC-TICK-7: the kernel coalesces the peer relay, newest per (client, orbital, event).
    #[test]
    fn newest_per_key_wins_and_the_first_item_opens_the_window() {
        let mut relay = TickRelay::default();
        relay.queue("World", tick(Some("a"), "MOVED", 1.0));
        assert_eq!(relay.due_in_ms(100), Some(50));
        relay.queue("World", tick(Some("a"), "MOVED", 2.0));
        relay.queue("World", tick(Some("b"), "MOVED", 9.0));
        assert_eq!(relay.due_in_ms(130), Some(20), "a joining item keeps the window's close");
        assert!(relay.flush_due(149).is_empty(), "nothing before the window closes");
        let items = relay.flush_due(150);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].payload, Some(Value::Number(2.0)));
        assert_eq!(items[0].origin_client_id.as_deref(), Some("a"));
        assert_eq!(items[1].payload, Some(Value::Number(9.0)));
    }

    #[test]
    fn control_an_empty_relay_names_no_wake_and_a_flushed_window_reopens() {
        let mut relay = TickRelay::default();
        assert_eq!(relay.due_in_ms(0), None, "no window open, no wake");
        assert!(relay.flush_due(1_000).is_empty());
        relay.set_interval(80);
        relay.queue("World", tick(None, "MOVED", 1.0));
        assert_eq!(relay.due_in_ms(0), Some(80));
        assert_eq!(relay.flush_due(80).len(), 1);
        assert_eq!(relay.due_in_ms(80), None, "a flushed window is closed");
        relay.queue("World", tick(None, "MOVED", 3.0));
        assert_eq!(relay.due_in_ms(200), Some(80));
        assert!(relay.flush_due(280)[0].origin_client_id.is_none());
    }

    #[test]
    fn different_events_and_orbitals_are_different_keys() {
        let mut relay = TickRelay::default();
        relay.queue("World", tick(Some("a"), "MOVED", 1.0));
        relay.queue("World", tick(Some("a"), "TURNED", 1.0));
        relay.queue("Other", tick(Some("a"), "MOVED", 1.0));
        assert_eq!(relay.due_in_ms(0), Some(50));
        assert_eq!(relay.flush_due(50).len(), 3);
    }
}
