//! Interning of program strings and expression subtrees: while one program is read, equal text shares one
//! allocation, and so does every list or object whose children are the same shared nodes in the same order. The
//! table lives only for the outermost [`scope`] on the thread and is dropped with it, so nothing outlives the parse.

use crate::schema::sexpr::{SExpression, SObject};
use crate::value::{Shared, Value, ValueMap};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher};

/// Interning keys are pointers and content hashes read only within one parse, so a fast fixed hasher serves; equal keys
/// are still compared in full.
type Fast = foldhash::fast::FixedState;

struct Table {
    held: HashSet<Shared<String>, Fast>,
    nodes: HashMap<u64, Vec<SExpression>, Fast>,
    /// The allocation of every list and record `nodes` holds, so a held subtree is known without hashing it.
    held_nodes: HashSet<usize, Fast>,
    values: HashMap<u64, Value, Fast>,
    collided: HashMap<u64, Vec<Value>, Fast>,
    defs: HashMap<u64, SExpression, Fast>,
    value_defs: HashMap<u64, Value, Fast>,
    node_requests: usize,
    node_distinct: usize,
    requests: usize,
    request_bytes: usize,
    held_bytes: usize,
}

thread_local! {
    static TABLE: RefCell<Option<Table>> = const { RefCell::new(None) };
}

/// What the active scope has been asked for and what it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    pub requests: usize,
    pub distinct: usize,
    pub request_bytes: usize,
    pub distinct_bytes: usize,
    pub node_requests: usize,
    pub node_distinct: usize,
}

struct Reset(bool);

impl Drop for Reset {
    fn drop(&mut self) {
        if self.0 {
            TABLE.with(|table| table.borrow_mut().take());
        }
    }
}

/// Runs `read` with an interning table active; a nested call joins the table of the outermost one.
pub fn scope<R>(read: impl FnOnce() -> R) -> R {
    let opened = TABLE.with(|table| {
        let mut table = table.borrow_mut();
        if table.is_some() {
            false
        } else {
            *table = Some(Table {
                held: HashSet::default(),
                nodes: HashMap::default(),
                held_nodes: HashSet::default(),
                defs: HashMap::default(),
                value_defs: HashMap::default(),
                values: HashMap::default(),
                collided: HashMap::default(),
                node_requests: 0,
                node_distinct: 0,
                requests: 0,
                request_bytes: 0,
                held_bytes: 0,
            });
            true
        }
    });
    let _reset = Reset(opened);
    read()
}

/// The shared copy of `text`: the one already held when a scope is active and has it, else a new allocation
/// (held by the scope, if any).
pub fn shared(text: &str) -> Shared<String> {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) => {
            table.requests += 1;
            table.request_bytes += text.len();
            match table.held.get(text) {
                Some(found) => found.clone(),
                None => {
                    let fresh = Shared::new(text.to_owned());
                    table.held_bytes += text.len();
                    table.held.insert(fresh.clone());
                    fresh
                }
            }
        }
        None => Shared::new(text.to_owned()),
    })
}

/// [`shared`] for an owned string: reuses its buffer when it is the first of its text.
pub fn shared_owned(text: String) -> Shared<String> {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) => {
            table.requests += 1;
            table.request_bytes += text.len();
            match table.held.get(text.as_str()) {
                Some(found) => found.clone(),
                None => {
                    table.held_bytes += text.len();
                    let fresh = Shared::new(text);
                    table.held.insert(fresh.clone());
                    fresh
                }
            }
        }
        None => Shared::new(text),
    })
}

/// The active scope's counts (`None` outside a scope).
pub fn stats() -> Option<Stats> {
    TABLE.with(|table| {
        table.borrow().as_ref().map(|table| Stats {
            requests: table.requests,
            distinct: table.held.len(),
            request_bytes: table.request_bytes,
            distinct_bytes: table.held_bytes,
            node_requests: table.node_requests,
            node_distinct: table.node_distinct,
        })
    })
}

/// How many distinct strings the active scope holds (0 outside a scope).
pub fn held() -> usize {
    TABLE.with(|table| table.borrow().as_ref().map_or(0, |table| table.held.len()))
}

