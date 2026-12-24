//! Which scheduler threads sleep and which look for work, and the handshake that keeps a queued runnable from being slept
//! through (EXEC-CONC-9). The rule is the one Erlang's and Go's schedulers follow:
//! - a thread that queues work wakes that queue's own holder if it sleeps; else one sleeper, sent to look through the
//!   queues, and only while no thread is already looking;
//! - a thread that stops looking because it has work (found on another queue or on its own) or leaves sends the next
//!   sleeper to look, if it was the last one looking and more is queued;
//! - a thread about to sleep says so first, stops looking, and then looks once more: at its own queue always, at every
//!   queue when no thread is left looking.
//!
//! So no runnable waits on a queue behind a busy thread while another thread sleeps, beyond the short while a looking
//! thread watches its own queue first (`threads.rs` `spin`). What a turn itself made ready for its own thread is on no
//! queue: it waits in that thread's run-next slot until the turn ends (`threads.rs` `run_next`).
//!
//! Every step has one shape: write your own word, cross a full memory fence, then read the other side's words. Of two
//! threads that each do so, the one whose fence comes second reads what the first wrote, so they never both miss each
//! other. The fence carries the ordering: the words themselves are written and read `Relaxed`, and a read-modify-write
//! always acts on the latest value. While every thread runs, queuing work crosses the fence, reads this state and
//! writes nothing here.
//!
//! The model at the end runs every interleaving of these steps under `--cfg loom`.

#[cfg(all(test, loom))]
use loom::sync::atomic::{fence, AtomicU64, AtomicUsize};
#[cfg(all(test, loom))]
use loom::sync::{Condvar, Mutex};
#[cfg(not(all(test, loom)))]
use std::sync::atomic::{fence, AtomicU64, AtomicUsize};
use std::sync::atomic::Ordering::{Relaxed, SeqCst};
#[cfg(not(all(test, loom)))]
use std::sync::{Condvar, Mutex};
use std::sync::PoisonError;

/// The most slots a scheduler has: one bit each in [`Idle`]'s set of sleepers.
pub(super) const MAX_SLOTS: usize = 64;

/// How a sleeping slot holder was woken.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Wake {
    /// To look at its own queue: it holds work, or the scheduler stops.
    Own,
    /// To look through the other queues: it is already counted among the threads looking.
    Search,
}

/// Where a slot's holder sleeps until it is sent a [`Wake`].
pub(super) struct Parker {
    /// The wake sent and not yet taken, with its sender's clock reading.
    sent: Mutex<Option<(Wake, u64)>>,
    woken: Condvar,
}

impl Parker {
    pub(super) fn new() -> Self {
        Parker { sent: Mutex::new(None), woken: Condvar::new() }
    }

    /// Wake the holder, saying how and when.
    pub(super) fn send(&self, wake: Wake, at_ns: u64) {
        *self.sent.lock().unwrap_or_else(PoisonError::into_inner) = Some((wake, at_ns));
        self.woken.notify_one();
    }

    /// Wake the holder because its scheduler stops. A wake already sent and not yet taken is kept: it wakes the holder
    /// as well, and a holder sent looking still gives that count back.
    #[cfg(test)]
    pub(super) fn nudge(&self, at_ns: u64) {
        self.sent.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert((Wake::Own, at_ns));
        self.woken.notify_one();
    }

