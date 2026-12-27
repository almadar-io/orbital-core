//! What each mounted trait last rendered, kept so an entity change repaints it.
//!
//! The web carries a `render-ui` leaf that reads `@entity` (and no `@payload`) as a
//! `RenderBindingMarker` and re-evaluates it against the live entity on every paint
//! (`deferEntityBindings` in `almadar-runtime`, `resolveRenderBindingMarkers` in
//! `almadar-ui`). A kernel hands its host fully resolved content, so it keeps the same
//! split itself: the unresolved source of each rendered slot, the bindings it was
//! flushed with, and the `@entity` it was resolved against. [`ProcessRenders::stale`]
//! re-resolves only the marker leaves against the entity as it is now.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::row_query::row_sets_in;
use orbital_core_base::error::EvalError;
use orbital_core_base::row_set::RowSetRef;
use orbital_core_base::session_key::{split_held_key, SessionKey};
use orbital_core_base::shared_entity::SharedEntity;
use orbital_core_base::array_data::ArrayData;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContext;
use orbital_core_eval::evaluator::map_memo::{MapMemo, SharedMapMemo};
use orbital_core_eval::evaluator::operators::get_operator;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Deepest `@config.X` forward chain followed to uncover an `@entity` leaf (the web's bound).
const CONFIG_HOPS: u8 = 8;

/// One slot of a trait's last render.
#[derive(Debug, Clone)]
struct RenderedSlot {
    slot: String,
    source: Value,
    flushed: Arc<BindingContext>,
    entity: SharedEntity,
    resolved: Value,
    /// The row-set references the resolved content carries (EXEC-RENDER-3).
    row_sets: Vec<RowSetRef>,
    /// The resolved content holds a `guest-view`.
    guest_view: bool,
    /// A kernel write touched an entity type one of `row_sets` points at since the slot last painted.
    rows_dirty: bool,
    /// The id of the one viewer the drawing's rows were judged for; `None` for a drawing every viewer may be shown.
    judged_for: Option<Value>,
    /// The `@entity` fields the slot's marker leaves read: a change to any other field leaves it as it is.
    reads: Reads,
}

/// Whom a drawing's rows were judged for, seen by the viewer it is repainted for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Judged {
    No,
    ForThem,
    ForAnother,
}

/// The `@entity` fields a slot's marker leaves read.
#[derive(Debug, Clone, PartialEq)]
enum Reads {
    /// A leaf reads the whole entity.
    All,
    Fields(BTreeSet<String>),
}

impl Reads {
    fn none() -> Self {
        Reads::Fields(BTreeSet::new())
    }

    fn union(self, other: Reads) -> Reads {
        match (self, other) {
            (Reads::Fields(mut a), Reads::Fields(b)) => {
                a.extend(b);
                Reads::Fields(a)
            }
            _ => Reads::All,
        }
    }

    /// Whether a field read differs between `before` and `now`.
    fn changed(&self, before: &Value, now: &Value) -> bool {
        match self {
            Reads::All => !before.equals_sharing(now),
            Reads::Fields(fields) => {
                fn field<'v>(v: &'v Value, f: &str) -> Option<&'v Value> {
                    v.as_object().and_then(|o| o.get(f))
                }
                fields.iter().any(|f| match (field(before, f), field(now, f)) {
                    (Some(before), Some(now)) => !before.equals_sharing(now),
                    (None, None) => false,
                    _ => true,
                })
            }
        }
    }
}

/// The `@entity` fields `source` reads against the live entity, walked as [`resolve_deferred`] walks it.
fn entity_reads(shared: &SharedRenders, source: &Value, flushed: &BindingContext, hops: u8) -> Reads {
    match source {
        Value::String(s) => {
            if is_marker(shared, source) {
                return fields_named(shared, source);
            }
            if let Some(key) = s.strip_prefix("@config.") {
                if !s.contains(' ') && hops < CONFIG_HOPS {
                    let forwarded = flushed.config.as_object().and_then(|o| o.get(key));
                    if let Some(next) = forwarded.filter(|next| *next != source) {
                        return entity_reads(shared, next, flushed, hops + 1);
                    }
                }
            }
            Reads::none()
        }
        Value::Array(items) => {
            let operator = items.as_boxed().and_then(<[Value]>::first).and_then(|head| match head {
                Value::String(op) => Some(op.as_str()),
                _ => None,
            });
            match operator {
                Some("fn") => Reads::none(),
                Some(op) if get_operator(op).is_some() => {
                    if is_marker(shared, source) {
                        fields_named(shared, source)
                    } else {
                        Reads::none()
                    }
                }
                _ => items.as_boxed().unwrap_or(&[]).iter().fold(Reads::none(), |acc, item| acc.union(entity_reads(shared, item, flushed, hops))),
            }
        }
        Value::Object(map) => map.values().fold(Reads::none(), |acc, v| acc.union(entity_reads(shared, v, flushed, hops))),
        _ => Reads::none(),
    }
}

/// Every `@entity.<field>` a value names; a bare `@entity` names them all.
fn fields_named(shared: &SharedRenders, value: &Value) -> Reads {
    let Value::Array(items) = value else { return fields_named_scanned(shared, value) };
    if let Some(found) = shared.source_facts.read().get(items).and_then(|(_, reads)| reads.clone()) {
        return found;
    }
    let reads = fields_named_scanned(shared, value);
    let mut facts = shared.source_facts.write();
    let marker = facts.get(items).and_then(|(marker, _)| *marker);
    facts.insert(items, (marker, Some(reads.clone())));
    reads
}

fn fields_named_scanned(shared: &SharedRenders, value: &Value) -> Reads {
    #[cfg(test)]
    shared.scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    match value {
        Value::String(s) => {
            let mut fields = BTreeSet::new();
            for (at, _) in s.match_indices("@entity") {
                let rest = &s[at + "@entity".len()..];
                match rest.chars().next() {
                    Some('.') => {
                        let name: String = rest[1..].chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
                        if name.is_empty() {
                            return Reads::All;
                        }
                        fields.insert(name);
                    }
                    None | Some('[') | Some(']') => return Reads::All,
                    Some(c) if !(c.is_alphanumeric() || c == '_') => return Reads::All,
                    Some(_) => {}
                }
            }
            Reads::Fields(fields)
        }
        Value::Array(items) => items.as_boxed().unwrap_or(&[]).iter().fold(Reads::none(), |acc, v| acc.union(fields_named(shared, v))),
        Value::Object(map) => map.values().fold(Reads::none(), |acc, v| acc.union(fields_named(shared, v))),
        _ => Reads::none(),
    }
}

/// A trait instance's `(trait name, entity id)`.
type Instance = (String, String);

/// A slot whose marker leaves resolve differently against the entity as it is now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Repaint {
    pub slot: String,
    pub content: Value,
    /// Repainted because the rows a reference in it points at changed (its content may be unchanged).
    pub rows_changed: bool,
}

/// A slot whose repaint failed to resolve: it keeps its last paint (G-ORBITAL-CORE-090).
#[derive(Debug, Clone, PartialEq)]
pub struct RepaintFault {
    pub slot: String,
    pub error: String,
}

/// An instance's repaints and the slots whose repaint failed.
pub(crate) type Stale = (String, String, Vec<Repaint>, Vec<RepaintFault>);

/// What [`ProcessRenders::stale`] reads from its caller.
pub(crate) struct StaleReads<'a, M, L, E, EV, RU, RL> {
    pub(crate) meter: Option<&'a Arc<orbital_core_eval::evaluator::steps::StepMeter>>,
    pub(crate) islands: Option<&'a orbital_core_eval::evaluator::islands::RunIslands>,
    pub(crate) mine: M,
    pub(crate) reads_live: L,
    pub(crate) entity_now: E,
    /// An instance's current `@entity` as the viewer of the repaint may read it, whether or not it was written.
    pub(crate) entity_for_viewer: EV,
    pub(crate) user_now: Option<&'a Value>,
    pub(crate) locale_now: Option<&'a Value>,
    pub(crate) rebind_user: RU,
    pub(crate) rebind_locale: RL,
}

/// The process a render operation acts for: another process's renders are never read or dropped by it.
pub(crate) type Process = SessionKey;

/// One `render-ui` of a transition: `(slot, unresolved source, resolved content, the scope it resolved under)`.
pub(crate) type Painted = (String, Value, Value, Option<orbital_core_eval::evaluator::context::LocalScope>);

/// When a paint was made: its place among the paints and drops, and how far the row writes were then. `at` is 0 until some paint has been sent to its owner, and nothing is marked before that.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Made {
    pub(crate) at: u64,
    rows: u64,
}

/// A change to a process's renders, carried to it from a process that does not own them.
pub(crate) enum RenderWrite {
    Paint { trait_name: String, entity_id: String, renders: Vec<Painted>, flushed: Box<BindingContext>, judged_for: Option<Value>, made: Made },
    Host { trait_name: String, slot: String, content: Option<Value>, at: u64 },
    Forget { traits: Vec<String>, at: u64 },
    Clear { at: u64 },
}

/// The bindings a kept render repaints under: the ledger of the step that painted it has ended.
pub(crate) fn kept_context(flushed: &BindingContext) -> BindingContext {
    let mut kept = flushed.clone();
    kept.set_step_role(orbital_core_eval::evaluator::context::StepRole { ledger: None, ..flushed.step_role().clone() });
    kept.clear_step_meter();
    kept.clear_islands();
    kept
}

/// When a process last dropped or replaced what it shows, so an older paint arriving later does not bring it back.
#[derive(Debug, Default)]
struct Marks {
    cleared: u64,
    traits: BTreeMap<String, TraitMarks>,
}

#[derive(Debug, Default)]
struct TraitMarks {
    forgotten: u64,
    /// By `(slot, held-under id)`; the host's paint of a slot is under no id.
    slots: BTreeMap<(String, String), u64>,
}

impl Marks {
    fn takes(&self, trait_name: &str, slot: &str, held_under: &str, at: u64) -> bool {
        if at < self.cleared {
            return false;
        }
        let Some(marks) = self.traits.get(trait_name) else { return true };
        let newer = |held_under: &str| marks.slots.get(&(slot.to_string(), held_under.to_string())).is_some_and(|mark| at < *mark);
        at >= marks.forgotten && !newer(held_under) && !newer("")
    }

