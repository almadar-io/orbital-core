//! EXEC-SEED-7 across deferred asks: the work a route mount's `$MOUNT` deliveries started is a lineage, and the page's
//! own seeds wait until it has settled. The lineage is a value a host dispatch is begun in
//! ([`crate::os_host::completion::KernelCompletionSink::begin_dispatch_in`]): a keyed ask that dispatch defers holds a
//! ticket until its completion has run, and the completion, and any work the deferred ask runs, is begun in the same
//! lineage, so an ask either of them defers holds a ticket of its own before the first one is returned.

use super::call::{CallSlot, Wake};
use orbital_core_base::sync::Mutex;
use std::sync::Arc;

/// What a lineage waiter waits for, evaluated by the lineage from its own counts.
#[derive(Debug, Clone, Copy)]
pub enum Until {
    /// No ticket is open.
    Settled,
    /// Every open ticket is a completion held for a `.lolo` kernel to run ([`MountLineage::hold_completion`]).
    OpenAtMostHeld,
    /// The next ticket close or [`MountLineage::notify`].
    Changed,
}

struct Waiter {
    until: Until,
    reply: Arc<CallSlot<()>>,
}

#[derive(Default)]
struct Lineage {
    open: usize,
    held: usize,
    waiters: Vec<Waiter>,
}

impl Lineage {
    fn holds(&self, until: Until, changed: bool) -> bool {
        match until {
            Until::Settled => self.open == 0,
            Until::OpenAtMostHeld => self.open <= self.held,
            Until::Changed => changed,
        }
    }

    fn take_met(&mut self) -> Vec<Arc<CallSlot<()>>> {
        let (met, waiting): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut self.waiters).into_iter().partition(|waiter| self.holds(waiter.until, true));
        self.waiters = waiting;
        met.into_iter().map(|waiter| waiter.reply).collect()
    }
}

#[derive(Default)]
enum Kind {
    #[default]
    Request,
    Announcing { outer: Option<Arc<MountLineage>>, over: std::sync::atomic::AtomicBool },
}

#[derive(Default)]
pub struct MountLineage {
    state: Mutex<Lineage>,
    kind: Kind,
    /// The process parked until this inbound delivery is answered (EXEC-CONC-14).
    asker: std::sync::OnceLock<super::process::ProcessId>,
    /// The open tickets that stand for messages the asker's mailbox holds back.
    held_back: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for MountLineage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountLineage")
            .field("open", &self.state.lock().open)
            .field("announcing", &matches!(self.kind, Kind::Announcing { .. }))
            .finish()
    }
}

/// Never under the lineage lock: a reply's wake may re-enter the lineage (EXEC-CONC-15).
fn fill_all(replies: Vec<Arc<CallSlot<()>>>) {
    for reply in replies {
        reply.fill(Ok(()));
    }
}

impl MountLineage {
    pub fn announcing(outer: Option<Arc<MountLineage>>) -> Self {
        Self { kind: Kind::Announcing { outer, over: Default::default() }, ..Self::default() }
    }

    pub(super) fn awaited_by(&self, asker: super::process::ProcessId) {
        let _ = self.asker.set(asker);
    }

    pub(super) fn is_awaited_by(&self, process: &super::process::ProcessId) -> bool {
        self.asker.get() == Some(process)
    }

    pub(super) fn hold_back(self: &Arc<Self>, tickets: usize) -> HeldBack {
        self.held_back.fetch_add(tickets, std::sync::atomic::Ordering::AcqRel);
        HeldBack(Arc::clone(self), tickets)
    }

    /// Every open ticket waits in the mailbox of the process that waits for them all: none of them can ever run.
    pub(super) fn waits_on_its_asker(&self) -> bool {
        let held = self.held_back.load(std::sync::atomic::Ordering::Acquire);
        let open = self.open_tickets();
        self.asker.get().is_some() && open > 0 && open <= held
    }

    /// Whether this is a route mount's `$MOUNT` work: nothing it delivers is held (EXEC-SEED-2).
    pub(crate) fn is_announcing(&self) -> bool {
        matches!(&self.kind, Kind::Announcing { over, .. } if !over.load(std::sync::atomic::Ordering::Acquire))
    }

