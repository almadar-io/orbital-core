//! The order one client kernel's requests are opened in: the order it made them, whatever order they arrive in
//! (EXEC-CONC-8). A client numbers its requests and sends each when it is made; transports do not keep that order.
//!
//! A number is over once its request was opened, was answered without being opened, or is below its client's floor. The
//! lowest request waiting opens when every number below its own is over. A request handed in here comes back out only to be
//! opened, its number over, or to be answered, its number over too: nothing waits on a request that has its answer.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// The requests of one client kernel, by the number it gave each.
pub(super) struct RequestOrder<T> {
    /// It and every number below it are over; `None` while none is.
    passed: Option<u64>,
    /// The numbers over past the first one still missing.
    answered: BTreeSet<u64>,
    waiting: BTreeMap<u64, T>,
    /// Someone is opening requests: what arrives meanwhile waits for them, so two never open at once.
    opening: bool,
    /// What waited when the session ended while someone was opening: handed back when nothing before it is due any more. What
    /// arrived since is not of the session that ended.
    ended: Vec<u64>,
}

impl<T> Default for RequestOrder<T> {
    fn default() -> Self {
        Self { passed: None, answered: BTreeSet::new(), waiting: BTreeMap::new(), opening: false, ended: Vec::new() }
    }
}

/// Why an arrival is not kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotKept {
    /// Its number is over or is already waiting: it never runs twice.
    Stale,
    /// It would wait, and the session holds as many waiting requests as it may.
    Full,
    /// Its client's lowest unanswered number is past its own.
    Misplaced,
}

/// What a session has room to keep for one more call.
#[derive(Debug, Clone, Copy)]
pub(super) struct Room {
    pub(super) requests: usize,
    /// Numbers answered out of turn. With no room for one, every number below it is given up.
    pub(super) marks: usize,
}

/// What an order keeps, as its session counts it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Kept {
    pub(super) waiting: usize,
    pub(super) marks: usize,
    pub(super) opening: usize,
}

/// What became of an arrival.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Arrival<T> {
    pub(super) refused: Option<(NotKept, T)>,
    /// The caller opens what [`RequestOrder::take`] hands it, until it hands none.
    pub(super) opens: bool,
}

/// What an opener does next.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Taken<T> {
    Open(T),
    /// What waited on a session that ended meanwhile, to be answered; what waited for it may be due now.
    Refuse(Vec<T>),
    /// The opening is over.
    Done,
}

impl<T> RequestOrder<T> {
    /// An order that takes up at `number`, whatever its client says is unanswered below it.
    pub(super) fn from_number(number: u64) -> Self {
        Self { passed: number.checked_sub(1), ..Self::default() }
    }

    /// Request `number` arrived, sent while `floor` was the lowest number its client had no answer to.
    pub(super) fn arrive(&mut self, number: u64, floor: u64, room: Room, request: T) -> Arrival<T> {
        let refused = if self.waiting.contains_key(&number) || self.is_over(number) {
            self.give_up_below(floor.min(number));
            Some((NotKept::Stale, request))
        } else if floor > number {
            self.over(number, room.marks);
            Some((NotKept::Misplaced, request))
        } else {
            self.give_up_below(floor);
            if room.requests == 0 && (self.opening || !self.is_due(number)) {
                self.over(number, room.marks);
                Some((NotKept::Full, request))
            } else {
                self.waiting.insert(number, request);
                None
            }
        };
        // A refused arrival can still release what waited: by its floor, or by its own number.
        let opens = !self.opening && self.due();
        self.opening |= opens;
        Arrival { refused, opens }
    }

    /// Request `number` was answered before it was handed in. Whether the caller opens what [`Self::take`] hands it.
    pub(super) fn answered(&mut self, number: u64, floor: u64, room: Room) -> bool {
        self.give_up_below(floor.min(number));
        if !self.waiting.contains_key(&number) && !self.is_over(number) {
            self.over(number, room.marks);
        }
        let opens = !self.opening && self.due();
        self.opening |= opens;
        opens
    }

