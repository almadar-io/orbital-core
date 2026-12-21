//! Where each `@config.<knob>` is read across an orbital and across a file's import closure: the readers that go
//! through each trait use's linked body. The per-trait reader is `orbital_core_base::schema::config_use::KnobUses`.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::link::linked;
use orbital_core_base::schema::config_use::{
    config_field_reads, entity_reads, field_def_reads, listen_reads, payload_reads, scan_all, text_reads,
    trait_ref_reads, KnobUses,
};
use orbital_core_base::schema::types::{ConfigField, EntityRef, Orbital, OrbitalRefObject, PageRef, TraitReference};
use std::collections::BTreeSet;

/// Where each `@config.<k>` is read across one orbital: inside a trait (by its index), or anywhere else in the orbital.
#[derive(Debug, Default, Clone)]
pub struct OrbitalKnobReads {
    /// Knobs read outside every inline trait's config declaration.
    elsewhere: BTreeSet<String>,
    /// `(trait index, declaring config field, knob read by that declaration)`.
    declared: Vec<(usize, String, String)>,
}

impl OrbitalKnobReads {
    pub fn of(orbital: &Orbital) -> Self {
        let mut reads = Self::default();
        let mut note = |knob: &str| {
            reads.elsewhere.insert(knob.to_string());
        };
        match &orbital.entity {
            EntityRef::Inline(entity) => entity_reads(entity, &mut note),
            EntityRef::Extends(extends) => extends.fields.iter().flatten().for_each(|f| field_def_reads(f, &mut note)),
            EntityRef::Reference(_) => {}
        }
        for entity in orbital.auxiliary_entities.iter().flatten() {
            if let EntityRef::Inline(entity) = entity {
                entity_reads(entity, &mut note);
            }
        }
        for listen in orbital.listens.iter().flatten() {
            listen_reads(listen, &mut note);
        }
        orbital.config.iter().flat_map(|c| c.values()).for_each(|field| config_field_reads(field, &mut note));
        for field in orbital.types.iter().flat_map(|t| t.values()).flatten() {
            payload_reads(field, &mut note);
        }
        for declaration in orbital.uses.iter().flatten() {
            declaration.config.iter().flat_map(|c| c.values()).for_each(|field| config_field_reads(field, &mut note));
        }
        for page in orbital.pages.iter().flatten() {
            match page {
                PageRef::Inline(page) => {
                    scan_all(
                        page.address.iter().chain(page.sections.iter().flatten().filter_map(|s| s.props.as_ref()).flat_map(|props| props.values())),
                        &mut note,
                    );
                    page.traits.iter().flatten().for_each(|t| trait_ref_reads(t, &mut note));
                    page.address_forwarded_from.iter().for_each(|knob| note(knob));
                }
                PageRef::Object(object) => {
                    scan_all(object.address.iter(), &mut note);
                    object.traits.iter().flatten().for_each(|t| trait_ref_reads(t, &mut note));
                }
                PageRef::Reference(_) => {}
            }
        }
        for (index, trait_ref) in orbital.traits.iter().enumerate() {
            match linked(trait_ref) {
                Some(def) => {
                    let body = KnobUses::of_body(&def);
                    reads.elsewhere.extend(body.by_knob.into_keys());
                    for (name, field) in def.config.iter().flat_map(|c| c.iter()) {
                        let mut found = Vec::new();
                        config_field_reads(field, &mut |knob| found.push(knob.to_string()));
                        reads.declared.extend(found.into_iter().map(|knob| (index, name.clone(), knob)));
                    }
                }
                None => match trait_ref {
                    TraitReference::Reference { .. } | TraitReference::Bound { .. } => {
                        trait_ref_reads(trait_ref, &mut |knob| {
                            reads.elsewhere.insert(knob.to_string());
                        });
                    }
                    TraitReference::Inline(_) => {}
                },
            }
        }
        reads
    }

    /// Whether anything reads the knob a trait declares: any read outside its own declaration (a sibling knob's
    /// default or type counts, the knob's own does not).
    pub fn is_read(&self, trait_index: usize, knob: &str) -> bool {
        self.elsewhere.contains(knob)
            || self.declared.iter().any(|(index, field, read)| read == knob && !(*index == trait_index && field == knob))
    }
}

/// The reads of every orbital of a file and of every file it imports: whether any of them reads a knob.
#[derive(Debug, Default, Clone)]
pub struct ClosureKnobReads {
    orbitals: Vec<OrbitalKnobReads>,
    texts: BTreeSet<String>,
}

impl ClosureKnobReads {
    pub fn add(&mut self, orbital: &Orbital) {
        self.orbitals.push(OrbitalKnobReads::of(orbital));
    }

