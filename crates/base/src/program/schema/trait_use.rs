//! The one typed read of what a trait body uses: `@entity.<field>` reads and writes, and the
//! `@trait.<Name>` tokens it embeds. One walk per expression feeds every caller.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::entity_slots::entity_slot_sites;
use crate::schema::sexpr::SExpression;
use crate::schema::types::TraitDefinition;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

thread_local! {
    static SHARED: RefCell<HashMap<usize, (Weak<TraitDefinition>, Arc<TraitUse>)>> = RefCell::new(HashMap::new());
    static SHARED_FLOOR: Cell<usize> = const { Cell::new(1024) };
}

#[cfg(test)]
thread_local! {
    static SHARED_BUILDS: Cell<usize> = const { Cell::new(0) };
}

/// The `<Name>` of an `@trait.<Name>` token: the text after `@trait.` up to the first `.` or `[`,
/// non-empty. `@trait.X`, `@trait.X.y` and `@trait.X[0]` all name `X`.
pub fn trait_ref_name(text: &str) -> Option<&str> {
    trait_ref_parts(text).map(|(name, _)| name)
}

/// [`trait_ref_name`] with the rest of the token after the name (`.y`, `[0]`, or empty), for a rewrite that renames `X`.
pub fn trait_ref_parts(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("@trait.")?;
    let end = rest.find(['.', '[']).unwrap_or(rest.len());
    (end > 0).then(|| rest.split_at(end))
}

fn root_field(path: &str) -> &str {
    let field = path.split('.').next().unwrap_or("");
    field.split('[').next().unwrap_or(field)
}

/// What a trait's own body reads, writes and embeds.
#[derive(Debug, Default, Clone)]
pub struct TraitUse {
    /// `@entity.<field>` reads (a `set` target counts) -> first site tag; `id`, `createdAt`,
    /// `updatedAt` are skipped.
    pub entity_reads: HashMap<String, String>,
    /// Fields written by `["set", "@entity.<field>", ..]`.
    pub entity_sets: HashSet<String>,
    /// `@trait.<Name>` names in first-met order, deduped; the trait's own name is not removed.
    pub trait_refs: Vec<String>,
    /// `@trait.<Name>` names in a config field's `forward_source` (the default as written, kept to reopen a
    /// forward): a call-site override replaced the live default, so these are not embeds the trait makes now.
    /// Only the stamp, which must follow a reopened forward, reads them.
    pub forward_trait_refs: Vec<String>,
    /// Entity names at an entity slot (`fetch`, `persist`, `@Name.path`, batch op tuples) anywhere in the visited
    /// expressions, listen guards and payload mappings included.
    pub entity_slots: HashSet<String>,
}

impl TraitUse {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Entity field facts: transition guards and effects, tick guards and effects, config-field defaults.
    /// `trait_refs` additionally covers every other live expression position: transition `ensures`, tick `at`,
    /// listen `guard`/`key`/`payloadMapping`, state `holds`. A config `forward_source` is kept apart in `forward_trait_refs`.
    pub fn of(td: &TraitDefinition) -> Self {
        let mut view = Self::empty();
        for transition in &td.state_machine.transitions {
            if let Some(guard) = &transition.guard {
                view.visit(guard, "GUARD");
            }
            for effect in transition.effects.iter().flatten() {
                view.visit(effect, "EFFECT");
            }
        }
        for tick in td.ticks.iter().flatten() {
            if let Some(guard) = &tick.guard {
                view.visit(guard, "TICK_GUARD");
            }
            for effect in &tick.effects {
                view.visit(effect, "TICK");
            }
        }
        for field in td.config.iter().flat_map(|c| c.values()) {
            if let Some(default) = &field.default {
                view.visit(default, "CONFIG_DEFAULT");
            }
        }
        for transition in &td.state_machine.transitions {
            for ensure in transition.ensures.iter().flatten() {
                view.visit_trait_refs(ensure);
            }
        }
        for state in &td.state_machine.states {
            if let Some(holds) = &state.holds {
                view.visit_trait_refs(holds);
            }
        }
        for tick in td.ticks.iter().flatten() {
            if let Some(at) = &tick.at {
                view.visit_trait_refs(at);
            }
        }
        for listen in td.listens.iter().flat_map(|l| l.iter()) {
            for expr in listen.guard.iter().chain(listen.key.iter()) {
                view.visit_trait_refs(expr);
            }
            for expr in listen.guard.iter().chain(listen.payload_mapping.iter().flat_map(|m| m.values())) {
                view.visit_entity_slots(expr);
            }
            for expr in listen.payload_mapping.iter().flat_map(|m| m.values()) {
                view.visit_trait_refs(expr);
            }
        }
        for field in td.config.iter().flat_map(|c| c.values()) {
            if let Some(source) = &field.forward_source {
                walk(source, "", &mut HashMap::new(), &mut HashSet::new(), Some(&mut view.forward_trait_refs));
            }
        }
        view
    }

