//! Entity source abstraction for the runtime kernel.
//!
//! An `EntitySource` hides the difference between a client-side in-memory cache
//! and a server-side persistence adapter so the kernel can read and write entity
//! data without knowing which environment it is running in.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::row_query::{
    apply_write, touched_ids, CreateIds, QueryRun, RowIdPage, RowPage, RowTable, RowWriteBatch,
    RowWriteFailureMode, RowWriteOp, RowWriteOutcome, ScanControl,
};
use orbital_core_base::row_set::{row_field, RowCompareOp, RowPredicate, RowQuery};
use orbital_core_base::schema::types::EntityIndex;
use orbital_core_base::value::Value;
use orbital_core_base::intern::KeyVocabulary;
use orbital_core_base::sync::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// What a store answers to a pushed-down row query.
#[derive(Debug, Clone, PartialEq)]
pub enum QueryAnswer<T> {
    /// The store ran the query.
    Rows(T),
    /// The store cannot carry this query, so the kernel reads rows instead. The reason is the word the std
    /// row-store drivers answer in `STORE_UNSUPPORTED`: the store's status word or the planner's decline word.
    Declined(String),
    /// The store tried and failed.
    Failed(String),
}

/// The decline reason of a store that pushes no query down.
pub const NO_QUERY_PUSHDOWN: &str = "the store pushes no query down";

impl<T> QueryAnswer<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> QueryAnswer<U> {
        match self {
            QueryAnswer::Rows(rows) => QueryAnswer::Rows(f(rows)),
            QueryAnswer::Declined(reason) => QueryAnswer::Declined(reason),
            QueryAnswer::Failed(message) => QueryAnswer::Failed(message),
        }
    }

    /// The rows. Panics on a decline or a failure; for tests that expect the store to run the query.
    pub fn unwrap_rows(self) -> T {
        match self {
            QueryAnswer::Rows(rows) => rows,
            QueryAnswer::Declined(reason) => panic!("the query was declined: {reason}"),
            QueryAnswer::Failed(message) => panic!("the query failed: {message}"),
        }
    }

    /// The failure message. Panics on rows or a decline; for tests that expect a failure.
    pub fn unwrap_failure(self) -> String {
        match self {
            QueryAnswer::Failed(message) => message,
            QueryAnswer::Rows(_) => panic!("the query ran, expected a failure"),
            QueryAnswer::Declined(reason) => panic!("the query was declined: {reason}"),
        }
    }

    /// The decline reason. Panics on rows or a failure; for tests that expect a decline.
    pub fn unwrap_declined(self) -> String {
        match self {
            QueryAnswer::Declined(reason) => reason,
            QueryAnswer::Rows(_) => panic!("the query ran, expected a decline"),
            QueryAnswer::Failed(message) => panic!("the query failed: {message}"),
        }
    }
}

impl<T> From<Result<T, String>> for QueryAnswer<T> {
    fn from(run: Result<T, String>) -> Self {
        match run {
            Ok(rows) => QueryAnswer::Rows(rows),
            Err(message) => QueryAnswer::Failed(message),
        }
    }
}

/// Abstract source for entity data. Rows travel as `Arc<Value>`, so a read hands out a pointer, not a copy.
pub trait EntitySource: Send + Sync {
    /// Whether this source holds the rows it is asked for; `false` for a source standing for a host that answers every
    /// row ask itself ([`crate::resumable::HostAnswered`]).
    fn holds_rows(&self) -> bool {
        true
    }

    /// Whether an `Err` this source just gave is "no answer yet": the step asking is waiting on the host. `false` for a
    /// source that answers in place.
    fn awaiting(&self) -> bool {
        false
    }

    /// Read an entity by type and ID.
    fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String>;