    /// The next request to open, for the one opening.
    pub(super) fn take(&mut self, room: Room) -> Taken<T> {
        if self.due() {
            if let Some((number, request)) = self.waiting.pop_first() {
                self.pass(Some(number));
                return Taken::Open(request);
            }
        }
        let ended = std::mem::take(&mut self.ended);
        let unopened = self.hand_back(ended, room);
        if !unopened.is_empty() {
            return Taken::Refuse(unopened);
        }
        self.opening = false;
        Taken::Done
    }

    /// The session ended: every request still waiting, none of which will be opened. While someone is opening, they are
    /// left to them: the request in hand may be the mount that begins the session anew.
    pub(super) fn end(&mut self, room: Room) -> Vec<T> {
        let waiting: Vec<u64> = self.waiting.keys().copied().collect();
        if self.opening {
            self.ended = waiting;
            return Vec::new();
        }
        self.hand_back(waiting, room)
    }

    /// A mount began the session anew.
    pub(super) fn revive(&mut self) {
        self.ended = Vec::new();
    }

    pub(super) fn kept(&self) -> Kept {
        Kept { waiting: self.waiting.len(), marks: self.answered.len(), opening: usize::from(self.opening) }
    }

    /// Take `numbers` off the waiting ones to be answered.
    fn hand_back(&mut self, numbers: Vec<u64>, room: Room) -> Vec<T> {
        let most = self.answered.len().saturating_add(room.marks);
        let mut unopened = Vec::with_capacity(numbers.len());
        for number in numbers {
            let Some(request) = self.waiting.remove(&number) else { continue };
            self.over(number, most.saturating_sub(self.answered.len()));
            unopened.push(request);
        }
        unopened
    }

    /// `number` was answered without being opened.
    fn over(&mut self, number: u64, marks: usize) {
        if marks == 0 || self.is_due(number) {
            return self.pass(Some(number));
        }
        self.answered.insert(number);
    }

    fn give_up_below(&mut self, floor: u64) {
        self.pass(floor.checked_sub(1));
    }

    /// Every number through `number` is over, and so is what was answered next to it.
    fn pass(&mut self, number: Option<u64>) {
        self.passed = self.passed.max(number);
        while let Some(next) = self.answered.first().copied().filter(|next| self.is_due(*next)) {
            self.answered.pop_first();
            self.passed = self.passed.max(Some(next));
        }
    }

    fn is_over(&self, number: u64) -> bool {
        Some(number) <= self.passed || self.answered.contains(&number)
    }

    /// The lowest waiting request has nothing left before it.
    fn due(&self) -> bool {
        self.waiting.first_key_value().is_some_and(|(number, _)| self.is_due(*number))
    }

    /// Every number below `number` is over.
    fn is_due(&self, number: u64) -> bool {
        number.checked_sub(1) <= self.passed
    }
}

/// The orders of one session's client kernels. At most `bound` requests wait in it, and at most as many client kernels and
/// numbers answered out of turn are remembered.
pub(super) struct SessionOrders<T> {
    by_client: HashMap<Arc<str>, RequestOrder<T>>,
    kept: Kept,
    /// A client kernel was refused with no room to remember it: one met from here on takes up at the first number seen.
    crowded: bool,
}

impl<T> Default for SessionOrders<T> {
    fn default() -> Self {
        Self { by_client: HashMap::new(), kept: Kept::default(), crowded: false }
    }
}

impl<T> SessionOrders<T> {
    fn room(&self, bound: usize) -> Room {
        Room { requests: bound.saturating_sub(self.kept.waiting), marks: bound.saturating_sub(self.by_client.len() + self.kept.marks) }
    }

    /// Run `judge` on the order of `by` and count what it keeps then.
    fn judged<R>(&mut self, by: &str, bound: usize, judge: impl FnOnce(&mut RequestOrder<T>, Room) -> R) -> Option<R> {
        let room = self.room(bound);
        let order = self.by_client.get_mut(by)?;
        let was = order.kept();
        let judged = judge(order, room);
        let now = order.kept();
        self.kept = Kept {
            waiting: self.kept.waiting - was.waiting + now.waiting,
            marks: self.kept.marks - was.marks + now.marks,
            opening: self.kept.opening - was.opening + now.opening,
        };
        Some(judged)
    }

