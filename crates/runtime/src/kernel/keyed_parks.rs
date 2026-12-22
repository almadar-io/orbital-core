use super::dispatch_scope::{ProcessKey, ProcessRecords, SessionKey};
use super::owners::OwnerPool;
use super::process::{AsKey, ProcessId};
use super::RuntimeKernel;
use crate::resumable::CallSite;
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

fn record_key(process: &ProcessId) -> Option<ProcessKey> {
    match process {
        ProcessId::Program => Some(ProcessKey::Program),
        ProcessId::Session(viewer) => SessionKey::viewer(viewer).ok().map(|session| ProcessKey::from(&session)),
        ProcessId::Row(owner, row) => Some(ProcessKey::row(owner, row)),
        ProcessId::StoreCall(key) => Some(ProcessKey::frame(key)),
    }
}

impl RuntimeKernel {
    /// The process whose mailbox takes the completion of an ask made at `site`: the store call the ask belongs to; else the
    /// owner of the site's row; a program-wide row's completion goes to the viewer that asked, when one did. The one rule
    /// both the booking of a deferred ask and the delivery of its completion read.
    pub(crate) fn completion_receiver(&self, site: Option<&CallSite>, store_call: Option<&str>, viewer: Option<&str>) -> ProcessId {
        let frame = store_call.map(str::to_string).or_else(|| site.filter(|site| self.is_store_call_row(&site.entity_id)).map(|site| site.entity_id.clone()));
        if let Some(frame) = frame {
            return ProcessId::StoreCall(frame);
        }
        let owner = site.map_or(ProcessId::Program, |site| self.owner_of_site(&site.trait_name, &site.entity_id));
        if owner != ProcessId::Program {
            return owner;
        }
        viewer.and_then(|viewer| self.viewer_owner(viewer)).unwrap_or(owner)
    }

    /// Hold each key open in its receiver's record: its completion waits in that mailbox until the returned hold is
    /// dropped (EXEC-CONC-1).
    pub(crate) fn hold_keys(&self, keys: Vec<(ProcessId, String)>) -> KeyedHold {
        let held: Vec<(ProcessId, Option<ProcessKey>, String)> = keys.into_iter().map(|(receiver, key)| (receiver.clone(), record_key(&receiver), key)).collect();
        for (_, record, key) in &held {
            if let Some(record) = record {
                self.records.open_key(record, key);
            }
        }
        KeyedHold { records: Arc::clone(&self.records), owners: Arc::clone(&self.owners), held }
    }

    /// Whether a dispatch that deferred `key` for `receiver` is still open.
    pub(crate) fn keyed_open(&self, receiver: &ProcessId, key: &str) -> bool {
        record_key(receiver).is_some_and(|record| self.records.read_at(record.key_ref(), |state| state.keyed_open.contains_key(key)).unwrap_or(false))
    }

    /// How many deferred keys are held open, over every process's record.
    pub(crate) fn keyed_open_count(&self) -> usize {
        self.records.count(|state| state.keyed_open.len())
    }

    /// Whether any process's record holds `key` open.
    #[cfg(test)]
    pub(crate) fn keyed_open_anywhere(&self, key: &str) -> bool {
        self.records.count(|state| usize::from(state.keyed_open.contains_key(key))) > 0
    }
}

/// The keyed calls one dispatch is waiting on, each held in the record of the process whose mailbox takes its completion;
/// dropping it (the dispatch ended, was re-parked or abandoned) lets those completions run.
pub struct KeyedHold {
    records: Arc<ProcessRecords>,
    owners: Arc<OwnerPool>,
    held: Vec<(ProcessId, Option<ProcessKey>, String)>,
}

impl Drop for KeyedHold {
    fn drop(&mut self) {
        for (_, record, key) in &self.held {
            let Some(record) = record else { continue };
            self.records.close_key(record.key_ref(), key);
        }
        if !self.held.is_empty() {
            self.owners.wake();
        }
    }
}