    fn takes_host(&self, trait_name: &str, slot: &str, at: u64) -> bool {
        at >= self.cleared
            && self.traits.get(trait_name).is_none_or(|marks| {
                at >= marks.forgotten && marks.slots.iter().all(|((marked, _), mark)| marked != slot || at >= *mark)
            })
    }

    /// Whether what `slot` holds under `held_under` was made after `at`.
    fn newer(&self, trait_name: &str, slot: &str, held_under: &str, at: u64) -> bool {
        self.traits.get(trait_name).and_then(|marks| marks.slots.get(&(slot.to_string(), held_under.to_string()))).is_some_and(|mark| *mark > at)
    }

    fn note(&mut self, trait_name: &str, slot: &str, held_under: &str, at: u64) {
        self.traits.entry(trait_name.to_string()).or_default().slots.insert((slot.to_string(), held_under.to_string()), at);
    }
}

/// The process an id renders are held under belongs to; `None` for a reserved id, which holds nothing.
pub(crate) fn owner_of(held_under: &str) -> Option<Process> {
    SessionKey::of(split_held_key(held_under).1).ok()
}

type WeakMemo = std::sync::Weak<orbital_core_base::sync::Mutex<MapMemo>>;

/// Values by `(trait, slot)`, shared across processes.
type BySlot<T> = orbital_core_base::sync::RwLock<BTreeMap<String, BTreeMap<String, T>>>;

/// A render source's marker verdict and the entity fields it names; none until asked.
type SourceFacts = (Option<bool>, Option<Reads>);

/// What no process owns: the immutable content a slot last rendered and the map memo it last made, by `(trait, slot)`,
/// so another process's equal render shares those allocations. It holds a value, never a process's state: a memo is
/// held weakly and goes with the slot that owns it. Locked after a process's record, and never calls back into one.
#[derive(Default)]
pub(crate) struct SharedRenders {
    last: BySlot<(Value, Value)>,
    memos: BySlot<WeakMemo>,
    /// A render source's marker verdict and the entity fields it names, per array allocation: the source does not change
    /// while it is held, and a repaint asks of every node in it.
    source_facts: orbital_core_base::sync::RwLock<orbital_core_base::value::ByAllocation<ArrayData, SourceFacts>>,
    /// The kernel's row writes: each written entity type with the count at its last write. A process hears them in its
    /// own turn ([`ProcessRenders::hear`]), so no writer reaches into its renders.
    rows: orbital_core_base::sync::RwLock<BTreeMap<String, u64>>,
    /// The count of the last write, stored under `rows`' write lock.
    rows_version: std::sync::atomic::AtomicU64,
    /// Numbers the paints and drops sent between processes, so their owner can order them.
    order: std::sync::atomic::AtomicU64,
    /// Whether any render write was ever sent to its owner.
    sent: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    scans: std::sync::atomic::AtomicUsize,
}

impl SharedRenders {
    /// The mark of a change a process makes to its own renders.
    pub(crate) fn made_here(&self) -> Made {
        let at = match self.sent.load(std::sync::atomic::Ordering::SeqCst) {
            true => self.order.load(std::sync::atomic::Ordering::SeqCst) + 1,
            false => 0,
        };
        Made { at, rows: self.rows_version.load(std::sync::atomic::Ordering::SeqCst) }
    }

    /// The mark of a change about to be sent to its owner.
    pub(crate) fn made_to_send(&self) -> Made {
        self.sent.store(true, std::sync::atomic::Ordering::SeqCst);
        let at = self.order.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Made { at, rows: self.rows_version.load(std::sync::atomic::Ordering::SeqCst) }
    }

    fn written_since(&self, seen: u64) -> BTreeSet<String> {
        if self.rows_version.load(std::sync::atomic::Ordering::SeqCst) == seen {
            return BTreeSet::new();
        }
        self.rows.read().iter().filter(|(_, at)| **at > seen).map(|(entity_type, _)| entity_type.clone()).collect()
    }

    /// A kernel write to each of `entity_types`.
    pub(crate) fn note_rows_changed(&self, entity_types: &BTreeSet<String>) {
        let mut rows = self.rows.write();
        let version = self.rows_version.load(std::sync::atomic::Ordering::SeqCst) + 1;
        for entity_type in entity_types {
            match rows.get_mut(entity_type) {
                Some(at) => *at = version,
                None => {
                    rows.insert(entity_type.clone(), version);
                }
            }
        }
        self.rows_version.store(version, std::sync::atomic::Ordering::SeqCst);
    }

    fn note(&self, trait_name: &str, slot: &str, source: &Value, resolved: &Value) {
        let unchanged = self.last.read().get(trait_name).and_then(|slots| slots.get(slot)).is_some_and(|(s, r)| same_allocation(s, source) && same_allocation(r, resolved));
        if !unchanged {
            self.last.write().entry(trait_name.to_string()).or_default().insert(slot.to_string(), (source.clone(), resolved.clone()));
        }
    }

    fn share_source(&self, trait_name: &str, slot: &str, source: Value) -> Value {
        match self.last.read().get(trait_name).and_then(|slots| slots.get(slot)) {
            Some((previous, _)) => source.shared_with(previous),
            None => source,
        }
    }

    fn share_resolved(&self, trait_name: &str, slot: &str, content: Value) -> Value {
        match self.last.read().get(trait_name).and_then(|slots| slots.get(slot)) {
            Some((_, previous)) => content.shared_with(previous),
            None => content,
        }
    }

    /// A memo for `slot` of `trait_name` with a render of it begun, sharing the call table of the last one made.
    fn fresh_memo(&self, trait_name: &str, slot: &str) -> SharedMapMemo {
        let memo = SharedMapMemo::default();
        let other = self.memos.read().get(trait_name).and_then(|slots| slots.get(slot)).and_then(std::sync::Weak::upgrade);
        if let Some(other) = other {
            memo.lock().share_calls(&other.lock());
        }
        memo
    }

    fn register_memo(&self, trait_name: &str, slot: &str, memo: &SharedMapMemo) {
        self.memos.write().entry(trait_name.to_string()).or_default().insert(slot.to_string(), Arc::downgrade(memo));
    }
}

/// What one process last rendered, in `(trait, entity id)` order: it lives in the process's record and is dropped with it.
#[derive(Debug, Default)]
pub(crate) struct ProcessRenders {
    instances: BTreeMap<Instance, Vec<RenderedSlot>>,
    /// What the host last painted on a `(trait, slot)` from a server leg, until the kernel paints that slot itself.
    host_paints: BTreeMap<(String, String), Value>,
    /// The traits whose shown content holds a `guest-view` node, kept at paint time.
    guest_view_traits: BTreeSet<String>,
    /// Per id renders are held under, the entity types whose rows were written since that holder last repainted: an
    /// instance of one reads a new `@entity`.
    rows_written: BTreeMap<String, BTreeSet<String>>,
    /// What each slot kept from its last render's maps (EXEC-RENDER-9), dropped with the slot.
    maps: BTreeMap<(Instance, String), SharedMapMemo>,
    /// While a repaint holds this process's instances and maps outside the record: the entity types written meanwhile.
    missed: Option<BTreeSet<String>>,
    /// The count of the last kernel row write this process heard.
    heard: u64,
    marks: Option<Box<Marks>>,
}

impl ProcessRenders {
    /// What this part holds: instances, host paints, guest-view marks, pending row writes and map memos.
    pub(crate) fn held(&self) -> usize {
        self.instances.len() + self.host_paints.len() + self.guest_view_traits.len() + self.rows_written.len() + self.maps.len()
    }
}

fn holds_guest_view(value: &Value) -> bool {
    match value {
        Value::Object(node) => {
            matches!(node.get("type"), Some(Value::String(t)) if t.as_str() == "guest-view")
                || node.values().any(holds_guest_view)
        }
        Value::Array(items) => items.as_boxed().unwrap_or(&[]).iter().any(holds_guest_view),
        _ => false,
    }
}

fn kept_of<'a>(own: Option<&'a ProcessRenders>, instance: &Instance, slot: &str) -> Option<&'a RenderedSlot> {
    own?.instances.get(instance)?.iter().find(|s| s.slot == slot)
}

/// `source` with every part equal to the source `slot` of this instance last rendered handed back as that allocation: a
/// step reads its `render-ui` out of the program anew, and what the slot kept is found by allocation (EXEC-RENDER-9).
/// Falls back to the last render of the slot by any process.
pub(crate) fn share_source_with_previous(own: Option<&ProcessRenders>, shared: &SharedRenders, trait_name: &str, entity_id: &str, slot: &str, source: Value) -> Value {
    let instance = (trait_name.to_string(), entity_id.to_string());
    match kept_of(own, &instance, slot) {
        Some(previous) => source.shared_with(&previous.source),
        None => shared.share_source(trait_name, slot, source),
    }
}

/// `content` with every subtree equal to what `slot` of this instance last resolved handed back as that
/// allocation, so a downstream stage can skip an unchanged part by identity.
pub(crate) fn share_with_previous(own: Option<&ProcessRenders>, shared: &SharedRenders, trait_name: &str, entity_id: &str, slot: &str, content: Value) -> Value {
    let instance = (trait_name.to_string(), entity_id.to_string());
    match kept_of(own, &instance, slot) {
        Some(previous) => content.shared_with(&previous.resolved),
        None => shared.share_resolved(trait_name, slot, content),
    }
}

/// A memo for a slot no process holds one of yet.
pub(crate) fn fresh_map_memo(shared: &SharedRenders, trait_name: &str, slot: &str) -> SharedMapMemo {
    let memo = shared.fresh_memo(trait_name, slot);
    memo.lock().begin();
    memo
}

/// What `previous` found in its render that `resolved` still holds, when that is known without a whole walk: all of
/// it when `resolved` is its allocation, and nothing when it found nothing and the parts of `resolved` it does not
/// share hold none.
fn markers_kept(resolved: &Value, previous: &RenderedSlot) -> Option<(Vec<RowSetRef>, bool)> {
    if same_allocation(resolved, &previous.resolved) {
        return Some((previous.row_sets.clone(), previous.guest_view));
    }
    (previous.row_sets.is_empty() && !previous.guest_view && !holds_marker_beside(resolved, &previous.resolved))
        .then(|| (Vec::new(), false))
}