fn same(a: &SExpression, b: &SExpression) -> bool {
    match (a, b) {
        (SExpression::Null, SExpression::Null) => true,
        (SExpression::Bool(a), SExpression::Bool(b)) => a == b,
        (SExpression::Number(a), SExpression::Number(b)) => a.to_bits() == b.to_bits(),
        (SExpression::String(a), SExpression::String(b)) => Shared::ptr_eq(a, b),
        (SExpression::Array(a), SExpression::Array(b)) => Shared::ptr_eq(a, b),
        (SExpression::Object(a), SExpression::Object(b)) => Shared::ptr_eq(a, b),
        _ => false,
    }
}

fn hash_node(node: &SExpression, state: &mut impl Hasher) {
    match node {
        SExpression::Null => 0u8.hash(state),
        SExpression::Bool(b) => (1u8, *b).hash(state),
        SExpression::Number(n) => (2u8, n.to_bits()).hash(state),
        SExpression::String(text) => (3u8, &**text as *const String as usize).hash(state),
        SExpression::Array(items) => {
            (4u8, &**items as *const Vec<SExpression> as usize).hash(state)
        }
        SExpression::Object(fields) => (5u8, &**fields as *const SObject as usize).hash(state),
    }
}

fn hash_items<'a>(items: impl Iterator<Item = &'a SExpression>, seed: u8) -> u64 {
    let mut state = Fast::default().build_hasher();
    seed.hash(&mut state);
    for item in items {
        hash_node(item, &mut state);
    }
    state.finish()
}

fn same_fields(a: &SObject, b: &SObject) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|((ka, va), (kb, vb))| Shared::ptr_eq(ka, kb) && same(va, vb))
}

fn node_allocation(node: &SExpression) -> Option<usize> {
    match node {
        SExpression::Array(items) => Some(Shared::as_ptr(items) as usize),
        SExpression::Object(fields) => Some(Shared::as_ptr(fields) as usize),
        _ => None,
    }
}

/// `expr` with every string, list and record replaced by the one the active scope holds for that content, children
/// first, so equal subtrees built apart (an import's trait specialized for two importers) become one allocation. A
/// subtree the scope already holds is kept as it is; outside a scope nothing changes.
pub fn share(expr: &mut SExpression) {
    if TABLE.with(|table| table.borrow().is_some()) {
        share_node(expr);
    }
}

fn share_node(expr: &mut SExpression) {
    match expr {
        SExpression::String(text) => *text = held_text(text),
        SExpression::Array(items) => {
            if is_held(Shared::as_ptr(items) as usize) {
                return;
            }
            let mut children: Vec<SExpression> = items.iter().cloned().collect();
            children.iter_mut().for_each(share_node);
            *expr = list(children);
        }
        SExpression::Object(fields) => {
            if is_held(Shared::as_ptr(fields) as usize) {
                return;
            }
            let mut rebuilt = SObject::with_capacity(fields.len());
            for (key, value) in fields.iter() {
                let mut value = value.clone();
                share_node(&mut value);
                rebuilt.insert(held_text(key), value);
            }
            *expr = record(rebuilt);
        }
        _ => {}
    }
}

fn is_held(allocation: usize) -> bool {
    TABLE.with(|table| table.borrow().as_ref().is_some_and(|table| table.held_nodes.contains(&allocation)))
}

/// The scope's allocation of `text`, holding this one when the scope has none.
fn held_text(text: &Shared<String>) -> Shared<String> {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) => match table.held.get(text.as_str()) {
            Some(found) => found.clone(),
            None => {
                table.held_bytes += text.len();
                table.held.insert(text.clone());
                text.clone()
            }
        },
        None => text.clone(),
    })
}

/// The list `items` as the one shared node the active scope holds for that content, else a new node (held by the
/// scope, if any). Two nodes are one only when every child is the same shared node, so a merge is never partial.
pub fn list(items: Vec<SExpression>) -> SExpression {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) => {
            table.node_requests += 1;
            let key = hash_items(items.iter(), 4);
            let bucket = table.nodes.entry(key).or_default();
            let found = bucket.iter().find(|held| {
                matches!(held, SExpression::Array(known)
                    if known.len() == items.len() && known.iter().zip(items.iter()).all(|(a, b)| same(a, b)))
            });
            match found {
                Some(held) => held.clone(),
                None => {
                    let fresh = SExpression::array(items);
                    table.held_nodes.extend(node_allocation(&fresh));
                    let bucket = table.nodes.entry(key).or_default();
                    bucket.push(fresh.clone());
                    table.node_distinct += 1;
                    fresh
                }
            }
        }
        None => SExpression::array(items),
    })
}

