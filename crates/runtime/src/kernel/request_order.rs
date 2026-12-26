//! The order one client kernel's requests are opened in: the order it made them, whatever order they arrive in
//! (EXEC-CONC-8). A client numbers its requests and sends each when it is made; transports do not keep that order.

use std::collections::BTreeMap;

/// The requests of one client kernel, by the number it gave each.
pub(super) struct RequestOrder<T> {
    /// The number opened next; `None` until the first request is opened.
    next: Option<u64>,
    /// Every number below it is answered or given up by the client.
    floor: u64,
    waiting: BTreeMap<u64, T>,
    /// Someone is opening requests: what arrives meanwhile waits for them, so two never open at once.
    opening: bool,
}

impl<T> Default for RequestOrder<T> {
    fn default() -> Self {
        Self { next: None, floor: 0, waiting: BTreeMap::new(), opening: false }
    }
}

/// What became of an arrival.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Arrival<T> {
    /// The caller opens what [`RequestOrder::take`] hands it, until it hands none.
    Open,
    /// It waits for an earlier number, or for whoever is opening.
    Waits,
    /// Its number was opened, given up or is already waiting: it never runs twice.
    Stale(T),
}

impl<T> RequestOrder<T> {
    /// Request `number` arrived, sent while `floor` was the lowest number its client had no answer to.
    pub(super) fn arrive(&mut self, number: u64, floor: u64, request: T) -> Arrival<T> {
        self.floor = self.floor.max(floor);
        if self.next.is_some_and(|next| number < next) || self.waiting.contains_key(&number) {
            return Arrival::Stale(request);
        }
        self.waiting.insert(number, request);
        if self.opening || !self.due() {
            return Arrival::Waits;
        }
        self.opening = true;
        Arrival::Open
    }

    /// The next request to open; `None` ends the opening.
    pub(super) fn take(&mut self) -> Option<T> {
        if !self.due() {
            self.opening = false;
            return None;
        }
        let (number, request) = self.waiting.pop_first()?;
        self.next = Some(number + 1);
        Some(request)
    }

    /// Every request still waiting, for a session that ends: none of them will be opened.
    pub(super) fn drain(&mut self) -> Vec<T> {
        std::mem::take(&mut self.waiting).into_values().collect()
    }

    /// The lowest waiting number has nothing left before it.
    fn due(&self) -> bool {
        self.waiting.first_key_value().is_some_and(|(number, _)| Some(*number) == self.next || *number <= self.floor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything `order` opens when `number` arrives.
    fn arrives(order: &mut RequestOrder<u64>, number: u64, floor: u64) -> Vec<u64> {
        match order.arrive(number, floor, number) {
            Arrival::Open => std::iter::from_fn(|| order.take()).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn control_requests_that_arrive_in_order_open_on_arrival() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(arrives(&mut order, 2, 1), [2]);
        assert_eq!(arrives(&mut order, 3, 3), [3]);
    }

    #[test]
    fn a_request_that_overtakes_an_earlier_one_waits_for_it() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 3, 1), []);
        assert_eq!(arrives(&mut order, 2, 1), []);
        assert_eq!(arrives(&mut order, 1, 1), [1, 2, 3]);
    }

    #[test]
    fn a_request_never_opens_twice() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(order.arrive(1, 1, 1), Arrival::Stale(1));
        assert_eq!(order.arrive(3, 2, 3), Arrival::Waits);
        assert_eq!(order.arrive(3, 2, 30), Arrival::Stale(30));
        assert_eq!(arrives(&mut order, 2, 2), [2, 3]);
    }

    #[test]
    fn a_floor_past_a_lost_request_opens_what_waited_for_it() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(arrives(&mut order, 3, 2), []);
        assert_eq!(arrives(&mut order, 4, 3), [3, 4], "number 2 was given up");
        assert_eq!(order.arrive(2, 2, 2), Arrival::Stale(2), "it arrives after all: it does not run behind its successors");
    }

    #[test]
    fn a_server_that_starts_anew_takes_up_at_the_clients_floor() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 9, 8), []);
        assert_eq!(arrives(&mut order, 8, 8), [8, 9]);
    }

    #[test]
    fn what_arrives_while_another_opens_is_left_to_it() {
        let mut order = RequestOrder::default();
        assert_eq!(order.arrive(1, 1, 1), Arrival::Open);
        assert_eq!(order.take(), Some(1));
        assert_eq!(order.arrive(2, 1, 2), Arrival::Waits, "request 1 is still being opened");
        assert_eq!(order.take(), Some(2));
        assert_eq!(order.take(), None);
        assert_eq!(arrives(&mut order, 3, 3), [3], "the opening ended");
    }

    #[test]
    fn an_ending_session_hands_back_what_never_opened() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(arrives(&mut order, 4, 2), []);
        assert_eq!(arrives(&mut order, 3, 2), []);
        assert_eq!(order.drain(), [3, 4]);
    }
}
