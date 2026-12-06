use super::dispatch_scope::{ProcessKey, ProcessRecords, SessionKey};
use super::owners::OwnerPool;
use super::process::{AsKey, ProcessId};
use super::RuntimeKernel;
use crate::resumable::CallSite;
use std::sync::Arc;

/// What the kernel counts about completions no process could take.
#[derive(Default)]
pub(crate) struct KeyedParks {
    dropped: std::sync::atomic::AtomicU64,
}

impl KeyedParks {
    /// Count a completion dropped because nothing could take it (its owner ended, its mail was refused).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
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
        ProcessId::Frame(key) => Some(ProcessKey::frame(key)),
    }
}

impl RuntimeKernel {
    /// The process whose mailbox takes the completion of an ask made at `site`: the store frame the ask belongs to; else the
    /// owner of the site's row; a program-wide row's completion goes to the viewer that asked, when one did. The one rule
    /// both the booking of a deferred ask and the delivery of its completion read.
    pub(crate) fn completion_receiver(&self, site: Option<&CallSite>, store_frame: Option<&str>, viewer: Option<&str>) -> ProcessId {
        let frame = store_frame.map(str::to_string).or_else(|| site.filter(|site| self.is_store_ask_frame(&site.entity_id)).map(|site| site.entity_id.clone()));
        if let Some(frame) = frame {
            return ProcessId::Frame(frame);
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
                self.records.write_key(record, |state| *state.keyed_open.entry(key.clone()).or_insert(0) += 1);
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

    /// Whether any process's record holds `key` open. The mailbox asks this, because the booking names its receiver by
    /// `completion_receiver` and the mailbox names its process by the message's place; they are not yet one rule.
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
            self.records.write_existing(record.key_ref(), |state| {
                if let Some(count) = state.keyed_open.get_mut(key) {
                    *count -= 1;
                    if *count == 0 {
                        state.keyed_open.remove(key);
                    }
                }
            });
        }
        if !self.held.is_empty() {
            self.owners.wake();
        }
    }
}