/// Whether a part of `value` that `beside` does not share holds a row-set marker or a `guest-view`.
fn holds_marker_beside(value: &Value, beside: &Value) -> bool {
    if same_allocation(value, beside) {
        return false;
    }
    match value {
        Value::Object(node) => {
            node.get(orbital_core_base::row_set::ROW_SET_MARKER).is_some()
                || matches!(node.get("type"), Some(Value::String(t)) if t.as_str() == "guest-view")
                || node.iter().any(|(key, child)| {
                    let other = match beside {
                        Value::Object(was) => was.get(key.as_str()).unwrap_or(&Value::Null),
                        _ => &Value::Null,
                    };
                    holds_marker_beside(child, other)
                })
        }
        Value::Array(items) => items.as_boxed().unwrap_or(&[]).iter().enumerate().any(|(at, item)| {
            let other = match beside {
                Value::Array(was) => was.as_boxed().and_then(|was| was.get(at)).unwrap_or(&Value::Null),
                _ => &Value::Null,
            };
            holds_marker_beside(item, other)
        }),
        _ => false,
    }
}

impl ProcessRenders {
    /// `renders` are one transition's `render-ui` effects in run order, as
    /// `(slot, unresolved source, resolved content)`; `flushed` is the context they resolved
    /// against. A null source clears its slot, as it does on the host.
    /// `judged_for`: the viewer whose reads the rows drawn were cut to, when they were.
    pub(crate) fn record(&mut self, shared: &SharedRenders, instance: (&str, &str), renders: Vec<Painted>, flushed: &BindingContext, judged_for: Option<&Value>, made: Made) {
        if renders.is_empty() {
            return;
        }
        self.hear(shared);
        let (trait_name, entity_id) = instance;
        let flushed = Arc::new(kept_context(flushed));
        let instance = (trait_name.to_string(), entity_id.to_string());
        let written = shared.written_since(made.rows);
        for (slot, source, resolved, scope) in renders {
            if self.marks.as_ref().is_some_and(|marks| !marks.takes(trait_name, &slot, entity_id, made.at)) {
                continue;
            }
            if made.at > 0 {
                self.marks.get_or_insert_with(Box::default).note(trait_name, &slot, entity_id, made.at);
            }
            let source = share_source_with_previous(Some(&*self), shared, trait_name, entity_id, &slot, source);
            self.host_paints.remove(&(trait_name.to_string(), slot.clone()));
            let slots = self.instances.entry(instance.clone()).or_default();
            let previous = slots.iter().position(|s| s.slot == slot).map(|at| slots.remove(at));
            let kept = previous.as_ref().and_then(|p| markers_kept(&resolved, p));
            if source.is_null() {
                self.maps.remove(&((trait_name.to_string(), entity_id.to_string()), slot));
                continue;
            }
            let flushed = match &scope {
                Some(scope) => Arc::new(flushed.with_local_scope(scope)),
                None => flushed.clone(),
            };
            shared.note(trait_name, &slot, &source, &resolved);
            let unchanged = previous.as_ref().is_some_and(|p| same_allocation(&source, &p.source) && same_allocation(&resolved, &p.resolved));
            if !unchanged {
                if let Some(memo) = self.maps.get(&((trait_name.to_string(), entity_id.to_string()), slot.clone())) {
                    memo.lock().repoint(&source, &resolved);
                }
            }
            let reads = match &previous {
                Some(p) if same_allocation(&source, &p.source) && (Arc::ptr_eq(&flushed.config, &p.flushed.config) || flushed.config == p.flushed.config) => p.reads.clone(),
                _ => entity_reads(shared, &source, &flushed, 0),
            };
            let (row_sets, guest_view) = kept.unwrap_or_else(|| (row_sets_in(&resolved), holds_guest_view(&resolved)));
            let rows_dirty = row_sets.iter().any(|r| written.contains(&r.entity_type));
            slots.push(RenderedSlot {
                slot,
                reads,
                source,
                entity: flushed.entity.clone(),
                flushed,
                row_sets,
                guest_view,
                resolved,
                rows_dirty,
                judged_for: judged_for.cloned(),
            });
        }
        if self.instances.get(&instance).is_some_and(Vec::is_empty) {
            self.instances.remove(&instance);
        }
        // Rows written after the paint was made: `hear` marked only the instances that were already here.
        if !written.is_empty() && self.instances.contains_key(&instance) {
            self.rows_written.entry(entity_id.to_string()).or_default().extend(written);
        }
        self.refresh_guest_views(trait_name);
    }

    #[cfg(test)]
    pub(crate) fn kept(&self, trait_name: &str, entity_id: &str, slot: &str) -> Option<(Value, Value)> {
        let slots = self.instances.get(&(trait_name.to_string(), entity_id.to_string()))?;
        slots.iter().find(|s| s.slot == slot).map(|s| (s.source.clone(), s.resolved.clone()))
    }

    /// What `slot` of this instance kept from its last render's maps, with a render of it begun: the memo the
    /// slot's content resolves under.
    pub(crate) fn map_memo(&mut self, shared: &SharedRenders, trait_name: &str, entity_id: &str, slot: &str) -> SharedMapMemo {
        let key = ((trait_name.to_string(), entity_id.to_string()), slot.to_string());
        let memo = match self.maps.get(&key) {
            Some(memo) => {
                let memo = memo.clone();
                memo.lock().begin();
                memo
            }
            None => {
                let memo = fresh_map_memo(shared, trait_name, slot);
                shared.register_memo(trait_name, slot, &memo);
                self.maps.insert(key, memo.clone());
                memo
            }
        };
        memo
    }

    pub(crate) fn instance_count(&self) -> usize {
        self.instances.len()
    }

    pub(crate) fn map_count(&self) -> usize {
        self.maps.len()
    }

    pub(crate) fn host_paint_count(&self) -> usize {
        self.host_paints.len()
    }

    pub(crate) fn rows_written_count(&self) -> usize {
        self.rows_written.values().map(BTreeSet::len).sum()
    }

    pub(crate) fn slot_count(&self) -> usize {
        self.instances.values().map(Vec::len).sum()
    }

    /// Whether `trait_name` shows a `guest-view` on any slot, without allocating.
    pub(crate) fn shows_guest_view(&self, trait_name: &str) -> bool {
        self.guest_view_traits.contains(trait_name)
    }

    fn refresh_guest_views(&mut self, trait_name: &str) {
        let shows = self.instances.iter().filter(|((t, _), _)| t == trait_name).flat_map(|(_, slots)| slots.iter()).any(|s| s.guest_view)
            || self.host_paints.iter().any(|((t, _), content)| t == trait_name && holds_guest_view(content));
        if shows {
            self.guest_view_traits.insert(trait_name.to_string());
        } else {
            self.guest_view_traits.remove(trait_name);
        }
    }

    /// What `trait_name` last painted on each slot, as the content the host holds, in paint order.
    pub(crate) fn held_slots(&self, trait_name: &str, entity_id: &str, reader: Option<&Value>) -> Vec<(String, Value)> {
        self.instances
            .get(&(trait_name.to_string(), entity_id.to_string()))
            .into_iter()
            .flatten()
            .filter(|s| s.judged_for.as_ref().is_none_or(|judged_for| reader == Some(judged_for)))
            .map(|s| (s.slot.clone(), s.resolved.clone()))
            .collect()
    }

    /// Whether `trait_name` holds a drawing whose rows were judged for one viewer.
    pub(crate) fn holds_judged(&self, trait_name: &str, entity_id: &str) -> bool {
        self.instances.get(&(trait_name.to_string(), entity_id.to_string())).is_some_and(|slots| slots.iter().any(|s| s.judged_for.is_some()))
    }

    /// The slots the host painted from a server leg for `trait_name`, in paint order.
    pub(crate) fn host_painted_slots(&self, trait_name: &str) -> Vec<(String, Value)> {
        self.host_paints.iter().filter(|((t, _), _)| t == trait_name).map(|((_, slot), content)| (slot.clone(), content.clone())).collect()
    }

    /// The host painted `content` on `slot` of `trait_name` from a server leg: it replaces whatever the kernel last
    /// rendered there (that older source must not repaint over it) and is what the slot shows. A null content
    /// clears the slot.
    pub(crate) fn host_painted(&mut self, trait_name: &str, slot: &str, content: Option<&Value>, at: u64) {
        if self.marks.as_ref().is_some_and(|marks| !marks.takes_host(trait_name, slot, at)) {
            return;
        }
        if at > 0 {
            self.marks.get_or_insert_with(Box::default).note(trait_name, slot, "", at);
        }
        self.forget_slot(trait_name, slot);
        let key = (trait_name.to_string(), slot.to_string());
        match content.filter(|c| !c.is_null()) {
            Some(content) => {
                self.host_paints.insert(key, content.clone());
            }
            None => {
                self.host_paints.remove(&key);
            }
        }
        self.refresh_guest_views(trait_name);
    }

    fn forget_slot(&mut self, trait_name: &str, slot: &str) {
        for ((t, _), slots) in &mut self.instances {
            if t == trait_name {
                slots.retain(|s| s.slot != slot);
            }
        }
        self.instances.retain(|_, slots| !slots.is_empty());
        self.maps.retain(|((t, _), s), _| !(t == trait_name && s == slot));
    }

    /// What this process shows that was made up to `at` is dropped; what was made after it stays, and so do the marks.
    pub(crate) fn clear(&mut self, at: u64) {
        if at > 0 {
            let marks = self.marks.get_or_insert_with(Box::default);
            marks.cleared = marks.cleared.max(at);
        }
        let marks = self.marks.as_deref();
        let newer = |trait_name: &str, slot: &str, held_under: &str| marks.is_some_and(|marks| marks.newer(trait_name, slot, held_under, at));
        for ((trait_name, held_under), slots) in &mut self.instances {
            slots.retain(|s| newer(trait_name, &s.slot, held_under));
        }
        self.instances.retain(|_, slots| !slots.is_empty());
        self.host_paints.retain(|(trait_name, slot), _| newer(trait_name, slot, ""));
        self.maps.retain(|((trait_name, held_under), slot), _| newer(trait_name, slot, held_under));
        if self.instances.is_empty() && self.host_paints.is_empty() {
            let marks = self.marks.take();
            *self = ProcessRenders { marks, ..ProcessRenders::default() };
            return;
        }
        for trait_name in std::mem::take(&mut self.guest_view_traits) {
            self.refresh_guest_views(&trait_name);
        }
    }

