//! EXEC-SEED-7 across deferred asks: the work a route mount's `$MOUNT` deliveries started is a lineage, and the page's
//! own seeds wait until it has settled. The lineage is a value a host dispatch is begun in
//! ([`crate::os_host::completion::KernelCompletionSink::begin_dispatch_in`]): a keyed ask that dispatch defers holds a
//! ticket until its completion has run, and the completion, and any work the deferred ask runs, is begun in the same
//! lineage, so an ask either of them defers holds a ticket of its own before the first one is returned.

use super::call::{CallSlot, Wake};
use orbital_core_base::sync::Mutex;
use std::sync::Arc;

type Done = Arc<dyn Fn(usize) -> bool + Send + Sync>;

struct Waiter {
    done: Done,
    slot: Arc<CallSlot<()>>,
}

#[derive(Default)]
struct Lineage {
    open: usize,
    waiters: Vec<Waiter>,
}

impl Lineage {
    fn take_met(&mut self) -> Vec<Arc<CallSlot<()>>> {
        let open = self.open;
        let (met, waiting): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut self.waiters).into_iter().partition(|waiter| (waiter.done)(open));
        self.waiters = waiting;
        met.into_iter().map(|waiter| waiter.slot).collect()
    }
}

#[derive(Default)]
enum Kind {
    #[default]
    Request,
    Announcing { outer: Option<Arc<MountLineage>> },
}

#[derive(Default)]
pub struct MountLineage {
    state: Mutex<Lineage>,
    kind: Kind,
}

impl std::fmt::Debug for MountLineage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountLineage")
            .field("open", &self.state.lock().open)
            .field("announcing", &matches!(self.kind, Kind::Announcing { .. }))
            .finish()
    }
}

fn fill_all(slots: Vec<Arc<CallSlot<()>>>) {
    for slot in slots {
        slot.fill(Ok(()));
    }
}

impl MountLineage {
    pub fn announcing(outer: Option<Arc<MountLineage>>) -> Self {
        Self { state: Mutex::default(), kind: Kind::Announcing { outer } }
    }

    /// A postponed delivery's ticket: on the request that sent it, never on a mount's announce barrier, which only the seeds it waits for could release (EXEC-QUEUE-14, EXEC-SEED-2).
    pub(crate) fn postponed_ticket(self: &Arc<Self>) -> Option<LineageTicket> {
        self.request_lineage().map(|lineage| lineage.ticket())
    }

    /// The request this lineage's work belongs to: a mount's announce barrier answers to the request that sent the mount.
    pub(crate) fn request_lineage(self: &Arc<Self>) -> Option<Arc<MountLineage>> {
        match &self.kind {
            Kind::Request => Some(Arc::clone(self)),
            Kind::Announcing { outer } => outer.clone(),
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

    /// A slot filled once `done` holds for the open ticket count: at once when `now` and it already does, else on the
    /// first ticket closed or notify after which it does. The waiter is dropped when it fills.
    fn waiter(&self, done: Done, now: bool) -> Arc<CallSlot<()>> {
        let slot = Arc::new(CallSlot::<()>::new("a mount lineage settling".to_string(), None));
        let mut state = self.state.lock();
        if now && done(state.open) {
            drop(state);
            slot.fill(Ok(()));
        } else {
            state.waiters.push(Waiter { done, slot: Arc::clone(&slot) });
        }
        slot
    }

    /// Run `wake` once, the next time a ticket closes or work of the lineage changed without one closing ([`Self::notify`]).
    pub(super) fn when_changed(&self, wake: Wake) {
        self.waiter(Arc::new(|_| true), false).when_ready(wake);
    }

    /// Run `wake` once no ticket of the lineage is open, at once when none is.
    pub fn when_settled(self: &Arc<Self>, wake: Wake) {
        self.waiter(Arc::new(|open| open == 0), true).when_ready(wake);
    }

    /// Look at every waiter again: work of the lineage changed without a ticket closing (a completion was held).
    pub fn notify(&self) {
        let met = self.state.lock().take_met();
        fill_all(met);
    }
}

#[cfg(feature = "std")]
impl super::RuntimeKernel {
    /// Wait until `done` holds for `lineage`'s open ticket count: the one call-slot wait (EXEC-CONC-2). The
    /// calling-thread scheduler runs what is runnable first; a host's thread blocks for the completions its own threads
    /// still land.
    pub fn await_lineage(&self, lineage: &Arc<MountLineage>, done: impl Fn(usize) -> bool + Send + Sync + 'static) {
        let slot = lineage.waiter(Arc::new(done), true);
        super::scheduler::host_wait::wait_on_host(Some(&*self.owners), || slot.ready(), || slot.wait_landed());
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
        let slot = lineage.waiter(Arc::new(|open| open <= 1), false);
        slot.when_ready(counting(&fired));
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
        let waiter = std::thread::spawn(move || super::super::RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, Arc::new(crate::entity_source::InMemoryEntityCache::new()), crate::config::KernelConfig::default()).await_lineage(&waiting, |open| open == 0));
        while lineage.watching() == 0 {
            std::thread::yield_now();
        }
        drop(ticket);
        waiter.join().unwrap();
        assert_eq!(lineage.watching(), 0);
    }
}
