//! The fields of a record value, in insertion order. A record of up to [`INDEXED_FROM`] fields is a list searched
//! in place; a wider one also keeps a hash index of positions. The API is `indexmap::IndexMap`'s, so every reader
//! is unchanged; equality ignores order, as `IndexMap`'s does.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::value::{Shared, Value};
use core::borrow::Borrow;
use core::hash::{BuildHasher, Hash};
use core::ops::{Index, IndexMut, RangeBounds};
use std::fmt;

type Key = Shared<String>;

/// Above this many fields a record keeps a hash index beside its list.
pub const INDEXED_FROM: usize = 16;

fn hash_of<Q: ?Sized + Hash>(key: &Q) -> u64 {
    foldhash::fast::FixedState::with_seed(0x5ca1_ab1e).hash_one(key)
}

/// The hasher argument `with_capacity_and_hasher` takes: records hash with one fixed hasher.
#[derive(Clone, Copy, Debug, Default)]
pub struct RecordHasher;

#[derive(Clone)]
pub struct RecordMap<V> {
    entries: Vec<(Key, V)>,
    index: Option<Box<hashbrown::HashTable<usize>>>,
}

impl<V> RecordMap<V> {
    pub fn new() -> Self {
        RecordMap {
            entries: Vec::new(),
            index: None,
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        RecordMap {
            entries: Vec::with_capacity(capacity),
            index: None,
        }
    }

    pub fn with_capacity_and_hasher(capacity: usize, _hasher: RecordHasher) -> Self {
        Self::with_capacity(capacity)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.entries.capacity()
    }

    pub fn reserve(&mut self, additional: usize) {
        self.entries.reserve(additional);
    }

    pub fn shrink_to_fit(&mut self) {
        self.entries.shrink_to_fit();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.index = None;
    }

    fn rebuild_index(&mut self) {
        if self.entries.len() <= INDEXED_FROM {
            self.index = None;
            return;
        }
        let mut table = hashbrown::HashTable::with_capacity(self.entries.len());
        for (at, (key, _)) in self.entries.iter().enumerate() {
            let entries = &self.entries;
            table.insert_unique(hash_of(key.as_str()), at, |&i| {
                hash_of(entries[i].0.as_str())
            });
        }
        self.index = Some(Box::new(table));
    }

    pub fn get_index_of<Q>(&self, key: &Q) -> Option<usize>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        match &self.index {
            None => self.entries.iter().position(|(k, _)| k.borrow() == key),
            Some(table) => table
                .find(hash_of(key), |&i| self.entries[i].0.borrow() == key)
                .copied(),
        }
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        self.get_index_of(key).is_some()
    }

    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        self.get_index_of(key).map(|at| &self.entries[at].1)
    }

    pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&Key, &V)>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        self.get_index_of(key)
            .map(|at| (&self.entries[at].0, &self.entries[at].1))
    }

    pub fn get_full<Q>(&self, key: &Q) -> Option<(usize, &Key, &V)>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        self.get_index_of(key)
            .map(|at| (at, &self.entries[at].0, &self.entries[at].1))
    }

    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        let at = self.get_index_of(key)?;
        Some(&mut self.entries[at].1)
    }

    pub fn get_index(&self, at: usize) -> Option<(&Key, &V)> {
        self.entries.get(at).map(|(k, v)| (k, v))
    }

    pub fn get_index_mut(&mut self, at: usize) -> Option<(&Key, &mut V)> {
        self.entries.get_mut(at).map(|(k, v)| (&*k, v))
    }

    pub fn first(&self) -> Option<(&Key, &V)> {
        self.entries.first().map(|(k, v)| (k, v))
    }

    pub fn last(&self) -> Option<(&Key, &V)> {
        self.entries.last().map(|(k, v)| (k, v))
    }

    /// Insert or replace; a replaced field keeps its position. The old value, if there was one.
    pub fn insert(&mut self, key: Key, value: V) -> Option<V> {
        self.insert_full(key, value).1
    }

    pub fn insert_full(&mut self, key: Key, value: V) -> (usize, Option<V>) {
        if let Some(at) = self.get_index_of(key.as_str()) {
            return (at, Some(core::mem::replace(&mut self.entries[at].1, value)));
        }
        let at = self.push_new(key, value);
        (at, None)
    }

    fn push_new(&mut self, key: Key, value: V) -> usize {
        let at = self.entries.len();
        let hash = hash_of(key.as_str());
        self.entries.push((key, value));
        match &mut self.index {
            Some(table) => {
                let entries = &self.entries;
                table.insert_unique(hash, at, |&i| hash_of(entries[i].0.as_str()));
            }
            None if self.entries.len() > INDEXED_FROM => self.rebuild_index(),
            None => {}
        }
        at
    }

    pub fn shift_remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        self.shift_remove_entry(key).map(|(_, v)| v)
    }

    pub fn shift_remove_entry<Q>(&mut self, key: &Q) -> Option<(Key, V)>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        let at = self.get_index_of(key)?;
        let removed = self.entries.remove(at);
        self.rebuild_index();
        Some(removed)
    }

    pub fn shift_remove_index(&mut self, at: usize) -> Option<(Key, V)> {
        if at >= self.entries.len() {
            return None;
        }
        let removed = self.entries.remove(at);
        self.rebuild_index();
        Some(removed)
    }

    pub fn swap_remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        let at = self.get_index_of(key)?;
        let (_, value) = self.entries.swap_remove(at);
        self.rebuild_index();
        Some(value)
    }

    #[deprecated(note = "`remove` disrupts the map order; use `shift_remove` or `swap_remove`")]
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        Q: ?Sized + Hash + Eq,
        Key: Borrow<Q>,
    {
        self.swap_remove(key)
    }

    pub fn pop(&mut self) -> Option<(Key, V)> {
        let popped = self.entries.pop();
        self.rebuild_index();
        popped
    }

    pub fn truncate(&mut self, len: usize) {
        self.entries.truncate(len);
        self.rebuild_index();
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Key, &mut V) -> bool) {
        self.entries.retain_mut(|(k, v)| keep(k, v));
        self.rebuild_index();
    }

    pub fn sort_keys(&mut self) {
        self.entries.sort_by(|a, b| a.0.cmp(&b.0));
        self.rebuild_index();
    }

    pub fn sort_by(
        &mut self,
        mut cmp: impl FnMut(&Key, &V, &Key, &V) -> core::cmp::Ordering,
    ) {
        self.entries.sort_by(|a, b| cmp(&a.0, &a.1, &b.0, &b.1));
        self.rebuild_index();
    }

    pub fn reverse(&mut self) {
        self.entries.reverse();
        self.rebuild_index();
    }

    pub fn drain<R: RangeBounds<usize>>(
        &mut self,
        range: R,
    ) -> impl Iterator<Item = (Key, V)> + '_ {
        self.index = None;
        self.entries.drain(range)
    }

    pub fn iter(&self) -> Iter<'_, V> {
        Iter(self.entries.iter())
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, V> {
        IterMut(self.entries.iter_mut())
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &Key> + ExactSizeIterator + Clone + '_ {
        self.entries.iter().map(|(k, _)| k)
    }

    pub fn values(
        &self,
    ) -> impl DoubleEndedIterator<Item = &V> + ExactSizeIterator + Clone + '_ {
        self.entries.iter().map(|(_, v)| v)
    }

    pub fn values_mut(
        &mut self,
    ) -> impl DoubleEndedIterator<Item = &mut V> + ExactSizeIterator + '_ {
        self.entries.iter_mut().map(|(_, v)| v)
    }

    pub fn into_keys(self) -> impl DoubleEndedIterator<Item = Key> + ExactSizeIterator {
        self.entries.into_iter().map(|(k, _)| k)
    }

    pub fn into_values(self) -> impl DoubleEndedIterator<Item = V> + ExactSizeIterator {
        self.entries.into_iter().map(|(_, v)| v)
    }

    pub fn entry(&mut self, key: Key) -> Entry<'_, V> {
        match self.get_index_of(key.as_str()) {
            Some(at) => Entry::Occupied(OccupiedEntry { map: self, at }),
            None => Entry::Vacant(VacantEntry { map: self, key }),
        }
    }
}

