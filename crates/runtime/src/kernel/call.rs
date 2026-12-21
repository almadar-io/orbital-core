//! EXEC-CONC-9a, EXEC-CONC-7, EXEC-STORE-4: the one reply slot of every "ask and wait for one answer" inside the kernel.
//! It ends exactly once, with the answer or with the named reason there is none ([`Down`]); the first fill stands. The
//! callee holds a [`Callee`], whose drop without an answer fills the reason; the callers read the slot, wait on it in
//! place, or register a wake and park.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::RuntimeKernel;
use orbital_core_base::sync::{Condvar, Mutex};
use std::borrow::Cow;
use std::sync::Arc;

/// What a parked caller is woken by once the reply lands (P5-4): it puts the caller's rest back in its owner's mailbox.
pub(crate) type Wake = Box<dyn FnOnce() + Send>;

/// Why a call has no answer.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Down {
    /// The callee's step panicked or its work failed.
    Crashed(String),
    /// The callee ended (its owner, session, kernel or guest went) before it answered.
    Ended(String),
    /// The callee's mailbox refused the call.
    Refused(String),
    /// The caller withdrew the call.
    Cancelled,
    /// The callee's work settled with nothing to answer.
    NoReply,
    /// The program was registered again: nothing booked under its earlier definition answers.
    ReRegistered(String),
    /// The caller's wait ran out.
    Timeout,
}

impl std::fmt::Display for Down {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Down::Crashed(why) => write!(f, "crashed: {why}"),
            Down::Ended(why) | Down::Refused(why) | Down::ReRegistered(why) => f.write_str(why),
            Down::Cancelled => f.write_str("the call was cancelled"),
            Down::NoReply => f.write_str("the call's work ended with no reply"),
            Down::Timeout => f.write_str("the call's wait timed out"),
        }
    }
}

impl Down {
    /// The class of failure this end names.
    pub fn failure(&self) -> orbital_core_base::failure::FailureKind {
        use orbital_core_base::failure::FailureKind;
        match self {
            Down::Crashed(_) => FailureKind::Crashed,
            Down::Ended(_) | Down::ReRegistered(_) => FailureKind::Ended,
            Down::Refused(_) => FailureKind::Unavailable,
            Down::Cancelled => FailureKind::Cancelled,
            Down::NoReply => FailureKind::Failed,
            Down::Timeout => FailureKind::Timeout,
        }
    }

    /// The `(code, status)` a host answers this end with.
    pub fn refusal(&self) -> orbital_core_base::failure::Refusal {
        use orbital_core_base::failure::Refusal;
        match self {
            Down::Crashed(_) => Refusal::DISPATCH_CRASHED,
            Down::Ended(_) => Refusal::DISPATCH_ENDED,
            Down::Refused(_) => Refusal::DISPATCH_REFUSED,
            Down::Cancelled => Refusal::DISPATCH_CANCELLED,
            Down::NoReply => Refusal::DISPATCH_NO_REPLY,
            Down::ReRegistered(_) => Refusal::PROGRAM_REREGISTERED,
            Down::Timeout => Refusal::DISPATCH_TIMEOUT,
        }
    }
}

#[cfg(test)]
impl Down {
    pub(crate) fn contains(&self, needle: &str) -> bool {
        self.to_string().contains(needle)
    }
}

#[cfg(feature = "std")]
pub(crate) use super::schedule::ScheduleTap as Tap;

/// A kernel built without `std` has no schedule to record on.
#[cfg(not(feature = "std"))]
#[derive(Clone)]
pub(crate) enum Tap {}

#[cfg(not(feature = "std"))]
impl Tap {
    fn note(&self, _point: &str) {
        match *self {}
    }
}

/// Where a slot records its landing on the controlled schedule a kernel follows: `call-landed:<label>`.
pub(crate) struct Landing {
    pub(super) tap: Tap,
    pub(super) label: String,
}

impl crate::kernel::Turn<'_> {
    /// The landing for a slot of a call made here, when this kernel follows a schedule; `label` is built only then.
    pub(crate) fn call_landing(&self, label: impl FnOnce() -> String) -> Option<Landing> {
        #[cfg(feature = "std")]
        {
            self.schedule_tap().map(|tap| Landing { tap, label: label() })
        }
        #[cfg(not(feature = "std"))]
        {
            let _ = label;
            None
        }
    }
}

