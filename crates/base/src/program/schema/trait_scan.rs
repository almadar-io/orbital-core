//! What one trait's body names: the `@trait.X` it embeds, whether it reads `@callsitePayload`, its `tree/fold` texts.
//! The kernel registers a trait from this read, and the compiler records a lazy page's placed traits from it.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::sexpr::SExpression;
use crate::schema::types::{ConfigField, StateDefinition, StateMachine, TraitDefinition, TransitionDefinition};
use crate::serde_walk::{self, WalkError};
use std::collections::HashSet;
use std::sync::Arc;

pub const CALLSITE_PAYLOAD_PREFIX: &str = "@callsitePayload.";

/// Names in the order they were first met.
pub type Names = Vec<String>;

pub fn add(into: &mut Names, name: &str) {
    if !into.iter().any(|n| n == name) {
        into.push(name.to_string());
    }
}

/// Every `@trait.X` a trait names in its config or state machine, in the order first met, itself excluded.
pub fn embedded_trait_refs(def: &TraitDefinition) -> Result<Names, WalkError> {
    scan(def).map(|scan| Arc::unwrap_or_clone(scan.refs))
}

/// Every trait reachable from `roots` through `@trait.X` (EXEC-EVAL-9), transitively, in first-met order, given each
/// trait's direct embeds; a root appears only when some trait in the walk references it.
pub fn trait_refs_from<'a>(roots: &[String], embeds_of: impl Fn(&str) -> Option<&'a [String]>) -> Names {
    let mut walked: Vec<String> = roots.to_vec();
    let mut seen: HashSet<String> = walked.iter().cloned().collect();
    let mut referenced: Vec<String> = Vec::new();
    let mut named: HashSet<String> = HashSet::new();
    let mut at = 0;
    while at < walked.len() {
        if let Some(children) = embeds_of(walked[at].as_str()) {
            for child in children.iter() {
                if named.insert(child.clone()) {
                    referenced.push(child.clone());
                }
                if seen.insert(child.clone()) {
                    walked.push(child.clone());
                }
            }
        }
        at += 1;
    }
    referenced
}

/// What registration reads from a trait's body, from one JSON reading of its config and state machine.
#[derive(Debug, Clone, Default)]
pub struct TraitScan {
    /// [`embedded_trait_refs`].
    pub refs: Arc<Names>,
    /// Whether the trait's own config or state machine reads `@callsitePayload.<field>`.
    pub callsite_payload: bool,
    /// Each `tree/fold` declaration text the whole trait writes.
    pub folds: Vec<String>,
}

const FOLD_HEAD: &str = "tree/fold";
const FOLD_WIDTH: usize = 5;
const FOLD_TEXT_AT: usize = 4;

struct Typed<'a, 'v, 'f> {
    visit: &'a mut (dyn FnMut(&str) + 'v),
    found: &'a mut (dyn FnMut(&[Option<&str>]) + 'f),
    /// The first refusal of an untyped part.
    walked: Result<(), WalkError>,
}

