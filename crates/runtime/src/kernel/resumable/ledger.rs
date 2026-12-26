//! One step's exchanges: the asks it made, the answers it got, and its ledger.

use super::*;
use crate::kernel::frame_table::SlotKey;

/// One request the in-flight step made and the answer it got.
#[derive(Debug, Clone)]
pub(crate) struct Exchange {
    pub(super) request: IoRequest,
    pub(super) answer: IoAnswer,
    /// Answered in a round of several asks (EXEC-QUEUE-8a): a replayed ask claims it only by an equal request.
    pub(super) ahead: bool,
    /// An earlier run of the step already claimed it.
    pub(super) replayed: bool,
}

/// What the step's latest ask got.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum LastAsk {
    #[default]
    Answered,
    /// Answered by an exchange an earlier run of the step already claimed.
    Again,
    Withheld,
}

impl Exchange {
    pub(crate) fn new(request: IoRequest, answer: IoAnswer) -> Self {
        Self { request, answer, ahead: false, replayed: false }
    }

    /// This exchange, marked as answered in a round of several asks when `ahead` (EXEC-QUEUE-8a).
    pub(crate) fn answered_ahead(self, ahead: bool) -> Self {
        Self { ahead, ..self }
    }
}

/// The rows a dispatch has read from the host, by (entity type, id); `None` is a row the host answered as absent. A
/// dispatch asks the host for a row once: its later steps read the answer, until the kernel writes that entity type.
/// A step that stops to await the host keeps none of its own reads or invalidations (its replay makes them again from
/// the journal), so the journal and the cache never both answer the same read.
pub(crate) type ReadCache = HashMap<(String, String), Option<Arc<Value>>>;

/// A dispatch's [`ReadCache`], allocated by its first read the host answers: a dispatch that reads nothing from the host
/// never builds one.
#[derive(Default, Clone)]
pub(crate) struct Reads(Option<Arc<ReadCache>>);

impl Reads {
    pub(super) fn lookup(&self, entity_type: &str, id: &str) -> Option<Option<Arc<Value>>> {
        let cache = self.0.as_ref().filter(|cache| !cache.is_empty())?;
        cache.get(&(entity_type, id) as &dyn SlotKey).cloned()
    }

    pub(super) fn remember(&mut self, entity_type: &str, id: &str, row: Option<Arc<Value>>) {
        Arc::make_mut(self.0.get_or_insert_with(Arc::default)).insert((entity_type.to_string(), id.to_string()), row);
    }

    pub(super) fn forget(&mut self, entity_type: &str) {
        let Some(cache) = self.0.as_mut().filter(|cache| cache.keys().any(|(t, _)| t == entity_type)) else {
            return;
        };
        Arc::make_mut(cache).retain(|(t, _), _| t != entity_type);
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.as_ref().is_none_or(|cache| cache.is_empty())
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &(String, String)> {
        self.0.iter().flat_map(|cache| cache.keys())
    }
}

/// What the replayed step left behind: the request it could not go on without, or a request that
/// disagrees with the recorded one.
pub(crate) struct StepEnd {
    pub(crate) reads: Reads,
    pub(crate) journal: Vec<Exchange>,
    pub(crate) pending: Asks,
    /// Row asks on store-bound entities, answered by their driver orbital in-kernel (EXEC-STORE-4).
    pub(crate) store_asks: Vec<StoreAsk>,
    pub(crate) diverged: Option<ResumeError>,
    /// The pending request is an operation on a socket the kernel owns: its connection actor answers it, never the host.
    #[cfg(feature = "wire-drivers")]
    pub(crate) socket_call: Option<SocketCall>,
}

/// The owner of the step that made a pending socket call.
#[cfg(feature = "wire-drivers")]
pub(crate) struct SocketCall {
    pub(crate) owner: Option<OwnerLabel>,
}

/// A row ask on an entity bound to a store-driver orbital: never sent to the host, answered by the driver's
/// keyed reply (`store_driver::answer_for`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoreAsk {
    pub(crate) driver: String,
    pub(crate) key: String,
    /// For an ensure ask (`ensure` set) this is an unused placeholder: the verb is built from `ensure`.
    pub(crate) request: IoRequest,
    /// The access paths this ask sends its driver (EXEC-STORE-6), in place of a row ask.
    pub(crate) ensure: Option<EnsureIndexes>,
}