/// The calls of one kind that are open, so a registration of the program again can end them all ([`Down::ReRegistered`]).
pub(crate) struct OpenCalls<T> {
    slots: Mutex<Vec<std::sync::Weak<CallSlot<T>>>>,
}

impl<T> Default for OpenCalls<T> {
    fn default() -> Self {
        OpenCalls { slots: Mutex::new(Vec::new()) }
    }
}

impl<T> OpenCalls<T> {
    /// `slot` is an open call; the calls that have ended since are forgotten.
    pub(crate) fn enroll(&self, slot: &Arc<CallSlot<T>>) {
        let mut slots = self.slots.lock();
        slots.retain(|held| held.upgrade().is_some_and(|held| !held.ready()));
        slots.push(Arc::downgrade(slot));
    }

    /// End every open call with `down`.
    pub(crate) fn end_all(&self, down: &Down) {
        let open = std::mem::take(&mut *self.slots.lock());
        for slot in open.into_iter().filter_map(|held| held.upgrade()) {
            slot.fill(Err(down.clone()));
        }
    }
}

struct State<T> {
    reply: Option<Result<T, Down>>,
    /// The reply has landed; it stays set after a caller has taken it.
    filled: bool,
    /// A watcher asked the waiter to look again ([`CallSlot::poke`]); cleared when a wait returns for it.
    poked: bool,
    wakes: Vec<Wake>,
}

/// What ended one [`CallSlot::wait_landed_or_poked_before`].
#[cfg(feature = "std")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Woke {
    Landed,
    Poked,
    TimedOut,
}

/// A thing the host's bell tells to look again when it rings.
#[cfg(feature = "std")]
pub(crate) trait Poke {
    fn poke(&self);
}

#[cfg(feature = "std")]
impl<T> Poke for CallSlot<T> {
    fn poke(&self) {
        CallSlot::poke(self);
    }
}

/// Where one call's answer lands, whatever the call is: a unit another owner steps, a store driver's work, a guest's
/// emit. A caller parked on it is woken by its wake (P5-4); more than one caller may wait on one slot.
pub(crate) struct CallSlot<T> {
    state: Mutex<State<T>>,
    ready: Condvar,
    /// What the call is, for the tables that list parked calls.
    what: String,
    landing: Option<Landing>,
    /// The token the host answers the callee's asks under, when the call is one a host-answered kernel sent.
    token: Option<u64>,
}

impl<T> Default for CallSlot<T> {
    fn default() -> Self {
        Self::new(String::new(), None)
    }
}

impl<T> CallSlot<T> {
    pub(crate) fn new(what: String, landing: Option<Landing>) -> Self {
        CallSlot { state: Mutex::new(State { reply: None, filled: false, poked: false, wakes: Vec::new() }), ready: Condvar::new(), what, landing, token: None }
    }

    /// This slot as the call a host answers the callee's asks of under `token`.
    pub(crate) fn tokened(mut self, token: Option<u64>) -> Self {
        self.token = token;
        self
    }

    pub(crate) fn token(&self) -> Option<u64> {
        self.token
    }

    pub(crate) fn what(&self) -> &str {
        &self.what
    }

    /// End the call with `reply`; the first fill stands, a later one is ignored. Records the landing, then runs the
    /// callers' wakes.
    pub(crate) fn fill(&self, reply: Result<T, Down>) {
        let wakes = {
            let mut state = self.state.lock();
            if state.filled {
                return;
            }
            state.reply = Some(reply);
            state.filled = true;
            self.ready.notify_all();
            std::mem::take(&mut state.wakes)
        };
        if let Some(landing) = &self.landing {
            landing.tap.note(&format!("call-landed:{}", landing.label));
        }
        for wake in wakes {
            wake();
        }
    }

    /// Whether the reply has landed.
    pub(crate) fn ready(&self) -> bool {
        self.state.lock().filled
    }

