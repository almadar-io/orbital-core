//! What each mounted trait last rendered, kept so an entity change repaints it.
//!
//! The web carries a `render-ui` leaf that reads `@entity` (and no `@payload`) as a
//! `RenderBindingMarker` and re-evaluates it against the live entity on every paint
//! (`deferEntityBindings` in `almadar-runtime`, `resolveRenderBindingMarkers` in
//! `almadar-ui`). A kernel hands its host fully resolved content, so it keeps the same
//! split itself: the unresolved source of each rendered slot, the bindings it was
//! flushed with, and the `@entity` it was resolved against. [`RenderStore::stale`]
//! re-resolves only the marker leaves against the entity as it is now.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::row_query::row_sets_in;
use orbital_core_base::error::EvalError;
use orbital_core_base::row_set::RowSetRef;
use orbital_core_base::session_key::{split_held_key, SessionKey};
use orbital_core_base::shared_entity::SharedEntity;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContext;
use orbital_core_eval::evaluator::map_memo::SharedMapMemo;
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
    /// A kernel write touched an entity type one of `row_sets` points at since the slot last painted.
    rows_dirty: bool,
    /// The `@entity` fields the slot's marker leaves read: a change to any other field leaves it as it is.
    reads: Reads,
    /// Whether the resolved content holds a `guest-view` node, read once when the slot is painted.
    guest_view: bool,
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
fn entity_reads(source: &Value, flushed: &BindingContext, hops: u8) -> Reads {
    match source {
        Value::String(s) => {
            if is_marker(source) {
                return fields_named(source);
            }
            if let Some(key) = s.strip_prefix("@config.") {
                if !s.contains(' ') && hops < CONFIG_HOPS {
                    let forwarded = flushed.config.as_object().and_then(|o| o.get(key));
                    if let Some(next) = forwarded.filter(|next| *next != source) {
                        return entity_reads(next, flushed, hops + 1);
                    }
                }
            }
            Reads::none()
        }
        Value::Array(items) => {
            let operator = items.first().and_then(|head| match head {
                Value::String(op) => Some(op.as_str()),
                _ => None,
            });
            match operator {
                Some("fn") => Reads::none(),
                Some(op) if get_operator(op).is_some() => {
                    if is_marker(source) {
                        fields_named(source)
                    } else {
                        Reads::none()
                    }
                }
                _ => items.iter().fold(Reads::none(), |acc, item| acc.union(entity_reads(item, flushed, hops))),
            }
        }
        Value::Object(map) => map.values().fold(Reads::none(), |acc, v| acc.union(entity_reads(v, flushed, hops))),
        _ => Reads::none(),
    }
}

/// Every `@entity.<field>` a value names; a bare `@entity` names them all.
fn fields_named(value: &Value) -> Reads {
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
        Value::Array(items) => items.iter().fold(Reads::none(), |acc, v| acc.union(fields_named(v))),
        Value::Object(map) => map.values().fold(Reads::none(), |acc, v| acc.union(fields_named(v))),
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

/// The process a render operation acts for: another process's renders are never read or dropped by it.
pub(crate) type Process = SessionKey;

/// The process an id renders are held under belongs to; `None` for a reserved id, which holds nothing.
fn owner_of(held_under: &str) -> Option<Process> {
    SessionKey::of(split_held_key(held_under).1).ok()
}

/// What one process last rendered, in `(trait, entity id)` order: dropped as one value with the process.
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
}

impl ProcessRenders {
    /// What this part holds: instances, host paints, guest-view marks, pending row writes and map memos.
    pub(crate) fn held(&self) -> usize {
        self.instances.len() + self.host_paints.len() + self.guest_view_traits.len() + self.rows_written.len() + self.maps.len()
    }
}

/// Every process's renders, by process.
#[derive(Debug, Default)]
pub(crate) struct RenderStore {
    parts: BTreeMap<Process, ProcessRenders>,
}

