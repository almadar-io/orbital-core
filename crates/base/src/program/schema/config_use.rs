//! The one reader of where each `@config.<knob>` is read in a trait.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::sexpr::SExpression;
use crate::schema::types::TraitDefinition;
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

fn knob_of(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("@config.")?;
    Some(rest.split('.').next().unwrap_or(rest))
}

impl KnobUses {
    /// One pass over a trait's guards, effects, ticks and config defaults.
    pub fn of(td: &TraitDefinition) -> Self {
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
        for default in td.config.iter().flat_map(|c| c.values()).filter_map(|field| field.default.as_ref()) {
            scan(default, &mut |knob| uses.note(knob, KnobUse::ForwardedKnob));
        }
        uses
    }

    fn note(&mut self, knob: &str, kind: KnobUse) {
        self.by_knob.entry(knob.to_string()).or_default().insert(kind);
    }

    fn effect(&mut self, effect: &SExpression) {
        if let SExpression::Array(items) = effect {
            if let [SExpression::String(op), target, SExpression::String(value)] = items.as_slice() {
                if op == "set" {
                    if let Some(knob) = knob_of(value) {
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

fn scan(expr: &SExpression, found: &mut impl FnMut(&str)) {
    match expr {
        SExpression::String(text) => {
            if let Some(knob) = knob_of(text) {
                found(knob);
            }
        }
        SExpression::Array(items) => items.iter().for_each(|item| scan(item, found)),
        SExpression::Object(fields) => fields.iter().for_each(|(_, value)| scan(value, found)),
        _ => {}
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
}
