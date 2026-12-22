//! The one reader of where each `@config.<knob>` is read in a trait.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::sexpr::SExpression;
use crate::schema::types::{
    ConfigField, EntityDefinition, FieldDefinition, FieldUpdate, ListenDefinition, PayloadField, TraitBinding,
    TraitDefinition, TraitReference,
};
use std::collections::{BTreeMap, BTreeSet};

/// A position a knob is read at. A read no position here places is `Unplaced`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KnobUse {
    /// Anywhere inside a transition or tick guard.
    Guard,
    /// Inside the default of a config field: the knob feeds another knob.
    ForwardedKnob,
    /// The third argument of a `set` effect, read whole.
    ValueOnly,
    /// Any other read: structural.
    Unplaced,
}

#[derive(Debug, Default, Clone)]
pub struct KnobUses {
    pub by_knob: BTreeMap<String, BTreeSet<KnobUse>>,
    /// Transition index -> the knobs its guard reads.
    pub guard_transitions: BTreeMap<usize, BTreeSet<String>>,
}

impl KnobUses {
    /// One pass over a trait's guards, effects, ticks, listens, emits and config declarations.
    pub fn of(td: &TraitDefinition) -> Self {
        let mut uses = Self::of_body(td);
        uses.config_reads(td.config.iter().flat_map(|c| c.values()));
        uses
    }

    /// `of` without the trait's own config declarations.
    pub fn of_body(td: &TraitDefinition) -> Self {
        let mut uses = Self::default();
        for (index, transition) in td.state_machine.transitions.iter().enumerate() {
            if let Some(guard) = &transition.guard {
                let mut knobs = BTreeSet::new();
                scan(guard, &mut |knob| {
                    knobs.insert(knob.to_string());
                });
                knobs.iter().for_each(|knob| uses.note(knob, KnobUse::Guard));
                if !knobs.is_empty() {
                    uses.guard_transitions.insert(index, knobs);
                }
            }
            for effect in transition.effects.iter().flatten() {
                uses.effect(effect);
            }
        }
        for tick in td.ticks.iter().flatten() {
            if let Some(guard) = &tick.guard {
                scan(guard, &mut |knob| uses.note(knob, KnobUse::Guard));
            }
            for effect in &tick.effects {
                uses.effect(effect);
            }
        }
        for ensure in td.state_machine.transitions.iter().flat_map(|t| t.ensures.iter().flatten()) {
            uses.unplaced(|found| scan(ensure, found));
        }
        for holds in td.state_machine.states.iter().filter_map(|s| s.holds.as_ref()) {
            uses.unplaced(|found| scan(holds, found));
        }
        for at in td.ticks.iter().flatten().filter_map(|t| t.at.as_ref()) {
            uses.unplaced(|found| scan(at, found));
        }
        for listen in td.listens.iter().flat_map(|l| l.iter()) {
            uses.unplaced(|found| listen_reads(listen, found));
        }
        for emit in td.emits.iter().flat_map(|e| e.iter()) {
            for field in emit.payload_schema.iter().flat_map(|f| f.iter()) {
                uses.unplaced(|found| payload_reads(field, found));
            }
        }
        for event in td.state_machine.events.iter().flatten() {
            for field in event.payload_schema.iter().flat_map(|f| f.iter()) {
                uses.unplaced(|found| payload_reads(field, found));
            }
        }
        if let Some(entity) = &td.linked_entity {
            uses.unplaced(|found| text_reads(entity, found));
        }
        for entity in td.data_entities.iter().flatten() {
            uses.unplaced(|found| entity_reads(entity, found));
        }
        uses
    }

    fn unplaced(&mut self, walk: impl FnOnce(&mut dyn FnMut(&str))) {
        walk(&mut |knob| self.note(knob, KnobUse::Unplaced));
    }

