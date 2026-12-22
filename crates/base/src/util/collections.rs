//! The insertion-ordered map every record type uses, on foldhash: order, not hashing, is the contract.

pub type IndexMap<K, V> = indexmap::IndexMap<K, V, foldhash::fast::RandomState>;

#[cfg(feature = "std")]
pub type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;

#[cfg(feature = "std")]
pub type HashSet<K> = std::collections::HashSet<K, foldhash::fast::RandomState>;