    pub(crate) fn forget_traits<'a>(&mut self, traits: impl IntoIterator<Item = &'a str>, at: u64) {
        let gone: Vec<&str> = traits.into_iter().collect();
        if at > 0 {
            let marks = self.marks.get_or_insert_with(Box::default);
            for trait_name in &gone {
                let marks = marks.traits.entry((*trait_name).to_string()).or_default();
                marks.forgotten = marks.forgotten.max(at);
                marks.slots.retain(|_, mark| *mark > at);
            }
        }
        let marks = self.marks.as_deref();
        let newer = |trait_name: &str, slot: &str, held_under: &str| marks.is_some_and(|marks| marks.newer(trait_name, slot, held_under, at));
        for ((trait_name, held_under), slots) in &mut self.instances {
            if gone.contains(&trait_name.as_str()) {
                slots.retain(|s| newer(trait_name, &s.slot, held_under));
            }
        }
        self.instances.retain(|_, slots| !slots.is_empty());
        self.host_paints.retain(|(t, slot), _| !gone.contains(&t.as_str()) || newer(t, slot, ""));
        self.maps.retain(|((t, held_under), slot), _| !gone.contains(&t.as_str()) || newer(t, slot, held_under));
        for trait_name in gone {
            self.refresh_guest_views(trait_name);
        }
    }

    /// Takes the instances and map memos out for a repaint that runs outside the record's lock; writes to rows
    /// meanwhile are kept for [`Self::take_back`].
    pub(crate) fn lend(&mut self) -> ProcessRenders {
        self.missed = Some(BTreeSet::new());
        ProcessRenders { instances: std::mem::take(&mut self.instances), maps: std::mem::take(&mut self.maps), ..ProcessRenders::default() }
    }

    pub(crate) fn take_back(&mut self, lent: ProcessRenders) {
        for (key, slots) in lent.instances {
            self.instances.entry(key).or_insert(slots);
        }
        for (key, memo) in lent.maps {
            self.maps.entry(key).or_insert(memo);
        }
        if let Some(types) = self.missed.take().filter(|types| !types.is_empty()) {
            self.mark_rows_changed(&types);
        }
    }

    /// A kernel write to each of `entity_types`: the slots holding a row-set reference to one of them repaint
    /// on the next [`Self::stale`], though the reference itself is unchanged, so a renderer re-resolves it.
    pub(crate) fn mark_rows_changed(&mut self, entity_types: &BTreeSet<String>) {
        self.mark(entity_types.iter(), |entity_type| entity_types.contains(entity_type));
    }

    /// Marks what the kernel wrote since this process last heard.
    pub(crate) fn hear(&mut self, shared: &SharedRenders) {
        if shared.rows_version.load(std::sync::atomic::Ordering::SeqCst) == self.heard {
            return;
        }
        let rows = shared.rows.read();
        let heard = std::mem::replace(&mut self.heard, shared.rows_version.load(std::sync::atomic::Ordering::SeqCst));
        let since = rows.iter().filter(move |(_, at)| **at > heard).map(|(entity_type, _)| entity_type);
        self.mark(since, |entity_type| rows.get(entity_type).is_some_and(|at| *at > heard));
    }

    fn mark<'a>(&mut self, types: impl Iterator<Item = &'a String> + Clone, written: impl Fn(&str) -> bool) {
        if let Some(missed) = &mut self.missed {
            missed.extend(types.clone().cloned());
        }
        for ((_, held_under), slots) in &mut self.instances {
            self.rows_written
                .entry(held_under.clone())
                .or_default()
                .extend(types.clone().cloned());
            for slot in slots.iter_mut() {
                if slot
                    .row_sets
                    .iter()
                    .any(|r| written(&r.entity_type))
                {
                    slot.rows_dirty = true;
                }
            }
        }
    }

    /// The entity types whose rows were written since the caller's holders last took them, by the entity id `mine`
    /// answers for each holder; another caller's holders keep theirs.
    pub(crate) fn take_rows_written(&mut self, mine: impl Fn(&str) -> Option<String>) -> BTreeMap<String, BTreeSet<String>> {
        let mut taken: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        self.rows_written.retain(|held_under, types| match mine(held_under) {
            Some(entity_id) => {
                taken.entry(entity_id).or_default().append(types);
                false
            }
            None => true,
        });
        taken
    }

    /// Every instance with a slot whose marker leaves resolve differently now, as
    /// `(trait, entity id, repaints)`. `entity_now` reads an instance's current `@entity`, or answers `None` when
    /// nothing wrote its frame or row since the last call, so the instance is not read or compared;
    /// `reads_live` says whether the client owns that instance's entity bindings (the web's
    /// `clientResolvesRenderBindings`). `user_now` is the session's `@user`: a slot resolved against another
    /// `@user` (the identity a server frame mirrored after the first paint, EXEC-IDENTITY-4) resolves again with
    /// only `@user` changed, on every instance; `locale_now` is the viewer's locale, and a slot painted under another (a
    /// locale bound after the first paint, G-CROSS-941) resolves again under it through `rebind_user`. The store is updated to what it returns, so a second
    /// call with nothing new returns nothing.
    pub(crate) fn stale<M, L, E, EV, RU, RL>(&mut self, shared: &SharedRenders, reads: StaleReads<'_, M, L, E, EV, RU, RL>) -> Vec<Stale>
    where
        M: Fn(&str) -> Option<String>,
        L: Fn(&str) -> bool,
        E: Fn(&str, &str) -> Option<Value>,
        EV: Fn(&str, &str) -> Value,
        RU: Fn(&str, &BindingContext, &Value, Judged) -> BindingContext,
        RL: Fn(&BindingContext, &Value) -> BindingContext,
    {
        let StaleReads { meter, islands, mine, reads_live, entity_now, entity_for_viewer, user_now, locale_now, rebind_user, rebind_locale } = reads;
        let mut out = Vec::new();
        for ((trait_name, held_under), slots) in &mut self.instances {
            // An instance another session holds is not this caller's to repaint.
            let Some(entity_id) = mine(held_under) else { continue };
            let entity_id = &entity_id;
            let live_entity = reads_live(trait_name);
            let now: Option<Arc<Value>> = if live_entity { entity_now(trait_name, entity_id).map(Arc::new) } else { None };
            let mut repaints = Vec::new();
            let mut faults = Vec::new();
            for slot in slots.iter_mut().filter(|s| {
                user_now.is_some_and(|u| *s.flushed.user != *u)
                    || locale_moved(&s.flushed, locale_now)
                    || (live_entity && (s.rows_dirty || now.as_ref().is_some_and(|n| s.reads.changed(s.entity.as_value(), n))))
            }) {
                let user_changed = user_now.filter(|u| *slot.flushed.user != **u);
                let mut for_another = false;
                if let Some(user) = user_changed {
                    let viewer = user.get("id").unwrap_or(&Value::Null);
                    let judged = match &slot.judged_for {
                        None => Judged::No,
                        Some(judged_for) if judged_for == viewer => Judged::ForThem,
                        Some(_) => Judged::ForAnother,
                    };
                    slot.flushed = Arc::new(rebind_user(trait_name, &slot.flushed, user, judged));
                    slot.reads = entity_reads(shared, &slot.source, &slot.flushed, 0);
                    if judged == Judged::ForAnother {
                        for_another = true;
                        slot.entity = SharedEntity::from_value(entity_for_viewer(trait_name, entity_id));
                        Arc::make_mut(&mut slot.flushed).set_entity_shared(slot.entity.clone());
                        slot.judged_for = Some(viewer.clone());
                    }
                }
                let locale_changed = locale_moved(&slot.flushed, locale_now);
                if let Some(locale) = locale_now.filter(|_| locale_changed) {
                    slot.flushed = Arc::new(rebind_locale(&slot.flushed, locale));
                }
                let entity_changed = now.as_ref().filter(|n| slot.reads.changed(slot.entity.as_value(), n));
                let rows_changed = live_entity && std::mem::take(&mut slot.rows_dirty);
                let resolved = if entity_changed.is_some() || user_changed.is_some() || locale_changed {
                    let mut flushed = (*slot.flushed).clone();
                    if let Some(meter) = meter {
                        flushed.set_step_meter(Arc::clone(meter));
                    }
                    if let Some(islands) = islands {
                        flushed.set_islands(islands.clone());
                    }
                    let mut live = flushed.clone();
                    live.entity = match entity_changed {
                        Some(now) => SharedEntity::from_arc(Arc::clone(now)),
                        None => slot.entity.clone(),
                    };
                    let memo = self
                        .maps
                        .entry(((trait_name.clone(), held_under.clone()), slot.slot.clone()))
                        .or_default();
                    memo.lock().begin();
                    live.set_map_memo(memo.clone());
                    match resolve_deferred(shared, &slot.source, &flushed, &live, 0) {
                        Ok(resolved) => resolved,
                        // What the last viewer was shown does not stay on the new one's screen.
                        Err(fault) if for_another => {
                            tracing::debug!(target: "almadar:trace:access", trait_name = %trait_name, slot = %slot.slot, %fault, "drawing withheld from a new viewer");
                            Value::Null
                        }
                        Err(fault) => {
                            if let Some(now) = entity_changed {
                                slot.entity = SharedEntity::from_arc(Arc::clone(now));
                            }
                            slot.rows_dirty = rows_changed;
                            faults.push(RepaintFault {
                                slot: slot.slot.clone(),
                                error: fault.to_string(),
                            });
                            continue;
                        }
                    }
                } else {
                    slot.resolved.clone()
                };
                if let Some(now) = entity_changed {
                    slot.entity = SharedEntity::from_arc(Arc::clone(now));
                }
                let resolved = resolved.shared_with(&slot.resolved);
                if rows_changed || !same_allocation(&resolved, &slot.resolved) {
                    let (row_sets, guest_view) = markers_kept(&resolved, slot)
                        .unwrap_or_else(|| (row_sets_in(&resolved), holds_guest_view(&resolved)));
                    slot.resolved = resolved.clone();
                    slot.row_sets = row_sets;
                    slot.guest_view = guest_view;
                    repaints.push(Repaint {
                        slot: slot.slot.clone(),
                        content: resolved,
                        rows_changed,
                    });
                }
            }
            if !repaints.is_empty() || !faults.is_empty() {
                out.push((trait_name.clone(), entity_id.clone(), repaints, faults));
            }
        }
        out
    }
}

