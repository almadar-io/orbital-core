use super::dispatch_scope::ProcessRecords;
use super::owners::OwnerPool;
use super::process::{ProcessId, ProcessRef};
use super::RuntimeKernel;
use crate::resumable::CallSite;
use orbital_core_base::session_key::PROGRAM_WIRE;
use orbital_core_base::sync::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// One completion pending per host key: the lease says whose outcome is still wanted.
#[derive(Default)]
pub(crate) struct KeyLeases {
    pub(crate) live: Mutex<HashMap<String, u64>>,
    next: std::sync::atomic::AtomicU64,
}

impl KeyLeases {
    /// `None` while `key` already has a completion pending.
    pub(crate) fn begin(&self, key: &str) -> Option<u64> {
        let mut live = self.live.lock();
        if live.contains_key(key) {
            return None;
        }
        let lease = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        live.insert(key.to_string(), lease);
        Some(lease)
    }

    /// Take `lease`'s right to deliver: `false` when the key was cancelled or taken since.
    pub(crate) fn claim(&self, key: &str, lease: u64) -> bool {
        let mut live = self.live.lock();
        if live.get(key) != Some(&lease) {
            return false;
        }
        live.remove(key);
        true
    }

    pub(crate) fn remove(&self, key: &str) -> bool {
        self.live.lock().remove(key).is_some()
    }
}

/// What the kernel counts about completions no process could take, and the keys the embedded server holds.
#[derive(Default)]
pub(crate) struct KeyedParks {
    pub(crate) leases: KeyLeases,
    dropped: std::sync::atomic::AtomicU64,
}

impl KeyedParks {
    /// Count a completion dropped because nothing could take it (its owner ended, its mail was refused).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn completion_dropped(&self) {
        self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn completions_dropped(&self) -> usize {
        usize::try_from(self.dropped.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(usize::MAX)
    }
}

/// The keys of deferred asks whose asking dispatch is still open, by the process whose mailbox takes the completion, each
/// with its open holds: a completion for one waits there until the dispatch has ended (EXEC-CONC-1). Outside the process
/// records, so reading, holding and releasing a key locks no process's record.
#[derive(Default)]
pub(super) struct OpenKeys {
    held: Mutex<hashbrown::HashMap<ProcessId, HashMap<String, usize>>>,
}

impl OpenKeys {
    fn open(&self, process: &ProcessId, key: &str) {
        *self.held.lock().entry(process.clone().into_record()).or_default().entry(key.to_string()).or_insert(0) += 1;
    }

    fn close(&self, process: ProcessRef<'_>, key: &str) {
        let process = process.record();
        let mut held = self.held.lock();
        let Some(keys) = held.get_mut(&process) else { return };
        if let Some(count) = keys.get_mut(key) {
            *count -= 1;
            if *count == 0 {
                keys.remove(key);
            }
        }
        if keys.is_empty() {
            held.remove(&process);
        }
    }

    fn holds(&self, process: ProcessRef<'_>, key: &str) -> bool {
        self.held.lock().get(&process.record()).is_some_and(|keys| keys.contains_key(key))
    }

    fn count(&self) -> usize {
        self.held.lock().values().map(HashMap::len).sum()
    }

