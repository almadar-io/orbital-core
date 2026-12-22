//! The one typed read of what a trait body uses: `@entity.<field>` reads and writes, and the
//! `@trait.<Name>` tokens it embeds. One walk per expression feeds every caller.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::entity_slots::entity_slot_sites;
use crate::schema::sexpr::SExpression;
use crate::schema::types::{ConfigField, PayloadField, TraitBinding, TraitDefinition};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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

    /// The view of a trait, built once and kept on the trait; a clone starts without it. A caller holding only a
    /// `&TraitDefinition` calls [`TraitUse::of`].
    pub fn shared(td: &Arc<TraitDefinition>) -> Arc<TraitUse> {
        td.use_view.get_or_build(|| Self::of(td))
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

/// Every entity name `td`'s declarations link it to: its linked entity, its entity slots, its `entity` knobs'
/// defaults, and the event payloads it declares as an entity or a relation to one.
pub fn declared_entity_links(td: &TraitDefinition) -> HashSet<String> {
    let mut links = TraitUse::of(td).entity_slots;
    links.extend(td.linked_entity.clone());
    links.extend(entity_knob_defaults(td.config.iter().flat_map(|c| c.values())));
    let emitted = td.emits.iter().flat_map(|e| e.iter()).map(|e| (&e.payload_entity, &e.payload_schema));
    let declared = td.state_machine.events.iter().flatten().map(|e| (&e.payload_entity, &e.payload_schema));
    for (entity, schema) in emitted.chain(declared) {
        links.extend(entity.clone());
        for field in schema.iter().flat_map(|s| s.iter()) {
            payload_entity_links(field, &mut links);
        }
    }
    links
}

/// [`declared_entity_links`] of a shared body as one use names them: its entity renames, its rebound entity and its
/// `entity` knob values.
pub fn bound_entity_links(body: &TraitDefinition, binding: &TraitBinding) -> HashSet<String> {
    let mut links: HashSet<String> = declared_entity_links(body)
        .into_iter()
        .map(|name| match (&binding.linked_entity, &body.linked_entity) {
            (Some(to), Some(from)) if *from == name => to.clone(),
            _ => match binding.entities.iter().flatten().find(|(from, _)| from.as_str() == name) {
                Some((_, to)) => to.as_str().to_string(),
                None => name,
            },
        })
        .collect();
    links.extend(binding.linked_entity.clone());
    links.extend(entity_knob_defaults(binding.config.iter().flat_map(|c| c.values())));
    links
}

fn entity_knob_defaults<'a>(fields: impl Iterator<Item = &'a ConfigField> + 'a) -> impl Iterator<Item = String> + 'a {
    fields.filter(|field| field.field_type == "entity").filter_map(|field| match &field.default {
        Some(SExpression::String(name)) => Some(name.to_string()),
        _ => None,
    })
}

fn payload_entity_links(field: &PayloadField, links: &mut HashSet<String>) {
    if let Some(entity) = &field.entity {
        links.insert(entity.as_str().to_string());
    }
    if let Some(relation) = &field.relation {
        links.insert(relation.entity.clone());
    }
    let nested = field
        .properties
        .iter()
        .flat_map(|p| p.iter())
        .chain(field.items.as_deref())
        .chain(field.additional_properties.as_deref());
    for field in nested {
        payload_entity_links(field, links);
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

    #[test]
    fn trait_use_is_built_once_per_trait_and_does_not_depend_on_the_thread() {
        let td = trait_with("Child");
        let first = TraitUse::shared(&td);
        let second = TraitUse::shared(&Arc::clone(&td));
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.trait_refs, ["Child"]);
        let other = Arc::clone(&td);
        let from_thread = std::thread::spawn(move || TraitUse::shared(&other)).join().expect("thread");
        assert!(Arc::ptr_eq(&first, &from_thread));
    }

    #[test]
    fn a_trait_rewritten_in_place_gets_its_own_view() {
        let mut td = trait_with("Child");
        let old = TraitUse::shared(&td);
        let kept = Arc::clone(&td);
        Arc::make_mut(&mut td).state_machine.transitions[0].effects =
            trait_with("Other").state_machine.transitions[0].effects.clone();
        let new = TraitUse::shared(&td);
        assert_eq!(new.trait_refs, ["Other"]);
        assert_eq!(TraitUse::shared(&kept).trait_refs, ["Child"]);
        assert!(Arc::ptr_eq(&old, &TraitUse::shared(&kept)));
    }
}