    /// A postponed delivery's ticket: on the request that sent it, never on a mount's announce barrier, which only the seeds it waits for could release (EXEC-QUEUE-14, EXEC-SEED-2).
    pub(crate) fn postponed_ticket(self: &Arc<Self>) -> Option<LineageTicket> {
        self.request_lineage().map(|lineage| lineage.ticket())
    }

    /// The request this lineage's work belongs to: a mount's announce barrier answers to the request that sent the mount.
    pub(crate) fn request_lineage(self: &Arc<Self>) -> Option<Arc<MountLineage>> {
        match &self.kind {
            Kind::Request => Some(Arc::clone(self)),
            Kind::Announcing { outer, .. } => outer.clone(),
        }
    }

    /// One deferred ask of the lineage, open until the ticket is dropped.
    pub fn ticket(self: &Arc<Self>) -> LineageTicket {
        self.state.lock().open += 1;
        LineageTicket(Arc::clone(self))
    }

    pub fn open_tickets(&self) -> usize {
        self.state.lock().open
    }

    /// Waiters whose condition has not held yet.
    pub fn watching(&self) -> usize {
        self.state.lock().waiters.len()
    }

    /// One completion of the lineage held for a `.lolo` kernel to run, counted until the mark drops. It wakes
    /// nothing: whoever holds the completion calls [`Self::notify`] once its own lock is released.
    pub fn hold_completion(self: &Arc<Self>) -> HeldCompletion {
        self.state.lock().held += 1;
        HeldCompletion(Arc::clone(self))
    }

    /// Run `wake` once, the next time a ticket closes or work of the lineage changed without one closing ([`Self::notify`]).
    pub(super) fn when_changed(&self, wake: Wake) {
        self.when(Until::Changed, wake);
    }

    /// Run `wake` once `until` holds, at once when it already does. It runs on the thread that made `until` hold, so it
    /// only fills a reply or posts to a process.
    pub fn when(&self, until: Until, wake: Wake) {
        let reply = Arc::new(CallSlot::<()>::new("a mount lineage waiter".to_string(), None));
        reply.when_ready(wake);
        let mut state = self.state.lock();
        if state.holds(until, false) {
            drop(state);
            reply.fill(Ok(()));
        } else {
            state.waiters.push(Waiter { until, reply });
        }
    }

    /// Run `wake` once no ticket of the lineage is open, at once when none is.
    pub fn when_settled(&self, wake: Wake) {
        self.when(Until::Settled, wake);
    }

    /// Once no ticket is open, post `work` ahead of the starts waiting in `session`'s mailbox: the thread that closed the
    /// last ticket runs none of it.
    pub(super) fn post_when_settled(&self, kernel: std::sync::Weak<super::RuntimeKernel>, session: Option<Arc<str>>, op: Option<super::OpId>, work: super::owners::HostWork) {
        self.when_settled(Box::new(move || {
            if let Some(kernel) = kernel.upgrade() {
                let work: super::owners::HostWork = match op {
                    None => work,
                    Some(op) => Box::new(move |turn| {
                        let _op = turn.enter_op(op);
                        work(turn)
                    }),
                };
                kernel.post_host_run(session.as_deref(), true, work);
            }
        }));
    }

    /// Look at every waiter again: work of the lineage changed without a ticket closing (a completion was held).
    pub fn notify(&self) {
        let met = self.state.lock().take_met();
        fill_all(met);
    }
}

/// The host's bell tells a lineage to look at its waiters again.
#[cfg(feature = "std")]
impl super::call::Poke for MountLineage {
    fn poke(&self) {
        self.notify();
    }
}

#[cfg(feature = "std")]
impl super::RuntimeKernel {
    /// A host thread outside any turn waits until `until` holds for `lineage`, by the scheduler's
    /// host wait (EXEC-CONC-9a); a turn parks with [`MountLineage::when`].
    pub fn await_lineage(&self, lineage: &Arc<MountLineage>, until: Until) -> Result<(), super::KernelError> {
        super::scheduler::host_wait::wait_for_lineage(&self.owners, lineage, until)
    }
}

/// A mount's announce: over when this drops, however it ends (EXEC-SEED-2).
pub(crate) struct AnnounceWindow(Arc<MountLineage>);

impl AnnounceWindow {
    pub(crate) fn of(lineage: &Arc<MountLineage>) -> Self {
        Self(Arc::clone(lineage))
    }
}