fn holds_guest_view(value: &Value) -> bool {
    match value {
        Value::Object(node) => {
            matches!(node.get("type"), Some(Value::String(t)) if t.as_str() == "guest-view")
                || node.values().any(holds_guest_view)
        }
        Value::Array(items) => items.iter().any(holds_guest_view),
        _ => false,
    }
}

impl RenderStore {
    /// `renders` are one transition's `render-ui` effects in run order, as
    /// `(slot, unresolved source, resolved content)`; `flushed` is the context they resolved
    /// against. A null source clears its slot, as it does on the host.
    pub(crate) fn record(
        &mut self,
        viewer: &Process,
        trait_name: &str,
        entity_id: &str,
        renders: Vec<(
            String,
            Value,
            Value,
            Option<orbital_core_eval::evaluator::context::LocalScope>,
        )>,
        flushed: &BindingContext,
    ) {
        if renders.is_empty() {
            return;
        }
        // A kept render repaints in later steps: the ledger of the step that painted it has ended.
        let flushed = {
            let mut kept = flushed.clone();
            kept.set_step_role(orbital_core_eval::evaluator::context::StepRole { ledger: None, ..flushed.step_role().clone() });
            Arc::new(kept)
        };
        let instance = (trait_name.to_string(), entity_id.to_string());
        for (slot, source, resolved, scope) in renders {
            let source = match self.previous(&instance, &slot) {
                Some(previous) => source.shared_with(&previous.source),
                None => source,
            };
            let part = self.parts.entry(viewer.clone()).or_default();
            part.host_paints.remove(&(trait_name.to_string(), slot.clone()));
            let slots = part.instances.entry(instance.clone()).or_default();
            slots.retain(|s| s.slot != slot);
            if source.is_null() {
                part.maps.remove(&((trait_name.to_string(), entity_id.to_string()), slot));
                continue;
            }
            let flushed = match &scope {
                Some(scope) => Arc::new(flushed.with_local_scope(scope)),
                None => flushed.clone(),
            };
            slots.push(RenderedSlot {
                slot,
                reads: entity_reads(&source, &flushed, 0),
                source,
                entity: flushed.entity.clone(),
                flushed,
                row_sets: row_sets_in(&resolved),
                guest_view: holds_guest_view(&resolved),
                resolved,
                rows_dirty: false,
            });
        }
        if let Some(part) = self.parts.get_mut(viewer) {
            if part.instances.get(&instance).is_some_and(Vec::is_empty) {
                part.instances.remove(&instance);
            }
        }
        self.refresh_guest_views(viewer, trait_name);
    }

    fn part_of(&self, held_under: &str) -> Option<&ProcessRenders> {
        self.parts.get(&owner_of(held_under)?)
    }

    #[cfg(test)]
    pub(crate) fn kept(&self, trait_name: &str, entity_id: &str, slot: &str) -> Option<(Value, Value)> {
        let slots = self.part_of(entity_id)?.instances.get(&(trait_name.to_string(), entity_id.to_string()))?;
        slots.iter().find(|s| s.slot == slot).map(|s| (s.source.clone(), s.resolved.clone()))
    }

    /// `content` with every subtree equal to what `slot` of this instance last resolved handed back as that
    /// allocation, so a downstream stage can skip an unchanged part by identity.
    pub(crate) fn share_with_previous(&self, trait_name: &str, entity_id: &str, slot: &str, content: Value) -> Value {
        let instance = (trait_name.to_string(), entity_id.to_string());
        let previous = self.previous(&instance, slot);
        match previous {
            Some(previous) => content.shared_with(&previous.resolved),
            None => content,
        }
    }