impl Typed<'_, '_, '_> {
    fn expr(&mut self, e: &SExpression) {
        e.walk_strings_and_calls(&mut *self.visit, FOLD_HEAD, FOLD_WIDTH, &mut *self.found);
    }

    fn list(&mut self, items: &[SExpression]) {
        SExpression::walk_list_strings_and_calls(items, &mut *self.visit, FOLD_HEAD, FOLD_WIDTH, &mut *self.found);
    }

    fn untyped<T: serde::Serialize + ?Sized>(&mut self, value: &T) {
        let walked = serde_walk::strings_and_calls(value, &mut *self.visit, FOLD_HEAD, FOLD_WIDTH, &mut *self.found);
        if self.walked.is_ok() {
            self.walked = walked;
        }
    }

    fn text(&mut self, text: &str) {
        (self.visit)(text);
    }

    fn config_field(&mut self, field: &ConfigField) {
        let ConfigField {
            record, nullable: _, additional_properties, field_type, default, label, description, synonyms, tier, values, union: _,
            items, properties, required: _, ref_id, projected_from, forwarded_from, nested_forwarded_from, forward_source: _,
            payload_for, wired: _,
        } = field;
        record.iter().for_each(|t| self.text(t));
        self.untyped(additional_properties);
        self.text(field_type);
        if let Some(default) = default {
            self.expr(default);
        }
        [label, description, synonyms, tier].into_iter().flatten().for_each(|t| self.text(t));
        self.untyped(values);
        self.untyped(items);
        self.untyped(properties);
        ref_id.iter().for_each(|t| self.text(t));
        self.untyped(projected_from);
        forwarded_from.iter().for_each(|t| self.text(t));
        self.untyped(nested_forwarded_from);
        payload_for.iter().for_each(|t| self.text(t));
    }

    fn state_machine(&mut self, machine: &StateMachine) {
        let StateMachine { states, events, transitions } = machine;
        for state in states {
            let StateDefinition { name, is_initial: _, is_terminal: _, description, time_bound_ms: _, holds } = state;
            self.text(name.as_str());
            description.iter().for_each(|t| self.text(t));
            if let Some(holds) = holds {
                self.expr(holds);
            }
        }
        self.untyped(events);
        for transition in transitions {
            let TransitionDefinition { from, to, event, event_id, guard, effects, ensures, await_render } = transition;
            self.untyped(from);
            self.text(to);
            self.text(event);
            event_id.iter().for_each(|t| self.text(t));
            if let Some(guard) = guard {
                self.expr(guard);
            }
            if let Some(effects) = effects {
                self.list(effects);
            }
            if let Some(ensures) = ensures {
                self.list(ensures);
            }
            self.untyped(await_render);
        }
    }
}