#[derive(Clone)]
pub struct Iter<'a, V>(core::slice::Iter<'a, (Key, V)>);

impl<'a, V> Iterator for Iter<'a, V> {
    type Item = (&'a Key, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (k, v))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<V> DoubleEndedIterator for Iter<'_, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, v)| (k, v))
    }
}

impl<V> ExactSizeIterator for Iter<'_, V> {}

pub struct IterMut<'a, V>(core::slice::IterMut<'a, (Key, V)>);

impl<'a, V> Iterator for IterMut<'a, V> {
    type Item = (&'a Key, &'a mut V);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (&*k, v))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<V> DoubleEndedIterator for IterMut<'_, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.0.next_back().map(|(k, v)| (&*k, v))
    }
}

impl<V> ExactSizeIterator for IterMut<'_, V> {}

pub enum Entry<'a, V> {
    Occupied(OccupiedEntry<'a, V>),
    Vacant(VacantEntry<'a, V>),
}

pub struct OccupiedEntry<'a, V> {
    map: &'a mut RecordMap<V>,
    at: usize,
}

pub struct VacantEntry<'a, V> {
    map: &'a mut RecordMap<V>,
    key: Key,
}

impl<'a, V> Entry<'a, V> {
    pub fn key(&self) -> &Key {
        match self {
            Entry::Occupied(e) => e.key(),
            Entry::Vacant(e) => e.key(),
        }
    }

    pub fn or_insert(self, default: V) -> &'a mut V {
        match self {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(default),
        }
    }

    pub fn or_insert_with(self, default: impl FnOnce() -> V) -> &'a mut V {
        match self {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(default()),
        }
    }

    pub fn or_default(self) -> &'a mut V
    where
        V: Default,
    {
        self.or_insert_with(V::default)
    }

    pub fn and_modify(mut self, modify: impl FnOnce(&mut V)) -> Self {
        if let Entry::Occupied(e) = &mut self {
            modify(e.get_mut());
        }
        self
    }

    pub fn insert_entry(self, value: V) -> OccupiedEntry<'a, V> {
        match self {
            Entry::Occupied(mut e) => {
                e.insert(value);
                e
            }
            Entry::Vacant(e) => {
                let at = e.map.push_new(e.key, value);
                OccupiedEntry { map: e.map, at }
            }
        }
    }
}