/// [`list`] for an object: keys are compared in authored order, so field order stays part of the content.
pub fn record(fields: SObject) -> SExpression {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) => {
            table.node_requests += 1;
            let mut state = Fast::default().build_hasher();
            5u8.hash(&mut state);
            for (key, value) in fields.iter() {
                (&**key as *const String as usize).hash(&mut state);
                hash_node(value, &mut state);
            }
            let key = state.finish();
            let bucket = table.nodes.entry(key).or_default();
            let found = bucket.iter().find(
                |held| matches!(held, SExpression::Object(known) if same_fields(known, &fields)),
            );
            match found {
                Some(held) => held.clone(),
                None => {
                    let fresh = SExpression::object(fields);
                    table.held_nodes.extend(node_allocation(&fresh));
                    let bucket = table.nodes.entry(key).or_default();
                    bucket.push(fresh.clone());
                    table.node_distinct += 1;
                    fresh
                }
            }
        }
        None => SExpression::object(fields),
    })
}

fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => a.to_bits() == b.to_bits(),
        (Value::Int(a), Value::Int(b)) => a == b,
        (Value::Bytes(a), Value::Bytes(b)) => Shared::ptr_eq(a, b),
        (Value::String(a), Value::String(b)) => Shared::ptr_eq(a, b),
        (Value::Array(a), Value::Array(b)) => Shared::ptr_eq(a, b),
        (Value::Object(a), Value::Object(b)) => Shared::ptr_eq(a, b),
        _ => false,
    }
}

fn hash_value(node: &Value, state: &mut impl Hasher) {
    match node {
        Value::Null => 0u8.hash(state),
        Value::Bool(b) => (1u8, *b).hash(state),
        Value::Number(n) => (2u8, n.to_bits()).hash(state),
        Value::String(text) => (3u8, &**text as *const String as usize).hash(state),
        Value::Array(items) => (4u8, &**items as *const crate::array_data::ArrayData as usize).hash(state),
        Value::Object(fields) => (5u8, &**fields as *const ValueMap as usize).hash(state),
        Value::Lambda(l) => (6u8, std::sync::Arc::as_ptr(&l.body) as usize).hash(state),
        Value::Sealed(sealed) => (7u8, std::sync::Arc::as_ptr(sealed) as usize).hash(state),
        Value::Int(i) => (8u8, *i).hash(state),
        Value::Bytes(b) => (9u8, &**b as *const Vec<u8> as usize).hash(state),
        Value::Blob(blob) => (10u8, blob.id()).hash(state),
    }
}

fn mergeable(node: &Value) -> bool {
    !matches!(node, Value::Lambda(_) | Value::Sealed(_) | Value::Blob(_))
}

/// The node held for `hash` that `same` accepts, else `make()` held under it. The first node of a hash takes no list of
/// its own; only a second distinct node with the same hash does.
fn held_node<T>(table: &mut Table, hash: u64, data: T, same: impl Fn(&Value, &T) -> bool, make: impl FnOnce(T) -> Value) -> Value {
    match table.values.get(&hash) {
        Some(first) if same(first, &data) => return first.clone(),
        Some(_) => {
            if let Some(found) = table.collided.get(&hash).and_then(|held| held.iter().find(|node| same(node, &data))) {
                return found.clone();
            }
            let fresh = make(data);
            table.collided.entry(hash).or_default().push(fresh.clone());
            table.node_distinct += 1;
            fresh
        }
        None => {
            let fresh = make(data);
            table.values.insert(hash, fresh.clone());
            table.node_distinct += 1;
            fresh
        }
    }
}

