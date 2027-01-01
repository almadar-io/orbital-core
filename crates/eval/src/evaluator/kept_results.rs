//! What pure callbacks made from whole elements, kept by content from one run of a program to the next (EXEC-EVAL-15).
//!
//! [`super::map_memo`] says which callbacks may be answered again and what each reads. There a result lives beside a
//! render slot and an element is known by its allocation; here the next run is another process, so the element, the
//! callback and every binding it reads are known by their content. The host that keeps a command's answer (`orb-kept:
//! reads`) hands the results of its last run in and takes this run's out; nothing here reads or writes a file.

use super::context::BindingContext;
use super::map_memo::{reads, Reads};
use super::operators::array::Callback;
use super::operators::{util::int_of, EvalResult};
use orbital_core_base::array_data::ArrayData;
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::{Shared, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

type Key = [u8; 32];

/// A result is kept when making it took this many evaluation steps, and [`STEPS_PER_BYTE`] for each byte it is written in:
/// less is made again sooner than it is stored and read.
const WORTH_KEEPING: u64 = 2_000;
const STEPS_PER_BYTE: u64 = 2;

/// After this many elements a callback of which fewer than one in this many was worth keeping is no longer looked at.
const TRIED: usize = 64;

/// A value nested deeper than this is neither kept nor looked up.
const MAX_DEPTH: usize = 256;

/// How deep in one another mapped elements are kept: a part, and the parts in it.
const DEPTH: u8 = 2;

/// The results one program's callbacks made, from its last run and from this one.
#[derive(Debug, Default)]
pub struct KeptResults {
    /// What every result rests on besides its callback and element: the program that runs and its operator table.
    basis: Key,
    before: HashMap<Key, Before>,
    /// The callbacks with a result in `before`: an element of any other is not looked up.
    known_before: HashSet<Key>,
    made: Mutex<HashMap<Key, Made>>,
    /// The content of values already read, by allocation; each is held, so its allocation stays this one.
    contents: Mutex<HashMap<usize, (Value, Content)>>,
    /// The content of the parts those values share, which `contents` holds with them.
    nodes: Arc<orbital_core_base::def_refs::NodeDigests>,
    reused: AtomicUsize,
    computed: AtomicUsize,
}

/// A callback whose results may be kept: its content, what it reads, and whether the last run left results of it.
#[derive(Debug)]
pub(crate) struct Known {
    content: Key,
    reads: Reads,
    stored: bool,
    worth: Worth,
}

/// How many elements a callback was asked for, and how many of them were kept or answered.
#[derive(Debug, Default)]
struct Worth {
    tried: AtomicUsize,
    kept: AtomicUsize,
}

impl Worth {
    fn pays(&self) -> bool {
        let tried = self.tried.load(Ordering::Relaxed);
        tried < TRIED || self.kept.load(Ordering::Relaxed) * TRIED >= tried
    }

    fn tried(&self) {
        self.tried.fetch_add(1, Ordering::Relaxed);
    }

    fn kept(&self) {
        self.kept.fetch_add(1, Ordering::Relaxed);
    }
}

fn worth_storing(steps: u64, result: &Value) -> bool {
    steps >= WORTH_KEEPING
        && orbital_core_base::def_refs::written_within(result, usize::try_from(steps / STEPS_PER_BYTE).unwrap_or(usize::MAX))
        && is_plain(result)
}

#[derive(Debug)]
struct Before {
    callback: Key,
    steps: u64,
    result: Value,
    used: AtomicBool,
}

/// What is known of a held value's content: a thread that meets one being read reads it too.
#[derive(Debug)]
enum Content {
    BeingRead,
    Known(Option<Key>),
}

#[derive(Debug)]
struct Made {
    callback: Key,
    steps: u64,
    result: Value,
}

/// A result as it is stored: its key, its callback's place in `callbacks`, the steps it took, its value.
#[derive(serde::Serialize, serde::Deserialize)]
struct Stored {
    basis: String,
    callbacks: Vec<String>,
    results: Vec<(String, usize, u64, Value)>,
}

fn hex(key: &Key) -> String {
    key.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Key> {
    let mut key = [0u8; 32];
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    for (at, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).ok()?;
    }
    Some(key)
}

/// Whether `value` written as JSON is read back as itself: no byte string, no blob, no lambda, no sealed record, no
/// number JSON cannot write, and no deeper than [`MAX_DEPTH`].
fn is_plain(value: &Value) -> bool {
    is_plain_but(value, &|_| false)
}

/// [`is_plain`] that does not walk the parts at addresses `known` answers for: they were found plain before.
fn is_plain_but(value: &Value, known: &dyn Fn(usize) -> bool) -> bool {
    fn walk(value: &Value, depth: usize, seen: &mut HashSet<usize>, known: &dyn Fn(usize) -> bool) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        if let Some((at, true)) = container(value) {
            if !seen.insert(at) || known(at) {
                return true;
            }
        }
        match value {
            Value::Null | Value::Bool(_) | Value::Int(_) | Value::String(_) => true,
            Value::Number(n) => n.is_finite(),
            Value::Array(items) => match items.as_boxed() {
                Some(items) => items.iter().all(|item| walk(item, depth + 1, seen, known)),
                None => items.view().iter().all(|item| walk(&item, depth + 1, seen, known)),
            },
            Value::Object(fields) => fields.iter().all(|(_, value)| walk(value, depth + 1, seen, known)),
            Value::Bytes(_) | Value::Blob(_) | Value::Lambda(_) | Value::Sealed(_) => false,
        }
    }
    walk(value, 0, &mut HashSet::new(), known)
}

