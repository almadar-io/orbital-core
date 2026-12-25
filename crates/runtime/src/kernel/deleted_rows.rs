//! The rows deletes removed, held so each delete notice is judged by the row as it was. A notice carries only the key.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;
use std::collections::VecDeque;
use std::sync::Arc;

use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;

use crate::entity_access::ReadScope;

/// Rows held at once. The oldest leaves first, and a notice whose row has left is withheld from every viewer.
pub(crate) const DELETED_ROWS_CAPACITY: usize = 4096;

/// Whether a read under `scope` is decided by the row: a refused read and a read open to everyone are not.
pub(crate) fn judged_per_row(scope: &ReadScope) -> bool {
    matches!(scope, ReadScope::Scoped(policy) if policy.value() != &Value::Bool(true))
}

pub(crate) struct DeletedRow {
    pub(crate) entity: Box<str>,
    pub(crate) row: Value,
}

struct Held<T> {
    next: u64,
    /// Numbered in ascending order; a released entry leaves no slot.
    entries: VecDeque<(u64, Arc<T>)>,
}

impl<T> Default for Held<T> {
    fn default() -> Self {
        Held { next: 0, entries: VecDeque::new() }
    }
}

/// Facts the kernel keeps for itself and names on the wire by an opaque key: at most [`DELETED_ROWS_CAPACITY`], the
/// oldest leaving first, and a key that names none answers nothing.
pub(crate) struct Kept<T> {
    /// Random per table, so a key another kernel or process minted matches nothing. `None`: no key is minted.
    nonce: Option<u64>,
    held: Mutex<Held<T>>,
}

pub(crate) type DeletedRows = Kept<DeletedRow>;

#[cfg(feature = "std")]
pub(crate) fn nonce() -> Option<u64> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[cfg(not(feature = "std"))]
pub(crate) fn nonce() -> Option<u64> {
    None
}

impl<T> Default for Kept<T> {
    fn default() -> Self {
        Kept { nonce: nonce(), held: Mutex::default() }
    }
}

impl<T> Kept<T> {
    fn key(nonce: u64, at: u64) -> Box<str> {
        format!("{nonce:016x}-{at}").into_boxed_str()
    }

    fn push(held: &mut Held<T>, entry: Arc<T>) -> u64 {
        if held.entries.len() == DELETED_ROWS_CAPACITY {
            held.entries.pop_front();
        }
        let at = held.next;
        held.next += 1;
        held.entries.push_back((at, entry));
        at
    }

    /// Drop every entry `which` names; its key then answers nothing.
    pub(crate) fn release(&self, which: impl Fn(&T) -> bool) {
        self.held.lock().entries.retain(|(_, entry)| !which(entry));
    }

    /// The key of `entry`, held once however often it is asked for.
    pub(crate) fn hold_once(&self, entry: Arc<T>) -> Option<Box<str>> {
        let nonce = self.nonce?;
        let mut held = self.held.lock();
        let found = held.entries.iter().rev().find(|(_, kept)| Arc::ptr_eq(kept, &entry)).map(|(at, _)| *at);
        let at = match found {
            Some(at) => at,
            None => Self::push(&mut held, entry),
        };
        Some(Self::key(nonce, at))
    }

    pub(crate) fn get(&self, key: &str) -> Option<Arc<T>> {
        let (minted_by, at) = key.split_once('-')?;
        if u64::from_str_radix(minted_by, 16).ok() != self.nonce {
            return None;
        }
        let at: u64 = at.parse().ok()?;
        let held = self.held.lock();
        let index = held.entries.binary_search_by_key(&at, |(kept, _)| *kept).ok()?;
        held.entries.get(index).map(|(_, entry)| Arc::clone(entry))
    }
}

impl Kept<DeletedRow> {
    /// Hold `row` of `entity` and answer its key.
    pub(crate) fn keep(&self, entity: &str, row: Value) -> Option<Box<str>> {
        let nonce = self.nonce?;
        let kept = Arc::new(DeletedRow { entity: entity.into(), row });
        let at = Self::push(&mut self.held.lock(), kept);
        Some(Self::key(nonce, at))
    }

    pub(crate) fn row(&self, key: &str) -> Option<Arc<DeletedRow>> {
        self.get(key)
    }
}