/// The list `items` as the one shared value node the active scope holds for that content, else a new node (held by
/// the scope, if any). Two nodes are one only when every child is the same shared node.
pub fn value_list(items: Vec<Value>) -> Value {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) if items.iter().all(mergeable) => {
            table.node_requests += 1;
            let mut state = Fast::default().build_hasher();
            4u8.hash(&mut state);
            items.iter().for_each(|item| hash_value(item, &mut state));
            held_node(table, state.finish(), items, |held, items| {
                matches!(held, Value::Array(known)
                    if known.as_boxed().is_some_and(|known| known.len() == items.len() && known.iter().zip(items.iter()).all(|(a, b)| same_value(a, b))))
            }, Value::array)
        }
        _ => Value::array(items),
    })
}

/// [`value_list`] for an object: fields are compared in order, so field order stays part of the content.
pub fn value_record(fields: ValueMap) -> Value {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) if fields.values().all(mergeable) => {
            table.node_requests += 1;
            let mut state = Fast::default().build_hasher();
            5u8.hash(&mut state);
            for (key, value) in fields.iter() {
                key.hash(&mut state);
                hash_value(value, &mut state);
            }
            held_node(table, state.finish(), fields, |held, fields| {
                matches!(held, Value::Object(known)
                    if known.len() == fields.len()
                        && known.iter().zip(fields.iter()).all(|((ka, va), (kb, vb))| ka == kb && same_value(va, vb)))
            }, Value::object)
        }
        _ => Value::object(fields),
    })
}

/// The field names a store has met: a row it keeps shares one allocation per name with every other row, so a
/// stored row costs its values, not a copy of each field name.
#[derive(Debug, Default)]
pub struct KeyVocabulary {
    held: HashSet<Shared<String>>,
}

impl KeyVocabulary {
    /// The held copy of `key`, taking `key` itself when its text is new.
    pub fn key(&mut self, key: &Shared<String>) -> Shared<String> {
        match self.held.get(key.as_str()) {
            Some(held) => held.clone(),
            None => {
                self.held.insert(key.clone());
                key.clone()
            }
        }
    }

    /// `row` with each top-level field name replaced by the held copy; a row whose names are all held already is
    /// returned as it is.
    pub fn row(&mut self, row: Value) -> Value {
        let Value::Object(fields) = row else {
            return row;
        };
        let canonical: Vec<Shared<String>> = fields.keys().map(|k| self.key(k)).collect();
        if fields.keys().zip(&canonical).all(|(k, c)| Shared::ptr_eq(k, c)) {
            return Value::Object(fields);
        }
        let mut shared = ValueMap::with_capacity_and_hasher(fields.len(), Default::default());
        for (key, (_, value)) in canonical.into_iter().zip(fields.into_inner()) {
            shared.insert(key, value);
        }
        Value::object(shared)
    }

    /// How many distinct names are held.
    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

/// Records the subtree a document wrote as `$def` `id` (`def_refs`), for the references after it in the same document.
pub fn define(id: u64, node: SExpression) -> Result<(), String> {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) => {
            table.defs.insert(id, node);
            Ok(())
        }
        None => Err(format!("`$def` {id} read outside a document's interning scope")),
    })
}

/// The subtree a document defined as `$def` `id` earlier in it.
pub fn defined(id: u64) -> Result<SExpression, String> {
    TABLE.with(|table| {
        table
            .borrow()
            .as_ref()
            .and_then(|table| table.defs.get(&id).cloned())
            .ok_or_else(|| format!("`$def` {id} was never written before this reference"))
    })
}

/// [`define`] for a document read as a [`Value`]: any list or record, typed position or expression, may be one.
pub fn define_value(id: u64, node: Value) -> Result<(), String> {
    TABLE.with(|table| match table.borrow_mut().as_mut() {
        Some(table) => {
            table.value_defs.insert(id, node);
            Ok(())
        }
        None => Err(format!("`$def` {id} read outside a document's interning scope")),
    })
}

/// [`defined`] for a document read as a [`Value`].
pub fn defined_value(id: u64) -> Result<Value, String> {
    TABLE.with(|table| {
        table
            .borrow()
            .as_ref()
            .and_then(|table| table.value_defs.get(&id).cloned())
            .ok_or_else(|| format!("`$def` {id} was never written before this reference"))
    })
}
