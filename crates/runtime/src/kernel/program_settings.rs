//! What a host sets for the whole program (P-058 W14): held once and read by every kernel of the program.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use orbital_core_base::sync::{Mutex, RwLock};

/// The program's settings: shared by design, one value for every kernel of the program.
#[derive(Default)]
pub(crate) struct ProgramSettings {
    /// Record each step's `@entity` after its effects (`DeliveryEntry::entity_after`); off unless a verifier asks.
    pub(super) record_entity_after: AtomicBool,
    /// Carry each executed hop's effects on the answer's `transitions`; off unless a verifier or debugger asks (P-049).
    pub(super) hop_effects: AtomicBool,
    /// Whether this host holds the circuit state itself ([`RuntimeKernel::set_stateful`]).
    pub(super) stateful: AtomicBool,
    /// No browser runs this program's `[client]` traits, so it runs them itself ([`RuntimeKernel::set_runs_client_traits`]).
    pub(super) runs_client_traits: AtomicBool,
    /// The program ends before the process does: a guest's, so its read-only data is counted and freed with it, never
    /// frozen for the process ([`super::RuntimeKernel::read_only`]).
    pub(super) ends_with_opener: AtomicBool,
    /// The host's clock and allocation reading, used only inside a cost scope (EXEC-COST-1).
    pub(super) cost_meter: super::handle_slot::HandleSlot<dyn orbital_core_base::cost::CostMeter>,
    /// The tags every JSON log line of the program's event steps carries (a guest's app and release, `program/open { log }`).
    pub(super) log_tags: RwLock<Option<serde_json::Map<String, serde_json::Value>>>,
    /// The host each guest the program opens runs under, when the kernel's own host offers one (EXEC-CONC-7).
    pub(super) guest_hosting: super::handle_slot::HandleSlot<dyn super::guest_hosting::GuestHosting>,
    /// What the host runs once a guest's open or close has freed memory, to give the freed pages back (EXEC-CONC-7).
    pub(super) memory_settler: super::handle_slot::HandleSlot<dyn Fn() + Send + Sync>,
    /// A step whose event payload held at least this many bytes settles memory once it returns; 0 never settles on size
    /// ([`RuntimeKernel::set_memory_settle_threshold`]).
    pub(super) memory_settle_threshold: AtomicU64,
    /// Whether the client's host holds a credential ([`RuntimeKernel::set_host_credential`]); `None` until it says.
    pub(super) host_credential: RwLock<Option<super::page_circuit::HostCredential>>,
    pub(super) dispatch_observer: super::handle_slot::HandleSlot<crate::dispatch_trace::DispatchObserver>,
    /// Read before `dispatch_observer` on every dispatch path, so an untraced dispatch takes no lock.
    pub(super) trace_switch: Arc<crate::dispatch_trace::TraceSwitch>,
    /// Where this kernel's due-tick outcomes go when no waiter hears them (a guest's, set at open).
    pub(super) due_sink: super::handle_slot::HandleSlot<dyn Fn(&super::resumable::DispatchOutcomes) + Send + Sync>,
    /// Every kernel's effect executor lists its client host asks for the opener's viewer when this is set (a guest).
    pub(super) asks_viewer: Arc<AtomicBool>,
    /// The trace and event streams the client host holds, by key: a `cancel-call` from any kernel of the program ends one.
    pub(super) host_streams: Arc<Mutex<std::collections::HashSet<String>>>,
    hop_feed: std::sync::OnceLock<Arc<super::hop::HopFeed>>,
    /// The operations this kernel has numbered; written only while someone reads hops.
    ops: std::sync::atomic::AtomicU64,
    /// This kernel's number in `OpId` and the counter its guests, and theirs, are numbered from; unset is a host's own, 0.
    kernel_numbers: std::sync::OnceLock<(u32, Arc<std::sync::atomic::AtomicU32>)>,
}

impl super::RuntimeKernel {
    pub(super) fn kernel_number(&self) -> u32 {
        self.settings.kernel_numbers.get().map_or(0, |(own, _)| *own)
    }

    /// Number this kernel as a guest of `opener`.
    pub(super) fn number_under(&self, opener: &super::RuntimeKernel) {
        let (_, next) = opener.settings.kernel_numbers.get_or_init(Default::default);
        let own = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        // A guest is numbered once, by its one opener.
        let _ = self.settings.kernel_numbers.set((own, Arc::clone(next)));
    }
}

impl ProgramSettings {
    pub(super) fn next_op(&self) -> u64 {
        self.ops.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    pub(super) fn hop_feed(&self) -> &Arc<super::hop::HopFeed> {
        self.hop_feed.get_or_init(|| Arc::new(super::hop::HopFeed::new(Arc::clone(&self.trace_switch))))
    }
}