    /// Sleep until a wake is sent; one sent already is taken at once.
    pub(super) fn wait(&self) -> (Wake, u64) {
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(wake) = sent.take() {
                return wake;
            }
            sent = self.woken.wait(sent).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// A scheduler's sleeping and searching threads. On lines of its own: it is written when a thread starts or stops
/// sleeping or looking, and only read when work is queued while every thread runs.
#[repr(align(128))]
pub(super) struct Idle {
    /// Bit `n`: slot `n`'s holder sleeps, or said it will and has not looked again yet. Whoever clears a bit it did not
    /// set owes that holder its wake.
    sleepers: AtomicU64,
    /// Threads looking through the other slots' queues, and sleepers a wake to do so is on its way to.
    searching: AtomicUsize,
}

impl Idle {
    pub(super) fn new() -> Self {
        Idle { sleepers: AtomicU64::new(0), searching: AtomicUsize::new(0) }
    }

    /// Work was put on `home`'s queue and the queue's length published: the slot to wake for it and how, if one is to be
    /// woken.
    pub(super) fn pushed(&self, home: usize) -> Option<(usize, Wake)> {
        fence(SeqCst);
        let sleepers = self.sleepers.load(Relaxed);
        if sleepers == 0 {
            return None;
        }
        let bit = 1u64 << home;
        if sleepers & bit != 0 && self.sleepers.fetch_and(!bit, Relaxed) & bit != 0 {
            // The queue's own holder sleeps and this caller cleared its bit: awake, it looks at its own queue first.
            return Some((home, Wake::Own));
        }
        // The holder is awake, in a turn, or being woken for work queued before this: this work waits behind it.
        self.send_one_looking()
    }

    /// A thread counted as looking looks no further: it found work, or it leaves its slot. `more` says whether a queue
    /// holds work (its own too: it is busy now, or gone). The slot to send looking in its place, if it was the last one
    /// looking.
    pub(super) fn found(&self, more: impl FnOnce() -> bool) -> Option<(usize, Wake)> {
        if self.searching.fetch_sub(1, Relaxed) != 1 {
            return None;
        }
        fence(SeqCst);
        if more() { self.send_one_looking() } else { None }
    }

    /// One sleeper to send looking, unless a thread already looks: one is sent at a time. Called past a fence.
    fn send_one_looking(&self) -> Option<(usize, Wake)> {
        loop {
            if self.sleepers.load(Relaxed) == 0 || self.searching.load(Relaxed) != 0 || self.searching.compare_exchange(0, 1, Relaxed, Relaxed).is_err() {
                return None;
            }
            // The count of one is this caller's until the sleeper it wakes takes it over.
            if let Some(slot) = self.claim() {
                return Some((slot, Wake::Search));
            }
            // A thread that said it sleeps while that count stood did not look for itself: look for it again.
            self.searching.fetch_sub(1, Relaxed);
            fence(SeqCst);
        }
    }

    /// The lowest sleeping slot, its bit cleared by this caller.
    fn claim(&self) -> Option<usize> {
        let mut sleepers = self.sleepers.load(Relaxed);
        while sleepers != 0 {
            let slot = sleepers.trailing_zeros() as usize;
            match self.sleepers.compare_exchange(sleepers, sleepers & !(1u64 << slot), Relaxed, Relaxed) {
                Ok(_) => return Some(slot),
                Err(now) => sleepers = now,
            }
        }
        None
    }

    /// A holder with nothing of its own to run asks to look through the other queues, which it may while fewer than half
    /// of `slots` do. `true`: it is counted as looking until [`Self::found`] or [`Self::sleep`]. A count read late only
    /// refuses a thread that then goes through [`Self::sleep`], which reads it past a fence.
    pub(super) fn search(&self, slots: usize) -> bool {
        let mut searching = self.searching.load(Relaxed);
        loop {
            if 2 * searching >= slots {
                return false;
            }
            match self.searching.compare_exchange(searching, searching + 1, Relaxed, Relaxed) {
                Ok(_) => return true,
                Err(now) => searching = now,
            }
        }
    }

    /// `slot`'s holder found nothing to run and is about to sleep; `searched` says it was looking. It says so, stops
    /// looking, then looks once more: `own` at its own queue, `others` at the other queues when no thread is left
    /// looking. First of the answer, `true`: it waits on its [`Parker`] now (it sleeps, or its wake is already on its
    /// way); `false`: there is work and it stays awake, counted as neither sleeping nor looking. Second, the slot to send
    /// looking in its place: the other queues hold work nobody looks for, and this holder turns to its own queue or to
    /// the wake it is owed, so it will not look for it itself.
    pub(super) fn sleep(&self, slot: usize, searched: bool, own: impl FnOnce() -> bool, others: impl FnOnce() -> bool) -> (bool, Option<(usize, Wake)>) {
        let bit = 1u64 << slot;
        self.sleepers.fetch_or(bit, Relaxed);
        if searched {
            self.searching.fetch_sub(1, Relaxed);
        }
        fence(SeqCst);
        let own = own();
        let unseen = self.searching.load(Relaxed) == 0 && others();
        if !own && !unseen {
            return (true, None);
        }
        // It takes its word back, unless a waker already cleared the bit: that wake is owed and is waited for.
        let waits = self.sleepers.fetch_and(!bit, Relaxed) & bit == 0;
        // Staying up with nothing of its own, it looks through the other queues itself.
        let send = if unseen && (own || waits) { self.send_one_looking() } else { None };
        (waits, send)
    }

    /// `slot`'s holder is awake whatever it said: after a crash, or as it leaves.
    pub(super) fn awake(&self, slot: usize) {
        self.sleepers.fetch_and(!(1u64 << slot), Relaxed);
    }

    /// Whether `slot`'s holder sleeps (or said it will).
    pub(super) fn sleeps(&self, slot: usize) -> bool {
        self.sleepers.load(Relaxed) & (1u64 << slot) != 0
    }
}

// The rule one step at a time, on one thread: who is woken, who looks, who sleeps.
#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn sleeps_with_nothing_to_see(idle: &Idle, slot: usize, searched: bool) {
        assert_eq!(idle.sleep(slot, searched, || false, || false), (true, None), "slot {slot}'s holder saw no work and did not sleep");
    }

