//! EXEC-SEED-7 across deferred asks: the work a route mount's `$MOUNT` deliveries started is a lineage, and the page's
//! own seeds wait until it has settled. A keyed ask deferred while a lineage is current holds a ticket until its
//! completion has run, and the completion, and any dispatch the deferred work makes, runs in the same lineage, so an
//! ask either of them defers holds a ticket of its own before the first one is returned.

use orbital_core_base::sync::{Condvar, Mutex};
use std::cell::RefCell;
use std::sync::Arc;

#[derive(Default)]
pub struct MountLineage {
    open: Mutex<usize>,
    settled: Condvar,
    /// The store ask this lineage's work answers (EXEC-STORE-4), and the dispatch that replied to it.
    store_ask: Option<String>,
    reply: Mutex<Option<crate::resumable::DispatchOutcomes>>,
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
        while *open > 0 {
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
        while !done(*open) {
            self.settled.wait(&mut open);
        }
    }

    /// The lineage of one store ask's driver work.
    pub fn for_store_ask(key: &str) -> Arc<Self> {
        Arc::new(Self {
            store_ask: Some(key.to_string()),
            ..Self::default()
        })
    }

    pub fn store_ask(&self) -> Option<&str> {
        self.store_ask.as_deref()
    }

    pub fn offer_reply(&self, outcomes: crate::resumable::DispatchOutcomes) {
        let _open = self.open.lock();
        *self.reply.lock() = Some(outcomes);
        self.settled.notify_all();
    }

    /// Block until the store ask has a reply or the lineage's work has settled without one.
    pub fn wait_reply(&self) {
        let mut open = self.open.lock();
        while *open > 0 && self.reply.lock().is_none() {
            self.settled.wait(&mut open);
        }
    }

    pub fn has_reply(&self) -> bool {
        self.reply.lock().is_some()
    }

    /// The reply, kept for every ask that shares this read (EXEC-STORE-7).
    pub fn take_reply(&self) -> Option<crate::resumable::DispatchOutcomes> {
        self.reply.lock().clone()
    }

    /// Block until a reply has been offered, whatever the lineage's open work.
    pub fn wait_offered(&self) {
        let mut open = self.open.lock();
        while self.reply.lock().is_none() {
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

thread_local! {
    static CURRENT: RefCell<Option<Arc<MountLineage>>> = const { RefCell::new(None) };
    static HELD: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// Run `release` once a step pass on the calling thread has committed (or its dispatch has ended): a store leg's
/// completion may then read what the asking step committed, such as the TLS session it opened.
pub fn hold_until_pass_commits(release: Box<dyn FnOnce()>) {
    HELD.with(|held| held.borrow_mut().push(release));
}

/// A step pass on the calling thread committed, or its dispatch ended: run what was held for it.
pub fn release_held() {
    let held = HELD.with(|held| std::mem::take(&mut *held.borrow_mut()));
    for release in held {
        release();
    }
}

/// The lineage the calling thread runs in.
pub fn thread_lineage() -> Option<Arc<MountLineage>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Run the calling thread in `lineage` until the scope drops; the outer lineage comes back then.
pub fn enter_lineage(lineage: Option<Arc<MountLineage>>) -> LineageScope {
    LineageScope(CURRENT.with(|current| current.replace(lineage)))
}

pub struct LineageScope(Option<Arc<MountLineage>>);

impl Drop for LineageScope {
    fn drop(&mut self) {
        let outer = self.0.take();
        CURRENT.with(|current| *current.borrow_mut() = outer);
    }
}