/// An entity's declared `@index` paths, and its stored fields for a schema-keeping driver, sent once to its driver.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EnsureIndexes {
    pub(crate) entity_type: String,
    pub(crate) indexes: Vec<orbital_core_base::schema::types::EntityIndex>,
    /// The entity's stored fields, for a driver declaring `schema`; empty otherwise.
    pub(crate) fields: Vec<crate::store_driver::StoredColumn>,
}

/// Which journal entries a step has claimed: a prefix counter while answers are claimed in order (no
/// allocation), and the indices claimed ahead of it when a keyed call is answered out of order.
#[derive(Default)]
pub(super) struct Claimed {
    pub(super) prefix: usize,
    pub(super) ahead: Vec<usize>,
}

impl Claimed {
    pub(super) fn covers(&self, entries: usize) -> bool {
        self.prefix >= entries
    }

    pub(super) fn has(&self, index: usize) -> bool {
        index < self.prefix || self.ahead.contains(&index)
    }

    pub(super) fn claim(&mut self, index: usize) {
        if index != self.prefix {
            self.ahead.push(index);
            return;
        }
        self.prefix += 1;
        while let Some(at) = self.ahead.iter().position(|&i| i == self.prefix) {
            self.ahead.swap_remove(at);
            self.prefix += 1;
        }
    }
}

#[derive(Default)]
pub(super) struct StepLedger {
    pub(super) reads: Reads,
    pub(super) reads_at_start: Reads,
    pub(super) journal: Vec<Exchange>,
    pub(super) claimed: Claimed,
    pub(super) pending: Asks,
    pub(super) store_asks: Vec<StoreAsk>,
    #[cfg(feature = "wire-drivers")]
    pub(super) socket_call: Option<SocketCall>,
    pub(super) keys: HashSet<String>,
    pub(super) blocked: bool,
    pub(super) diverged: Option<ResumeError>,
    /// The fetch group of the ask the step blocked on: later asks of that group join its round (EXEC-QUEUE-8a).
    pub(super) group: Option<(usize, usize)>,
    pub(super) last_ask: LastAsk,
}

/// The call facts one step stamps on the asks it makes: the call site, how the host settled the last call, the call the host
/// deferred and the key of the substrate op being run.
#[derive(Default)]
pub(crate) struct Scratch {
    pub(super) site: Mutex<Option<CallSite>>,
    pub(super) verdict: Mutex<Option<CallVerdict>>,
    pub(super) deferred_call: Mutex<Option<DeferredCall>>,
    pub(super) substrate_key: Mutex<Option<String>>,
    /// The trait and row whose transition the step runs, stamped while its effects run: what its keyed asks are scoped
    /// by, whichever thread records or replays it (G-ORBITAL-CORE-319).
    pub(super) owner: Mutex<Option<(String, String)>>,
    /// The fetch group of the effect running now: its effect list and the index of its first fetch (EXEC-QUEUE-8a).
    pub(super) fetch_group: Mutex<Option<(usize, usize)>>,
}

pub(super) struct StepInner {
    pub(super) ledger: Mutex<StepLedger>,
    pub(super) scratch: Scratch,
    /// Who the step works for: what its asks carry.
    pub(super) asker: Asker,
}

/// One step's ledger, minted by the drive that runs the step. An ask made through a port view that names it is journaled
/// into it, and no other ask is.
#[derive(Clone)]
pub(crate) struct StepHandle(pub(super) Arc<StepInner>);

