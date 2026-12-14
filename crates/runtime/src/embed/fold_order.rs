//! The client role's open flights (EXEC-CONC-8): a dispatch that owes the host a leg opens a flight in the order the
//! kernel ran it. The order the answers fold in is the client port's own (`client_kernel.rs`, `Order`); this set only
//! names the flights still open, for the resync gate and the predictions a flight's end closes.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::sync::Mutex;
use std::collections::BTreeSet;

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
    next_flight: u64,
    open: BTreeSet<u64>,
}

#[derive(Default)]
pub(super) struct FoldOrder {
    state: Mutex<Open>,
}

impl FoldOrder {
    pub(super) fn open(&self) -> u64 {
        let mut s = self.state.lock();
        let flight = s.next_flight;
        s.next_flight += 1;
        s.open.insert(flight);
        flight
    }

    /// The flight ended (its legs are folded, or the host gave up on them).
    pub(super) fn end(&self, flight: u64) -> bool {
        self.state.lock().open.remove(&flight)
    }

    pub(super) fn open_count(&self) -> usize {
        self.state.lock().open.len()
    }

    /// Every open flight ends: a host that posts and folds synchronously has no overlapping dispatch.
    pub(super) fn end_all(&self) {
        self.state.lock().open.clear();
    }
}