    /// The row, or `None` when no such row exists. A store that tracks absence says so here; the default
    /// reads the row and takes `Ok(Null)` as absent, so an `Err` stays a failure rather than a miss.
    fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
        let row = self.read(entity_type, id)?;
        Ok(if row.is_null() { None } else { Some(row) })
    }

    /// Write entity data, creating or updating as needed.
    fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String>;

    /// Create a new entity.
    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String>;

    /// Delete an entity.
    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String>;

    /// Clear all stored entities.
    fn clear(&self);

    /// Count stored entities across all types; a store that cannot count says why.
    fn count(&self) -> Result<usize, String>;

    /// Count the rows this store holds in this process into `held` (EXEC-COST-2); a store whose rows live
    /// elsewhere holds none here.
    fn held(&self, _held: &mut orbital_core_base::held::HeldBytes) {}

    /// List all entities of a given type (empty vec if none).
    fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String>;

    /// At most `limit` rows of `entity_type`, in the store's own order. The default stops a [`Self::scan`] at `limit`; a source that
    /// answers through a host asks it for no more than `limit` rows.
    fn list_limited(&self, entity_type: &str, limit: usize) -> Result<Vec<Arc<Value>>, String> {
        let mut rows = Vec::new();
        if limit == 0 {
            return Ok(rows);
        }
        self.scan(entity_type, &mut |row| {
            rows.push(Arc::clone(row));
            if rows.len() >= limit {
                ScanControl::Stop
            } else {
                ScanControl::Continue
            }
        })?;
        Ok(rows)
    }

    /// Offer each row of `entity_type` to `visit` until it says stop. The default lists the table and
    /// wraps each row; a store that holds `Arc` rows overrides it and hands out pointers.
    fn scan(
        &self,
        entity_type: &str,
        visit: &mut dyn FnMut(&Arc<Value>) -> ScanControl,
    ) -> Result<(), String> {
        for row in self.list(entity_type)? {
            if visit(&row) == ScanControl::Stop {
                break;
            }
        }
        Ok(())
    }

    /// The page of rows matching `query.policy AND query.filter`, ordered and windowed. The default runs the
    /// query over [`Self::scan`]; a store with a native query overrides it. A source that cannot answer declines with its reason.
    fn query_page(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowPage> {
        let mut run = QueryRun::new(query);
        if let Err(e) = self.scan(entity_type, &mut |row| run.visit(row)) {
            return QueryAnswer::Failed(e);
        }
        run.finish().into()
    }

    /// The ids of the page `query_page` would return, no row cloned.
    fn query_ids(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowIdPage> {
        let mut run = QueryRun::new(query);
        if let Err(e) = self.scan(entity_type, &mut |row| run.visit(row)) {
            return QueryAnswer::Failed(e);
        }
        run.finish_ids().into()
    }

    /// One conditional write (the row is tested and written in one step). `None` = not supported here.
    fn write_where(&self, _op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
        None
    }

    /// A batch of conditional writes: `atomic` all-or-nothing, `stop` ending at the first failure. `None` = not
    /// supported here; nothing was written.
    fn write_batch(&self, _batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        None
    }

    /// Bind `entity_type` to its `persistent:` collection. Entities bound to one
    /// collection are one table (JS `MockPersistenceAdapter`, the TS shell); a
    /// source that already keys its storage by collection ignores this.
    fn bind_collection(&self, _entity_type: &str, _collection: &str) {}

    /// Declare the access paths of `entity_type`'s rows (`@index`). A path changes a query's cost, never its
    /// result; a source with no use for them ignores the call.
    fn declare_indexes(&self, _entity_type: &str, _indexes: &[EntityIndex]) {}

    /// The stores this source holds rows in (a bound collection, else an entity name); a remote store does not
    /// enumerate its collections and answers none.
    fn entity_types(&self) -> Vec<String> {
        Vec::new()
    }
}

/// In-memory entity cache used by the client runtime.
#[derive(Debug, Default)]
pub struct InMemoryEntityCache {
    /// Rows per entity in insertion order, as the JS store's `Map`. Each table has its own lock; the outer
    /// lock is held only to find, add or remove a table.
    data: RwLock<HashMap<String, Table>>,
    /// Mints ids for id-less creates, one counter across entity types (JS `InMemoryPersistence`).
    id_counter: std::sync::atomic::AtomicUsize,
    /// Entity name -> its bound collection: the store key it reads and writes.
    collections: RwLock<HashMap<String, String>>,
    /// A create naming a taken id fails (JS `MockPersistenceAdapter`, the database drivers) instead of merging.
    refuse_duplicate_ids: bool,
    /// The declared access paths per store key. Always locked after `data`.
    indexes: RwLock<HashMap<String, StoreIndexes>>,
    /// Rows offered to a query so far.
    visited: std::sync::atomic::AtomicUsize,
    /// The field names its rows share.
    vocabulary: Mutex<KeyVocabulary>,
}

type Table = Arc<RwLock<RowTable>>;

/// The position of `key`'s table among a batch's sorted `keys`.
fn slot(keys: &[String], key: &str) -> Option<usize> {
    keys.binary_search_by(|k| k.as_str().cmp(key)).ok()
}

/// The rows of an [`InMemoryEntityCache`] at a point in time.
#[derive(Debug)]
pub(crate) struct RowsCopy {
    tables: Vec<(String, RowTable)>,
    next_id: usize,
}

impl RowsCopy {
    pub(crate) fn held(&self, held: &mut orbital_core_base::held::HeldBytes) {
        for (key, table) in &self.tables {
            held.raw(key.capacity() as u64);
            held.raw((table.capacity() * core::mem::size_of::<(String, Arc<Value>)>()) as u64);
            for (id, row) in table {
                held.raw(id.capacity() as u64);
                held.shared_value(row);
            }
        }
    }
}

/// One index key component: a scalar the equality comparison can match (`same_value`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum IndexKey {
    Text(String),
    Flag(bool),
    Number(u64),
    Whole(i64),
}