    /// Whether a wake waits for the reply, which the thread that lands it runs.
    pub(crate) fn awaits_wake(&self) -> bool {
        !self.state.lock().wakes.is_empty()
    }

    /// Run `wake` once the reply has landed, at once when it already has.
    pub(crate) fn when_ready(&self, wake: Wake) {
        let mut state = self.state.lock();
        if state.filled {
            drop(state);
            wake();
        } else {
            state.wakes.push(wake);
        }
    }

    /// Wait in place until the reply has landed, leaving it in the slot: for callers that read it with [`Self::reply`].
    pub(crate) fn wait_landed(&self) {
        let mut state = self.state.lock();
        while !state.filled {
            self.ready.wait(&mut state);
        }
    }

    /// Ask the thread waiting in [`Self::wait_landed_or_poked_before`] to look again, without filling the slot.
    #[cfg_attr(not(feature = "std"), allow(dead_code))]
    pub(crate) fn poke(&self) {
        let mut state = self.state.lock();
        state.poked = true;
        self.ready.notify_all();
    }

    /// Wait for the reply until `deadline` (then end the call with [`Down::Timeout`]), returning [`Woke::Poked`] (the poke cleared) when [`Self::poke`] came first.
    #[cfg(feature = "std")]
    pub(crate) fn wait_landed_or_poked_before(&self, deadline: Option<orbital_core_base::time_util::Instant>) -> Woke {
        {
            let mut state = self.state.lock();
            while !state.filled && !state.poked {
                match deadline {
                    None => self.ready.wait(&mut state),
                    Some(deadline) => {
                        let now = orbital_core_base::time_util::instant_now();
                        if now >= deadline {
                            break;
                        }
                        self.ready.wait_for(&mut state, deadline - now);
                    }
                }
            }
            if state.filled {
                return Woke::Landed;
            }
            if state.poked {
                state.poked = false;
                return Woke::Poked;
            }
        }
        self.fill(Err(Down::Timeout));
        Woke::TimedOut
    }

    /// Take the reply once it has landed, never waiting: for a caller woken by [`Self::when_ready`].
    pub(crate) fn take(&self) -> Option<Result<T, Down>> {
        self.state.lock().reply.take()
    }

    /// Wait in place for the reply and take it: for the one caller that owns the answer.
    pub(crate) fn wait(&self) -> Result<T, Down> {
        let mut state = self.state.lock();
        loop {
            if let Some(reply) = state.reply.take() {
                return reply;
            }
            self.ready.wait(&mut state);
        }
    }

    /// As [`Self::wait`], ending the call with [`Down::Timeout`] once `timeout` has passed with no reply.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn wait_for(&self, timeout: std::time::Duration) -> Result<T, Down> {
        let deadline = orbital_core_base::time_util::instant_now() + timeout;
        {
            let mut state = self.state.lock();
                loop {
                if let Some(reply) = state.reply.take() {
                    return reply;
                }
                let now = orbital_core_base::time_util::instant_now();
                if now >= deadline {
                    break;
                }
                    self.ready.wait_for(&mut state, deadline - now);
            }
        }
        self.fill(Err(Down::Timeout));
        self.state.lock().reply.take().unwrap_or(Err(Down::Timeout))
    }
}

impl<T: Clone> CallSlot<T> {
    /// The reply, left in the slot, when it has landed.
    pub(crate) fn reply(&self) -> Option<Result<T, Down>> {
        self.state.lock().reply.clone()
    }
}

/// The callee's end of a call: answered once; dropped unanswered (its owner ended, its mailbox went, its step panicked),
/// it ends the call with the reason its caller is owed.
pub(crate) struct Callee<T> {
    slot: Arc<CallSlot<T>>,
    answered: bool,
    ended: Cow<'static, str>,
    crashed: Cow<'static, str>,
}

impl<T> Callee<T> {
    /// `ended` is the reason given when this end is dropped, `crashed` when it is dropped by a panic.
    pub(crate) fn new(slot: Arc<CallSlot<T>>, ended: impl Into<Cow<'static, str>>, crashed: impl Into<Cow<'static, str>>) -> Self {
        Callee { slot, answered: false, ended: ended.into(), crashed: crashed.into() }
    }

