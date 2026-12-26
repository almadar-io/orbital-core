//! A kernel table that is almost always empty: a reader that finds it empty takes no lock.
use orbital_core_base::sync::RwLock;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

pub(crate) trait Held {
    fn held(&self) -> usize;
}

impl<V> Held for Vec<V> {
    fn held(&self) -> usize {
        self.len()
    }
}

impl<K, V> Held for HashMap<K, V> {
    fn held(&self) -> usize {
        self.len()
    }
}

impl<T> Held for Option<T> {
    fn held(&self) -> usize {
        usize::from(self.is_some())
    }
}

#[derive(Default)]
pub(crate) struct Rare<T> {
    /// The table's length, stored (Release) under the write lock as it is left and read (Acquire) with no lock: an entry
    /// made before a message was posted is seen by the turn that takes the message.
    len: AtomicUsize,
    table: RwLock<T>,
}

impl<T: Held> Rare<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.len.load(Ordering::Acquire) == 0
    }

    pub(crate) fn read(&self) -> impl Deref<Target = T> + '_ {
        self.table.read()
    }

    pub(crate) fn write(&self) -> Written<'_, T, impl DerefMut<Target = T> + '_> {
        Written { len: &self.len, table: self.table.write() }
    }
}

pub(crate) struct Written<'a, T: Held, G: DerefMut<Target = T>> {
    len: &'a AtomicUsize,
    table: G,
}

impl<T: Held, G: DerefMut<Target = T>> Deref for Written<'_, T, G> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.table
    }
}

impl<T: Held, G: DerefMut<Target = T>> DerefMut for Written<'_, T, G> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.table
    }
}

impl<T: Held, G: DerefMut<Target = T>> Drop for Written<'_, T, G> {
    fn drop(&mut self) {
        self.len.store(self.table.held(), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::Rare;

    #[test]
    fn a_table_reads_empty_exactly_while_it_holds_nothing() {
        let table: Rare<Vec<u8>> = Rare::default();
        assert!(table.is_empty());
        table.write().push(1);
        assert!(!table.is_empty());
        table.write().clear();
        assert!(table.is_empty());
    }
}