fn index_key(value: &Value) -> Option<IndexKey> {
    match value {
        Value::String(s) => Some(IndexKey::Text(s.clone().into_inner())),
        Value::Bool(b) => Some(IndexKey::Flag(*b)),
        Value::Int(i) => Some(IndexKey::Whole(*i)),
        Value::Number(n) if !n.is_nan() => {
            if n.fract() == 0.0 && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(n) {
                return Some(IndexKey::Whole(*n as i64));
            }
            Some(IndexKey::Number(f64::to_bits(*n)))
        }
        _ => None,
    }
}

/// The access paths of one store: for each declared path and each prefix length of its fields, the ids of the
/// rows by their values on that prefix. A row whose value on a field is not a matchable scalar is on no
/// entry from that field on, so an equality lookup never needs it.
#[derive(Debug, Default)]
struct StoreIndexes {
    paths: Vec<Vec<String>>,
    levels: Vec<Vec<HashMap<Vec<IndexKey>, HashSet<String>>>>,
}

impl StoreIndexes {
    fn new(declared: &[EntityIndex]) -> Self {
        let mut paths: Vec<Vec<String>> = Vec::new();
        for index in declared.iter().filter(|i| !i.fields.is_empty()) {
            if !paths.contains(&index.fields) {
                paths.push(index.fields.clone());
            }
        }
        let levels = paths.iter().map(|p| vec![HashMap::new(); p.len()]).collect();
        Self { paths, levels }
    }

    fn prefixes(path: &[String], row: &Value) -> Vec<Vec<IndexKey>> {
        let mut key: Vec<IndexKey> = Vec::new();
        let mut out = Vec::new();
        for field in path {
            match row_field(row, field).as_deref().and_then(index_key) {
                Some(k) => key.push(k),
                None => break,
            }
            out.push(key.clone());
        }
        out
    }

    fn add(&mut self, id: &str, row: &Value) {
        for (path, levels) in self.paths.iter().zip(self.levels.iter_mut()) {
            for (prefix, level) in Self::prefixes(path, row).into_iter().zip(levels.iter_mut()) {
                level.entry(prefix).or_default().insert(id.to_string());
            }
        }
    }