    /// The view of a trait allocation, built once per allocation. An entry holds a `Weak` of the trait, so its address
    /// cannot be reused while the entry lives, and a trait rewritten in place (`Arc::make_mut` with the entry's `Weak`
    /// out) moves to a new allocation and misses; a hit also checks `Weak::ptr_eq`. A caller holding only a
    /// `&TraitDefinition` calls [`TraitUse::of`]. Dead entries are dropped when the table doubles, and
    /// [`TraitUse::forget_shared`] empties it where an epoch ends.
    pub fn shared(td: &Arc<TraitDefinition>) -> Arc<TraitUse> {
        let key = Arc::as_ptr(td) as usize;
        let weak = Arc::downgrade(td);
        if let Some(view) = SHARED.with(|m| {
            m.borrow().get(&key).filter(|(w, _)| w.ptr_eq(&weak)).map(|(_, v)| Arc::clone(v))
        }) {
            return view;
        }
        #[cfg(test)]
        SHARED_BUILDS.with(|n| n.set(n.get() + 1));
        let view = Arc::new(Self::of(td));
        SHARED.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() >= SHARED_FLOOR.with(|f| f.get()) {
                m.retain(|_, (w, _)| w.strong_count() > 0);
                SHARED_FLOOR.with(|f| f.set((m.len() * 2).max(1024)));
            }
            m.insert(key, (weak, Arc::clone(&view)));
        });
        view
    }

    /// Empties the [`TraitUse::shared`] table of this thread.
    pub fn forget_shared() {
        SHARED.with(|m| m.borrow_mut().clear());
        SHARED_FLOOR.with(|f| f.set(1024));
    }

    /// Every `@trait.<Name>` the trait could embed: the live positions, then the forward sources.
    pub fn all_trait_refs(&self) -> Vec<String> {
        let mut all = self.trait_refs.clone();
        for name in &self.forward_trait_refs {
            if !all.contains(name) {
                all.push(name.clone());
            }
        }
        all
    }

    fn visit_trait_refs(&mut self, expr: &SExpression) {
        walk(
            expr,
            "",
            &mut HashMap::new(),
            &mut HashSet::new(),
            Some(&mut self.trait_refs),
        );
    }

    fn visit_entity_slots(&mut self, expr: &SExpression) {
        for site in entity_slot_sites(expr) {
            if let Some(name) = site.name(expr) {
                self.entity_slots.insert(name.to_string());
            }
        }
        match expr {
            SExpression::Array(items) => items.iter().for_each(|item| self.visit_entity_slots(item)),
            SExpression::Object(map) => map.values().for_each(|v| self.visit_entity_slots(v)),
            _ => {}
        }
    }

    pub fn visit(&mut self, expr: &SExpression, site: &str) {
        self.visit_entity_slots(expr);
        walk(
            expr,
            site,
            &mut self.entity_reads,
            &mut self.entity_sets,
            Some(&mut self.trait_refs),
        );
    }
}

pub(crate) fn walk(
    expr: &SExpression,
    site: &str,
    reads: &mut HashMap<String, String>,
    sets: &mut HashSet<String>,
    mut trait_refs: Option<&mut Vec<String>>,
) {
    match expr {
        SExpression::String(s) => {
            if let Some(path) = s.strip_prefix("@entity.") {
                let field = root_field(path);
                if !field.is_empty() && !matches!(field, "id" | "createdAt" | "updatedAt") {
                    reads
                        .entry(field.to_string())
                        .or_insert_with(|| site.to_string());
                }
            } else if let (Some(name), Some(refs)) = (trait_ref_name(s), trait_refs.as_deref_mut())
            {
                if !refs.iter().any(|r| r == name) {
                    refs.push(name.to_string());
                }
            }
        }
        SExpression::Array(arr) => {
            if let (Some(SExpression::String(op)), Some(SExpression::String(target))) =
                (arr.first(), arr.get(1))
            {
                if op == "set" {
                    if let Some(path) = target.strip_prefix("@entity.") {
                        let field = root_field(path);
                        if !field.is_empty() {
                            sets.insert(field.to_string());
                        }
                    }
                }
            }
            for item in arr {
                walk(item, site, reads, sets, trait_refs.as_deref_mut());
            }
        }
        SExpression::Object(obj) => {
            for value in obj.values() {
                walk(value, site, reads, sets, trait_refs.as_deref_mut());
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trait_with(child: &str) -> Arc<TraitDefinition> {
        Arc::new(
            crate::json_value::from_json_value(&serde_json::json!({
                "name": "Host",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{
                        "from": "idle", "to": "idle", "event": "GO",
                        "effects": [["set", "@entity.b", format!("@trait.{child}.x")]]
                    }]
                }
            }))
            .expect("fixture"),
        )
    }

    fn builds() -> usize {
        SHARED_BUILDS.with(|n| n.get())
    }

    #[test]
    fn trait_use_is_built_once_per_trait_allocation_in_a_scope() {
        TraitUse::forget_shared();
        let td = trait_with("Child");
        let before = builds();
        let first = TraitUse::shared(&td);
        let second = TraitUse::shared(&Arc::clone(&td));
        assert_eq!(builds() - before, 1);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.trait_refs, ["Child"]);
    }

    #[test]
    fn a_trait_rewritten_to_a_new_allocation_gets_its_own_view() {
        TraitUse::forget_shared();
        let mut td = trait_with("Child");
        let before = builds();
        let old = TraitUse::shared(&td);
        let kept = Arc::clone(&td);
        Arc::make_mut(&mut td).state_machine.transitions[0].effects =
            trait_with("Other").state_machine.transitions[0].effects.clone();
        let new = TraitUse::shared(&td);
        assert_eq!(new.trait_refs, ["Other"]);
        assert_eq!(TraitUse::shared(&kept).trait_refs, ["Child"]);
        assert!(Arc::ptr_eq(&old, &TraitUse::shared(&kept)));
        assert_eq!(builds() - before, 2);
    }
}
