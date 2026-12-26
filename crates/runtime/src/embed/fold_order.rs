//! The client role's open flights (EXEC-CONC-8), the one registry of them: whatever owes the host an answer (a
//! dispatch, a frame, a mount, a flight a host opened) is open here until that answer folded or was given up on. The
//! resync gate and a live push's wait read it (EXEC-DIST-7, EXEC-DIST-9). The order answers fold in is `legs.rs`'s.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::sync::Mutex;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Who has already run an emit that is delivered to its listeners alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EmitOrigin {
    /// Another client's push: the emitter's own arm did not run here.
    Peer,
    /// A live message of this client's own running call: the emitter's own arm ran as that call's progress dispatch.
    Own,
}

#[derive(Default)]
struct Open {
    /// The kernel's count of flights opened: a visit that ends is stamped with it.
    next_flight: Arc<AtomicU64>,
    open: BTreeSet<u64>,
}

#[derive(Default)]
pub(crate) struct FoldOrder {
    state: Mutex<Open>,
}

impl FoldOrder {
    pub(crate) fn counting(next_flight: Arc<AtomicU64>) -> Self {
        Self { state: Mutex::new(Open { next_flight, open: BTreeSet::new() }) }
    }

    pub(crate) fn open(&self) -> u64 {
        let mut s = self.state.lock();
        let flight = s.next_flight.fetch_add(1, Ordering::SeqCst);
        s.open.insert(flight);
        flight
    }

    /// The flight ended (its legs are folded, or the host gave up on them).
    pub(crate) fn end(&self, flight: u64) -> bool {
        self.state.lock().open.remove(&flight)
    }

    /// The number the next flight opens under: every flight opened before now is below it.
    pub(crate) fn next(&self) -> u64 {
        self.state.lock().next_flight.load(Ordering::SeqCst)
    }

    /// Whether a flight opened before `flight` still owes an answer: only such a flight's answer can close a gap below
    /// what `flight`'s own answer holds. `None` names a fold of no flight, which every open flight came before.
    pub(crate) fn open_before(&self, flight: Option<u64>) -> bool {
        self.state.lock().open.first().is_some_and(|oldest| flight.is_none_or(|flight| *oldest < flight))
    }

    #[cfg(test)]
    pub(crate) fn newest(&self) -> Option<u64> {
        self.state.lock().open.last().copied()
    }

    /// Every open flight ends: a host that posts and folds synchronously has no overlapping dispatch.
    pub(super) fn end_all(&self) {
        self.state.lock().open.clear();
    }
}