    fn remove(&mut self, id: &str, row: &Value) {
        for (path, levels) in self.paths.iter().zip(self.levels.iter_mut()) {
            for (prefix, level) in Self::prefixes(path, row).into_iter().zip(levels.iter_mut()) {
                if let Some(ids) = level.get_mut(&prefix) {
                    ids.remove(id);
                    if ids.is_empty() {
                        level.remove(&prefix);
                    }
                }
            }
        }
    }

    fn clear(&mut self) {
        for level in self.levels.iter_mut().flatten() {
            level.clear();
        }
    }

    /// The smallest set of ids that holds every row `query` can admit, from an equality its policy or filter
    /// requires on the leading fields of a path; `None` when no path is covered.
    fn candidates(&self, query: &RowQuery) -> Option<Vec<String>> {
        let mut required: Vec<(&str, &Value)> = Vec::new();
        for predicate in [&query.policy, &query.filter].into_iter().flatten() {
            required_equalities(predicate, &mut required);
        }
        let mut best: Option<Vec<String>> = None;
        for (path, levels) in self.paths.iter().zip(&self.levels) {
            let mut key: Vec<IndexKey> = Vec::new();
            for field in path {
                let Some(k) = required
                    .iter()
                    .find(|(f, _)| *f == field.as_str())
                    .and_then(|(_, v)| index_key(v))
                else {
                    break;
                };
                key.push(k);
            }
            if key.is_empty() {
                continue;
            }
            let ids: Vec<String> = levels[key.len() - 1]
                .get(&key)
                .map(|ids| ids.iter().cloned().collect())
                .unwrap_or_default();
            if best.as_ref().is_none_or(|b| ids.len() < b.len()) {
                best = Some(ids);
            }
        }
        best
    }
}

/// The `field == constant` comparisons every admitted row must satisfy: the predicate itself, or a conjunct of it.
fn required_equalities<'p>(predicate: &'p RowPredicate, out: &mut Vec<(&'p str, &'p Value)>) {
    match predicate {
        RowPredicate::Compare { field, op: RowCompareOp::Eq, value } if !value.is_null() => {
            out.push((field.as_str(), value));
        }
        RowPredicate::All { of } => {
            for p in of {
                required_equalities(p, out);
            }
        }
        _ => {}
    }
}

impl InMemoryEntityCache {
    /// Create a new empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// The server's mock store: a create naming a taken id fails, as `MockPersistenceAdapter` and the database
    /// drivers refuse it.
    pub fn refusing_duplicate_ids() -> Self {
        Self {
            refuse_duplicate_ids: true,
            ..Self::default()
        }
    }

    /// A copy of every table's rows (pointer copies of the rows themselves) and the id counter, for [`Self::restore_rows`].
    pub(crate) fn copy_rows(&self) -> RowsCopy {
        let tables = self.data.read().iter().map(|(key, table)| (key.clone(), table.read().clone())).collect();
        RowsCopy { tables, next_id: self.id_counter.load(std::sync::atomic::Ordering::SeqCst) }
    }

    /// Put the rows back exactly as `copy` holds them: a table the copy lacks is emptied, the declared indexes are rebuilt.
    pub(crate) fn restore_rows(&self, copy: &RowsCopy) {
        let existing: Vec<(String, Table)> = self.data.read().iter().map(|(key, table)| (key.clone(), table.clone())).collect();
        for (key, table) in &existing {
            match copy.tables.iter().find(|(held, _)| held == key) {
                Some((_, rows)) => *table.write() = rows.clone(),
                None => table.write().clear(),
            }
        }
        for (key, rows) in &copy.tables {
            if !existing.iter().any(|(held, _)| held == key) {
                *self.table_or_create(key).write() = rows.clone();
            }
        }
        self.id_counter.store(copy.next_id, std::sync::atomic::Ordering::SeqCst);
        let tables: HashMap<String, Table> = self.data.read().clone();
        for (key, store) in self.indexes.write().iter_mut() {
            store.clear();
            if let Some(table) = tables.get(key) {
                for (id, row) in table.read().iter() {
                    store.add(id, row);
                }
            }
        }
    }