    /// [`RequestOrder::arrive`] for client kernel `by`.
    pub(super) fn arrive(&mut self, by: &str, number: u64, floor: u64, bound: usize, request: T) -> Arrival<T> {
        if !self.remembers(by, number, bound) {
            return Arrival { refused: Some((NotKept::Full, request)), opens: false };
        }
        self.judged(by, bound, |order, room| order.arrive(number, floor, room, request)).expect("the client kernel's order is there")
    }

    /// [`RequestOrder::answered`] for client kernel `by`.
    pub(super) fn answered(&mut self, by: &str, number: u64, floor: u64, bound: usize) -> bool {
        self.remembers(by, number, bound) && self.judged(by, bound, |order, room| order.answered(number, floor, room)).unwrap_or_default()
    }

    /// Whether `by` has an order, made now for its request `number` when there is room.
    fn remembers(&mut self, by: &str, number: u64, bound: usize) -> bool {
        if self.by_client.contains_key(by) {
            return true;
        }
        if self.room(bound).marks == 0 {
            self.crowded = true;
            return false;
        }
        let order = if self.crowded { RequestOrder::from_number(number) } else { RequestOrder::default() };
        self.by_client.insert(Arc::from(by), order);
        true
    }

    /// [`RequestOrder::take`] for client kernel `by`.
    pub(super) fn take(&mut self, by: &str, bound: usize) -> Option<Taken<T>> {
        self.judged(by, bound, RequestOrder::take)
    }

    /// [`RequestOrder::end`] of every order.
    pub(super) fn end(&mut self, bound: usize) -> Vec<T> {
        let clients: Vec<Arc<str>> = self.by_client.iter().filter(|(_, order)| order.opening || !order.waiting.is_empty()).map(|(by, _)| Arc::clone(by)).collect();
        clients.iter().filter_map(|by| self.judged(by, bound, RequestOrder::end)).flatten().collect()
    }

    pub(super) fn revive(&mut self) {
        self.by_client.values_mut().for_each(RequestOrder::revive);
    }

    /// Someone is opening a request of the session.
    pub(super) fn opening(&self) -> bool {
        self.kept.opening > 0
    }

    pub(super) fn is_empty(&self) -> bool {
        self.by_client.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_kernel_refused_with_no_room_to_remember_it_is_not_waited_for_later() {
        let mut orders = SessionOrders::default();
        assert!(orders.arrive("a", 1, 1, 1, 1).opens);
        assert_eq!(orders.take("a", 1), Some(Taken::Open(1)));
        assert_eq!(orders.arrive("b", 7, 7, 1, 7).refused, Some((NotKept::Full, 7)));
        assert!(orders.arrive("b", 8, 7, 2, 8).opens, "number 7 was answered");
    }

    #[test]
    fn a_session_counts_what_its_orders_keep() {
        let mut orders = SessionOrders::default();
        for number in [3, 4] {
            assert_eq!(orders.arrive("a", number, 2, 2, number).refused, None);
        }
        assert_eq!(orders.arrive("a", 5, 2, 2, 5).refused, Some((NotKept::Full, 5)));
        assert_eq!(orders.kept, Kept { waiting: 2, marks: 1, opening: 0 });
        assert_eq!(orders.end(2), [3, 4], "with no room for more marks number 2 is given up");
        assert_eq!(orders.kept, Kept::default());
        assert!(orders.arrive("a", 6, 2, 2, 6).opens);
        assert!(orders.opening());
    }

    const NONE: [u64; 0] = [];
    const ROOM: Room = Room { requests: 100, marks: 100 };
    const FULL: Room = Room { requests: 0, marks: 100 };

    fn opened(order: &mut RequestOrder<u64>) -> Vec<u64> {
        std::iter::from_fn(|| match order.take(ROOM) {
            Taken::Open(number) => Some(number),
            Taken::Refuse(unopened) => panic!("no session ended: {unopened:?}"),
            Taken::Done => None,
        })
        .collect()
    }

    /// Everything `order` opens when `number` arrives.
    fn arrives(order: &mut RequestOrder<u64>, number: u64, floor: u64) -> Vec<u64> {
        match order.arrive(number, floor, ROOM, number).opens {
            true => opened(order),
            false => Vec::new(),
        }
    }

    fn refusal(order: &mut RequestOrder<u64>, number: u64, floor: u64, room: Room) -> Option<NotKept> {
        order.arrive(number, floor, room, number).refused.map(|(why, _)| why)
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
        assert_eq!(arrives(&mut order, 3, 1), NONE);
        assert_eq!(arrives(&mut order, 2, 1), NONE);
        assert_eq!(arrives(&mut order, 1, 1), [1, 2, 3]);
    }

    #[test]
    fn a_request_never_opens_twice() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(refusal(&mut order, 1, 1, ROOM), Some(NotKept::Stale));
        assert_eq!(refusal(&mut order, 3, 2, ROOM), None);
        assert_eq!(refusal(&mut order, 3, 2, ROOM), Some(NotKept::Stale));
        assert_eq!(arrives(&mut order, 2, 2), [2, 3]);
    }

