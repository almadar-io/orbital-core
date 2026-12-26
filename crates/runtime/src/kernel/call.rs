//! EXEC-CONC-9a, EXEC-CONC-7, EXEC-STORE-4: the one reply slot of every "ask and wait for one answer" inside the kernel.
//! It ends exactly once, with the answer or with the named reason there is none ([`Down`]); the first fill stands. The
//! callee holds a [`Callee`], whose drop without an answer fills the reason; the callers read the slot or register a wake
//! and park. The waits are the scheduler's (`scheduler/host_wait.rs`).

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::scheduler::host_wait::Bell;
use orbital_core_base::sync::Mutex;
use std::borrow::Cow;
use std::sync::Arc;

/// What a parked caller is woken by once the reply lands (P5-4): it puts the caller's rest back in its owner's mailbox.
pub(crate) type Wake = Box<dyn FnOnce() + Send>;

/// Why a call has no answer.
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
    slots: Arc<Listing<T>>,
}

/// The open calls by serial, shared with each listed slot so the call that ends takes itself out.
type Listing<T> = Mutex<hashbrown::HashMap<u64, std::sync::Weak<CallSlot<T>>>>;

impl<T> Default for OpenCalls<T> {
    fn default() -> Self {
        OpenCalls { slots: Arc::new(Mutex::new(hashbrown::HashMap::new())) }
    }
}

impl<T> OpenCalls<T> {
    /// `slot` becomes an open call and is handed out. It is listed here, while nobody else can hold it: no end comes
    /// before its listing, and it is in this list only. Its fill, or its drop unfilled, takes it out
    /// ([`CallSlot::leave_open`]); enrolling looks at no other call.
    pub(crate) fn open(&self, mut slot: CallSlot<T>) -> Arc<CallSlot<T>> {
        // A call that has already ended is not open.
        if slot.state.get_mut().filled {
            return Arc::new(slot);
        }
        slot.listed = Some(Arc::downgrade(&self.slots));
        let slot = Arc::new(slot);
        self.slots.lock().insert(slot.serial, Arc::downgrade(&slot));
        slot
    }

    /// End every open call with `down`, in the order the calls were made.
    pub(crate) fn end_all(&self, down: &Down) {
        let mut open: Vec<(u64, std::sync::Weak<CallSlot<T>>)> = std::mem::take(&mut *self.slots.lock()).into_iter().collect();
        open.sort_unstable_by_key(|(serial, _)| *serial);
        for slot in open.into_iter().filter_map(|(_, held)| held.upgrade()) {
            slot.fill(Err(down.clone()));
        }
    }
}

pub(crate) struct State<T> {
    reply: Option<Result<T, Down>>,
    /// The reply has landed; it stays set after a caller has taken it.
    filled: bool,
    wakes: Vec<Wake>,
}

impl<T> State<T> {
    pub(crate) fn landed(&self) -> bool {
        self.filled
    }

    pub(crate) fn take_reply(&mut self) -> Option<Result<T, Down>> {
        self.reply.take()
    }
}

/// A thing the host's bell tells to look again when it rings.
#[cfg(feature = "std")]
pub(crate) trait Poke {
    fn poke(&self);
}

static NEXT_CALL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Where one call's answer lands, whatever the call is: a unit another owner steps, a store driver's work, a guest's
/// emit. A caller parked on it is woken by its wake (P5-4); more than one caller may wait on one slot.
pub(crate) struct CallSlot<T> {
    /// Tells this call from every other of the process: what a wait on it names (EXEC-CONC-14).
    serial: u64,
    state: Mutex<State<T>>,
    ready: Bell,
    /// What the call is, for the tables that list parked calls.
    what: String,
    landing: Option<Landing>,
    /// The token the host answers the callee's asks under, when the call is one a host-answered kernel sent.
    token: Option<u64>,
    /// The open calls this one is listed in, set before the call is shared ([`OpenCalls::open`]).
    listed: Option<std::sync::Weak<Listing<T>>>,
    /// What the waits name the call by: set when it is sent between owners, else made by the first wait on it.
    chain: std::sync::OnceLock<Arc<super::process::CallChain>>,
}

impl<T> Default for CallSlot<T> {
    fn default() -> Self {
        Self::new(String::new(), None)
    }
}

impl<T> Drop for CallSlot<T> {
    fn drop(&mut self) {
        // A filled call already left when it was filled.
        if !self.state.get_mut().filled {
            self.leave_open();
        }
    }
}

impl<T> CallSlot<T> {
    pub(crate) fn new(what: String, landing: Option<Landing>) -> Self {
        let serial = NEXT_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        CallSlot { serial, state: Mutex::new(State { reply: None, filled: false, wakes: Vec::new() }), ready: Bell::new(), what, landing, token: None, listed: None, chain: std::sync::OnceLock::new() }
    }