    /// What `slot` last rendered that a new render may share equal parts with: this instance's own, else any other
    /// instance's of the trait (another session's row). Only allocations are shared, never what an instance holds: a
    /// part that differs stays the new render's own.
    fn previous(&self, instance: &Instance, slot: &str) -> Option<&RenderedSlot> {
        let of = |slots: &'_ Vec<RenderedSlot>| slots.iter().position(|s| s.slot == slot);
        if let Some(slots) = self.part_of(&instance.1).and_then(|part| part.instances.get(instance)) {
            if let Some(at) = of(slots) {
                return slots.get(at);
            }
        }
        self.parts.values().find_map(|part| {
            part.instances
                .range((instance.0.clone(), String::new())..)
                .take_while(|((held_by, _), _)| *held_by == instance.0)
                .find_map(|(_, slots)| of(slots).and_then(|at| slots.get(at)))
        })
    }

    /// `source` with every part equal to the source `slot` of this instance last rendered handed back as that
    /// allocation: a step reads its `render-ui` out of the program anew, and what the slot kept is found by
    /// allocation (EXEC-RENDER-9).
    pub(crate) fn share_source_with_previous(&self, trait_name: &str, entity_id: &str, slot: &str, source: Value) -> Value {
        let instance = (trait_name.to_string(), entity_id.to_string());
        let previous = self.previous(&instance, slot);
        match previous {
            Some(previous) => source.shared_with(&previous.source),
            None => source,
        }
    }

    /// What `slot` of this instance kept from its last render's maps, with a render of it begun: the memo the
    /// slot's content resolves under.
    pub(crate) fn map_memo(&mut self, trait_name: &str, entity_id: &str, slot: &str) -> SharedMapMemo {
        let key = ((trait_name.to_string(), entity_id.to_string()), slot.to_string());
        let own = owner_of(entity_id);
        let kept = own.as_ref().and_then(|process| self.parts.get(process)).and_then(|part| part.maps.get(&key));
        let memo = match kept {
            Some(memo) => memo.clone(),
            None => {
                let memo = SharedMapMemo::default();
                let other = self.parts.values().find_map(|part| {
                    part.maps
                        .range(((trait_name.to_string(), String::new()), String::new())..)
                        .take_while(|(((held_by, _), _), _)| held_by == trait_name)
                        .find(|((_, held_slot), _)| held_slot == slot)
                        .map(|(_, other)| other)
                });
                if let Some(other) = other {
                    memo.lock().share_calls(&other.lock());
                }
                if let Some(process) = own {
                    self.parts.entry(process).or_default().maps.insert(key, memo.clone());
                }
                memo
            }
        };
        memo.lock().begin();
        memo
    }

    /// How many trait instances hold a render.
    pub(crate) fn instance_count(&self) -> usize {
        self.parts.values().map(|part| part.instances.len()).sum()
    }

    /// How many slots keep a map memo.
    pub(crate) fn map_count(&self) -> usize {
        self.parts.values().map(|part| part.maps.len()).sum()
    }

    pub(crate) fn host_paint_count(&self) -> usize {
        self.parts.values().map(|part| part.host_paints.len()).sum()
    }

    pub(crate) fn rows_written_count(&self) -> usize {
        self.parts.values().flat_map(|part| part.rows_written.values()).map(BTreeSet::len).sum()
    }

    pub(crate) fn slot_count(&self) -> usize {
        self.parts.values().flat_map(|part| part.instances.values()).map(Vec::len).sum()
    }

    /// What `process` holds of renders.
    #[cfg(test)]
    pub(crate) fn held_for(&self, process: &Process) -> usize {
        self.parts.get(process).map_or(0, ProcessRenders::held)
    }

    /// The slots `process` holds painted by `trait_name`, on any instance.
    #[cfg(test)]
    pub(crate) fn held_for_trait(&self, process: &Process, trait_name: &str) -> usize {
        self.parts.get(process).map_or(0, |part| {
            part.instances.iter().filter(|((t, _), _)| t == trait_name).map(|(_, slots)| slots.len()).sum()
        })
    }

    /// `process` ended: everything it rendered goes with it.
    pub(crate) fn drop_process(&mut self, process: &Process) {
        self.parts.remove(process);
    }