    #[test]
    fn a_floor_past_a_lost_request_opens_what_waited_for_it() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(arrives(&mut order, 3, 2), NONE);
        assert_eq!(arrives(&mut order, 4, 3), [3, 4], "number 2 was given up");
        assert_eq!(refusal(&mut order, 2, 2, ROOM), Some(NotKept::Stale), "it does not run behind its successors");
    }

    #[test]
    fn a_floor_carried_by_a_refused_arrival_still_opens_what_waited() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(arrives(&mut order, 3, 2), NONE);
        let arrival = order.arrive(5, 3, FULL, 5);
        assert_eq!(arrival, Arrival { refused: Some((NotKept::Full, 5)), opens: true });
        assert_eq!(opened(&mut order), [3]);
    }

    #[test]
    fn a_request_refused_for_room_or_for_its_place_holds_nothing_behind_it() {
        for (floor, room, why) in [(1, FULL, NotKept::Full), (9, ROOM, NotKept::Misplaced)] {
            let mut order = RequestOrder::default();
            assert_eq!(refusal(&mut order, 2, floor, room), Some(why));
            assert_eq!(arrives(&mut order, 3, 1), NONE, "number 1 is still missing");
            assert_eq!(arrives(&mut order, 1, 1), [1, 3]);
            assert_eq!(refusal(&mut order, 2, 1, ROOM), Some(NotKept::Stale));
        }
    }

    #[test]
    fn a_full_session_still_opens_what_is_due() {
        let mut order = RequestOrder::default();
        assert_eq!(refusal(&mut order, 2, 1, FULL), Some(NotKept::Full));
        let arrival = order.arrive(1, 1, FULL, 1);
        assert_eq!(arrival, Arrival { refused: None, opens: true });
        assert_eq!(opened(&mut order), [1]);
    }

    #[test]
    fn with_no_room_to_remember_an_answered_number_what_is_missing_below_it_is_given_up() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 5, 1), NONE);
        assert_eq!(refusal(&mut order, 7, 1, Room { requests: 0, marks: 0 }), Some(NotKept::Full));
        assert_eq!(opened(&mut order), [5]);
        assert_eq!(order.kept(), Kept::default());
        assert_eq!(refusal(&mut order, 6, 1, ROOM), Some(NotKept::Stale));
        assert_eq!(arrives(&mut order, 8, 1), [8]);
    }

    #[test]
    fn a_server_that_starts_anew_takes_up_at_the_clients_floor() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 9, 8), NONE);
        assert_eq!(refusal(&mut order, 7, 7, ROOM), Some(NotKept::Stale), "the client had its answer before the restart");
        assert_eq!(arrives(&mut order, 8, 8), [8, 9]);
    }

    #[test]
    fn what_arrives_while_another_opens_is_left_to_it() {
        let mut order = RequestOrder::default();
        assert!(order.arrive(1, 1, ROOM, 1).opens);
        assert_eq!(order.take(ROOM), Taken::Open(1));
        assert!(!order.arrive(2, 1, ROOM, 2).opens, "request 1 is still being opened");
        assert_eq!(order.take(ROOM), Taken::Open(2));
        assert_eq!(order.take(ROOM), Taken::Done);
        assert_eq!(arrives(&mut order, 3, 3), [3], "the opening ended");
    }

    #[test]
    fn an_ending_session_hands_back_what_never_opened_and_nothing_waits_for_it() {
        let mut order = RequestOrder::default();
        assert_eq!(arrives(&mut order, 1, 1), [1]);
        assert_eq!(arrives(&mut order, 4, 2), NONE);
        assert_eq!(arrives(&mut order, 3, 2), NONE);
        assert_eq!(order.end(ROOM), [3, 4]);
        assert_eq!(arrives(&mut order, 5, 2), NONE, "number 2 is on its way");
        assert_eq!(arrives(&mut order, 2, 2), [2, 5]);
    }

    #[test]
    fn a_session_that_ends_while_one_opens_hands_the_rest_back_when_it_is_done() {
        let mut order = RequestOrder::default();
        assert!(order.arrive(1, 1, ROOM, 1).opens);
        assert_eq!(order.take(ROOM), Taken::Open(1));
        assert!(!order.arrive(3, 1, ROOM, 3).opens);
        assert_eq!(order.end(ROOM), NONE);
        assert!(!order.arrive(4, 1, ROOM, 4).opens, "made since: it may be the mount that begins the session anew");
        assert_eq!(order.take(ROOM), Taken::Refuse(vec![3]));
        assert_eq!(order.take(ROOM), Taken::Done);
        assert_eq!(arrives(&mut order, 2, 2), [2, 4]);
    }

    #[test]
    fn what_waited_only_for_requests_an_end_answered_opens_in_the_same_opening() {
        let mut order = RequestOrder::default();
        assert!(order.arrive(1, 1, ROOM, 1).opens);
        assert_eq!(order.take(ROOM), Taken::Open(1));
        assert!(!order.arrive(3, 1, ROOM, 3).opens);
        assert_eq!(order.end(ROOM), NONE);
        assert_eq!(order.arrive(4, 1, ROOM, 4).refused, None);
        assert_eq!(order.arrive(2, 1, FULL, 2).refused, Some((NotKept::Full, 2)));
        assert_eq!(order.take(ROOM), Taken::Open(3), "due before the end handed it back: it is refused at its opening");
        assert_eq!(order.take(ROOM), Taken::Open(4));
        assert_eq!(order.take(ROOM), Taken::Done);
    }

    #[test]
    fn control_a_session_revived_by_the_one_opening_keeps_the_rest() {
        let mut order = RequestOrder::default();
        assert!(order.arrive(1, 1, ROOM, 1).opens);
        assert_eq!(order.take(ROOM), Taken::Open(1));
        assert!(!order.arrive(3, 1, ROOM, 3).opens);
        assert_eq!(order.end(ROOM), NONE);
        order.revive();
        assert_eq!(order.take(ROOM), Taken::Done);
        assert_eq!(arrives(&mut order, 2, 1), [2, 3]);
    }

    #[test]
    fn the_lowest_and_the_highest_number_there_are_open_once() {
        for number in [0, u64::MAX] {
            let mut order = RequestOrder::default();
            assert_eq!(arrives(&mut order, number, number), [number]);
            assert_eq!(refusal(&mut order, number, number, ROOM), Some(NotKept::Stale));
        }
    }

    /// A client's numbers and what became of each, beside the order they are put through.
    struct Traffic {
        order: RequestOrder<u64>,
        opened: Vec<u64>,
        /// Answered by the order, opened or not.
        told: BTreeSet<u64>,
        /// The highest floor the order was shown.
        floor: u64,
        most_marks: usize,
    }

    impl Traffic {
        fn room(&self, requests: usize) -> Room {
            Room { requests, marks: self.most_marks - self.order.kept().marks }
        }

        fn take(&mut self) {
            match self.order.take(self.room(1)) {
                Taken::Open(number) => {
                    assert!(self.opened.last().is_none_or(|last| *last < number), "{number} opened after {:?}", self.opened.last());
                    assert!(self.told.insert(number), "{number} was answered twice");
                    self.opened.push(number);
                }
                Taken::Refuse(unopened) => self.answered(unopened),
                Taken::Done => {}
            }
        }

        fn answered(&mut self, unopened: Vec<u64>) {
            for number in unopened {
                assert!(self.told.insert(number), "{number} was answered twice");
            }
        }

        /// Nothing waits, unless it is being opened, whose lower numbers are all answered or given up.
        fn check(&self) {
            assert!(self.order.kept().marks <= self.most_marks);
            let Some((lowest, _)) = self.order.waiting.first_key_value() else { return };
            let missing = (self.floor.max(1)..*lowest).any(|number| !self.told.contains(&number));
            assert!(missing || self.order.opening, "{lowest} waits for nothing: told {:?}, floor {}", self.told, self.floor);
        }
    }

    #[test]
    fn whatever_arrives_is_refused_ends_or_comes_twice_nothing_waits_for_an_answered_request() {
        for seed in 1..=3000u64 {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut random = move |below: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % below
            };
            let most_marks = if seed % 3 == 0 { 2 } else { 100 };
            let mut traffic = Traffic { order: RequestOrder::default(), opened: Vec::new(), told: BTreeSet::new(), floor: 0, most_marks };
            let last = 12u64;
            // The numbers the client has an answer to: its floor says so.
            let mut heard: BTreeSet<u64> = BTreeSet::new();
            let mut on_the_way: Vec<(u64, u64)> = Vec::new();
            let mut made = 0;
            while made < last || !on_the_way.is_empty() || traffic.order.opening {
                match random(10) {
                    0..=2 if made < last => {
                        made += 1;
                        let floor = (1..=made).find(|number| !heard.contains(number)).unwrap();
                        // One in ten never arrives: its client hears of the loss.
                        match random(10) {
                            0 => drop(heard.insert(made)),
                            _ => on_the_way.push((made, floor)),
                        }
                    }
                    3..=5 if !on_the_way.is_empty() => {
                        let at = random(on_the_way.len() as u64) as usize;
                        let (number, floor) = match random(8) {
                            0 => on_the_way[at],
                            _ => on_the_way.swap_remove(at),
                        };
                        traffic.floor = traffic.floor.max(floor);
                        let copy = traffic.told.contains(&number) || traffic.order.waiting.contains_key(&number);
                        let room = traffic.room(usize::from(random(6) != 0));
                        let arrival = traffic.order.arrive(number, floor, room, number);
                        if let Some((why, number)) = arrival.refused {
                            assert!(!copy || why == NotKept::Stale);
                            if !copy {
                                traffic.told.insert(number);
                            }
                        }
                        if arrival.opens {
                            traffic.take();
                        }
                    }
                    6 | 7 if traffic.order.opening => traffic.take(),
                    8 if random(4) == 0 => {
                        let unopened = traffic.order.end(traffic.room(1));
                        traffic.answered(unopened);
                        if random(2) == 0 {
                            traffic.order.revive();
                        }
                    }
                    _ => {
                        let told: Vec<u64> = traffic.told.iter().copied().filter(|number| !heard.contains(number)).collect();
                        if !told.is_empty() {
                            heard.insert(told[random(told.len() as u64) as usize]);
                        }
                    }
                }
                traffic.check();
            }
            // The client's next requests, each made with every loss and answer so far known.
            for number in last + 1..=2 * last {
                traffic.floor = (1..=number).find(|number| !heard.contains(number) && !traffic.told.contains(number)).unwrap_or(number);
                if traffic.order.arrive(number, traffic.floor, ROOM, number).opens {
                    while traffic.order.opening {
                        traffic.take();
                    }
                }
                traffic.check();
            }
            assert!(traffic.order.waiting.is_empty(), "seed {seed}: {:?} left waiting", traffic.order.waiting);
        }
    }
}