pub fn scan(def: &TraitDefinition) -> Result<TraitScan, WalkError> {
    let mut refs = Names::new();
    let mut callsite_payload = false;
    let mut folds = Vec::new();
    let mut visit = |text: &str| {
        if let Some(name) = crate::schema::trait_ref_name(text) {
            add(&mut refs, name);
        }
        callsite_payload |= text.starts_with(CALLSITE_PAYLOAD_PREFIX);
    };
    let mut found = |items: &[Option<&str>]| {
        if let Some(text) = items[FOLD_TEXT_AT] {
            folds.push(text.to_string());
        }
    };
    let TraitDefinition {
        name: _, id: _, entity_rebindable: _, entity_contract, effect_row, description: _, linked_entity: _, linked_entity_id: _,
        entity_ref_ids: _, trait_embed_ids: _, emits, listens, dropped_listens, state_machine, ticks, config, data_entities,
        dispatch: _, source_behavior, source_declaration, source_entity_definition, type_params, type_args: _, use_view: _,
    } = def;
    serde_walk::once(|| -> Result<(), WalkError> {
        let mut typed = Typed { visit: &mut visit, found: &mut found, walked: Ok(()) };
        if let Some(config) = config {
            for field in config.values() {
                typed.config_field(field);
            }
        }
        typed.state_machine(state_machine);
        typed.walked?;
        serde_walk::calls(entity_contract, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(effect_row, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(emits, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(listens, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(dropped_listens, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(ticks, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(data_entities, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(source_behavior, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(source_declaration, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(source_entity_definition, FOLD_HEAD, FOLD_WIDTH, &mut found)?;
        serde_walk::calls(type_params, FOLD_HEAD, FOLD_WIDTH, &mut found)
    })?;
    refs.retain(|name| name != &def.name);
    Ok(TraitScan { refs: Arc::new(refs), callsite_payload, folds })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;
    use serde_json::json;

    fn def(value: serde_json::Value) -> TraitDefinition {
        from_json_value(&value).unwrap()
    }

    fn host() -> TraitDefinition {
        def(
            json!({ "name": "Host", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "LOADED",
                "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.Child"] }]] }] } }),
        )
    }

    fn child(label: &str) -> TraitDefinition {
        def(
            json!({ "name": "Child", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                "effects": [["render-ui", "main", { "type": "button", "label": label }]] }] } }),
        )
    }

    fn scan_by_serde(def: &TraitDefinition) -> TraitScan {
        let mut refs = Names::new();
        let mut callsite_payload = false;
        let mut folds = Vec::new();
        let mut visit = |text: &str| {
            if let Some(name) = crate::schema::trait_ref_name(text) {
                add(&mut refs, name);
            }
            callsite_payload |= text.starts_with(CALLSITE_PAYLOAD_PREFIX);
        };
        let mut found = |items: &[Option<&str>]| {
            if let Some(text) = items[FOLD_TEXT_AT] {
                folds.push(text.to_string());
            }
        };
        serde_walk::once(|| {
            if let Some(config) = &def.config {
                serde_walk::strings_and_calls(config, &mut visit, FOLD_HEAD, FOLD_WIDTH, &mut found).unwrap();
            }
            serde_walk::strings_and_calls(&def.state_machine, &mut visit, FOLD_HEAD, FOLD_WIDTH, &mut found).unwrap();
        });
        refs.retain(|name| name != &def.name);
        TraitScan { refs: Arc::new(refs), callsite_payload, folds }
    }

    #[test]
    fn the_typed_scan_equals_the_serde_scan_of_the_config_and_state_machine() {
        let rich = def(json!({
            "name": "Host",
            "config": { "panel": { "type": "string", "default": "@trait.Panel", "label": "@trait.L", "values": ["a", "b"] },
                        "n": { "type": "string", "default": ["tree/fold", "a", 1, 2, "decl"] } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true, "description": "@trait.D" }],
                "events": [{ "key": "GO", "description": "@callsitePayload.d" }],
                "transitions": [
                    { "from": ["idle"], "to": "idle", "event": "GO", "guard": ["=", "@trait.G", 1], "effects": [
                        ["render-ui", "main", { "children": ["@trait.Child", ["tree/fold", "x", 0, 0, "text"]] }],
                        ["set", "@callsitePayload.id"]
                    ] }
                ]
            }
        }));
        for d in [host(), child("@callsitePayload.error"), child("static"), rich] {
            let (typed, serde) = (scan(&d).unwrap(), scan_by_serde(&d));
            assert_eq!((typed.refs, typed.callsite_payload), (serde.refs, serde.callsite_payload));
            assert_eq!(typed.folds, serde.folds);
        }
    }

    fn json_scan(d: &TraitDefinition) -> (Names, bool) {
        let mut refs = Names::new();
        let mut payload = false;
        let mut visit = |text: &str| {
            if let Some(name) = crate::schema::trait_ref_name(text) {
                add(&mut refs, name);
            }
            payload |= text.starts_with(CALLSITE_PAYLOAD_PREFIX);
        };
        if let Some(config) = &d.config {
            serde_walk::strings(&serde_json::to_value(config).unwrap(), &mut visit).unwrap();
        }
        serde_walk::strings(&serde_json::to_value(&d.state_machine).unwrap(), &mut visit).unwrap();
        refs.retain(|name| name != &d.name);
        (refs, payload)
    }

    #[test]
    fn the_scan_reads_the_string_values_the_json_holds_and_never_a_key() {
        let d = def(json!({
            "name": "Host",
            "config": { "panel": { "type": "string", "default": "@trait.Panel" }, "@trait.Key": { "type": "string" } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "GO" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [
                        ["render-ui", "main", { "type": "stack", "children": ["@trait.Child", "@trait.Host", { "@trait.Ignored": "@callsitePayload.id" }] }]
                    ] }
                ]
            }
        }));
        let scanned = scan(&d).unwrap();
        assert_eq!(((*scanned.refs).clone(), scanned.callsite_payload), json_scan(&d));
        assert_eq!(*scanned.refs, vec!["Panel".to_string(), "Child".to_string()], "a key never counts, nor the trait itself");
        assert!(scanned.callsite_payload);
        let plain = host();
        assert_eq!({ let s = scan(&plain).unwrap(); (Arc::unwrap_or_clone(s.refs), s.callsite_payload) }, json_scan(&plain), "control: the fixture host");
    }

    #[test]
    fn the_scan_collects_a_fold_from_every_part_of_a_trait_and_none_from_a_trait_without() {
        let fold = |text: &str| json!(["tree/fold", "items", "acc", "item", text]);
        let d = def(json!({
            "name": "Folder",
            "config": { "f": { "type": "string", "default": fold("config-fold") } },
            "ticks": [{ "name": "t", "interval": 1000, "effects": [fold("tick-fold")] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.x", fold("effect-fold")]] }] }
        }));
        let mut folds = scan(&d).unwrap().folds;
        folds.sort();
        assert_eq!(folds, ["config-fold", "effect-fold", "tick-fold"]);
        assert!(scan(&host()).unwrap().folds.is_empty());
    }
}