impl std::fmt::Debug for StepHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StepHandle")
    }
}

impl orbital_core_eval::evaluator::context::StepLedgerRef for StepHandle {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl StepHandle {
    pub(super) fn mint(journal: Vec<Exchange>, reads: Reads, asker: Asker) -> Self {
        let ledger = StepLedger { reads_at_start: reads.clone(), reads, journal, ..StepLedger::default() };
        Self(Arc::new(StepInner { ledger: Mutex::new(ledger), scratch: Scratch::default(), asker }))
    }

    pub(super) fn asker(&self) -> &Asker {
        &self.0.asker
    }

    pub(super) fn ledger(&self) -> MutexGuard<'_, StepLedger> {
        self.0.ledger.lock()
    }

    /// What the step left behind.
    pub(super) fn finish(&self) -> StepEnd {
        let mut l = std::mem::take(&mut *self.ledger());
        if l.pending.is_empty() && l.store_asks.is_empty() && l.diverged.is_none() {
            if let Some(left) = l.journal.iter().enumerate().find(|(i, e)| e.ahead && !l.claimed.has(*i)) {
                l.diverged = Some(ResumeError::Unclaimed(Box::new(left.1.request.clone())));
            }
        }
        for (at, exchange) in l.journal.iter_mut().enumerate() {
            exchange.replayed |= l.claimed.has(at);
        }
        StepEnd {
            reads: if l.pending.is_empty() && l.store_asks.is_empty() && l.diverged.is_none() { l.reads } else { l.reads_at_start },
            journal: l.journal,
            pending: l.pending,
            store_asks: l.store_asks,
            diverged: l.diverged,
            #[cfg(feature = "wire-drivers")]
            socket_call: l.socket_call,
        }
    }
}

/// The requests one step leaves outstanding: a step that asks nothing carries no request inline.
pub(crate) type Asks = Vec<IoRequest>;

/// The entity a row ask addresses (a batch: its first op's).
pub(super) fn request_entity(request: &IoRequest) -> Option<&str> {
    match request {
        IoRequest::ReadRow { entity_type, .. }
        | IoRequest::ListRows { entity_type, .. }
        | IoRequest::QueryRows { entity_type, .. }
        | IoRequest::CreateRow { entity_type, .. }
        | IoRequest::WriteRow { entity_type, .. }
        | IoRequest::DeleteRow { entity_type, .. } => Some(entity_type),
        IoRequest::WriteRows { batch, .. } => batch.ops.first().map(RowWriteOp::entity_type),
        IoRequest::CommitRows { rows, .. } => rows.first().map(|row| row.entity_type.as_str()),
        _ => None,
    }
}

/// Give each of `requests` the next id of its dispatch, in issue order.
pub(crate) fn number_requests(next_id: &mut u64, requests: Asks) -> Vec<PendingRequest> {
    let mut numbered = Vec::with_capacity(requests.len());
    for request in requests {
        let id = RequestId::from_raw(*next_id);
        *next_id += 1;
        numbered.push(PendingRequest { id, request });
    }
    numbered
}

/// The error a handler returns when the step cannot get an answer yet; the step's result is dropped.
pub(crate) const AWAITING_HOST: &str = "awaiting host I/O";

pub(crate) const NO_PAGE_FACTS_HOST: &str = "browser/page-facts: no host answers page facts";
pub(crate) const NO_TAB_HOST: &str = "browser/tab: no host answers browser tabs";

pub(crate) const NO_PROMPT_HOST: &str = "browser/prompt: no on-device model is wired into this host";

pub(crate) const NO_EMBED_HOST: &str = "browser/embed: no on-device embedder is wired into this host";

/// The error a call settled `Cancelled` carries, as JS's `untilAborted` rejects.
pub(super) const CALL_CANCELLED: &str = "The call was cancelled";

pub(super) enum Asked {
    Answer(IoAnswer),
    Withheld,
}