fn container(value: &Value) -> Option<(usize, bool)> {
    match value {
        Value::Array(items) => Some((Shared::as_ptr(items) as usize, Shared::is_shared(items))),
        Value::Object(fields) => Some((Shared::as_ptr(fields) as usize, Shared::is_shared(fields))),
        _ => None,
    }
}

fn content_of(value: &SExpression) -> Option<Key> {
    orbital_core_base::def_refs::digest_scope(|| orbital_core_base::def_refs::sha256_of(value)).ok()
}

impl KeptResults {
    /// The results `stored` holds (what [`Self::to_store`] wrote), for a run resting on `basis`: the program it runs,
    /// whose types a callback may name, and the operator table. Results made on another basis, or text that does not
    /// read, count as none.
    pub fn from_store(stored: Option<&[u8]>, basis: [u8; 32]) -> Arc<Self> {
        let held = stored
            .and_then(|bytes| orbital_core_base::json_value::from_json_slice::<Stored>(bytes).ok())
            .filter(|held| held.basis == hex(&basis));
        let before: HashMap<Key, Before> = held
            .into_iter()
            .flat_map(|held| {
                let callbacks: Vec<Option<Key>> = held.callbacks.iter().map(|text| unhex(text)).collect();
                held.results.into_iter().filter_map(move |(key, callback, steps, result)| {
                    let callback = (*callbacks.get(callback)?)?;
                    Some((unhex(&key)?, Before { callback, steps, result, used: AtomicBool::new(false) }))
                })
            })
            .collect();
        let known_before = before.values().map(|held| held.callback).collect();
        Arc::new(Self { basis, before, known_before, ..Self::default() })
    }

    /// This run's results to store: the ones it made and the ones it answered from; what it did not ask for goes.
    pub fn to_store(&self) -> serde_json::Result<Vec<u8>> {
        let made = self.made.lock();
        let used = self.before.iter().filter(|(_, held)| held.used.load(Ordering::Relaxed)).map(|(key, held)| (key, &held.callback, held.steps, &held.result));
        let mut kept: Vec<_> = made.iter().map(|(key, made)| (key, &made.callback, made.steps, &made.result)).chain(used).collect();
        kept.sort_by_key(|(key, ..)| *key);
        let callbacks: std::collections::BTreeSet<&Key> = kept.iter().map(|(_, callback, ..)| *callback).collect();
        let place: HashMap<&Key, usize> = callbacks.iter().enumerate().map(|(at, callback)| (*callback, at)).collect();
        let results = kept.into_iter().map(|(key, callback, steps, result)| (hex(key), place[callback], steps, result.clone())).collect();
        serde_json::to_vec(&Stored { basis: hex(&self.basis), callbacks: callbacks.into_iter().map(hex).collect(), results })
    }

    /// How many elements were answered from a kept result, and how many were computed.
    pub fn counts(&self) -> (usize, usize) {
        (self.reused.load(Ordering::Relaxed), self.computed.load(Ordering::Relaxed))
    }

    fn content(&self, value: &Value) -> Option<Key> {
        use orbital_core_base::def_refs::{digest_scope, digest_scope_with, sha256_of};
        let Some((at, _)) = container(value) else {
            return is_plain(value).then(|| digest_scope(|| sha256_of(value)).ok()).flatten();
        };
        if let Some((_, Content::Known(held))) = self.contents.lock().get(&at) {
            return *held;
        }
        // Held before its parts are hashed: no address in `nodes` is given to another value.
        self.contents.lock().insert(at, (value.clone(), Content::BeingRead));
        let content = is_plain_but(value, &|at| self.nodes.holds(at)).then(|| digest_scope_with(&self.nodes, || sha256_of(value)).ok()).flatten();
        self.contents.lock().insert(at, (value.clone(), Content::Known(content)));
        content
    }