    /// The store an entity's rows live in: its bound collection, else its name.
    fn store_key(&self, entity_type: &str) -> String {
        self.collections
            .read()
            .get(entity_type)
            .cloned()
            .unwrap_or_else(|| entity_type.to_string())
    }

    fn table(&self, key: &str) -> Option<Table> {
        self.data.read().get(key).cloned()
    }

    fn table_or_create(&self, key: &str) -> Table {
        if let Some(table) = self.table(key) {
            return table;
        }
        self.data.write().entry(key.to_string()).or_default().clone()
    }

    fn tables(&self) -> Vec<Table> {
        self.data.read().values().cloned().collect()
    }

    pub(crate) fn next_id(&self, entity_type: &str) -> String {
        let n = self
            .id_counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        format!("{}-{n}", self.store_key(entity_type))
    }

    /// A minted id no row of the entity's store holds: a mock seed names its rows in the same `<store>-<n>` form.
    fn free_id(&self, entity_type: &str) -> String {
        let key = self.store_key(entity_type);
        let table = self.table(&key);
        loop {
            let id = self.next_id(entity_type);
            if !table.as_ref().is_some_and(|table| table.read().contains_key(&id)) {
                return id;
            }
        }
    }

    /// Move a row between the index entries of `key`: out of `before`'s, into `after`'s.
    fn reindex(&self, key: &str, id: &str, before: Option<&Arc<Value>>, after: Option<&Arc<Value>>) {
        if matches!((before, after), (Some(b), Some(a)) if Arc::ptr_eq(b, a)) {
            return;
        }
        if let Some(store) = self.indexes.write().get_mut(key) {
            if let Some(before) = before {
                store.remove(id, before);
            }
            if let Some(after) = after {
                store.add(id, after);
            }
        }
    }

