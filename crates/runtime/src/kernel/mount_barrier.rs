//! EXEC-SEED-7 across deferred asks: the work a route mount's `$MOUNT` deliveries started is a lineage, and the page's
//! own seeds wait until it has settled. The lineage is a value a host dispatch is begun in
//! ([`crate::os_host::completion::KernelCompletionSink::begin_dispatch_in`]): a keyed ask that dispatch defers holds a
//! ticket until its completion has run, and the completion, and any work the deferred ask runs, is begun in the same
//! lineage, so an ask either of them defers holds a ticket of its own before the first one is returned.

use orbital_core_base::sync::{Condvar, Mutex};
use std::sync::Arc;

#[derive(Default)]
pub struct MountLineage {
    open: Mutex<usize>,
    settled: Condvar,
}

impl std::fmt::Debug for MountLineage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountLineage")
            .field("open", &*self.open.lock())
            .finish()
    }
}

impl MountLineage {
    /// One deferred ask of the lineage, open until the ticket is dropped.
    pub fn ticket(self: &Arc<Self>) -> LineageTicket {
        *self.open.lock() += 1;
        LineageTicket(Arc::clone(self))
    }

    /// Block until no ticket of the lineage is open.
    pub fn wait_settled(&self) {
        let mut open = self.open.lock();
        let mut blocked = None;
        while *open > 0 {
            blocked.get_or_insert_with(|| super::scheduler::Blocking::enter(super::scheduler::BlockKind::MountLineage));
            self.settled.wait(&mut open);
        }
    }

    pub fn open_tickets(&self) -> usize {
        *self.open.lock()
    }

    /// Wake every waiter to look again: work of the lineage changed without a ticket closing (a completion was held).
    pub fn notify(&self) {
        let _open = self.open.lock();
        self.settled.notify_all();
    }

    /// Block until `done` holds for the open ticket count; it is looked at again on every ticket closed and every notify.
    pub fn wait_until(&self, mut done: impl FnMut(usize) -> bool) {
        let mut open = self.open.lock();
        let mut blocked = None;
        while !done(*open) {
            blocked.get_or_insert_with(|| super::scheduler::Blocking::enter(super::scheduler::BlockKind::MountLineage));
            self.settled.wait(&mut open);
        }
    }
}

#[derive(Debug)]
pub struct LineageTicket(Arc<MountLineage>);

impl Drop for LineageTicket {
    fn drop(&mut self) {
        let mut open = self.0.open.lock();
        *open -= 1;
        if *open == 0 {
            self.0.settled.notify_all();
        }
    }
}