    /// What is known of the callback written `(fn params body)`; `None` where its results are not kept: it is not pure, or
    /// reads the locale or the clock.
    fn known(&self, params: &[&Shared<String>], body: &SExpression) -> Option<Known> {
        let reads = reads(params, body).filter(|read| !read.locale() && !read.tokens().iter().any(|token| token.as_str() == "@now"))?;
        let mut content = Sha256::new();
        content.update(content_of(body)?);
        for param in params {
            content.update((param.len() as u64).to_le_bytes());
            content.update(param.as_bytes());
        }
        let content: Key = content.finalize().into();
        Some(Known { content, reads, stored: self.known_before.contains(&content), worth: Worth::default() })
    }

    fn answer(&self, key: &Key) -> Option<(u64, Value)> {
        if let Some(held) = self.before.get(key) {
            held.used.store(true, Ordering::Relaxed);
            return Some((held.steps, held.result.clone()));
        }
        self.made.lock().get(key).map(|made| (made.steps, made.result.clone()))
    }
}

/// One walk over a list whose callback's results are kept.
pub(crate) struct KeptWalk {
    results: Arc<KeptResults>,
    known: Arc<Known>,
    /// The callback with what it reads, as content: taken when the first element needs it, `None` where a value it reads
    /// has no content.
    site: OnceLock<Option<Key>>,
    indexed: bool,
}

impl KeptWalk {
    /// For elements evaluated under a [`BindingContext::kept_child`] of `ctx`. `None` where nothing is kept: no store,
    /// a list of plain scalars, a callback that is not written in place or whose results are not kept or not worth it.
    pub(crate) fn open(callback: &Callback, items: &ArrayData, ctx: &BindingContext) -> Option<Self> {
        let results = ctx.kept_results().filter(|_| ctx.kept_depth() < DEPTH && ctx.trace().is_none() && !ctx.holds_linear_local())?;
        ctx.step_meter()?;
        container(items.as_boxed()?.first()?)?;
        let Callback::Literal { params, body, list } = callback else {
            return None;
        };
        let known = ctx.plans().kept_callback(list, || results.known(params, body).map(Arc::new)).filter(|known| known.worth.pays())?;
        Some(Self { results: Arc::clone(results), known, site: OnceLock::new(), indexed: params.len() >= 2 })
    }

    fn site_of(&self, ctx: &BindingContext) -> Option<Key> {
        let mut site = Sha256::new();
        site.update(self.results.basis);
        site.update(self.known.content);
        for token in self.known.reads.tokens() {
            site.update((token.len() as u64).to_le_bytes());
            site.update(token.as_bytes());
            match ctx.resolve_binding(token) {
                Some(value) => {
                    site.update([1]);
                    site.update(self.results.content(&value)?);
                }
                None => site.update([0]),
            }
        }
        Some(site.finalize().into())
    }

    fn key(&self, index: usize, item: &Value, ctx: &BindingContext) -> Option<Key> {
        let mut key = Sha256::new();
        key.update((*self.site.get_or_init(|| self.site_of(ctx)))?);
        key.update(self.results.content(item)?);
        if self.indexed {
            key.update((index as u64).to_le_bytes());
        }
        Some(key.finalize().into())
    }

    /// The callback's answer for `item` at `index`, evaluated under `inner`. An element is looked up only where the last
    /// run left results of this callback, and its content is taken otherwise only for a result worth storing.
    pub(crate) fn answer(&self, index: usize, item: &Value, callback: &Callback, inner: &BindingContext) -> EvalResult {
        let apply = || callback.apply(vec![item.clone(), int_of(index)], inner);
        if !self.known.worth.pays() {
            return apply();
        }
        self.known.worth.tried();
        let sought = self.known.stored.then(|| self.key(index, item, inner)).flatten();
        if let Some((steps, result)) = sought.as_ref().and_then(|key| self.results.answer(key)) {
            inner.charge(steps)?;
            self.known.worth.kept();
            self.results.reused.fetch_add(1, Ordering::Relaxed);
            return Ok(result);
        }
        let taken = || inner.step_meter().and_then(|meter| meter.taken());
        let before = taken();
        let result = apply()?;
        self.results.computed.fetch_add(1, Ordering::Relaxed);
        let Some(steps) = taken().zip(before).and_then(|(after, before)| after.checked_sub(before)).filter(|steps| worth_storing(*steps, &result)) else {
            return Ok(result);
        };
        if let Some(key) = sought.or_else(|| self.key(index, item, inner)) {
            self.known.worth.kept();
            self.results.made.lock().insert(key, Made { callback: self.known.content, steps, result: result.clone() });
        }
        Ok(result)
    }
}