    fn config_reads<'a>(&mut self, fields: impl Iterator<Item = &'a ConfigField>) {
        for field in fields {
            config_field_reads(field, &mut |knob| self.note(knob, KnobUse::ForwardedKnob));
        }
    }

    fn note(&mut self, knob: &str, kind: KnobUse) {
        self.by_knob.entry(knob.to_string()).or_default().insert(kind);
    }

    fn effect(&mut self, effect: &SExpression) {
        if let SExpression::Array(items) = effect {
            if let [SExpression::String(op), target, SExpression::String(value)] = items.as_slice() {
                if op == "set" {
                    if let Some(knob) = value.strip_prefix("@config.").and_then(config_token_name) {
                        self.note(knob, KnobUse::ValueOnly);
                        scan(target, &mut |knob| self.note(knob, KnobUse::Unplaced));
                        return;
                    }
                }
            }
        }
        scan(effect, &mut |knob| self.note(knob, KnobUse::Unplaced));
    }

    /// True unless every read of the knob is `ValueOnly`; a knob never seen is structural.
    pub fn is_structural(&self, knob: &str) -> bool {
        self.by_knob.get(knob).is_none_or(|kinds| kinds.iter().any(|kind| *kind != KnobUse::ValueOnly))
    }

    /// The transitions whose guard reads a knob, ascending. Read before inline folds knobs to defaults, after which such a guard can look statically false.
    pub fn guarded_transitions(&self) -> Vec<usize> {
        self.guard_transitions.keys().copied().collect()
    }

    /// The knobs the guards of the transitions at `guarded` read, sorted and unique.
    pub fn guard_knobs(&self, guarded: &[usize]) -> Vec<String> {
        let knobs: BTreeSet<&String> = guarded.iter().filter_map(|i| self.guard_transitions.get(i)).flatten().collect();
        knobs.into_iter().cloned().collect()
    }
}

/// The knob a `@config.` token at the start of `rest` names: the identifier run after it, non-empty.
pub fn config_token_name(rest: &str) -> Option<&str> {
    let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

/// Every knob a text reads: `@config.<k>` anywhere in it, or `@payload(<k>)` / `@entity(<k>)` / `@payload(.<k>)` as a
/// dependent type. One pass over the bytes finds every `@` token.
pub fn text_reads(text: &str, found: &mut dyn FnMut(&str)) {
    const CONFIG: &str = "@config.";
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(offset) = bytes[from..].iter().position(|b| *b == b'@') {
        let at = from + offset;
        let tail = &text[at..];
        if let Some(rest) = tail.strip_prefix(CONFIG) {
            if let Some(name) = config_token_name(rest) {
                found(name);
            }
        } else if let Some(rest) = tail.strip_prefix("@payload(").or_else(|| tail.strip_prefix("@entity(")) {
            if let Some(close) = rest.find(')') {
                found(rest[..close].strip_prefix('.').unwrap_or(&rest[..close]));
            }
        }
        from = at + 1;
    }
}

fn scan(expr: &SExpression, found: &mut dyn FnMut(&str)) {
    match expr {
        SExpression::String(text) => text_reads(text, found),
        SExpression::Array(items) => items.iter().for_each(|item| scan(item, &mut *found)),
        SExpression::Object(fields) => fields.iter().for_each(|(_, value)| scan(value, &mut *found)),
        _ => {}
    }
}

pub fn scan_all<'a>(exprs: impl Iterator<Item = &'a SExpression>, found: &mut dyn FnMut(&str)) {
    exprs.for_each(|expr| scan(expr, &mut *found));
}

pub fn listen_reads(listen: &ListenDefinition, found: &mut dyn FnMut(&str)) {
    scan_all(listen.guard.iter().chain(listen.key.iter()).chain(listen.payload_mapping.iter().flat_map(|m| m.values())), found);
}

pub fn payload_reads(field: &PayloadField, found: &mut dyn FnMut(&str)) {
    text_reads(&field.field_type, found);
    if let Some(entity) = &field.entity {
        text_reads(entity, found);
    }
    for when in field.type_when.iter().flatten() {
        found(&when.knob);
    }
    for nested in field.properties.iter().flat_map(|p| p.iter()) {
        payload_reads(nested, &mut *found);
    }
    for nested in field.items.iter().chain(field.additional_properties.iter()) {
        payload_reads(nested, &mut *found);
    }
}

pub fn field_def_reads(field: &FieldDefinition, found: &mut dyn FnMut(&str)) {
    if let Some(record) = &field.record {
        text_reads(record, found);
    }
    scan_all(field.default.iter().chain(field.derived.iter()), found);
    if let Some(FieldUpdate::Policy(policy)) = &field.update {
        scan(policy, found);
    }
    for nested in field.items.iter().chain(field.additional_properties.iter()) {
        field_def_reads(nested, &mut *found);
    }
    for nested in field.properties.iter().flat_map(|p| p.values()) {
        field_def_reads(nested, &mut *found);
    }
}

pub fn config_field_reads(field: &ConfigField, found: &mut dyn FnMut(&str)) {
    text_reads(&field.field_type, found);
    if let Some(record) = &field.record {
        text_reads(record, found);
    }
    scan_all(field.default.iter().chain(field.forward_source.iter()), found);
    for nested in field.items.iter().chain(field.additional_properties.iter()) {
        field_def_reads(nested, &mut *found);
    }
    for nested in field.properties.iter().flat_map(|p| p.values()) {
        field_def_reads(nested, &mut *found);
    }
}