    pub(crate) fn slot(&self) -> &Arc<CallSlot<T>> {
        &self.slot
    }

    pub(crate) fn answer(mut self, reply: Result<T, Down>) {
        self.answered = true;
        self.slot.fill(reply);
    }
}

impl<T> Drop for Callee<T> {
    fn drop(&mut self) {
        if !self.answered {
            let down = if std::thread::panicking() { Down::Crashed(std::mem::take(&mut self.crashed).into_owned()) } else { Down::Ended(std::mem::take(&mut self.ended).into_owned()) };
            self.slot.fill(Err(down));
        }
    }
}

#[cfg(all(test, feature = "std", not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn counting_wake(woken: &Arc<std::sync::atomic::AtomicUsize>) -> Wake {
        let woken = Arc::clone(woken);
        Box::new(move || {
            woken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
    }

    /// EXEC-CALL-1: a reply slot is filled once and every caller waiting on it is woken.
    #[test]
    fn every_caller_waiting_on_one_slot_is_woken_once_and_the_first_fill_stands() {
        let slot: CallSlot<u32> = CallSlot::default();
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        slot.when_ready(counting_wake(&woken));
        slot.when_ready(counting_wake(&woken));
        slot.fill(Ok(1));
        slot.fill(Err(Down::Cancelled));
        assert_eq!(woken.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(slot.reply(), Some(Ok(1)));
    }

    #[test]
    fn a_callee_dropped_unanswered_ends_the_call_and_an_answered_one_does_not() {
        let ended: Arc<CallSlot<u32>> = Arc::default();
        drop(Callee::new(Arc::clone(&ended), "gone", "crashed"));
        assert_eq!(ended.reply(), Some(Err(Down::Ended("gone".to_string()))));
        let answered: Arc<CallSlot<u32>> = Arc::default();
        Callee::new(Arc::clone(&answered), "gone", "crashed").answer(Ok(7));
        assert_eq!(answered.reply(), Some(Ok(7)));
    }

    #[test]
    fn every_open_call_ends_named_re_registered_and_an_ended_one_keeps_its_reply() {
        let calls: OpenCalls<u32> = OpenCalls::default();
        let open: Arc<CallSlot<u32>> = Arc::default();
        let answered: Arc<CallSlot<u32>> = Arc::default();
        calls.enroll(&open);
        calls.enroll(&answered);
        answered.fill(Ok(3));
        calls.end_all(&Down::ReRegistered("again".to_string()));
        assert_eq!(open.reply(), Some(Err(Down::ReRegistered("again".to_string()))));
        assert_eq!(answered.reply(), Some(Ok(3)));
    }

    #[test]
    fn a_poke_wakes_a_waiter_without_filling_and_a_fill_still_lands() {
        let slot: Arc<CallSlot<u32>> = Arc::default();
        let waiter = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || {
                let first = slot.wait_landed_or_poked_before(None);
                let second = slot.wait_landed_or_poked_before(None);
                (first, second)
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        slot.poke();
        while slot.state.lock().poked {
            std::thread::yield_now();
        }
        assert!(!slot.ready());
        slot.fill(Ok(4));
        assert_eq!(waiter.join().unwrap(), (Woke::Poked, Woke::Landed));
        assert_eq!(slot.reply(), Some(Ok(4)));

        let idle: CallSlot<u32> = CallSlot::default();
        let deadline = orbital_core_base::time_util::instant_now() + std::time::Duration::from_millis(5);
        assert_eq!(idle.wait_landed_or_poked_before(Some(deadline)), Woke::TimedOut);
        assert_eq!(idle.reply(), Some(Err(Down::Timeout)));
    }

    #[test]
    fn a_wait_that_runs_out_ends_the_call_with_the_timeout() {
        let slot: CallSlot<u32> = CallSlot::default();
        assert_eq!(slot.wait_for(std::time::Duration::from_millis(5)), Err(Down::Timeout));
        slot.fill(Ok(1));
        assert!(slot.ready());
        assert_eq!(slot.reply(), None, "a taken reply stays taken, and a late fill does not replace the timeout");
    }
}