    #[test]
    fn work_on_a_sleeping_holders_queue_wakes_that_holder_and_no_other() {
        let idle = Idle::new();
        (0..4).for_each(|slot| sleeps_with_nothing_to_see(&idle, slot, false));
        assert_eq!(idle.pushed(2), Some((2, Wake::Own)));
        assert_eq!((0..4).filter(|slot| idle.sleeps(*slot)).collect::<Vec<_>>(), [0, 1, 3], "another holder was woken");
        assert_eq!(idle.searching.load(Relaxed), 0, "a holder woken for its own queue was counted as looking");
    }

    #[test]
    fn control_work_queued_while_every_holder_is_awake_wakes_nobody_and_writes_nothing() {
        let idle = Idle::new();
        assert_eq!(idle.pushed(2), None);
        assert_eq!((idle.sleepers.load(Relaxed), idle.searching.load(Relaxed)), (0, 0));
    }

    #[test]
    fn work_behind_an_awake_holder_sends_one_sleeper_looking_and_the_next_only_when_that_one_found_work() {
        let idle = Idle::new();
        sleeps_with_nothing_to_see(&idle, 1, false);
        sleeps_with_nothing_to_see(&idle, 3, false);
        assert_eq!(idle.pushed(0), Some((1, Wake::Search)));
        assert_eq!(idle.pushed(0), None, "a second sleeper was sent looking while one already looks");
        assert_eq!(idle.found(|| true), Some((3, Wake::Search)), "the last holder looking found work with more queued and sent nobody after it");
        assert_eq!(idle.found(|| true), None, "nobody is left asleep to send");
        assert_eq!(idle.searching.load(Relaxed), 0);
    }

    #[test]
    fn control_a_holder_that_found_the_last_queued_work_sends_nobody_looking() {
        let idle = Idle::new();
        sleeps_with_nothing_to_see(&idle, 1, false);
        sleeps_with_nothing_to_see(&idle, 3, false);
        assert_eq!(idle.pushed(0), Some((1, Wake::Search)));
        assert_eq!(idle.found(|| false), None);
        assert!(idle.sleeps(3), "a sleeper was woken with nothing queued");
    }

    // A second sender finds the holder's bit already cleared by the first: the holder is being woken for the first
    // runnable, so the second waits behind it and a sleeper is sent looking for it.
    #[test]
    fn work_queued_behind_a_holder_that_is_being_woken_sends_another_sleeper_looking() {
        let idle = Idle::new();
        sleeps_with_nothing_to_see(&idle, 0, false);
        sleeps_with_nothing_to_see(&idle, 1, false);
        assert_eq!(idle.pushed(0), Some((0, Wake::Own)));
        assert_eq!(idle.pushed(0), Some((1, Wake::Search)), "the second runnable waits behind the first with a holder asleep");
    }

    #[test]
    fn a_holder_about_to_sleep_that_sees_work_on_its_own_queue_stays_awake() {
        let idle = Idle::new();
        assert_eq!(idle.sleep(1, false, || true, || false), (false, None));
        assert!(!idle.sleeps(1), "it stayed awake and is still listed as sleeping");
    }

    #[test]
    fn the_last_holder_looking_looks_at_every_queue_before_it_sleeps() {
        let idle = Idle::new();
        assert!(idle.search(4));
        assert_eq!(idle.sleep(1, true, || false, || true), (false, None), "the last holder looking slept with work queued, or sent another where it looks itself");
        assert_eq!((idle.sleeps(1), idle.searching.load(Relaxed)), (false, 0));
    }