    /// Whether `trait_name` shows a `guest-view` on any slot, without allocating.
    pub(crate) fn shows_guest_view(&self, session: Option<&str>, trait_name: &str) -> bool {
        SessionKey::of(session)
            .ok()
            .and_then(|process| self.parts.get(&process))
            .is_some_and(|part| part.guest_view_traits.contains(trait_name))
    }

    fn refresh_guest_views(&mut self, viewer: &Process, trait_name: &str) {
        let Some(part) = self.parts.get_mut(viewer) else {
            return;
        };
        let shows = part.instances.iter().filter(|((t, _), _)| t == trait_name).flat_map(|(_, slots)| slots.iter()).any(|s| s.guest_view)
            || part.host_paints.iter().any(|((t, _), content)| t == trait_name && holds_guest_view(content));
        if shows {
            part.guest_view_traits.insert(trait_name.to_string());
        } else {
            part.guest_view_traits.remove(trait_name);
        }
        if part.held() == 0 {
            self.parts.remove(viewer);
        }
    }

    /// What `trait_name` last painted on each slot, as the content the host holds, in paint order.
    pub(crate) fn held(&self, trait_name: &str, entity_id: &str) -> Vec<(String, Value)> {
        self.part_of(entity_id)
            .and_then(|part| part.instances.get(&(trait_name.to_string(), entity_id.to_string())))
            .into_iter()
            .flatten()
            .map(|s| (s.slot.clone(), s.resolved.clone()))
            .collect()
    }

    /// What `trait_name` shows on each slot for `entity_id`: the kernel's own renders, and the host's paints of the
    /// slots it painted since, in paint order.
    pub(crate) fn shown(&self, session: Option<&str>, trait_name: &str, entity_id: &str) -> Vec<(String, Value)> {
        let mut out = self.held(trait_name, entity_id);
        let painted = SessionKey::of(session).ok().and_then(|process| self.parts.get(&process));
        out.extend(
            painted
                .into_iter()
                .flat_map(|part| part.host_paints.iter())
                .filter(|((t, _), _)| t == trait_name)
                .map(|((_, slot), content)| (slot.clone(), content.clone())),
        );
        out
    }

    /// The host painted `content` on `slot` of `trait_name` from a server leg: it replaces whatever the kernel last
    /// rendered there (that older source must not repaint over it) and is what the slot shows. A null content
    /// clears the slot.
    pub(crate) fn host_painted(&mut self, viewer: &Process, trait_name: &str, slot: &str, content: Option<&Value>) {
        self.forget_slot(viewer, trait_name, slot);
        let key = (trait_name.to_string(), slot.to_string());
        match content.filter(|c| !c.is_null()) {
            Some(content) => {
                self.parts.entry(viewer.clone()).or_default().host_paints.insert(key, content.clone());
            }
            None => {
                if let Some(part) = self.parts.get_mut(viewer) {
                    part.host_paints.remove(&key);
                }
            }
        }
        self.refresh_guest_views(viewer, trait_name);
    }

    fn forget_slot(&mut self, viewer: &Process, trait_name: &str, slot: &str) {
        let Some(part) = self.parts.get_mut(viewer) else {
            return;
        };
        for ((t, _), slots) in &mut part.instances {
            if t == trait_name {
                slots.retain(|s| s.slot != slot);
            }
        }
        part.instances.retain(|_, slots| !slots.is_empty());
        part.maps.retain(|((t, _), s), _| !(t == trait_name && s == slot));
    }

    pub(crate) fn forget_traits<'a>(&mut self, viewer: &Process, traits: impl IntoIterator<Item = &'a str>) {
        let gone: Vec<&str> = traits.into_iter().collect();
        let Some(part) = self.parts.get_mut(viewer) else {
            return;
        };
        part.instances.retain(|(t, _), _| !gone.contains(&t.as_str()));
        part.host_paints.retain(|(t, _), _| !gone.contains(&t.as_str()));
        part.guest_view_traits.retain(|t| !gone.contains(&t.as_str()));
        part.maps.retain(|((t, _), _), _| !gone.contains(&t.as_str()));
    }

    pub(crate) fn clear(&mut self, viewer: &Process) {
        self.parts.remove(viewer);
    }

    /// A kernel write to each of `entity_types`: the slots holding a row-set reference to one of them repaint
    /// on the next [`Self::stale`], though the reference itself is unchanged, so a renderer re-resolves it.
    pub(crate) fn mark_rows_changed(&mut self, entity_types: &BTreeSet<String>) {
        for part in self.parts.values_mut() {
            part.mark_rows_changed(entity_types);
        }
    }
}