impl<'a, V> OccupiedEntry<'a, V> {
    pub fn key(&self) -> &Key {
        &self.map.entries[self.at].0
    }
    pub fn index(&self) -> usize {
        self.at
    }
    pub fn get(&self) -> &V {
        &self.map.entries[self.at].1
    }
    pub fn get_mut(&mut self) -> &mut V {
        &mut self.map.entries[self.at].1
    }
    pub fn into_mut(self) -> &'a mut V {
        &mut self.map.entries[self.at].1
    }
    pub fn insert(&mut self, value: V) -> V {
        core::mem::replace(&mut self.map.entries[self.at].1, value)
    }
    pub fn shift_remove(self) -> V {
        let (_, value) = self.map.entries.remove(self.at);
        self.map.rebuild_index();
        value
    }
    pub fn swap_remove(self) -> V {
        let (_, value) = self.map.entries.swap_remove(self.at);
        self.map.rebuild_index();
        value
    }
}

impl<'a, V> VacantEntry<'a, V> {
    pub fn key(&self) -> &Key {
        &self.key
    }
    pub fn into_key(self) -> Key {
        self.key
    }
    pub fn insert(self, value: V) -> &'a mut V {
        let at = self.map.push_new(self.key, value);
        &mut self.map.entries[at].1
    }
}

impl<V: PartialEq> PartialEq for RecordMap<V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().all(|(k, v)| other.get(k.as_str()) == Some(v))
    }
}

impl<V: Eq> Eq for RecordMap<V> {}

impl<V: fmt::Debug> fmt::Debug for RecordMap<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<Q, V> Index<&Q> for RecordMap<V>
where
    Q: ?Sized + Hash + Eq,
    Key: Borrow<Q>,
{
    type Output = V;
    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("RecordMap: key not found")
    }
}

impl<Q, V> IndexMut<&Q> for RecordMap<V>
where
    Q: ?Sized + Hash + Eq,
    Key: Borrow<Q>,
{
    fn index_mut(&mut self, key: &Q) -> &mut V {
        self.get_mut(key).expect("RecordMap: key not found")
    }
}

impl<V> Extend<(Key, V)> for RecordMap<V> {
    fn extend<I: IntoIterator<Item = (Key, V)>>(&mut self, iter: I) {
        let iter = iter.into_iter();
        self.entries.reserve(iter.size_hint().0);
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl<'a, V: Clone> Extend<(&'a Key, &'a V)> for RecordMap<V> {
    fn extend<I: IntoIterator<Item = (&'a Key, &'a V)>>(&mut self, iter: I) {
        self.extend(iter.into_iter().map(|(k, v)| (k.clone(), v.clone())));
    }
}

impl<V> FromIterator<(Key, V)> for RecordMap<V> {
    fn from_iter<I: IntoIterator<Item = (Key, V)>>(iter: I) -> Self {
        let mut map = RecordMap::new();
        map.extend(iter);
        map
    }
}

impl<V, const N: usize> From<[(Key, V); N]> for RecordMap<V> {
    fn from(items: [(Key, V); N]) -> Self {
        items.into_iter().collect()
    }
}

impl<V> IntoIterator for RecordMap<V> {
    type Item = (Key, V);
    type IntoIter = std::vec::IntoIter<(Key, V)>;
    fn into_iter(self) -> Self::IntoIter {
        self.entries.into_iter()
    }
}

impl<'a, V> IntoIterator for &'a RecordMap<V> {
    type Item = (&'a Key, &'a V);
    type IntoIter = Iter<'a, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a, V> IntoIterator for &'a mut RecordMap<V> {
    type Item = (&'a Key, &'a mut V);
    type IntoIter = IterMut<'a, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<V: serde::Serialize> serde::Serialize for RecordMap<V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter())
    }
}

impl<'de, V: serde::Deserialize<'de>> serde::Deserialize<'de> for RecordMap<V> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields<V>(core::marker::PhantomData<V>);
        impl<'de, V: serde::Deserialize<'de>> serde::de::Visitor<'de> for Fields<V> {
            type Value = RecordMap<V>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a record")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<RecordMap<V>, A::Error> {
                let mut map = RecordMap::with_capacity(access.size_hint().unwrap_or(0).min(4096));
                while let Some((k, v)) = access.next_entry::<Key, V>()? {
                    map.insert(k, v);
                }
                Ok(map)
            }
        }
        deserializer.deserialize_map(Fields(core::marker::PhantomData))
    }
}

impl<V> Default for RecordMap<V> {
    fn default() -> Self {
        RecordMap::new()
    }
}

/// The fields of a kernel record value.
pub type ValueMap = RecordMap<Value>;
