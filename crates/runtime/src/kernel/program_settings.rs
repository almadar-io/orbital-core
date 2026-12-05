//! What a host sets for the whole program (P-058 W14): held once and read by every kernel of the program.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use orbital_core_base::sync::{Mutex, RwLock};

/// The program's settings: shared by design, one value for every kernel of the program.
#[derive(Default)]
pub(crate) struct ProgramSettings {
    /// The host runs an emit's listeners whenever it marks the emit `dispatched`, so a fold runs only the client-only ones.
    pub(super) host_fans_out: AtomicBool,
    /// Record each step's `@entity` after its effects (`DeliveryEntry::entity_after`); off unless a verifier asks.
    pub(super) record_entity_after: AtomicBool,
    /// Carry each executed hop's effects on the answer's `transitions`; off unless a verifier or debugger asks (P-049).
    pub(super) hop_effects: AtomicBool,
    /// Whether this host holds the circuit state itself ([`RuntimeKernel::set_stateful`]).
    pub(super) stateful: AtomicBool,
    /// No browser runs this program's `[client]` traits, so it runs them itself ([`RuntimeKernel::set_runs_client_traits`]).
    pub(super) runs_client_traits: AtomicBool,
    /// The host's clock and allocation reading, used only inside a cost scope (EXEC-COST-1).
    pub(super) cost_meter: RwLock<Option<Arc<dyn orbital_core_base::cost::CostMeter>>>,
    /// The tags every JSON log line of the program's event steps carries (a guest's app and release, `program/open { log }`).
    pub(super) log_tags: RwLock<Option<serde_json::Map<String, serde_json::Value>>>,
    /// The trait a guest's opener named as its seed writer (`program/open { seed }`): its `persist create` is not held
    /// to the entity's `@create` policy (EXEC-CONC-7).
    pub(super) seed_writer: Mutex<Option<String>>,
    /// The host each guest the program opens runs under, when the kernel's own host offers one (EXEC-CONC-7).
    pub(super) guest_hosting: RwLock<Option<Arc<dyn super::guest_hosting::GuestHosting>>>,
    /// What the host runs once a guest's open or close has freed memory, to give the freed pages back (EXEC-CONC-7).
    pub(super) memory_settler: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Whether the client's host holds a credential ([`RuntimeKernel::set_host_credential`]); `None` until it says.
    pub(super) host_credential: RwLock<Option<super::page_circuit::HostCredential>>,
    pub(super) dispatch_observer: RwLock<Option<Arc<crate::dispatch_trace::DispatchObserver>>>,
    /// Every kernel's effect executor lists its client host asks for the opener's viewer when this is set (a guest).
    pub(super) asks_viewer: Arc<AtomicBool>,
    /// The trace and event streams the client host holds, by key: a `cancel-call` from any kernel of the program ends one.
    pub(super) host_streams: Arc<Mutex<std::collections::HashSet<String>>>,
}