    // Slot 1's holder is the last one looking; slot 2's holder went to sleep because of it, and a sender that queued
    // behind busy slot 0 sent nobody for the same reason. Work then lands on slot 1's own queue: it turns to it, and what
    // waits behind slot 0 is not left with a holder asleep.
    #[test]
    fn the_last_holder_looking_that_turns_to_its_own_queue_sends_a_sleeper_looking_for_the_rest() {
        let idle = Idle::new();
        assert!(idle.search(3));
        sleeps_with_nothing_to_see(&idle, 2, false);
        assert_eq!(idle.pushed(0), None, "a holder looks: nobody is sent");
        assert_eq!(idle.sleep(1, true, || true, || true), (false, Some((2, Wake::Search))), "it has work of its own: it stays up and sends the sleeper looking");
        assert_eq!((idle.sleeps(2), idle.searching.load(Relaxed)), (false, 1), "work waits behind slot 0, slot 2's holder sleeps and nobody looks");
    }

    // The same when the work on its own queue was queued after it said it sleeps: the sender woke it for its own queue,
    // so it waits for that wake and still sends a sleeper looking for the rest.
    #[test]
    fn a_holder_owed_a_wake_for_its_own_queue_sends_a_sleeper_looking_for_what_the_other_queues_hold() {
        let idle = Idle::new();
        sleeps_with_nothing_to_see(&idle, 3, false);
        let mut sent = None;
        let rest = idle.sleep(2, false, || {
            sent = idle.pushed(2);
            true
        }, || true);
        assert_eq!(sent, Some((2, Wake::Own)));
        assert_eq!(rest, (true, Some((3, Wake::Search))));
    }

    #[test]
    fn control_a_holder_that_turns_to_its_own_queue_sends_nobody_when_no_other_queue_holds_work_or_a_thread_still_looks() {
        let idle = Idle::new();
        assert!(idle.search(4));
        sleeps_with_nothing_to_see(&idle, 2, false);
        assert_eq!(idle.sleep(1, true, || true, || false), (false, None), "no other queue holds work");
        assert!(idle.search(4) && idle.search(4));
        assert_eq!(idle.sleep(1, true, || true, || true), (false, None), "another thread still looks: the other queues are its to look through");
        assert_eq!((idle.sleeps(2), idle.searching.load(Relaxed)), (true, 1));
    }

    #[test]
    fn control_a_holder_that_stops_looking_while_another_still_looks_sleeps_on_its_own_queue_alone() {
        let idle = Idle::new();
        assert!(idle.search(4) && idle.search(4));
        let looked = std::cell::Cell::new(false);
        let (slept, sent) = idle.sleep(1, true, || false, || {
            looked.set(true);
            true
        });
        assert!(slept && sent.is_none() && !looked.get(), "the other holder still looks: every queue is its to look through");
        assert_eq!(idle.searching.load(Relaxed), 1);
    }

    #[test]
    fn a_holder_whose_wake_is_already_sent_waits_for_it() {
        let idle = Idle::new();
        let mut sent = None;
        let rest = idle.sleep(2, false, || {
            sent = idle.pushed(2);
            true
        }, || false);
        assert_eq!(sent, Some((2, Wake::Own)));
        assert_eq!(rest, (true, None), "the wake a sender owes this holder would be left in its parker for its next sleep");
    }

    #[test]
    fn a_thread_may_start_looking_while_fewer_than_half_the_slots_do() {
        let idle = Idle::new();
        assert_eq!((0..6).filter(|_| idle.search(6)).count(), 3);
        assert_eq!(idle.found(|| false), None);
        assert!(idle.search(6), "a holder that stopped looking did not free its place");
        assert_eq!((0..5).filter(|_| Idle::new().search(1)).count(), 5, "a one-slot scheduler's holder may look (it finds no other queue)");
        let three = Idle::new();
        assert_eq!((0..3).filter(|_| three.search(3)).count(), 2, "of three slots, the second starts while one looks; the third does not");
    }
}

// Every interleaving of the steps above, on a model of the scheduler small enough to run them all: the real `Idle` and
// `Parker`, queues that publish their length the way a slot's does, and a holder's loop in the order `Schedulers::next`
// makes its calls. A runnable slept through leaves the model waiting for ever, which loom reports as a deadlock.
#[cfg(all(test, loom))]
mod model {
    use super::*;
    use loom::sync::atomic::{AtomicBool, AtomicUsize as Len};
    use loom::sync::Arc;
    use std::collections::VecDeque;