    /// A file's own app-level `config {}`: a default or type there reads a knob.
    pub fn add_config<'a>(&mut self, fields: impl Iterator<Item = &'a ConfigField>) {
        for field in fields {
            config_field_reads(field, &mut |knob| {
                self.texts.insert(knob.to_string());
            });
        }
    }

    /// An orbital reference's typed fields: its config, string maps, field lists, trait overrides and listens.
    pub fn add_reference(&mut self, reference: &OrbitalRefObject) {
        let mut found = |knob: &str| {
            self.texts.insert(knob.to_string());
        };
        let maps = [&reference.fields, &reference.pages, &reference.events, &reference.entities, &reference.mock];
        for text in maps.into_iter().flatten().flat_map(|m| m.values()).chain(reference.entity.iter()).chain(reference.collection.iter()) {
            text_reads(text, &mut found);
        }
        for text in reference.roles.iter().chain(reference.mounts.iter()).flat_map(|m| m.values()).flatten() {
            text_reads(text, &mut found);
        }
        reference.config.iter().flat_map(|c| c.values()).for_each(|field| config_field_reads(field, &mut found));
        reference.extend.iter().chain(reference.retype.iter()).flatten().for_each(|field| field_def_reads(field, &mut found));
        for over in reference.traits.iter().flat_map(|t| t.values()).map(|o| &o.0) {
            over.config.iter().flat_map(|c| c.values()).for_each(|field| config_field_reads(field, &mut found));
            for text in over.events.iter().chain(over.fields.iter()).flat_map(|m| m.values()).map(|t| t.as_str()) {
                text_reads(text, &mut found);
            }
            if let Some(entity) = &over.linked_entity {
                text_reads(entity, &mut found);
            }
            over.listens.iter().flatten().for_each(|listen| listen_reads(listen, &mut found));
        }
        reference.listens.iter().flatten().for_each(|entry| listen_reads(&entry.listen, &mut found));
    }

    /// True when any orbital, declaration or text of the closure reads the knob.
    pub fn is_read(&self, knob: &str) -> bool {
        self.texts.contains(knob)
            || self.orbitals.iter().any(|reads| reads.elsewhere.contains(knob) || reads.declared.iter().any(|(_, _, read)| read == knob))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn trait_json(extra: serde_json::Value) -> serde_json::Value {
        let mut base = json!({
            "name": "T", "linkedEntity": "Widget",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }] }
        });
        base.as_object_mut().expect("object").extend(extra.as_object().expect("object").clone());
        base
    }

    #[test]
    fn a_knobs_own_default_does_not_read_it_but_a_siblings_does() {
        let orbital: Orbital = from_json_value(&json!({
            "name": "O",
            "entity": { "name": "Widget", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [trait_json(json!({ "config": {
                "own": { "type": "string", "default": "@config.own" },
                "src": { "type": "string", "default": "x" },
                "dst": { "type": "string", "default": "@config.src" } } }))]
        })).expect("orbital parses");
        let reads = OrbitalKnobReads::of(&orbital);
        assert!(!reads.is_read(0, "own"));
        assert!(reads.is_read(0, "src"));
        assert!(!reads.is_read(0, "dst"));
    }

    fn orbital_reading(extra: serde_json::Value) -> Orbital {
        from_json_value(&json!({
            "name": "O",
            "entity": { "name": "Widget", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [trait_json(extra)]
        })).expect("orbital parses")
    }

    #[test]
    fn a_closure_reads_a_knob_any_orbital_or_declaration_reads() {
        let mut closure = ClosureKnobReads::default();
        closure.add(&orbital_reading(json!({ "config": { "mine": { "type": "string", "default": "@config.title" } } })));
        closure.add(&orbital_reading(json!({ "emits": [{ "event": "OUT", "payloadSchema": [{ "name": "v", "type": "@payload(g)" }] }] })));
        assert!(closure.is_read("title") && closure.is_read("g"));
        assert!(!closure.is_read("never_seen"));
    }

    #[test]
    fn a_file_config_default_is_a_read() {
        let field: ConfigField = from_json_value(&json!({ "type": "string", "default": "@config.other" })).expect("field");
        let mut closure = ClosureKnobReads::default();
        closure.add_config([&field].into_iter());
        assert!(closure.is_read("other") && !closure.is_read("k"));
    }

    #[test]
    fn a_reference_reads_through_its_trait_override_config_and_its_events_map() {
        let reference: OrbitalRefObject = from_json_value(&json!({
            "ref": "Up.orbitals.Doc",
            "events": { "OPEN": "@config.openEvent" },
            "traits": { "View": { "config": { "title": { "type": "string", "default": "@config.heading" } } } }
        })).expect("reference parses");
        let mut closure = ClosureKnobReads::default();
        closure.add_reference(&reference);
        assert!(closure.is_read("openEvent") && closure.is_read("heading"));
        assert!(!closure.is_read("unrelated"));
    }
}