/// Whether `a` is `b`'s allocation, which after `shared_with` is exactly whether they are equal.
fn same_allocation(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(_), Value::Object(_)) | (Value::Array(_), Value::Array(_)) => a.shares_allocation(b),
        (Value::String(a), Value::String(b)) => orbital_core_base::value::Shared::ptr_eq(a, b),
        _ => a == b,
    }
}

/// Whether `s` holds the token `name` (`@entity`, `@payload`) as a whole path root.
fn holds_token(s: &str, name: &str) -> bool {
    s.match_indices(name).any(|(at, _)| {
        s[at + name.len()..]
            .chars()
            .next()
            .is_none_or(|c| matches!(c, '.' | '[' | ']'))
    })
}

fn holds_binding(value: &Value, names: &[&str]) -> bool {
    match value {
        Value::String(s) => names.iter().any(|n| holds_token(s, n)),
        Value::Array(items) => items.as_boxed().unwrap_or(&[]).iter().any(|v| holds_binding(v, names)),
        Value::Object(map) => map.values().any(|v| holds_binding(v, names)),
        _ => false,
    }
}

/// A leaf the host re-evaluates against the live entity: it reads `@entity` and no payload.
fn is_marker(shared: &SharedRenders, value: &Value) -> bool {
    #[cfg(test)]
    let counted = || shared.scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let Value::Array(items) = value else {
        #[cfg(test)]
        counted();
        return is_marker_scanned(value);
    };
    if let Some(found) = shared.source_facts.read().get(items).and_then(|(marker, _)| *marker) {
        return found;
    }
    #[cfg(test)]
    counted();
    let marker = is_marker_scanned(value);
    let mut facts = shared.source_facts.write();
    let reads = facts.get(items).and_then(|(_, reads)| reads.clone());
    facts.insert(items, (Some(marker), reads));
    marker
}

fn is_marker_scanned(value: &Value) -> bool {
    holds_binding(value, &["@entity"]) && !holds_binding(value, &["@payload", "@callsitePayload"])
}

/// `source` resolved with every marker leaf read against `live` and everything else against
/// `flushed`; the same leaf split `deferEntityBindings` makes. With `live == flushed` the
/// result is `flushed.resolve_value(source)`.
pub(crate) fn resolve_deferred(
    shared: &SharedRenders,
    source: &Value,
    flushed: &BindingContext,
    live: &BindingContext,
    hops: u8,
) -> Result<Value, EvalError> {
    Ok(match source {
        Value::String(s) => {
            if is_marker(shared, source) {
                return Ok(live.resolve_value_checked(source)?.into_owned());
            }
            if let Some(key) = s.strip_prefix("@config.") {
                if !s.contains(' ') && hops < CONFIG_HOPS {
                    let forwarded = flushed.config.as_object().and_then(|o| o.get(key));
                    if let Some(next) = forwarded.filter(|next| *next != source) {
                        return resolve_deferred(shared, next, flushed, live, hops + 1);
                    }
                }
            }
            flushed.resolve_value_checked(source)?.into_owned()
        }
        Value::Array(items) => {
            let Some(boxed) = items.as_boxed() else { return Ok(source.clone()) };
            let operator = boxed.first().and_then(|head| match head {
                Value::String(op) => Some(op.as_str()),
                _ => None,
            });
            match operator {
                Some("fn") => flushed.resolve_value_checked(source)?.into_owned(),
                Some(op) if get_operator(op).is_some() => {
                    let ctx = if is_marker(shared, source) { live } else { flushed };
                    ctx.resolve_value_checked(source)?.into_owned()
                }
                _ => Value::array(
                    boxed
                        .iter()
                        .map(|item| {
                            if flushed.is_unset_config_binding(item) {
                                Ok(Value::Null)
                            } else {
                                resolve_deferred(shared, item, flushed, live, hops)
                            }
                        })
                        .collect::<Result<Vec<Value>, _>>()?,
                ),
            }
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(_, v)| !flushed.is_unset_config_binding(v))
                .map(|(k, v)| Ok((k.clone(), resolve_deferred(shared, v, flushed, live, hops)?)))
                .collect::<Result<_, EvalError>>()?,
        ),
        other => other.clone(),
    })
}