    /// Offer `visit` the rows `query` can admit: those a declared path names for it, else every row. The query
    /// still tests each one, so an index narrows the scan and nothing else.
    fn offer_candidates(
        &self,
        entity_type: &str,
        query: &RowQuery,
        visit: &mut dyn FnMut(&Arc<Value>) -> ScanControl,
    ) -> Result<(), String> {
        if self.indexes.read().is_empty() {
            return self.scan(entity_type, visit);
        }
        let narrowed: Option<Vec<Arc<Value>>> = {
            let collections = self.collections.read();
            let key: &str = collections.get(entity_type).map_or(entity_type, String::as_str);
            let table = self.table(key);
            let table = table.as_ref().map(|t| t.read());
            let indexes = self.indexes.read();
            indexes.get(key).and_then(|store| store.candidates(query)).map(|ids| {
                ids.iter()
                    .filter_map(|id| table.as_ref().and_then(|table| table.get(id)).cloned())
                    .collect()
            })
        };
        let Some(rows) = narrowed else {
            return self.scan(entity_type, visit);
        };
        let mut offered = 0;
        for row in &rows {
            offered += 1;
            if visit(row) == ScanControl::Stop {
                break;
            }
        }
        self.visited.fetch_add(offered, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// How many rows queries have been offered so far (a scan counts every row it hands out).
    pub fn rows_visited(&self) -> usize {
        self.visited.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn indexed(&self, key: &str) -> bool {
        self.indexes.read().contains_key(key)
    }

    /// Apply `ops` under the write locks of the tables they touch, taken in name order; `atomic` restores those
    /// tables on a failure. The index entries of every row the batch touched are brought to the rows' final state.
    fn apply_batch(&self, batch: &RowWriteBatch) -> Vec<RowWriteOutcome> {
        let op_keys: Vec<String> = batch.ops.iter().map(|op| self.store_key(op.entity_type())).collect();
        let mut keys = op_keys.clone();
        keys.sort();
        keys.dedup();
        let mut created: Vec<String> = Vec::new();
        let tables: Vec<Table> = keys
            .iter()
            .map(|key| match self.table(key) {
                Some(table) => table,
                None => {
                    created.push(key.clone());
                    self.table_or_create(key)
                }
            })
            .collect();
        let (outcomes, remove) = {
            let mut guards: Vec<_> = tables.iter().map(|table| table.write()).collect();
            let mut refs: Vec<&mut RowTable> = guards.iter_mut().map(|guard| &mut **guard).collect();
            self.apply_batch_locked(&mut refs, &keys, &op_keys, &created, batch)
        };
        drop(tables);
        if !remove.is_empty() {
            let mut data = self.data.write();
            for key in remove {
                if data.get(&key).is_some_and(|table| Arc::strong_count(table) == 1) {
                    data.remove(&key);
                }
            }
        }
        outcomes
    }

    fn apply_batch_locked(
        &self,
        refs: &mut [&mut RowTable],
        keys: &[String],
        op_keys: &[String],
        created: &[String],
        batch: &RowWriteBatch,
    ) -> (Vec<RowWriteOutcome>, Vec<String>) {
        let indexing = !self.indexes.read().is_empty();
        let mut before: Vec<(String, usize, String, Option<Arc<Value>>)> = Vec::new();
        if indexing {
            for (op, key) in batch.ops.iter().zip(op_keys) {
                let Some(at) = slot(keys, key).filter(|_| self.indexed(key)) else {
                    continue;
                };
                for id in touched_ids(op) {
                    if !before.iter().any(|(k, _, i, _)| k == key && *i == id) {
                        let row = refs[at].get(&id).cloned();
                        before.push((key.clone(), at, id, row));
                    }
                }
            }
        }
        let (outcomes, remove) = self.apply_ops(refs, keys, op_keys, created, batch);
        if !indexing || !op_keys.iter().any(|key| self.indexed(key)) {
            return (outcomes, remove);
        }
        for (key, outcome) in op_keys.iter().zip(&outcomes) {
            if let (RowWriteOutcome::Created { row }, Some(at)) = (outcome, slot(keys, key)) {
                if let Some(id) = row.get_path("id").as_deref().and_then(|v| v.as_str()) {
                    if !before.iter().any(|(k, _, i, _)| k == key && i.as_str() == id) {
                        before.push((key.clone(), at, id.to_string(), None));
                    }
                }
            }
        }
        for (key, at, id, was) in &before {
            let now = refs[*at].get(id).cloned();
            self.reindex(key, id, was.as_ref(), now.as_ref());
        }
        (outcomes, remove)
    }

    fn apply_ops(
        &self,
        refs: &mut [&mut RowTable],
        keys: &[String],
        op_keys: &[String],
        created: &[String],
        batch: &RowWriteBatch,
    ) -> (Vec<RowWriteOutcome>, Vec<String>) {
        let snapshot: Option<Vec<RowTable>> = (batch.on_failure == RowWriteFailureMode::Atomic && batch.ops.len() > 1)
            .then(|| refs.iter().map(|table| (**table).clone()).collect());
        let mut seen = vec![false; keys.len()];
        let mut outcomes: Vec<RowWriteOutcome> = Vec::with_capacity(batch.ops.len());
        let mut remove: Vec<String> = Vec::new();
        for (op, key) in batch.ops.iter().zip(op_keys) {
            let entity = op.entity_type().to_string();
            let mut first = false;
            let outcome = match slot(keys, key) {
                Some(at) => {
                    first = !core::mem::replace(&mut seen[at], true);
                    let mut mint = || self.next_id(&entity);
                    apply_write(&mut *refs[at], op, &mut CreateIds::Mint(&mut mint), &mut self.vocabulary.lock())
                }
                None => RowWriteOutcome::Failed { message: format!("the batch holds no table for entity key '{key}'") },
            };
            let applied = outcome.applied();
            if !applied && first && created.contains(key) {
                remove.push(key.clone());
            }
            outcomes.push(outcome);
            if !applied {
                if batch.on_failure == RowWriteFailureMode::Atomic {
                    if let Some(snapshot) = snapshot {
                        for (table, saved) in refs.iter_mut().zip(snapshot) {
                            **table = saved;
                        }
                        remove = created.to_vec();
                    }
                    let failing = outcomes.pop().unwrap_or(RowWriteOutcome::RolledBack);
                    let mut undone: Vec<RowWriteOutcome> = outcomes
                        .iter()
                        .map(|_| RowWriteOutcome::RolledBack)
                        .collect();
                    undone.push(failing);
                    return (undone, remove);
                }
                break;
            }
        }
        (outcomes, remove)
    }
}

impl EntitySource for InMemoryEntityCache {
    fn read(&self, entity_type: &str, id: &str) -> Result<Arc<Value>, String> {
        self.table(&self.store_key(entity_type))
            .and_then(|type_cache| type_cache.read().get(id).cloned())
            .ok_or_else(|| format!("Entity not found in cache: {}:{}", entity_type, id))
    }

    fn find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
        Ok(self
            .table(&self.store_key(entity_type))
            .and_then(|type_cache| type_cache.read().get(id).cloned()))
    }

    fn write(&self, entity_type: &str, id: &str, data: &Value) -> Result<Value, String> {
        let key = self.store_key(entity_type);
        let index_key = (!self.indexes.read().is_empty()).then(|| key.clone());
        let mut incoming = data.clone();
        if let Some(obj) = incoming.as_object_mut() {
            obj.insert("id".into(), Value::string(id.to_string()));
        }
        let incoming = self.vocabulary.lock().row(incoming);
        let table = self.table_or_create(&key);
        let mut type_cache = table.write();

        // Read-modify-write: merge `data` into the EXISTING record so a partial write
        // (a `set` of one field, a `persist` of a slice, a re-fetch of a projection)
        // can never drop untouched fields. A full replace here was the root cause of
        // `@entity.<untouched-field>` reverting to a literal token on the next render
        // (e.g. board `current*` / tabs `activeTab`). Incoming wins on conflict; the
        // canonical `id` is stamped last. With no existing record — or a non-object on
        // either side — this degrades to a plain insert (first write / scalar entity).
        let record = match (type_cache.get(id).map(|row| &**row), &incoming) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                let mut obj = existing.clone();
                for (k, v) in incoming {
                    obj.insert(k.clone(), v.clone());
                }
                Value::Object(obj)
            }
            _ => incoming.clone(),
        };
        let row = Arc::new(record.clone());
        let was = type_cache.insert(id.to_string(), row.clone());
        if let Some(key) = index_key {
            self.reindex(&key, id, was.as_ref(), Some(&row));
        }
        Ok(record)
    }

