//! EXEC-SEED-7 across deferred asks: the work a route mount's `$MOUNT` deliveries started is a lineage, and the page's
//! own seeds wait until it has settled. The lineage is a value a host dispatch is begun in
//! ([`crate::os_host::completion::KernelCompletionSink::begin_dispatch_in`]): a keyed ask that dispatch defers holds a
//! ticket until its completion has run, and the completion, and any work the deferred ask runs, is begun in the same
//! lineage, so an ask either of them defers holds a ticket of its own before the first one is returned.

use super::call::Wake;
use orbital_core_base::sync::{Condvar, Mutex};
use std::sync::Arc;

#[derive(Default)]
struct Lineage {
    open: usize,
    watchers: Vec<Wake>,
}

#[derive(Default)]
pub struct MountLineage {
    state: Mutex<Lineage>,
}

impl std::fmt::Debug for MountLineage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountLineage")
            .field("open", &self.state.lock().open)
            .finish()
    }
}

/// One thread's single wait: a wake sets it, the thread that waits on it takes the signal. The wait is on this gate
/// alone, never on the lineage's state.
#[derive(Default)]
pub(super) struct Gate {
    signalled: Mutex<bool>,
    raised: Condvar,
}

impl Gate {
    pub(super) fn waker(self: &Arc<Self>) -> Wake {
        let gate = Arc::clone(self);
        Box::new(move || {
            *gate.signalled.lock() = true;
            gate.raised.notify_all();
        })
    }

    /// Wait for the next signal and take it, or until `deadline`: false when the deadline came first.
    #[cfg(feature = "std")]
    pub(super) fn wait_before(&self, kind: super::scheduler::BlockKind, deadline: Option<std::time::Instant>) -> bool {
        let mut signalled = self.signalled.lock();
        let mut blocked = None;
        while !*signalled {
            blocked.get_or_insert_with(|| super::scheduler::Blocking::enter(kind));
            match deadline {
                None => self.raised.wait(&mut signalled),
                Some(deadline) => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        return false;
                    }
                    self.raised.wait_for(&mut signalled, deadline - now);
                }
            }
        }
        *signalled = false;
        true
    }
}

fn run(wakes: Vec<Wake>) {
    for wake in wakes {
        wake();
    }
}

impl MountLineage {
    /// One deferred ask of the lineage, open until the ticket is dropped.
    pub fn ticket(self: &Arc<Self>) -> LineageTicket {
        self.state.lock().open += 1;
        LineageTicket(Arc::clone(self))
    }

    /// Block until no ticket of the lineage is open.
    #[cfg(feature = "std")]
    pub fn wait_settled(&self) {
        self.wait_until(|open| open == 0);
    }

    pub fn open_tickets(&self) -> usize {
        self.state.lock().open
    }

    /// Wakes still waiting for the lineage to change.
    pub fn watching(&self) -> usize {
        self.state.lock().watchers.len()
    }

    /// Run `wake` once, the next time a ticket closes or work of the lineage changed without one closing ([`Self::notify`]).
    pub(super) fn when_changed(&self, wake: Wake) {
        self.state.lock().watchers.push(wake);
    }

    /// Run `wake` once no ticket of the lineage is open, at once when none is.
    pub fn when_settled(self: &Arc<Self>, wake: Wake) {
        let mut state = self.state.lock();
        if state.open == 0 {
            drop(state);
            wake();
        } else {
            let lineage = Arc::clone(self);
            state.watchers.push(Box::new(move || lineage.when_settled(wake)));
        }
    }

    /// Wake every watcher to look again: work of the lineage changed without a ticket closing (a completion was held).
    pub fn notify(&self) {
        let wakes = std::mem::take(&mut self.state.lock().watchers);
        run(wakes);
    }

    /// Block until `done` holds for the open ticket count; it is looked at again on every ticket closed and every notify.
    #[cfg(feature = "std")]
    pub fn wait_until(&self, mut done: impl FnMut(usize) -> bool) {
        let gate = Arc::new(Gate::default());
        loop {
            {
                let mut state = self.state.lock();
                if done(state.open) {
                    return;
                }
                state.watchers.push(gate.waker());
            }
            gate.wait_before(super::scheduler::BlockKind::MountLineage, None);
        }
    }
}

#[derive(Debug)]
pub struct LineageTicket(Arc<MountLineage>);

impl Drop for LineageTicket {
    fn drop(&mut self) {
        let wakes = {
            let mut state = self.0.state.lock();
            state.open -= 1;
            std::mem::take(&mut state.watchers)
        };
        run(wakes);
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

    // A waiter on another thread returns once its ticket closes, with its wait on its own gate.
    #[test]
    fn a_waiter_returns_when_the_lineage_settles() {
        let lineage = Arc::new(MountLineage::default());
        let ticket = lineage.ticket();
        let waiting = Arc::clone(&lineage);
        let waiter = std::thread::spawn(move || waiting.wait_settled());
        while lineage.watching() == 0 {
            std::thread::yield_now();
        }
        drop(ticket);
        waiter.join().unwrap();
        assert_eq!(lineage.watching(), 0);
    }
}