    struct Model {
        idle: Idle,
        parkers: Vec<Parker>,
        queues: Vec<(Mutex<VecDeque<u8>>, Len)>,
        stop: AtomicBool,
        ran: Mutex<usize>,
        all_ran: Condvar,
    }

    impl Model {
        fn new(slots: usize) -> Arc<Self> {
            Arc::new(Model {
                idle: Idle::new(),
                parkers: (0..slots).map(|_| Parker::new()).collect(),
                queues: (0..slots).map(|_| (Mutex::new(VecDeque::new()), Len::new(0))).collect(),
                stop: AtomicBool::new(false),
                ran: Mutex::new(0),
                all_ran: Condvar::new(),
            })
        }

        /// `Schedulers::enqueue`: the runnable is queued and its queue's length published, then the wake rule is asked.
        fn enqueue(&self, home: usize, item: u8) {
            {
                let mut queue = self.queues[home].0.lock().unwrap();
                queue.push_back(item);
                self.queues[home].1.store(queue.len(), Relaxed);
            }
            self.signal(self.idle.pushed(home));
        }

        fn signal(&self, wake: Option<(usize, Wake)>) {
            if let Some((slot, wake)) = wake {
                self.parkers[slot].send(wake, 0);
            }
        }

        fn pop(&self, slot: usize) -> Option<u8> {
            let mut queue = self.queues[slot].0.lock().unwrap();
            let item = queue.pop_front();
            self.queues[slot].1.store(queue.len(), Relaxed);
            item
        }

        fn holds(&self, slot: usize) -> bool {
            self.queues[slot].1.load(Relaxed) > 0
        }

        fn any(&self) -> bool {
            (0..self.queues.len()).any(|slot| self.holds(slot))
        }

        fn steal(&self, home: usize) -> Option<u8> {
            (0..self.queues.len()).filter(|slot| *slot != home && self.holds(*slot)).find_map(|slot| self.pop(slot))
        }

        fn run(&self, _item: u8) {
            *self.ran.lock().unwrap() += 1;
            self.all_ran.notify_all();
        }

        /// A slot holder, in the order `Schedulers::next` makes its calls. With `long_turn`, the first runnable it takes
        /// from its own queue is a turn that never ends: it does not look at any queue again.
        fn hold(&self, slot: usize, long_turn: bool) {
            let mut searching = false;
            loop {
                if self.stop.load(SeqCst) {
                    // `Schedulers::leave`: it sleeps no more, and a thread that was looking gives its count back as one
                    // that found work does.
                    self.idle.awake(slot);
                    if searching {
                        self.signal(self.idle.found(|| self.any()));
                    }
                    return;
                }
                let own = self.pop(slot);
                let from_own = own.is_some();
                let found = own.or_else(|| {
                    searching = searching || self.idle.search(self.queues.len());
                    searching.then(|| self.steal(slot)).flatten()
                });
                if let Some(item) = found {
                    if std::mem::take(&mut searching) {
                        self.signal(self.idle.found(|| self.any()));
                    }
                    self.run(item);
                    if long_turn && from_own {
                        return;
                    }
                    continue;
                }
                let own = || self.holds(slot) || self.stop.load(SeqCst);
                let others = || (0..self.queues.len()).any(|other| other != slot && self.holds(other));
                let (waits, send) = self.idle.sleep(slot, std::mem::take(&mut searching), own, others);
                self.signal(send);
                if waits {
                    searching = self.parkers[slot].wait().0 == Wake::Search;
                }
            }
        }

        /// Wait until every sender returned and `count` runnables ran, then stop the holders. With the senders done,
        /// nobody sends a wake to a holder that is already leaving.
        fn finish<const N: usize>(&self, senders: [loom::thread::JoinHandle<()>; N], count: usize) {
            senders.into_iter().for_each(|sender| sender.join().unwrap());
            let mut ran = self.ran.lock().unwrap();
            while *ran < count {
                ran = self.all_ran.wait(ran).unwrap();
            }
            drop(ran);
            self.stop.store(true, SeqCst);
            for parker in &self.parkers {
                parker.nudge(0);
            }
        }
    }

    fn holder(model: &Arc<Model>, slot: usize) -> loom::thread::JoinHandle<()> {
        let model = Arc::clone(model);
        loom::thread::spawn(move || model.hold(slot, false))
    }