impl ProcessRenders {
    fn mark_rows_changed(&mut self, entity_types: &BTreeSet<String>) {
        for ((_, held_under), slots) in &mut self.instances {
            self.rows_written
                .entry(held_under.clone())
                .or_default()
                .extend(entity_types.iter().cloned());
            for slot in slots.iter_mut() {
                if slot
                    .row_sets
                    .iter()
                    .any(|r| entity_types.contains(&r.entity_type))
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
    pub(crate) fn stale(
        &mut self,
        mine: impl Fn(&str) -> Option<String>,
        reads_live: impl Fn(&str) -> bool,
        entity_now: impl Fn(&str, &str) -> Option<Value>,
        user_now: Option<&Value>,
        locale_now: Option<&Value>,
        rebind_user: impl Fn(&str, &BindingContext, &Value) -> BindingContext,
        rebind_locale: impl Fn(&BindingContext, &Value) -> BindingContext,
    ) -> Vec<Stale> {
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
                if let Some(user) = user_changed {
                    slot.flushed = Arc::new(rebind_user(trait_name, &slot.flushed, user));
                    slot.reads = entity_reads(&slot.source, &slot.flushed, 0);
                }
                let locale_changed = locale_moved(&slot.flushed, locale_now);
                if let Some(locale) = locale_now.filter(|_| locale_changed) {
                    slot.flushed = Arc::new(rebind_locale(&slot.flushed, locale));
                }
                let entity_changed = now.as_ref().filter(|n| slot.reads.changed(slot.entity.as_value(), n));
                let rows_changed = live_entity && std::mem::take(&mut slot.rows_dirty);
                let resolved = if entity_changed.is_some() || user_changed.is_some() || locale_changed {
                    let mut live = (*slot.flushed).clone();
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
                    match resolve_deferred(&slot.source, &slot.flushed, &live, 0) {
                        Ok(resolved) => resolved,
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
                    slot.resolved = resolved.clone();
                    slot.row_sets = row_sets_in(&resolved);
                    slot.guest_view = holds_guest_view(&resolved);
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

impl RenderStore {
    /// The entity types whose rows were written since the caller's holders last took them, by the entity id `mine`
    /// answers for each holder; another caller's holders keep theirs.
    pub(crate) fn take_rows_written(&mut self, mine: impl Fn(&str) -> Option<String>) -> BTreeMap<String, BTreeSet<String>> {
        let mut taken: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for part in self.parts.values_mut() {
            for (entity_id, mut types) in part.take_rows_written(&mine) {
                taken.entry(entity_id).or_default().append(&mut types);
            }
        }
        taken
    }

    /// Every instance with a slot whose marker leaves resolve differently now, in every part `mine` names an
    /// instance of (see [`ProcessRenders::stale`]).
    pub(crate) fn stale(
        &mut self,
        mine: impl Fn(&str) -> Option<String>,
        reads_live: impl Fn(&str) -> bool,
        entity_now: impl Fn(&str, &str) -> Option<Value>,
        user_now: Option<&Value>,
        locale_now: Option<&Value>,
        rebind_user: impl Fn(&str, &BindingContext, &Value) -> BindingContext,
        rebind_locale: impl Fn(&BindingContext, &Value) -> BindingContext,
    ) -> Vec<Stale> {
        self.parts
            .values_mut()
            .flat_map(|part| part.stale(&mine, &reads_live, &entity_now, user_now, locale_now, &rebind_user, &rebind_locale))
            .collect()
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
        Value::Array(items) => items.iter().any(|v| holds_binding(v, names)),
        Value::Object(map) => map.values().any(|v| holds_binding(v, names)),
        _ => false,
    }
}

/// A leaf the host re-evaluates against the live entity: it reads `@entity` and no payload.
fn is_marker(value: &Value) -> bool {
    holds_binding(value, &["@entity"]) && !holds_binding(value, &["@payload", "@callsitePayload"])
}

/// `source` resolved with every marker leaf read against `live` and everything else against
/// `flushed`; the same leaf split `deferEntityBindings` makes. With `live == flushed` the
/// result is `flushed.resolve_value(source)`.
pub(crate) fn resolve_deferred(
    source: &Value,
    flushed: &BindingContext,
    live: &BindingContext,
    hops: u8,
) -> Result<Value, EvalError> {
    Ok(match source {
        Value::String(s) => {
            if is_marker(source) {
                return Ok(live.resolve_value_checked(source)?.into_owned());
            }
            if let Some(key) = s.strip_prefix("@config.") {
                if !s.contains(' ') && hops < CONFIG_HOPS {
                    let forwarded = flushed.config.as_object().and_then(|o| o.get(key));
                    if let Some(next) = forwarded.filter(|next| *next != source) {
                        return resolve_deferred(next, flushed, live, hops + 1);
                    }
                }
            }
            flushed.resolve_value_checked(source)?.into_owned()
        }
        Value::Array(items) => {
            let operator = items.first().and_then(|head| match head {
                Value::String(op) => Some(op.as_str()),
                _ => None,
            });
            match operator {
                Some("fn") => flushed.resolve_value_checked(source)?.into_owned(),
                Some(op) if get_operator(op).is_some() => {
                    let ctx = if is_marker(source) { live } else { flushed };
                    ctx.resolve_value_checked(source)?.into_owned()
                }
                _ => Value::Array(
                    items
                        .iter()
                        .map(|item| {
                            if flushed.is_unset_config_binding(item) {
                                Ok(Value::Null)
                            } else {
                                resolve_deferred(item, flushed, live, hops)
                            }
                        })
                        .collect::<Result<_, _>>()?,
                ),
            }
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(_, v)| !flushed.is_unset_config_binding(v))
                .map(|(k, v)| Ok((k.clone(), resolve_deferred(v, flushed, live, hops)?)))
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

    fn program() -> Process {
        SessionKey::Program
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
            resolve_deferred(&source, &c, &c, 0).unwrap(),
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
        assert_eq!(resolve_deferred(&source, &c, &c, 0).unwrap(), plain);
    }

    #[test]
    fn control_a_set_config_knob_still_resolves_in_a_repaint() {
        let mut c = ctx(json!({ "n": 1 }), json!({}));
        c.set_config(val(json!({ "asset": { "src": "a.png" } })));
        let source = val(json!({ "asset": "@config.asset" }));
        assert_eq!(
            resolve_deferred(&source, &c, &c, 0).unwrap(),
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
            resolve_deferred(&source, &flushed, &live, 0).unwrap(),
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
        let resolved = resolve_deferred(&source, &flushed, &live, 0).unwrap();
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
            resolve_deferred(&val(json!("@config.body")), &flushed, &live, 0).unwrap(),
            val(json!(9))
        );
    }

    #[test]
    fn control_a_self_forwarding_config_knob_terminates() {
        let mut flushed = ctx(json!({}), json!({}));
        flushed.set_config(val(json!({ "loop": "@config.loop" })));
        let out = resolve_deferred(&val(json!("@config.loop")), &flushed, &flushed.clone(), 0);
        assert_eq!(out.unwrap(), val(json!("@config.loop")));
    }

    #[test]
    fn a_render_lambda_body_is_left_for_the_renderer() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let live = ctx(json!({ "n": 2 }), json!({}));
        let source =
            val(json!(["fn", "row", { "type": "typography", "content": "@entity.n @row.name" }]));
        assert_eq!(
            resolve_deferred(&source, &flushed, &live, 0).unwrap(),
            flushed.resolve_value(&source).into_owned()
        );
    }

    #[test]
    fn a_repaint_keeps_the_allocation_of_every_part_the_change_did_not_touch() {
        let flushed = ctx(json!({ "n": 1 }), json!({}));
        let mut store = RenderStore::default();
        let source = val(json!({ "children": [{ "id": "hud", "content": "@entity.n" }, { "id": "logo", "content": "static" }] }));
        let first = val(json!({ "children": [{ "id": "hud", "content": 1 }, { "id": "logo", "content": "static" }] }));
        store.record(&program(), "Hud", "e", vec![("main".into(), source, first.clone(), None)], &flushed);
        let now = val(json!({ "n": 2 }));
        let out = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(now.clone()), None, None, |_, c, _| c.clone(), |c, _| c.clone());
        let content = &out[0].2[0].content;
        let kids = |v: &Value| match v.get("children") {
            Some(Value::Array(items)) => items.clone(),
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
        let first = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(now.clone()), None, None, |_, c, _| c.clone(), |c, _| c.clone());
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].2,
            vec![Repaint {
                slot: "hud".into(),
                content: val(json!({ "content": 2 })),
                rows_changed: false
            }]
        );
        assert!(store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(now.clone()), None, None, |_, c, _| c.clone(), |c, _| c.clone()).is_empty());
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
        let a = first.as_object().unwrap().get("rows").unwrap().as_array().unwrap()[0].clone();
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
        let repaints = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(now.clone()), None, None, |_, c, _| c.clone(), |c, _| c.clone());
        assert_eq!(repaints[0].2[0].content, val(json!({ "items": [{ "label": "a!" }, { "label": "c!" }] })));
        assert_eq!(memo.lock().counts(), (1, 3), "the repaint answers row a from the first render and computes only the new row");

        let read = || val(json!({ "items": ["array/map", "@entity.rows", ["fn", "r", { "label": ["str/concat", "@r.name", "!"] }]] }));
        let mut live = flushed.clone();
        live.set_entity(now.clone());
        let step = |store: &mut RenderStore, source: &Value| {
            let mut under = live.clone();
            under.set_map_memo(store.map_memo("List", "e", "main"));
            under.resolve_value_checked(source).unwrap().into_owned()
        };
        let shared = store.share_source_with_previous("List", "e", "main", read());
        let resolved = step(&mut store, &shared);
        assert_eq!(memo.lock().counts(), (3, 3), "a step reads its source anew: shared with the slot's last source, both rows are answered from what was kept");
        store.record(&program(), "List", "e", vec![("main".into(), read(), resolved, None)], &live);
        let again = store.share_source_with_previous("List", "e", "main", read());
        step(&mut store, &again);
        assert_eq!(memo.lock().counts(), (5, 3), "a recorded source keeps the allocations of the one before it, so the next step still finds what was kept");
        step(&mut store, &read());
        assert_eq!(memo.lock().counts(), (5, 5), "control: the source as read, in its own allocations, is another callback and computes both rows");

        store.record(&program(), "List", "e", vec![("main".into(), Value::Null, Value::Null, None)], &flushed);
        assert_eq!(store.map_memo("List", "e", "main").lock().counts(), (0, 0), "a cleared slot starts with nothing kept");
    }

    #[test]
    fn a_slot_reads_the_entity_fields_its_marker_leaves_name() {
        let flushed = ctx(json!({}), json!({}));
        let reads = |source: serde_json::Value| entity_reads(&val(source), &flushed, 0);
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
        assert_eq!(entity_reads(&val(json!({ "a": "@config.label" })), &flushed, 0), Reads::Fields(["title".to_string()].into_iter().collect()));
    }

    #[test]
    fn a_change_to_a_field_no_leaf_reads_does_not_resolve_the_slot_again() {
        let flushed = ctx(json!({ "n": 1, "scroll": 0 }), json!({}));
        let mut store = RenderStore::default();
        store.record(&program(), "Hud", "e", vec![("hud".into(), val(json!({ "content": "@entity.n" })), val(json!({ "content": 1 })), None)], &flushed);
        assert!(
            store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(val(json!({ "n": 1, "scroll": 5 }))), None, None, |_, c, _| c.clone(), |c, _| c.clone()).is_empty(),
            "only a field the slot does not read changed"
        );
        let out = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(val(json!({ "n": 2, "scroll": 5 }))), None, None, |_, c, _| c.clone(), |c, _| c.clone());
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
            store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| None, None, None, |_, c, _| c.clone(), |c, _| c.clone()).is_empty(),
            "an instance nothing wrote since its paint is not read again"
        );
        let user = val(json!({ "name": "ann" }));
        let rebind = |_: &str, c: &BindingContext, u: &Value| {
            let mut c = c.clone();
            c.set_user(u.clone());
            c
        };
        let out = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| None, Some(&user), None, rebind, |c, _| c.clone());
        assert_eq!(out.len(), 1, "a changed @user repaints an instance nothing wrote");
        let out = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(val(json!({ "n": 2 }))), Some(&user), None, rebind, |c, _| c.clone());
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
        assert!(store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| None, None, Some(&en), |_, c, _| c.clone(), relocale).is_empty());
        assert!(store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| None, None, Some(&en), |_, c, _| c.clone(), relocale).is_empty());
    }

    #[test]
    fn a_locale_change_repaints_a_trait_the_client_does_not_own_with_the_entity_it_painted() {
        let (mut store, _) = painted_in(Some("en"));
        let en = Value::string("en");
        let sl = Value::string("sl");
        let unread = |_: &str, _: &str| -> Option<Value> { panic!("a trait the client does not own never reads its entity") };
        assert!(store.stale(|held: &str| Some(held.to_string()), |_| false, unread, None, Some(&en), |_, c, _| c.clone(), relocale).is_empty(), "control: the painted locale repaints nothing");
        let out = store.stale(|held: &str| Some(held.to_string()), |_| false, unread, None, Some(&sl), |_, c, _| c.clone(), relocale);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].2[0].content, val(json!("1sl")), "repainted in the bound locale over the entity it was painted with");
        assert!(store.stale(|held: &str| Some(held.to_string()), |_| false, unread, None, Some(&sl), |_, c, _| c.clone(), relocale).is_empty(), "and settles");
    }

    #[test]
    fn a_locale_change_repaints_with_the_current_entity_once() {
        let (mut store, _) = painted_in(Some("en"));
        let en = Value::string("en");
        let sl = Value::string("sl");
        let moved = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(val(json!({ "n": 2 }))), None, Some(&en), |_, c, _| c.clone(), relocale);
        assert_eq!(moved.len(), 1, "control: the entity write repaints in the painted locale");
        let out = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| None, None, Some(&sl), |_, c, _| c.clone(), relocale);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].2[0].content, val(json!("2sl")), "the repaint carries the entity as last read, never the first paint's");
        assert!(store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| None, None, Some(&sl), |_, c, _| c.clone(), relocale).is_empty(), "and settles");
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
            .stale(|held: &str| Some(held.to_string()), |_| false, |_, _| Some(val(json!({ "n": 2 }))), None, None, |_, c, _| c.clone(), |c, _| c.clone())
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
            .stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(val(json!({ "n": 2 }))), None, None, |_, c, _| c.clone(), |c, _| c.clone())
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
        let out = store.stale(|held: &str| Some(held.to_string()), |_| true, |_, _| Some(val(json!({ "n": 2 }))), None, None, |_, c, _| c.clone(), |c, _| c.clone());
        assert_eq!(
            out.iter()
                .map(|(t, _, _, _)| t.as_str())
                .collect::<Vec<_>>(),
            vec!["B"]
        );
    }
}