impl Drop for AnnounceWindow {
    fn drop(&mut self) {
        if let Kind::Announcing { over, .. } = &self.0.kind {
            over.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

#[derive(Debug)]
pub struct LineageTicket(Arc<MountLineage>);

impl Drop for LineageTicket {
    fn drop(&mut self) {
        let met = {
            let mut state = self.0.state.lock();
            state.open -= 1;
            state.take_met()
        };
        fill_all(met);
    }
}

/// Tickets of a lineage counted as held back while the message standing for them is queued.
#[derive(Debug)]
pub(crate) struct HeldBack(Arc<MountLineage>, usize);

impl Drop for HeldBack {
    fn drop(&mut self) {
        self.0.held_back.fetch_sub(self.1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[derive(Debug)]
pub struct HeldCompletion(Arc<MountLineage>);

impl Drop for HeldCompletion {
    fn drop(&mut self) {
        self.0.state.lock().held -= 1;
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counting(fired: &Arc<AtomicUsize>) -> Wake {
        let fired = Arc::clone(fired);
        Box::new(move || {
            fired.fetch_add(1, Ordering::SeqCst);
        })
    }

    // A wake for the settled lineage runs when the last ticket closes, never before and never on a notify, and not again.
    #[test]
    fn a_settled_wake_runs_when_the_last_ticket_closes_and_only_then() {
        let lineage = Arc::new(MountLineage::default());
        let fired = Arc::new(AtomicUsize::new(0));
        let (first, second) = (lineage.ticket(), lineage.ticket());
        lineage.when_settled(counting(&fired));
        lineage.notify();
        drop(first);
        assert_eq!(fired.load(Ordering::SeqCst), 0, "ran with a ticket still open");
        drop(second);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        let _again = lineage.ticket();
        assert_eq!(fired.load(Ordering::SeqCst), 1, "ran again");
        assert_eq!(lineage.watching(), 0);
    }

    // Control: a lineage with nothing open runs a settled wake at once and keeps nothing.
    #[test]
    fn control_a_lineage_with_no_ticket_open_runs_a_settled_wake_at_once() {
        let lineage = Arc::new(MountLineage::default());
        let fired = Arc::new(AtomicUsize::new(0));
        lineage.when_settled(counting(&fired));
        assert_eq!((fired.load(Ordering::SeqCst), lineage.watching()), (1, 0));
    }

    // A waiter whose condition holds after a notify is filled once and dropped; a later notify does not fill it again.
    #[test]
    fn a_waiter_whose_condition_holds_after_a_notify_is_filled_once_and_dropped() {
        let lineage = Arc::new(MountLineage::default());
        let fired = Arc::new(AtomicUsize::new(0));
        let ticket = lineage.ticket();
        let other = lineage.ticket();
        let _held = lineage.hold_completion();
        lineage.when(Until::OpenAtMostHeld, counting(&fired));
        drop(other);
        assert_eq!((fired.load(Ordering::SeqCst), lineage.watching()), (1, 0));
        let fired = Arc::new(AtomicUsize::new(0));
        lineage.when(Until::Changed, counting(&fired));
        assert_eq!(lineage.watching(), 1);
        lineage.notify();
        lineage.notify();
        assert_eq!((fired.load(Ordering::SeqCst), lineage.watching()), (1, 0));
        drop(ticket);
        assert_eq!(fired.load(Ordering::SeqCst), 1, "filled again");
    }

    // Control: a waiter whose condition does not hold stays registered through a notify and fills when it does.
    #[test]
    fn control_a_waiter_whose_condition_does_not_hold_stays_through_a_notify() {
        let lineage = Arc::new(MountLineage::default());
        let fired = Arc::new(AtomicUsize::new(0));
        let ticket = lineage.ticket();
        lineage.when_settled(counting(&fired));
        lineage.notify();
        assert_eq!((fired.load(Ordering::SeqCst), lineage.watching()), (0, 1));
        drop(ticket);
        assert_eq!((fired.load(Ordering::SeqCst), lineage.watching()), (1, 0));
    }

    #[test]
    fn a_postponed_ticket_on_an_ordinary_lineage_counts_on_itself() {
        let lineage = Arc::new(MountLineage::default());
        let ticket = lineage.postponed_ticket();
        assert!(ticket.is_some());
        assert_eq!(lineage.open_tickets(), 1);
    }

    #[test]
    fn a_postponed_ticket_on_an_announce_barrier_counts_on_the_request_that_sent_the_mount() {
        let outer = Arc::new(MountLineage::default());
        let barrier = Arc::new(MountLineage::announcing(Some(Arc::clone(&outer))));
        let fired = Arc::new(AtomicUsize::new(0));
        let ticket = barrier.postponed_ticket();
        assert!(ticket.is_some());
        assert_eq!((outer.open_tickets(), barrier.open_tickets()), (1, 0));
        barrier.when_settled(counting(&fired));
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_postponed_ticket_on_an_announce_barrier_with_no_request_lineage_is_none() {
        let barrier = Arc::new(MountLineage::announcing(None));
        assert!(barrier.postponed_ticket().is_none());
        assert_eq!(barrier.open_tickets(), 0);
    }

    // A host's thread waiting on the lineage returns once its ticket closes, through the one call-slot wait.
    #[test]
    fn a_host_thread_awaiting_the_lineage_returns_when_it_settles() {
        let lineage = Arc::new(MountLineage::default());
        let ticket = lineage.ticket();
        let waiting = Arc::clone(&lineage);
        let waiter = std::thread::spawn(move || super::super::RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::support::config()).await_lineage(&waiting, Until::Settled).expect("no recording is followed"));
        while lineage.watching() == 0 {
            std::thread::yield_now();
        }
        drop(ticket);
        waiter.join().unwrap();
        assert_eq!(lineage.watching(), 0);
    }

    #[test]
    fn a_met_waiter_is_answered_after_the_lineage_lock_is_released() {
        let lineage = Arc::new(MountLineage::default());
        let ticket = lineage.ticket();
        let (heard, answered) = std::sync::mpsc::channel();
        let again = Arc::clone(&lineage);
        lineage.when_settled(Box::new(move || {
            let _nested = again.ticket();
            let _ = heard.send(again.open_tickets());
        }));
        std::thread::spawn(move || drop(ticket));
        assert_eq!(answered.recv_timeout(std::time::Duration::from_secs(5)), Ok(1));
    }

    // The slot's owner posts its follow-up, so closing the last ticket runs none of it.
    #[test]
    fn the_last_ticket_dropping_thread_runs_no_follow_up_work() {
        let kernel = crate::kernel::RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::support::config());
        let lineage = Arc::new(MountLineage::default());
        let ticket = lineage.ticket();
        let ran = Arc::new(AtomicUsize::new(0));
        let follow_up = counting(&ran);
        lineage.post_when_settled(Arc::downgrade(&kernel), None, None, Box::new(move |_| follow_up()));
        let wakes = Arc::new(AtomicUsize::new(0));
        let into = Arc::clone(&wakes);
        kernel.on_landed(Arc::new(move || {
            into.fetch_add(1, Ordering::SeqCst);
        }));
        std::thread::spawn(move || drop(ticket)).join().unwrap();
        assert_eq!((ran.load(Ordering::SeqCst), lineage.watching()), (0, 0));
        assert_eq!(wakes.load(Ordering::SeqCst), 1, "the host was not told");
        kernel.settle_host_work();
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    // Control: open tickets beyond the held completions keep the waiter through every notify.
    #[test]
    fn a_settled_posts_work_runs_on_the_posters_operation() {
        let kernel = crate::kernel::RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::support::config());
        let lineage = Arc::new(MountLineage::default());
        let op = kernel.mint_op();
        let seen = Arc::new(Mutex::new(None));
        let into = Arc::clone(&seen);
        lineage.post_when_settled(Arc::downgrade(&kernel), None, Some(op), Box::new(move |turn| *into.lock() = Some(turn.thread_op())));
        kernel.settle_host_work();
        assert_eq!(*seen.lock(), Some(Some(op)));
    }

    #[test]
    fn an_unmet_waiter_stays() {
        let lineage = Arc::new(MountLineage::default());
        let fired = Arc::new(AtomicUsize::new(0));
        let (_first, _second) = (lineage.ticket(), lineage.ticket());
        let held = lineage.hold_completion();
        lineage.when(Until::OpenAtMostHeld, counting(&fired));
        lineage.notify();
        drop(held);
        lineage.notify();
        assert_eq!((fired.load(Ordering::SeqCst), lineage.watching()), (0, 1));
    }
}