/// A slot painted in one locale while the viewer now reads another (G-CROSS-941). A slot painted with no locale is
/// not moved by the viewer's first one, so a program or path that never named a locale repaints nothing.
fn locale_moved(flushed: &BindingContext, now: Option<&Value>) -> bool {
    matches!(&*flushed.locale, Value::String(_)) && now.is_some_and(|now| *flushed.locale != *now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    // P-086 R6: a render source's marker verdict and the fields it names are scanned once per allocation, not on every
    // repaint.
    #[test]
    fn a_render_sources_marker_and_reads_are_scanned_once_per_allocation() {
        let source = from_json_value(&json!(["str/concat", "@entity.title", " · ", ["math/add", "@entity.count", 1]])).unwrap();
        let payloaded = from_json_value(&json!(["str/concat", "@entity.title", "@payload.note"])).unwrap();
        let shared = SharedRenders::default();
        let scans = || shared.scans.load(std::sync::atomic::Ordering::Relaxed);
        let (marker, reads) = (is_marker(&shared, &source), fields_named(&shared, &source));
        let after_first = scans();
        assert_eq!((is_marker(&shared, &source), fields_named(&shared, &source)), (marker.clone(), reads.clone()));
        assert_eq!(scans(), after_first, "the same source was scanned again");
        assert!(marker);
        assert_eq!(reads, Reads::Fields(["count".to_string(), "title".to_string()].into_iter().collect()));
        assert_eq!(is_marker(&shared, &payloaded), is_marker_scanned(&payloaded), "control: a payload-reading leaf is no marker");
        assert!(!is_marker(&shared, &payloaded));
        let mut changed = source.clone();
        changed.as_boxed_list_mut().unwrap()[1] = Value::string("@entity.other".to_string());
        assert_eq!(fields_named(&shared, &changed), Reads::Fields(["count".to_string(), "other".to_string()].into_iter().collect()), "control: a changed copy answers for itself");
    }

    #[test]
    fn a_sources_facts_are_shared_across_threads_and_not_across_holders() {
        let source = from_json_value(&json!(["str/concat", "@entity.title"])).unwrap();
        let shared = SharedRenders::default();
        std::thread::scope(|scope| {
            scope.spawn(|| is_marker(&shared, &source)).join().unwrap();
        });
        let after_thread = shared.scans.load(std::sync::atomic::Ordering::Relaxed);
        assert!(is_marker(&shared, &source));
        assert_eq!(shared.scans.load(std::sync::atomic::Ordering::Relaxed), after_thread, "another thread's scan was not seen");
        let other = SharedRenders::default();
        assert!(is_marker(&other, &source));
        assert_eq!(other.scans.load(std::sync::atomic::Ordering::Relaxed), 1, "control: another holder scans for itself");
    }

    fn program() -> Process {
        SessionKey::Program
    }

    #[derive(Default)]
    struct RenderStore {
        part: ProcessRenders,
        shared: SharedRenders,
    }

    impl RenderStore {
        fn record(&mut self, _: &Process, trait_name: &str, entity_id: &str, renders: Vec<Painted>, flushed: &BindingContext) {
            self.part.record(&self.shared, (trait_name, entity_id), renders, flushed, None, self.shared.made_here());
        }

        fn forget_traits<'a>(&mut self, _: &Process, traits: impl IntoIterator<Item = &'a str>) {
            self.part.forget_traits(traits, self.shared.made_here().at);
        }

        fn map_memo(&mut self, trait_name: &str, entity_id: &str, slot: &str) -> SharedMapMemo {
            self.part.map_memo(&self.shared, trait_name, entity_id, slot)
        }

        fn share_with_previous(&self, trait_name: &str, entity_id: &str, slot: &str, content: Value) -> Value {
            share_with_previous(Some(&self.part), &self.shared, trait_name, entity_id, slot, content)
        }

        fn share_source_with_previous(&self, trait_name: &str, entity_id: &str, slot: &str, source: Value) -> Value {
            share_source_with_previous(Some(&self.part), &self.shared, trait_name, entity_id, slot, source)
        }

        fn shows_guest_view(&self, trait_name: &str) -> bool {
            self.part.shows_guest_view(trait_name)
        }

        fn stale<M, L, E, EV, RU, RL>(&mut self, reads: StaleReads<'_, M, L, E, EV, RU, RL>) -> Vec<Stale>
        where
            M: Fn(&str) -> Option<String>,
            L: Fn(&str) -> bool,
            E: Fn(&str, &str) -> Option<Value>,
            EV: Fn(&str, &str) -> Value,
            RU: Fn(&str, &BindingContext, &Value, Judged) -> BindingContext,
            RL: Fn(&BindingContext, &Value) -> BindingContext,
        {
            self.part.stale(&self.shared, reads)
        }
    }

    impl<'a, M, L, E, EV, RU, RL> StaleReads<'a, M, L, E, EV, RU, RL> {
        fn as_user(self, user: &'a Value) -> Self {
            Self { user_now: Some(user), ..self }
        }

        fn in_locale(self, locale: &'a Value) -> Self {
            Self { locale_now: Some(locale), ..self }
        }
    }

    type Mine = fn(&str) -> Option<String>;

    #[test]
    fn a_process_hears_a_row_write_once_in_its_own_turn() {
        let mut store = RenderStore::default();
        let drawn = val(json!(["x"]));
        store.record(&program(), "List", "r1", vec![("main".to_string(), drawn.clone(), drawn, None)], &ctx(json!({}), json!({})));
        store.shared.note_rows_changed(&BTreeSet::from(["Task".to_string()]));
        let all: Mine = |held| Some(held.to_string());
        assert!(store.part.take_rows_written(all).is_empty(), "the writer marked nothing in the process");
        store.part.hear(&store.shared);
        assert_eq!(store.part.take_rows_written(all), BTreeMap::from([("r1".to_string(), BTreeSet::from(["Task".to_string()]))]));
        store.part.hear(&store.shared);
        assert!(store.part.take_rows_written(all).is_empty(), "a write already heard was heard again");
    }

    fn held(held: &str) -> Option<String> {
        Some(held.to_string())
    }

    /// An unmetered read of every held instance, with no `@user` or locale bound.
    fn reads<'a, L, E, RU, RL>(reads_live: L, entity_now: E, rebind_user: RU, rebind_locale: RL) -> StaleReads<'a, Mine, L, E, fn(&str, &str) -> Value, impl Fn(&str, &BindingContext, &Value, Judged) -> BindingContext, RL>
    where
        L: Fn(&str) -> bool,
        E: Fn(&str, &str) -> Option<Value>,
        RU: Fn(&str, &BindingContext, &Value) -> BindingContext,
        RL: Fn(&BindingContext, &Value) -> BindingContext,
    {
        StaleReads { meter: None, islands: None, mine: held, reads_live, entity_now, entity_for_viewer: |_, _| Value::Null, user_now: None, locale_now: None, rebind_user: move |trait_name: &str, flushed: &BindingContext, user: &Value, _| rebind_user(trait_name, flushed, user), rebind_locale }
    }

    fn ctx(entity: serde_json::Value, payload: serde_json::Value) -> BindingContext {
        let mut c = BindingContext::new();
        c.set_entity(from_json_value(&entity).unwrap());
        c.set_payload(from_json_value(&payload).unwrap());
        c
    }

    fn val(v: serde_json::Value) -> Value {
        from_json_value(&v).unwrap()
    }

    #[test]
    fn a_guest_view_is_found_in_a_nested_tree_and_not_in_one_without() {
        assert!(holds_guest_view(&val(json!({ "type": "stack", "children": [{ "type": "box", "children": [{ "type": "guest-view" }] }] }))));
        assert!(!holds_guest_view(&val(json!({ "type": "stack", "children": [{ "type": "box" }] }))));
    }

    #[test]
    fn a_token_is_a_whole_path_root() {
        assert!(holds_token("@entity", "@entity"));
        assert!(holds_token("a @entity.x b", "@entity"));
        assert!(holds_token("@entity[0]", "@entity"));
        assert!(!holds_token("@entityRow.x", "@entity"));
        assert!(!holds_token("entity.x", "@entity"));
    }

    #[test]
    fn with_the_same_entity_the_split_walk_equals_plain_resolution() {
        let c = ctx(json!({ "n": 3 }), json!({ "tag": "t" }));
        let source = val(json!({
            "a": "@entity.n",
            "b": ["x", "@payload.tag", { "c": "n=@entity.n" }],
            "d": ["+", "@entity.n", 1],
            "e": 5
        }));
        assert_eq!(
            resolve_deferred(&SharedRenders::default(), &source, &c, &c, 0).unwrap(),
            c.resolve_value(&source).into_owned()
        );
    }

    #[test]
    fn an_unset_config_knob_is_an_absent_prop_in_a_repaint_as_in_the_first_paint() {
        let mut c = ctx(json!({ "n": 1 }), json!({}));
        c.set_config(val(json!({ "title": "T" })));
        let source = val(
            json!({ "title": "@config.title", "asset": "@config.asset", "rows": ["@config.asset", "@entity.n"] }),
        );
        let plain = c.resolve_value(&source).into_owned();
        assert_eq!(plain, val(json!({ "title": "T", "rows": [null, 1] })));
        assert_eq!(resolve_deferred(&SharedRenders::default(), &source, &c, &c, 0).unwrap(), plain);
    }

    #[test]
    fn control_a_set_config_knob_still_resolves_in_a_repaint() {
        let mut c = ctx(json!({ "n": 1 }), json!({}));
        c.set_config(val(json!({ "asset": { "src": "a.png" } })));
        let source = val(json!({ "asset": "@config.asset" }));
        assert_eq!(
            resolve_deferred(&SharedRenders::default(), &source, &c, &c, 0).unwrap(),
            val(json!({ "asset": { "src": "a.png" } }))
        );
    }

    #[test]
    fn an_entity_only_leaf_follows_the_live_entity() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let live = ctx(json!({ "n": 2 }), json!({}));
        let source = val(
            json!({ "pure": "@entity.n", "embedded": "n=@entity.n", "call": ["+", "@entity.n", 10] }),
        );
        assert_eq!(
            resolve_deferred(&SharedRenders::default(), &source, &flushed, &live, 0).unwrap(),
            val(json!({ "pure": 2, "embedded": "n=2", "call": 12 }))
        );
    }

    #[test]
    fn control_a_leaf_that_also_reads_the_payload_stays_at_the_flushed_entity() {
        let flushed = ctx(json!({ "n": 1 }), json!({ "tag": "t" }));
        let live = ctx(json!({ "n": 2 }), json!({}));
        let source = val(
            json!({ "mixed": "n=@entity.n @payload.tag", "call": ["str/concat", "@entity.n", "@payload.tag"] }),
        );
        let resolved = resolve_deferred(&SharedRenders::default(), &source, &flushed, &live, 0).unwrap();
        assert_eq!(
            resolved.as_object().unwrap().get("mixed"),
            Some(&val(json!("n=1 t")))
        );
    }

    #[test]
    fn a_config_forward_that_uncovers_an_entity_leaf_follows_the_live_entity() {
        let mut flushed = ctx(json!({ "n": 1 }), json!({}));
        flushed.set_config(val(json!({ "body": "@entity.n" })));
        let mut live = flushed.clone();
        live.set_entity(val(json!({ "n": 9 })));
        assert_eq!(
            resolve_deferred(&SharedRenders::default(), &val(json!("@config.body")), &flushed, &live, 0).unwrap(),
            val(json!(9))
        );
    }

    #[test]
    fn control_a_self_forwarding_config_knob_terminates() {
        let mut flushed = ctx(json!({}), json!({}));
        flushed.set_config(val(json!({ "loop": "@config.loop" })));
        let out = resolve_deferred(&SharedRenders::default(), &val(json!("@config.loop")), &flushed, &flushed.clone(), 0);
        assert_eq!(out.unwrap(), val(json!("@config.loop")));
    }

    #[test]
    fn a_render_lambda_body_is_left_for_the_renderer() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let live = ctx(json!({ "n": 2 }), json!({}));
        let source =
            val(json!(["fn", "row", { "type": "typography", "content": "@entity.n @row.name" }]));
        assert_eq!(
            resolve_deferred(&SharedRenders::default(), &source, &flushed, &live, 0).unwrap(),
            flushed.resolve_value(&source).into_owned()
        );
    }

    fn rows(store: &RenderStore, slot: &str) -> Vec<String> {
        store.part.instances[&("App".to_string(), "e".to_string())]
            .iter()
            .find(|s| s.slot == slot)
            .map(|s| s.row_sets.iter().map(|r| r.entity_type.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_marker_in_the_changed_part_of_a_render_is_found_beside_the_parts_it_shares() {
        let flushed = ctx(json!({}), json!({}));
        let mut store = RenderStore::default();
        let reference = RowSetRef { entity_type: "Task".into(), ids: vec![], total: 0, query: Default::default() };
        let marker = orbital_core_base::row_set::row_set_marker(&reference).expect("a readable reference");
        let first = val(json!({ "children": [{ "id": "a", "n": 1 }, { "id": "b", "n": 1 }] }));
        store.record(&program(), "App", "e", vec![("main".into(), first.clone(), first.clone(), None)], &flushed);
        assert!(rows(&store, "main").is_empty());
        let plain = val(json!({ "children": [{ "id": "a", "n": 1 }, { "id": "b", "n": 2 }] }));
        let plain = store.share_with_previous("App", "e", "main", plain);
        store.record(&program(), "App", "e", vec![("main".into(), plain.clone(), plain.clone(), None)], &flushed);
        assert!(rows(&store, "main").is_empty(), "control: a change with no marker carries none");
        assert!(!store.shows_guest_view("App"), "control: a change with no guest-view shows none");
        let mut with = match plain.clone() {
            Value::Object(map) => (*map).clone(),
            other => panic!("an object, not {other:?}"),
        };
        with.insert("rows".to_string().into(), marker.clone());
        with.insert("guest".to_string().into(), val(json!({ "type": "guest-view" })));
        let marked = store.share_with_previous("App", "e", "main", Value::object(with));
        store.record(&program(), "App", "e", vec![("main".into(), marked.clone(), marked.clone(), None)], &flushed);
        assert_eq!(rows(&store, "main"), vec!["Task".to_string()], "a marker added beside shared parts is found");
        assert!(store.shows_guest_view("App"), "a guest-view added beside shared parts is found");
        let again = val(json!({ "children": [{ "id": "a", "n": 1 }, { "id": "b", "n": 3 }] }));
        let mut again = match again {
            Value::Object(map) => (*map).clone(),
            other => panic!("an object, not {other:?}"),
        };
        again.insert("rows".to_string().into(), marker);
        again.insert("guest".to_string().into(), val(json!({ "type": "guest-view" })));
        let again = store.share_with_previous("App", "e", "main", Value::object(again));
        store.record(&program(), "App", "e", vec![("main".into(), again.clone(), again.clone(), None)], &flushed);
        assert_eq!(rows(&store, "main"), vec!["Task".to_string()], "a marker the previous render held and this one shares stays found");
        assert!(store.shows_guest_view("App"));
    }

    #[test]
    fn a_trait_shows_a_guest_view_while_any_slot_holds_one_and_not_after_it_clears() {
        let flushed = ctx(json!({}), json!({}));
        let mut store = RenderStore::default();
        let guest = val(json!({ "type": "stack", "children": [{ "type": "guest-view" }] }));
        let plain = val(json!({ "type": "stack", "children": [] }));
        store.record(&program(), "App", "e", vec![("main".into(), guest.clone(), guest.clone(), None)], &flushed);
        assert!(store.shows_guest_view("App"), "a slot holding a guest-view shows one");
        store.record(&program(), "App", "e", vec![("side".into(), plain.clone(), plain.clone(), None)], &flushed);
        assert!(store.shows_guest_view("App"), "another slot painting leaves the guest-view shown");
        let again = store.share_with_previous("App", "e", "main", guest.clone().shared_with(&Value::Null));
        store.record(&program(), "App", "e", vec![("main".into(), guest.clone(), again, None)], &flushed);
        assert!(store.shows_guest_view("App"), "the same allocation painted again still shows it");
        store.record(&program(), "App", "e", vec![("main".into(), plain.clone(), plain.clone(), None)], &flushed);
        assert!(!store.shows_guest_view("App"), "control: once no slot holds one, none is shown");
        store.record(&program(), "App", "e", vec![("main".into(), guest.clone(), guest.clone(), None)], &flushed);
        store.record(&program(), "App", "e", vec![("main".into(), Value::Null, Value::Null, None)], &flushed);
        assert!(!store.shows_guest_view("App"), "a cleared slot shows none");
    }

    #[test]
    fn a_repaint_keeps_the_allocation_of_every_part_the_change_did_not_touch() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let mut store = RenderStore::default();
        let source = val(json!({ "children": [{ "id": "hud", "content": "@entity.n" }, { "id": "logo", "content": "static" }] }));
        let first = val(json!({ "children": [{ "id": "hud", "content": 1 }, { "id": "logo", "content": "static" }] }));
        store.record(&program(), "Hud", "e", vec![("main".into(), source, first.clone(), None)], &flushed);
        let now = val(json!({ "n": 2 }));
        let out = store.stale(reads(|_| true, |_, _| Some(now.clone()), |_, c, _| c.clone(), |c, _| c.clone()));
        let content = &out[0].2[0].content;
        let kids = |v: &Value| match v.get("children") {
            Some(Value::Array(items)) => items.as_boxed().unwrap().to_vec(),
            other => panic!("children, not {other:?}"),
        };
        assert!(same_allocation(&kids(content)[1], &kids(&first)[1]), "the untouched sibling is the previous allocation");
        assert!(!same_allocation(&kids(content)[0], &kids(&first)[0]), "control: the changed leaf's parent is new");
        let shared = store.share_with_previous("Hud", "e", "main", content.clone().shared_with(&Value::Null));
        assert!(same_allocation(&shared, content), "a recorded render equal to the shown one is that allocation");
        let fresh = val(json!({ "children": [] }));
        assert!(!same_allocation(&store.share_with_previous("Hud", "e", "other", fresh.clone()), content), "control: another slot shares nothing");
    }

    #[test]
    fn stale_repaints_only_changed_marker_slots_and_then_settles() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let mut store = RenderStore::default();
        store.record(&program(), 
            "Hud",
            "e",
            vec![
                (
                    "hud".into(),
                    val(json!({ "content": "@entity.n" })),
                    val(json!({ "content": 1 })),
                    None,
                ),
                (
                    "fixed".into(),
                    val(json!({ "content": "static" })),
                    val(json!({ "content": "static" })),
                    None,
                ),
            ],
            &flushed,
        );
        let now = val(json!({ "n": 2 }));
        let first = store.stale(reads(|_| true, |_, _| Some(now.clone()), |_, c, _| c.clone(), |c, _| c.clone()));
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].2,
            vec![Repaint {
                slot: "hud".into(),
                content: val(json!({ "content": 2 })),
                rows_changed: false
            }]
        );
        assert!(store.stale(reads(|_| true, |_, _| Some(now.clone()), |_, c, _| c.clone(), |c, _| c.clone())).is_empty());
    }

    // EXEC-RENDER-9a: an operator call of a slot's source answers what it answered last time while what it reads is the
    // same; a changed field it reads, an operator that is not pure, a changed locale and an applied lambda value each
    // run it again.
    #[test]
    fn exec_render_9a_a_calls_answer_is_reused_only_while_what_it_reads_is_the_same() {
        let mut store = RenderStore::default();
        let memo = store.map_memo("Card", "e", "main");
        let (messages, catalogs): (Arc<std::collections::HashMap<String, String>>, Arc<std::collections::HashMap<String, Arc<std::collections::HashMap<String, String>>>>) = Default::default();
        let render = |source: &Value, entity: Value, locale: &str| {
            let mut under = BindingContext::new();
            under.set_entity(entity);
            under.set_i18n(Value::string(locale.to_string()), Arc::clone(&messages), Arc::clone(&catalogs));
            under.set_map_memo(memo.clone());
            under.resolve_value_checked(source).unwrap().into_owned()
        };
        let reused = || memo.lock().subtrees_reused();
        let named = |name: &str| val(json!({ "name": name, "rows": [{ "name": "a" }] }));

        let source = val(json!({ "t": ["str/concat", "@entity.name", "!"] }));
        assert_eq!(render(&source, named("x"), "en"), val(json!({ "t": "x!" })));
        let before = reused();
        assert_eq!(render(&source, named("x"), "en"), val(json!({ "t": "x!" })));
        assert_eq!(reused(), before + 1, "the same field read answers the kept value");
        assert_eq!(render(&source, named("y"), "en"), val(json!({ "t": "y!" })), "control: a changed field runs the call again");
        assert_eq!(reused(), before + 1);

        let random = val(json!({ "t": ["time/isPast", "2000-01-01T00:00:00Z"] }));
        render(&random, named("x"), "en");
        let before = reused();
        render(&random, named("x"), "en");
        assert_eq!(reused(), before, "control: an operator that is not pure is never answered from what was kept");

        let direction = val(json!({ "t": ["i18n/direction"] }));
        let en = render(&direction, named("x"), "en");
        let before = reused();
        assert_eq!(render(&direction, named("x"), "en"), en);
        assert_eq!(reused(), before + 1, "the same locale answers the kept value");
        let ar = render(&direction, named("x"), "ar");
        assert_eq!(reused(), before + 1, "control: a changed locale runs a locale reader again");
        assert_ne!(ar, en);

        let lambda = val(json!({ "t": ["array/map", "@entity.rows", ["if", true, ["fn", "r", ["str/concat", "@r.name", "?"]], null]] }));
        assert_eq!(render(&lambda, named("x"), "en"), val(json!({ "t": ["a?"] })));
        let before = reused();
        render(&lambda, named("x"), "en");
        assert_eq!(reused(), before, "control: a call that applied a lambda value is not kept");
    }

    #[test]
    fn a_repaint_computes_only_the_mapped_rows_that_changed_and_a_cleared_slot_keeps_nothing() {
        let rows = |second: Value| {
            let mut fields = orbital_core_base::value::value_map_with_capacity(1);
            fields.insert("rows".to_string().into(), Value::array(vec![val(json!({ "name": "a" })), second]));
            Value::object(fields)
        };
        let kept = val(json!({ "name": "b" }));
        let source = val(json!({ "items": ["array/map", "@entity.rows", ["fn", "r", { "label": ["str/concat", "@r.name", "!"] }]] }));
        let mut flushed = BindingContext::new();
        let first = rows(kept.clone());
        let a = first.as_object().unwrap().get("rows").unwrap().as_boxed_list().unwrap()[0].clone();
        flushed.set_entity(first);
        let mut store = RenderStore::default();
        let memo = store.map_memo("List", "e", "main");
        let mut under = flushed.clone();
        under.set_map_memo(memo.clone());
        let resolved = under.resolve_value_checked(&source).unwrap().into_owned();
        assert_eq!(memo.lock().counts(), (0, 2), "control: the first render computes both rows");
        store.record(&program(), "List", "e", vec![("main".into(), source.clone(), resolved, None)], &flushed);

        let mut fields = orbital_core_base::value::value_map_with_capacity(1);
        fields.insert("rows".to_string().into(), Value::array(vec![a, val(json!({ "name": "c" }))]));
        let now = Value::object(fields);
        let repaints = store.stale(reads(|_| true, |_, _| Some(now.clone()), |_, c, _| c.clone(), |c, _| c.clone()));
        assert_eq!(repaints[0].2[0].content, val(json!({ "items": [{ "label": "a!" }, { "label": "c!" }] })));
        assert_eq!(memo.lock().counts(), (1, 3), "the repaint answers row a from the first render and computes only the new row");

        let read = || val(json!({ "items": ["array/map", "@entity.rows", ["fn", "r", { "label": ["str/concat", "@r.name", "!"] }]] }));
        let mut fields = orbital_core_base::value::value_map_with_capacity(1);
        let a = now.as_object().unwrap().get("rows").unwrap().as_boxed_list().unwrap()[0].clone();
        fields.insert("rows".to_string().into(), Value::array(vec![a, val(json!({ "name": "e" }))]));
        let mut live = flushed.clone();
        live.set_entity(Value::object(fields));
        let step = |store: &mut RenderStore, source: &Value| {
            let mut under = live.clone();
            under.set_map_memo(store.map_memo("List", "e", "main"));
            under.resolve_value_checked(source).unwrap().into_owned()
        };
        let shared = store.share_source_with_previous("List", "e", "main", read());
        let resolved = step(&mut store, &shared);
        assert_eq!(memo.lock().counts(), (2, 4), "a step reads its source anew: shared with the slot's last source, the unchanged row is answered from what was kept");
        store.record(&program(), "List", "e", vec![("main".into(), read(), resolved, None)], &live);
        let again = store.share_source_with_previous("List", "e", "main", read());
        let whole = memo.lock().subtrees_reused();
        step(&mut store, &again);
        assert_eq!(memo.lock().counts(), (2, 4), "EXEC-RENDER-9a: the map reads the same rows, so the call answers what it answered last time and maps nothing");
        assert_eq!(memo.lock().subtrees_reused(), whole + 1);
        step(&mut store, &read());
        assert_eq!(memo.lock().counts(), (2, 6), "control: the source as read, in its own allocations, is another call and callback and computes both rows");

        store.record(&program(), "List", "e", vec![("main".into(), Value::Null, Value::Null, None)], &flushed);
        assert_eq!(store.map_memo("List", "e", "main").lock().counts(), (0, 0), "a cleared slot starts with nothing kept");
    }

    #[test]
    fn a_slot_reads_the_entity_fields_its_marker_leaves_name() {
        let flushed = ctx(json!({}), json!({}));
        let reads = |source: serde_json::Value| entity_reads(&SharedRenders::default(), &val(source), &flushed, 0);
        let fields = |names: &[&str]| Reads::Fields(names.iter().map(|n| n.to_string()).collect());
        assert_eq!(reads(json!({ "a": "@entity.n", "b": ["+", "@entity.m.x", 1] })), fields(&["m", "n"]));
        assert_eq!(reads(json!({ "a": "@entity" })), Reads::All, "the whole entity read is every field");
        assert_eq!(reads(json!(["object/get", "@entity", "n"])), Reads::All, "an operator handed the whole entity reads every field");
        assert_eq!(reads(json!({ "a": "static", "b": ["+", "@payload.n", "@entity.n"] })), fields(&[]), "control: a leaf that reads the payload is resolved at flush, not against the live entity");
        assert_eq!(reads(json!(["fn", "x", "@entity.n"])), fields(&[]), "control: a render lambda is the renderer's");
    }

    #[test]
    fn a_config_knob_that_forwards_to_an_entity_leaf_reads_that_field() {
        let mut flushed = ctx(json!({}), json!({}));
        flushed.set_config(val(json!({ "label": "@entity.title" })));
        assert_eq!(entity_reads(&SharedRenders::default(), &val(json!({ "a": "@config.label" })), &flushed, 0), Reads::Fields(["title".to_string()].into_iter().collect()));
    }

    #[test]
    fn a_change_to_a_field_no_leaf_reads_does_not_resolve_the_slot_again() {
        let flushed = ctx(json!({ "n": 1, "scroll": 0 }), json!({}));
        let mut store = RenderStore::default();
        store.record(&program(), "Hud", "e", vec![("hud".into(), val(json!({ "content": "@entity.n" })), val(json!({ "content": 1 })), None)], &flushed);
        assert!(
            store.stale(reads(|_| true, |_, _| Some(val(json!({ "n": 1, "scroll": 5 }))), |_, c, _| c.clone(), |c, _| c.clone())).is_empty(),
            "only a field the slot does not read changed"
        );
        let out = store.stale(reads(|_| true, |_, _| Some(val(json!({ "n": 2, "scroll": 5 }))), |_, c, _| c.clone(), |c, _| c.clone()));
        assert_eq!(out.len(), 1, "control: the field the slot reads changed, so it repaints");
        assert_eq!(out[0].2[0].content, val(json!({ "content": 2 })));
    }

    #[test]
    fn an_instance_the_kernel_reports_unwritten_is_not_read_and_a_new_user_still_repaints_it() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let mut store = RenderStore::default();
        store.record(&program(), 
            "Hud",
            "e",
            vec![(
                "hud".into(),
                val(json!({ "content": "@entity.n", "who": "@user.name" })),
                val(json!({ "content": 1, "who": null })),
                None,
            )],
            &flushed,
        );
        assert!(
            store.stale(reads(|_| true, |_, _| None, |_, c, _| c.clone(), |c, _| c.clone())).is_empty(),
            "an instance nothing wrote since its paint is not read again"
        );
        let user = val(json!({ "name": "ann" }));
        let rebind = |_: &str, c: &BindingContext, u: &Value| {
            let mut c = c.clone();
            c.set_user(u.clone());
            c
        };
        let out = store.stale(reads(|_| true, |_, _| None, rebind, |c, _| c.clone()).as_user(&user));
        assert_eq!(out.len(), 1, "a changed @user repaints an instance nothing wrote");
        let out = store.stale(reads(|_| true, |_, _| Some(val(json!({ "n": 2 }))), rebind, |c, _| c.clone()).as_user(&user));
        assert_eq!(out.len(), 1, "control: a written instance whose entity changed repaints");
    }

    fn painted_in(locale: Option<&str>) -> (RenderStore, BindingContext) {
        let mut flushed = ctx(json!({ "n": 1 }), json!({}));
        if let Some(locale) = locale {
            flushed.set_i18n(Value::string(locale), Default::default(), Default::default());
        }
        let mut store = RenderStore::default();
        store.record(&program(),
            "Hud",
            "e",
            vec![("hud".into(), val(json!(["str/concat", "@entity.n", "@locale"])), val(json!("1en")), None)],
            &flushed,
        );
        (store, flushed)
    }

    fn relocale(c: &BindingContext, locale: &Value) -> BindingContext {
        let mut c = c.clone();
        c.set_i18n(locale.clone(), Default::default(), Default::default());
        c
    }

    #[test]
    fn control_a_slot_painted_with_no_locale_is_not_repainted_for_the_viewers_first_locale() {
        let (mut store, _) = painted_in(None);
        let en = Value::string("en");
        assert!(store.stale(reads(|_| true, |_, _| None, |_, c, _| c.clone(), relocale).in_locale(&en)).is_empty());
        assert!(store.stale(reads(|_| true, |_, _| None, |_, c, _| c.clone(), relocale).in_locale(&en)).is_empty());
    }

    #[test]
    fn a_locale_change_repaints_a_trait_the_client_does_not_own_with_the_entity_it_painted() {
        let (mut store, _) = painted_in(Some("en"));
        let en = Value::string("en");
        let sl = Value::string("sl");
        let unread = |_: &str, _: &str| -> Option<Value> { panic!("a trait the client does not own never reads its entity") };
        assert!(store.stale(reads(|_| false, unread, |_, c, _| c.clone(), relocale).in_locale(&en)).is_empty(), "control: the painted locale repaints nothing");
        let out = store.stale(reads(|_| false, unread, |_, c, _| c.clone(), relocale).in_locale(&sl));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].2[0].content, val(json!("1sl")), "repainted in the bound locale over the entity it was painted with");
        assert!(store.stale(reads(|_| false, unread, |_, c, _| c.clone(), relocale).in_locale(&sl)).is_empty(), "and settles");
    }

    #[test]
    fn a_locale_change_repaints_with_the_current_entity_once() {
        let (mut store, _) = painted_in(Some("en"));
        let en = Value::string("en");
        let sl = Value::string("sl");
        let moved = store.stale(reads(|_| true, |_, _| Some(val(json!({ "n": 2 }))), |_, c, _| c.clone(), relocale).in_locale(&en));
        assert_eq!(moved.len(), 1, "control: the entity write repaints in the painted locale");
        let out = store.stale(reads(|_| true, |_, _| None, |_, c, _| c.clone(), relocale).in_locale(&sl));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].2[0].content, val(json!("2sl")), "the repaint carries the entity as last read, never the first paint's");
        assert!(store.stale(reads(|_| true, |_, _| None, |_, c, _| c.clone(), relocale).in_locale(&sl)).is_empty(), "and settles");
    }

    #[test]
    fn control_a_trait_the_client_does_not_own_is_skipped() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let mut store = RenderStore::default();
        store.record(&program(), 
            "Hud",
            "e",
            vec![("hud".into(), val(json!("@entity.n")), val(json!(1)), None)],
            &flushed,
        );
        assert!(store
            .stale(reads(|_| false, |_, _| Some(val(json!({ "n": 2 }))), |_, c, _| c.clone(), |c, _| c.clone()))
            .is_empty());
    }

    #[test]
    fn a_null_source_clears_the_slot() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let mut store = RenderStore::default();
        store.record(&program(), 
            "Hud",
            "e",
            vec![("hud".into(), val(json!("@entity.n")), val(json!(1)), None)],
            &flushed,
        );
        store.record(&program(), 
            "Hud",
            "e",
            vec![("hud".into(), Value::Null, Value::Null, None)],
            &flushed,
        );
        assert!(store
            .stale(reads(|_| true, |_, _| Some(val(json!({ "n": 2 }))), |_, c, _| c.clone(), |c, _| c.clone()))
            .is_empty());
    }

    #[test]
    fn forgetting_a_trait_drops_only_that_trait() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let mut store = RenderStore::default();
        for t in ["A", "B"] {
            store.record(&program(), 
                t,
                "e",
                vec![("s".into(), val(json!("@entity.n")), val(json!(1)), None)],
                &flushed,
            );
        }
        store.forget_traits(&program(), ["A"]);
        let out = store.stale(reads(|_| true, |_, _| Some(val(json!({ "n": 2 }))), |_, c, _| c.clone(), |c, _| c.clone()));
        assert_eq!(
            out.iter()
                .map(|(t, _, _, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["B"]
        );
    }
    #[test]
    fn an_unchanged_repaint_scans_nothing_and_a_changed_config_or_source_rescans() {
        let scans = |store: &RenderStore| store.shared.scans.load(std::sync::atomic::Ordering::Relaxed);
        let source = val(json!("@entity.title"));
        let mut flushed = ctx(json!({ "title": "t" }), json!({}));
        flushed.set_config(val(json!({ "k": 1 })));
        let mut store = RenderStore::default();
        let paint = |store: &mut RenderStore, source: &Value, flushed: &BindingContext| {
            store.record(&program(), "App", "e", vec![("main".into(), source.clone(), source.clone(), None)], flushed);
        };
        paint(&mut store, &source, &flushed);
        let first = scans(&store);
        assert!(first > 0);
        paint(&mut store, &source, &flushed);
        assert_eq!(scans(&store), first, "an unchanged repaint scanned the source");
        flushed.set_config(val(json!({ "k": 2 })));
        paint(&mut store, &source, &flushed);
        assert!(scans(&store) > first, "a changed config did not rescan");
        let after_config = scans(&store);
        paint(&mut store, &val(json!("@entity.other")), &flushed);
        assert!(scans(&store) > after_config, "a changed source did not rescan");
    }

    #[test]
    fn replacing_a_slot_moves_it_to_the_end_as_before() {
        let mut flushed = ctx(json!({}), json!({}));
        flushed.set_config(val(json!({})));
        let mut store = RenderStore::default();
        let a = val(json!({ "type": "a" }));
        let b = val(json!({ "type": "b" }));
        store.record(&program(), "App", "e", vec![("one".into(), a.clone(), a.clone(), None), ("two".into(), b.clone(), b.clone(), None)], &flushed);
        store.record(&program(), "App", "e", vec![("one".into(), a.clone(), a.clone(), None)], &flushed);
        let order: Vec<_> = store.part.instances[&("App".to_string(), "e".to_string())].iter().map(|s| s.slot.as_str()).collect();
        assert_eq!(order, vec!["two", "one"]);
    }
}
