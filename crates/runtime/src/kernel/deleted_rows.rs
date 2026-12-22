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

#[derive(Default)]
struct Held {
    /// The number of the oldest row in `rows`.
    first: u64,
    rows: VecDeque<Arc<DeletedRow>>,
}

pub(crate) struct DeletedRows {
    /// Random per table, so a key another kernel or process minted matches nothing. `None`: no key is minted.
    nonce: Option<u64>,
    held: Mutex<Held>,
}

#[cfg(feature = "std")]
fn nonce() -> Option<u64> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[cfg(not(feature = "std"))]
fn nonce() -> Option<u64> {
    None
}

impl Default for DeletedRows {
    fn default() -> Self {
        DeletedRows { nonce: nonce(), held: Mutex::default() }
    }
}

impl DeletedRows {
    /// Hold `row` of `entity` and answer its key.
    pub(crate) fn keep(&self, entity: &str, row: Value) -> Option<Box<str>> {
        let nonce = self.nonce?;
        let kept = Arc::new(DeletedRow { entity: entity.into(), row });
        let mut held = self.held.lock();
        if held.rows.len() == DELETED_ROWS_CAPACITY {
            held.rows.pop_front();
            held.first += 1;
        }
        let at = held.first + held.rows.len() as u64;
        held.rows.push_back(kept);
        drop(held);
        Some(format!("{nonce:016x}-{at}").into_boxed_str())
    }

    pub(crate) fn row(&self, key: &str) -> Option<Arc<DeletedRow>> {
        let (minted_by, at) = key.split_once('-')?;
        if u64::from_str_radix(minted_by, 16).ok() != self.nonce {
            return None;
        }
        let at: u64 = at.parse().ok()?;
        let held = self.held.lock();
        let index = usize::try_from(at.checked_sub(held.first)?).ok()?;
        held.rows.get(index).cloned()
    }
}