    fn long_turn_holder(model: &Arc<Model>, slot: usize) -> loom::thread::JoinHandle<()> {
        let model = Arc::clone(model);
        loom::thread::spawn(move || model.hold(slot, true))
    }

    /// Every holder ends, and every count left stands for a wake to look that its holder left without taking, which only
    /// a stopping scheduler has (a holder stopped after another claimed it): no count stands for nothing.
    fn ends<const N: usize>(model: &Arc<Model>, holders: [loom::thread::JoinHandle<()>; N]) {
        holders.into_iter().for_each(|holder| holder.join().unwrap());
        let untaken = model.parkers.iter().filter(|parker| matches!(*parker.sent.lock().unwrap(), Some((Wake::Search, _)))).count();
        assert_eq!(model.idle.searching.load(SeqCst), untaken, "a thread is counted as looking that neither looks nor was sent a wake to look");
    }

    fn sender(model: &Arc<Model>, items: &'static [(usize, u8)]) -> loom::thread::JoinHandle<()> {
        let model = Arc::clone(model);
        loom::thread::spawn(move || items.iter().for_each(|(home, item)| model.enqueue(*home, *item)))
    }

    // A runnable queued on a slot whose holder may be awake, about to sleep or asleep is run: no order of the holder's
    // "I sleep" and the sender's "I queued" loses it.
    #[test]
    fn a_runnable_queued_while_its_holder_goes_to_sleep_is_run() {
        loom::model(|| {
            let model = Model::new(2);
            let holders = [holder(&model, 0), holder(&model, 1)];
            model.finish([sender(&model, &[(0, 1), (1, 2)])], 2);
            ends(&model, holders);
        });
    }

    // Slot 0's holder is inside a long turn (it never looks at its queue here): what is queued behind it is run by the
    // other holder, the second runnable as surely as the first, so no step of waking, looking, finding and sleeping again
    // leaves the count of looking threads wrong.
    #[test]
    fn runnables_queued_behind_a_busy_holder_are_run_by_another_one_after_the_other() {
        loom::model(|| {
            let model = Model::new(2);
            let holders = [holder(&model, 1)];
            model.finish([sender(&model, &[(0, 1), (0, 2)])], 2);
            ends(&model, holders);
        });
    }

    // Two senders queue behind the busy holder at once: only one of them sends a sleeper looking, and both runnables are
    // run.
    #[test]
    fn two_senders_queuing_behind_a_busy_holder_at_once_lose_neither_runnable() {
        loom::model(|| {
            let model = Model::new(2);
            let holders = [holder(&model, 1)];
            model.finish([sender(&model, &[(0, 1)]), sender(&model, &[(0, 2)])], 2);
            ends(&model, holders);
        });
    }

    // Two senders queue on one sleeping holder's own queue at once: the one that does not get to wake it sends the other
    // holder looking, and both runnables are run.
    #[test]
    fn two_senders_queuing_on_one_sleeping_holders_queue_at_once_lose_neither_runnable() {
        loom::model(|| {
            let model = Model::new(2);
            let holders = [holder(&model, 0), holder(&model, 1)];
            model.finish([sender(&model, &[(0, 1)]), sender(&model, &[(0, 2)])], 2);
            ends(&model, holders);
        });
    }

    // Slot 0's holder is inside a long turn. Slot 1's holder is the last thread looking when work lands on its own queue,
    // and that work is a turn that never ends: what was queued behind slot 0 meanwhile is still run, by the holder that
    // went to sleep because a thread was looking.
    #[test]
    fn work_behind_a_busy_holder_is_run_when_the_last_holder_looking_turns_to_its_own_queue() {
        loom::model(|| {
            let model = Model::new(3);
            let holders = [long_turn_holder(&model, 1), holder(&model, 2)];
            model.finish([sender(&model, &[(0, 1), (1, 2)])], 2);
            ends(&model, holders);
        });
    }

    // Three slots, one holder busy: with two holders free at most one looks at a time, and what the first finds while
    // more is queued sends the second looking.
    #[test]
    fn with_two_free_holders_what_is_queued_behind_a_busy_one_is_all_run() {
        loom::model(|| {
            let model = Model::new(3);
            let holders = [holder(&model, 1), holder(&model, 2)];
            model.finish([sender(&model, &[(0, 1), (0, 2)])], 2);
            ends(&model, holders);
        });
    }
}
