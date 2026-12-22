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
    /// The trait a guest's opener named as its seed writer (`program/open { seed }`): its `persist create` is not held
    /// to the entity's `@create` policy (EXEC-CONC-7).
    pub(super) seed_writer: Mutex<Option<String>>,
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
    /// Where this kernel's due-tick outcomes go when no waiter hears them (a guest's, set at open).
    pub(super) due_sink: super::handle_slot::HandleSlot<dyn Fn(&super::resumable::DispatchOutcomes) + Send + Sync>,
    /// Every kernel's effect executor lists its client host asks for the opener's viewer when this is set (a guest).
    pub(super) asks_viewer: Arc<AtomicBool>,
    /// The trace and event streams the client host holds, by key: a `cancel-call` from any kernel of the program ends one.
    pub(super) host_streams: Arc<Mutex<std::collections::HashSet<String>>>,
}