pub fn entity_reads(entity: &EntityDefinition, found: &mut dyn FnMut(&str)) {
    scan_all(
        [&entity.read_policy, &entity.create_policy, &entity.update_policy, &entity.delete_policy]
            .into_iter()
            .flatten()
            .chain(entity.invariants.iter().flatten())
            .chain(entity.instances.iter().flatten().flat_map(|row| row.values()))
            .chain(entity.locale_instances.iter().flat_map(|l| l.values()).flatten().flat_map(|row| row.values())),
        found,
    );
    entity.fields.iter().for_each(|field| field_def_reads(field, &mut *found));
}

pub fn trait_ref_reads(trait_ref: &TraitReference, found: &mut dyn FnMut(&str)) {
    let binding = match trait_ref {
        TraitReference::Reference { binding, .. } => Some(&**binding),
        TraitReference::Bound { binding, .. } => Some(&**binding),
        TraitReference::Inline(_) => None,
    };
    if let Some(binding) = binding {
        let TraitBinding { config, listens, linked_entity, .. } = binding;
        config.iter().flat_map(|c| c.values()).for_each(|field| config_field_reads(field, &mut *found));
        listens.iter().flatten().for_each(|listen| listen_reads(listen, &mut *found));
        if let Some(entity) = linked_entity {
            text_reads(entity, found);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;
    use serde_json::json;

    fn uses_of(transitions: serde_json::Value, ticks: serde_json::Value, config: serde_json::Value) -> KnobUses {
        let td: TraitDefinition = from_json_value(&json!({
            "name": "T", "linkedEntity": "Widget", "config": config, "ticks": ticks,
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO" }], "transitions": transitions }
        })).expect("trait parses");
        KnobUses::of(&td)
    }

    fn kinds(uses: &KnobUses, knob: &str) -> Vec<KnobUse> {
        uses.by_knob.get(knob).map(|k| k.iter().copied().collect()).unwrap_or_default()
    }

    fn one(effect: serde_json::Value) -> KnobUses {
        uses_of(json!([{ "from": "idle", "to": "idle", "event": "GO", "effects": [effect] }]), json!([]), json!({}))
    }

    #[test]
    fn one_string_with_three_knob_tokens_yields_exactly_those_three() {
        let mut found = Vec::new();
        text_reads("(+ @config.a (* @config.b_2.x @config.c) @config. @configx.z)", &mut |k| found.push(k.to_string()));
        assert_eq!(found, ["a", "b_2", "c"]);
    }

    #[test]
    fn a_guard_read_is_a_guard_use_and_structural() {
        let uses = uses_of(
            json!([{ "from": "idle", "to": "idle", "event": "GO", "guard": ["and", "@config.on", "@config.mode.x"] },
                   { "from": "idle", "to": "idle", "event": "GO" }]),
            json!([]), json!({}));
        assert_eq!(kinds(&uses, "on"), vec![KnobUse::Guard]);
        assert_eq!(uses.guarded_transitions(), vec![0]);
        assert_eq!(uses.guard_knobs(&[0]), vec!["mode".to_string(), "on".to_string()]);
        assert!(uses.is_structural("on"));
    }

    #[test]
    fn a_tick_guard_read_is_a_guard_use_without_a_transition() {
        let uses = uses_of(json!([]), json!([{ "name": "pulse", "interval": 10, "guard": "@config.live", "effects": [["set", "@entity.n", 1]] }]), json!({}));
        assert_eq!(kinds(&uses, "live"), vec![KnobUse::Guard]);
        assert!(uses.guarded_transitions().is_empty());
    }

    #[test]
    fn a_set_value_read_whole_is_value_only() {
        let uses = one(json!(["set", "@entity.x", "@config.label"]));
        assert_eq!(kinds(&uses, "label"), vec![KnobUse::ValueOnly]);
        assert!(!uses.is_structural("label"));
    }

    #[test]
    fn config_set_value_with_space_or_dash_marks_the_same_knob_as_text_reads() {
        for value in ["@config.a b", "@config.a-x"] {
            let mut read = Vec::new();
            text_reads(value, &mut |k| read.push(k.to_string()));
            let uses = one(json!(["set", "@entity.x", value]));
            assert_eq!(uses.by_knob.keys().cloned().collect::<Vec<_>>(), read, "{value}");
        }
    }

    #[test]
    fn a_set_value_dotted_path_names_its_knob_value_only() {
        let uses = one(json!(["set", "@entity.x", "@config.a.path"]));
        assert_eq!(uses.by_knob.keys().collect::<Vec<_>>(), ["a"]);
        assert_eq!(kinds(&uses, "a"), vec![KnobUse::ValueOnly]);
    }

    #[test]
    fn a_set_value_inside_an_expression_is_unplaced() {
        let uses = one(json!(["set", "@entity.x", ["+", "@config.label", 1]]));
        assert_eq!(kinds(&uses, "label"), vec![KnobUse::Unplaced]);
        assert!(uses.is_structural("label"));
    }

    #[test]
    fn a_set_target_read_is_unplaced() {
        let uses = one(json!(["set", "@config.t", "@config.v"]));
        assert_eq!(kinds(&uses, "t"), vec![KnobUse::Unplaced]);
        assert_eq!(kinds(&uses, "v"), vec![KnobUse::ValueOnly]);
    }

    #[test]
    fn a_fetch_where_read_is_unplaced() {
        let uses = one(json!(["fetch", "Thing", { "where": "@config.filter" }]));
        assert_eq!(kinds(&uses, "filter"), vec![KnobUse::Unplaced]);
        assert!(uses.is_structural("filter"));
    }

    #[test]
    fn a_config_default_read_is_a_forwarded_knob() {
        let uses = uses_of(json!([]), json!([]), json!({ "mine": { "type": "string", "default": "@config.other" } }));
        assert_eq!(kinds(&uses, "other"), vec![KnobUse::ForwardedKnob]);
        assert!(uses.is_structural("other"));
    }

    #[test]
    fn a_knob_read_value_only_and_in_a_guard_is_structural_and_an_unseen_knob_is_structural() {
        let uses = uses_of(
            json!([{ "from": "idle", "to": "idle", "event": "GO", "guard": "@config.k", "effects": [["set", "@entity.x", "@config.k"]] }]),
            json!([]), json!({}));
        assert_eq!(kinds(&uses, "k"), vec![KnobUse::Guard, KnobUse::ValueOnly]);
        assert!(uses.is_structural("k"));
        assert!(uses.is_structural("never_seen"));
    }

    fn trait_json(extra: serde_json::Value) -> serde_json::Value {
        let mut base = json!({
            "name": "T", "linkedEntity": "Widget",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }] }
        });
        base.as_object_mut().expect("object").extend(extra.as_object().expect("object").clone());
        base
    }

    fn body_of(extra: serde_json::Value) -> KnobUses {
        let td: TraitDefinition = from_json_value(&trait_json(extra)).expect("trait parses");
        KnobUses::of(&td)
    }

    #[test]
    fn a_read_in_each_non_effect_position_is_seen() {
        let ensures = json!({ "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "ensures": [["=", "@config.a", 1]] }] } });
        let holds = json!({ "stateMachine": { "states": [{ "name": "idle", "isInitial": true, "holds": ["=", "@config.b", 1] }],
            "events": [{ "key": "GO" }], "transitions": [] } });
        let tick_at = json!({ "ticks": [{ "name": "p", "at": "@config.c", "effects": [["set", "@entity.n", 1]] }] });
        let listen = json!({ "listens": [{ "event": "X.GO", "triggers": "GO", "guard": ["=", "@config.d", 1] }] });
        let mapping = json!({ "listens": [{ "event": "X.GO", "triggers": "GO", "payloadMapping": { "v": "@config.e" } }] });
        let emit = json!({ "emits": [{ "event": "OUT", "payloadSchema": [{ "name": "v", "type": "string", "typeWhen": [{ "knob": "f", "equals": "x", "type": "number" }] }] }] });
        let dependent = json!({ "emits": [{ "event": "OUT", "payloadSchema": [{ "name": "v", "type": "@payload(g)" }] }] });
        let config_type = json!({ "config": { "mine": { "type": "@entity(h)" } } });
        for (extra, knob) in [(ensures, "a"), (holds, "b"), (tick_at, "c"), (listen, "d"), (mapping, "e"), (emit, "f"), (dependent, "g"), (config_type, "h")] {
            assert!(body_of(extra).by_knob.contains_key(knob), "knob {knob} not seen");
        }
    }

    #[test]
    fn an_embedded_config_token_is_read_with_its_boundary() {
        let uses = one(json!(["set", "@entity.x", ["concat", "a @config.label_2 b", "@config.labelx"]]));
        assert!(uses.by_knob.contains_key("label_2") && uses.by_knob.contains_key("labelx"));
        assert!(!uses.by_knob.contains_key("label"));
    }
}