    /// The process `process` names ended: its keys go with it.
    pub(super) fn forget(&self, process: &ProcessRef<'_>) {
        self.held.lock().remove(&process.record());
    }
}

/// The `(trait, row)` notices of a saved row posted and not yet read: one read answers every notice waiting.
#[derive(Default)]
pub(super) struct RowNotices(Mutex<hashbrown::HashSet<(String, String)>>);

/// One posted notice; dropped when its process reads the row, or with the message when no mailbox takes it.
pub(super) struct RowNotice {
    records: Arc<ProcessRecords>,
    pub(super) of: (String, String),
}

impl RowNotice {
    /// `None` while a notice of `row` for `trait_name` still waits.
    pub(super) fn post(records: &Arc<ProcessRecords>, trait_name: &str, row: &str) -> Option<Self> {
        let of = (trait_name.to_string(), row.to_string());
        records.row_notices.0.lock().insert(of.clone()).then(|| Self { records: Arc::clone(records), of })
    }
}

impl Drop for RowNotice {
    fn drop(&mut self) {
        self.records.row_notices.0.lock().remove(&self.of);
    }
}

/// Whether `process` has a record: a reserved viewer id names none.
fn has_record(process: &ProcessId) -> bool {
    !matches!(process, ProcessId::Session(viewer) | ProcessId::Part(viewer, _) if viewer.is_empty() || &**viewer == PROGRAM_WIRE)
}

impl RuntimeKernel {
    /// The process whose mailbox takes the completion of an ask made at `site` in `context`: the store call the ask belongs
    /// to; else the owner of the site's instance ([`Self::owner_of_instance`]), held by the context's session; an ask with
    /// no site falls to who asked. The one rule both the booking of a deferred ask and the delivery of its completion read.
    pub(crate) fn completion_receiver_for(&self, site: Option<&CallSite>, store_call: Option<&str>, context: &super::viewer_dispatch::RunContext) -> ProcessId {
        if let Some(frame) = store_call {
            return ProcessId::store_call(frame);
        }
        match site {
            Some(site) => self.owner_of_instance(&site.trait_name, &site.entity_id, context.session()),
            None => context.session().or_else(|| context.asker().map(|asker| &**asker)).and_then(|viewer| self.viewer_owner(viewer)).unwrap_or(ProcessId::Program),
        }
    }

    /// Hold each key open for its receiver: its completion waits in that mailbox until the returned hold is dropped
    /// (EXEC-CONC-1).
    pub(crate) fn hold_keys(&self, keys: Vec<(ProcessId, String)>) -> KeyedHold {
        for (receiver, key) in &keys {
            if has_record(receiver) {
                self.records.open_keys.open(receiver, key);
            }
        }
        KeyedHold { records: Arc::clone(&self.records), owners: Arc::clone(&self.owners), held: keys }
    }

    /// `cancel-call` of `key`: its reply wait closes and its pending completion is dropped.
    pub(crate) fn cancel_keyed_call(&self, key: &str) {
        self.drop_reply_gate(key);
        self.keyed_parks.leases.remove(key);
    }

    /// Whether a dispatch that deferred `key` for `receiver` is still open.
    pub(crate) fn keyed_open(&self, receiver: &ProcessId, key: &str) -> bool {
        has_record(receiver) && self.records.open_keys.holds(receiver.borrowed(), key)
    }

    /// How many deferred keys are held open, over every process.
    pub(crate) fn keyed_open_count(&self) -> usize {
        self.records.open_keys.count()
    }

    /// Whether `key` is held open for any process.
    #[cfg(test)]
    pub(crate) fn keyed_open_anywhere(&self, key: &str) -> bool {
        self.records.open_keys.held.lock().values().any(|keys| keys.contains_key(key))
    }
}

/// The keyed calls one dispatch is waiting on, each held for the process whose mailbox takes its completion;
/// dropping it (the dispatch ended, was re-parked or abandoned) lets those completions run.
pub struct KeyedHold {
    records: Arc<ProcessRecords>,
    owners: Arc<OwnerPool>,
    held: Vec<(ProcessId, String)>,
}

impl KeyedHold {
    /// Take over `other`'s keys: they are released with this hold's.
    pub(crate) fn absorb(&mut self, mut other: KeyedHold) {
        self.held.append(&mut other.held);
    }
}

impl Drop for KeyedHold {
    fn drop(&mut self) {
        for (receiver, key) in &self.held {
            if has_record(receiver) {
                self.records.open_keys.close(receiver.borrowed(), key);
            }
        }
        // A key's completion waits in its receiver's mailbox and nowhere else.
        self.owners.wake_each(self.held.iter().map(|(receiver, _)| receiver));
    }
}