    fn create(&self, entity_type: &str, data: &Value) -> Result<Value, String> {
        let id = data
            .as_object()
            .and_then(|obj| obj.get("id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| self.free_id(entity_type));
        let data = match data {
            Value::Object(obj) if !obj.contains_key("id") => {
                let mut obj = obj.clone();
                obj.insert("id".into(), Value::string(id.clone()));
                Value::Object(obj)
            }
            other => other.clone(),
        };
        let data = &data;
        let field_count = data.as_object().map(|o| o.len()).unwrap_or(0);
        tracing::debug!(target: orbital_core_base::logging::ns::SERVER_DATA, entity = %entity_type, id = %id, fields = field_count, "data:create");
        if !self.refuse_duplicate_ids {
            return self.write(entity_type, &id, data);
        }
        let key = self.store_key(entity_type);
        let index_key = (!self.indexes.read().is_empty()).then(|| key.clone());
        let mut record = data.clone();
        if let Some(obj) = record.as_object_mut() {
            obj.insert("id".into(), Value::string(id.clone()));
        }
        let record = self.vocabulary.lock().row(record);
        let table = self.table_or_create(&key);
        let mut table = table.write();
        if table.contains_key(&id) {
            return Err(format!("Entity {entity_type} with id {id} already exists"));
        }
        let row = Arc::new(record.clone());
        match index_key {
            Some(key) => {
                table.insert(id.clone(), row.clone());
                self.reindex(&key, &id, None, Some(&row));
            }
            None => {
                table.insert(id, row);
            }
        }
        Ok(record)
    }

    fn delete(&self, entity_type: &str, id: &str) -> Result<(), String> {
        let key = self.store_key(entity_type);
        let table = self.table(&key);
        if let Some(removed) = table.and_then(|type_cache| type_cache.write().shift_remove(id)) {
            self.reindex(&key, id, Some(&removed), None);
        }
        Ok(())
    }

    fn clear(&self) {
        let mut data = self.data.write();
        data.clear();
        for store in self.indexes.write().values_mut() {
            store.clear();
        }
    }

    fn declare_indexes(&self, entity_type: &str, indexes: &[EntityIndex]) {
        let key = self.store_key(entity_type);
        let table = self.table(&key);
        let rows = table.as_ref().map(|t| t.read());
        let mut store = StoreIndexes::new(indexes);
        for (id, row) in rows.iter().flat_map(|rows| rows.iter()) {
            store.add(id, row);
        }
        self.indexes.write().insert(key, store);
    }

    fn count(&self) -> Result<usize, String> {
        Ok(self.tables().iter().map(|type_cache| type_cache.read().len()).sum())
    }

    fn held(&self, held: &mut orbital_core_base::held::HeldBytes) {
        for table in self.tables() {
            let table = table.read();
            held.raw((table.capacity() * core::mem::size_of::<(String, Arc<Value>)>()) as u64);
            for (id, row) in table.iter() {
                held.raw(id.capacity() as u64);
                held.shared_value(row);
            }
        }
    }

    fn list(&self, entity_type: &str) -> Result<Vec<Arc<Value>>, String> {
        let key = self.store_key(entity_type);
        let rows: Vec<Arc<Value>> = self
            .table(&key)
            .map(|type_cache| type_cache.read().values().cloned().collect())
            .unwrap_or_default();
        tracing::trace!(
            target: orbital_core_base::logging::ns::SERVER_DATA,
            entity = %entity_type,
            count = rows.len(),
            known_types = ?self.data.read().keys().collect::<Vec<_>>(),
            "data:list",
        );
        Ok(rows)
    }

    /// Pointer copies under the read lock; the lock is released before any predicate runs.
    fn scan(
        &self,
        entity_type: &str,
        visit: &mut dyn FnMut(&Arc<Value>) -> ScanControl,
    ) -> Result<(), String> {
        let rows: Vec<Arc<Value>> = self
            .table(&self.store_key(entity_type))
            .map(|type_cache| type_cache.read().values().cloned().collect())
            .unwrap_or_default();
        let mut offered = 0;
        for row in &rows {
            offered += 1;
            if visit(row) == ScanControl::Stop {
                break;
            }
        }
        self.visited.fetch_add(offered, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    fn query_page(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowPage> {
        let mut run = QueryRun::new(query);
        if let Err(e) = self.offer_candidates(entity_type, query, &mut |row| run.visit(row)) {
            return QueryAnswer::Failed(e);
        }
        run.finish().into()
    }

    fn query_ids(&self, entity_type: &str, query: &RowQuery) -> QueryAnswer<RowIdPage> {
        let mut run = QueryRun::new(query);
        if let Err(e) = self.offer_candidates(entity_type, query, &mut |row| run.visit(row)) {
            return QueryAnswer::Failed(e);
        }
        run.finish_ids().into()
    }

    fn write_where(&self, op: &RowWriteOp) -> Option<Result<RowWriteOutcome, String>> {
        let batch = RowWriteBatch {
            ops: vec![op.clone()],
            on_failure: RowWriteFailureMode::Stop,
        };
        Some(Ok(self
            .apply_batch(&batch)
            .pop()
            .unwrap_or(RowWriteOutcome::RolledBack)))
    }

    fn write_batch(&self, batch: &RowWriteBatch) -> Option<Result<Vec<RowWriteOutcome>, String>> {
        Some(Ok(self.apply_batch(batch)))
    }

    fn bind_collection(&self, entity_type: &str, collection: &str) {
        self.collections
            .write()
            .insert(entity_type.to_string(), collection.to_string());
    }

    fn entity_types(&self) -> Vec<String> {
        self.data.read().keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests;