    /// The call has ended: it leaves the open calls it is listed in, with no other call looked at.
    fn leave_open(&self) {
        if let Some(open) = self.listed.as_ref().and_then(std::sync::Weak::upgrade) {
            open.lock().remove(&self.serial);
        }
    }

    /// This slot as the call a host answers the callee's asks of under `token`.
    pub(crate) fn tokened(mut self, token: Option<u64>) -> Self {
        self.token = token;
        self
    }

    /// This slot as a call a turn of `caller` sent another owner, and the work a wait on it names.
    pub(crate) fn asked_by(mut self, caller: super::process::ProcessId) -> (Self, super::process::Work) {
        let chain = Arc::new(super::process::CallChain::of(self.serial, caller));
        self.chain = std::sync::OnceLock::from(Arc::clone(&chain));
        (self, super::process::Work::Call(chain))
    }

    /// The work a wait on this call names; `None` for a call that is not between owners.
    pub(crate) fn work(&self) -> Option<super::process::Work> {
        self.chain.get().cloned().map(super::process::Work::Call)
    }

    /// The chain of this call, made with `holder` as its asker when no send made one.
    pub(crate) fn chain_of(&self, holder: impl FnOnce() -> super::process::ProcessId) -> Arc<super::process::CallChain> {
        Arc::clone(self.chain.get_or_init(|| Arc::new(super::process::CallChain::of(self.serial, holder()))))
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
        self.leave_open();
        if let Some(landing) = &self.landing {
            landing.tap.note(&format!("call-landed:{}", landing.label));
        }
        for wake in wakes {
            wake();
        }
    }

    /// The lock and the bell a fill rings: only the scheduler can sleep on the bell (EXEC-CONC-9a).
    pub(crate) fn watched(&self) -> (&Mutex<State<T>>, &Bell) {
        (&self.state, &self.ready)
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

    /// Take the reply once it has landed, never waiting: for a caller woken by [`Self::when_ready`].
    pub(crate) fn take(&self) -> Option<Result<T, Down>> {
        self.state.lock().reply.take()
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
        let open = calls.open(CallSlot::default());
        let answered = calls.open(CallSlot::default());
        answered.fill(Ok(3));
        calls.end_all(&Down::ReRegistered("again".to_string()));
        assert_eq!(open.reply(), Some(Err(Down::ReRegistered("again".to_string()))));
        assert_eq!(answered.reply(), Some(Ok(3)));
    }

    // EXEC-CONC-9a: a call that ends takes itself out of the open calls; enrolling a call looks at no other.
    #[test]
    fn an_ended_call_leaves_the_open_calls_by_itself() {
        let calls: OpenCalls<u32> = OpenCalls::default();
        let [filled, dropped, open] = [(); 3].map(|()| calls.open(CallSlot::default()));
        let listed = || calls.slots.lock().len();
        assert_eq!(listed(), 3);
        filled.fill(Ok(1));
        assert_eq!(listed(), 2, "a filled call stayed listed");
        drop(dropped);
        assert_eq!(listed(), 1, "a call dropped unfilled stayed listed");
        assert!(calls.slots.lock().contains_key(&open.serial), "control: the open call is still listed");
    }

    #[test]
    fn a_call_that_ended_before_it_was_opened_is_not_listed() {
        let calls: OpenCalls<u32> = OpenCalls::default();
        let ended = CallSlot::default();
        ended.fill(Ok(1));
        let ended = calls.open(ended);
        assert_eq!(calls.slots.lock().len(), 0);
        assert_eq!(ended.reply(), Some(Ok(1)));
    }

    #[test]
    fn open_calls_end_in_the_order_the_calls_were_made() {
        let calls: OpenCalls<u32> = OpenCalls::default();
        let ended = Arc::new(Mutex::new(Vec::new()));
        let made: Vec<CallSlot<u32>> = (0..8).map(|_| CallSlot::default()).collect();
        let serials: Vec<u64> = made.iter().map(|slot| slot.serial).collect();
        // Opened last-made first: the end order is the order made, not the order opened.
        let _open: Vec<Arc<CallSlot<u32>>> = made
            .into_iter()
            .rev()
            .map(|slot| {
                let (ended, serial) = (Arc::clone(&ended), slot.serial);
                slot.when_ready(Box::new(move || ended.lock().push(serial)));
                calls.open(slot)
            })
            .collect();
        calls.end_all(&Down::ReRegistered("again".to_string()));
        assert_eq!(*ended.lock(), serials);
    }
}
