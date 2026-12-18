//! Call-site payload capture: which embedded children a transition re-renders under its own payload.
//!
//! A JSX-hoisted child trait reads `@callsitePayload.<field>` — the payload of the transition that
//! composed it (`@trait.Child` in that transition's `render-ui`). A child renders once at its own
//! lifecycle event and never again, so after the composing transition the server re-fires the child's
//! lifecycle arm under the composing payload. This module is the static half: the adjacency, the
//! children a set of fired effects compose, and the lifecycle event a repaint may use. JS twin:
//! `@almadar/core` `embedded-trait-config.ts` + `StateMachineCore.repaintLifecycleEvent`.
use std::prelude::v1::*;
use std::sync::Arc;

use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::serde_walk;
use orbital_core_base::schema::types::{ConfigField, StateDefinition, StateMachine, TraitDefinition, TransitionDefinition};
use std::collections::{HashMap, HashSet};

const TRAIT_BINDING_PREFIX: &str = "@trait.";
const CONFIG_BINDING_PREFIX: &str = "@config.";
const CALLSITE_PAYLOAD_PREFIX: &str = "@callsitePayload.";

/// The lifecycle events a trait runs when it enters a page, in the order a repaint tries them.
const LIFECYCLE_EVENTS: [&str; 3] = ["INIT", "LOAD", "$MOUNT"];

/// Names in the order they were first met.
pub type Names = Vec<String>;

fn add(into: &mut Names, name: &str) {
    if !into.iter().any(|n| n == name) {
        into.push(name.to_string());
    }
}

#[cfg(test)]
fn as_json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

fn trait_refs<T: serde::Serialize + ?Sized>(value: &T, into: &mut Names) {
    serde_walk::strings(value, &mut |s| {
        if let Some(rest) = s.strip_prefix(TRAIT_BINDING_PREFIX) {
            let name = rest.split('.').next().unwrap_or_default();
            if !name.is_empty() {
                add(into, name);
            }
        }
    });
}

fn config_keys<T: serde::Serialize + ?Sized>(value: &T, into: &mut Names) {
    serde_walk::strings(value, &mut |s| {
        if let Some(rest) = s.strip_prefix(CONFIG_BINDING_PREFIX) {
            let key = rest.split('.').next().unwrap_or_default();
            if !key.is_empty() {
                add(into, key);
            }
        }
    });
}

fn contains_prefixed<T: serde::Serialize + ?Sized>(value: &T, prefix: &str) -> bool {
    let mut found = false;
    serde_walk::strings(value, &mut |s| found |= s.starts_with(prefix));
    found
}

/// Whether a resolved config value holds an `@callsitePayload.<field>` binding.
pub fn config_references_callsite_payload(config: &serde_json::Value) -> bool {
    contains_prefixed(config, CALLSITE_PAYLOAD_PREFIX)
}

/// Whether the trait's own config or state machine reads `@callsitePayload.<field>`.
pub fn references_callsite_payload(def: &TraitDefinition) -> bool {
    def.config
        .as_ref()
        .is_some_and(|config| contains_prefixed(config, CALLSITE_PAYLOAD_PREFIX))
        || contains_prefixed(&def.state_machine, CALLSITE_PAYLOAD_PREFIX)
}

/// Every `@trait.X` a trait names in its config or state machine, in the order first met, itself excluded.
pub(crate) fn embedded_trait_refs(def: &TraitDefinition) -> Names {
    Arc::unwrap_or_clone(scan(def).refs)
}

/// What registration reads from a trait's body, from one JSON reading of its config and state machine.
#[derive(Debug, Clone, Default)]
pub(crate) struct TraitScan {
    /// [`embedded_trait_refs`].
    pub(crate) refs: Arc<Names>,
    /// [`references_callsite_payload`].
    pub(crate) callsite_payload: bool,
    /// Each `tree/fold` declaration text the whole trait writes.
    pub(crate) folds: Vec<String>,
}

const FOLD_HEAD: &str = "tree/fold";
const FOLD_WIDTH: usize = 5;
const FOLD_TEXT_AT: usize = 4;

struct Typed<'a, 'v, 'f> {
    visit: &'a mut (dyn FnMut(&str) + 'v),
    found: &'a mut (dyn FnMut(&[Option<&str>]) + 'f),
}

impl Typed<'_, '_, '_> {
    fn expr(&mut self, e: &SExpression) {
        e.walk_strings_and_calls(&mut *self.visit, FOLD_HEAD, FOLD_WIDTH, &mut *self.found);
    }

    fn list(&mut self, items: &[SExpression]) {
        SExpression::walk_list_strings_and_calls(items, &mut *self.visit, FOLD_HEAD, FOLD_WIDTH, &mut *self.found);
    }

    fn untyped<T: serde::Serialize + ?Sized>(&mut self, value: &T) {
        serde_walk::strings_and_calls(value, &mut *self.visit, FOLD_HEAD, FOLD_WIDTH, &mut *self.found);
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
            let TransitionDefinition { from, to, event, event_id, guard, effects, ensures, await_render, hot: _ } = transition;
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

pub(crate) fn scan(def: &TraitDefinition) -> TraitScan {
    let mut refs = Names::new();
    let mut callsite_payload = false;
    let mut folds = Vec::new();
    let mut visit = |text: &str| {
        if let Some(rest) = text.strip_prefix(TRAIT_BINDING_PREFIX) {
            let name = rest.split('.').next().unwrap_or_default();
            if !name.is_empty() {
                add(&mut refs, name);
            }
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
        dispatch: _, source_behavior, source_declaration, source_entity_definition, type_params, type_args: _,
    } = def;
    serde_walk::once(|| {
        let mut typed = Typed { visit: &mut visit, found: &mut found };
        if let Some(config) = config {
            for field in config.values() {
                typed.config_field(field);
            }
        }
        typed.state_machine(state_machine);
        serde_walk::calls(entity_contract, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(effect_row, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(emits, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(listens, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(dropped_listens, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(ticks, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(data_entities, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(source_behavior, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(source_declaration, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(source_entity_definition, FOLD_HEAD, FOLD_WIDTH, &mut found);
        serde_walk::calls(type_params, FOLD_HEAD, FOLD_WIDTH, &mut found);
    });
    refs.retain(|name| name != &def.name);
    TraitScan { refs: Arc::new(refs), callsite_payload, folds }
}

/// The states `def` shows `child` in: the target of each transition whose effects embed it (`@trait.<child>`, or
/// `@config.<k>` whose config value names it), in declaration order. Empty when only config names it.
pub(super) fn embedding_states(def: &TraitDefinition, child: &str) -> Names {
    let mut via_config = Names::new();
    for (key, field) in def.config.iter().flatten() {
        let mut refs = Names::new();
        trait_refs(field, &mut refs);
        if refs.iter().any(|r| r == child) {
            add(&mut via_config, key);
        }
    }
    let mut states = Names::new();
    for transition in &def.state_machine.transitions {
        let effects = &transition.effects;
        let mut refs = Names::new();
        trait_refs(effects, &mut refs);
        let mut keys = Names::new();
        config_keys(effects, &mut keys);
        if refs.iter().any(|r| r == child) || keys.iter().any(|k| via_config.contains(k)) {
            add(&mut states, &transition.to);
        }
    }
    states
}

/// Whether any transition of `def` paints a slot (`render-ui`).
pub(super) fn renders(def: &TraitDefinition) -> bool {
    let mut paints = false;
    for t in &def.state_machine.transitions {
        serde_walk::walk(&t.effects, &mut |step| paints |= step == serde_walk::Step::Str { at: Some(0), text: "render-ui" });
    }
    paints
}

/// Referrer trait -> the embedded children (`@trait.X` in its config or state machine) whose subtree
/// needs a re-render under the referrer's payload: a child that reads `@callsitePayload`, or is a
/// pass-through to a descendant that does. One orbital's traits, so same-named traits of sibling
/// orbitals never alias.
pub fn capture_children(traits: &[&TraitDefinition]) -> HashMap<String, Names> {
    let scans: Vec<(&str, TraitScan)> = traits.iter().map(|t| (t.name.as_str(), scan(t))).collect();
    capture_children_scanned(&scans.iter().map(|(name, scan)| (*name, scan)).collect::<Vec<_>>())
}

/// [`capture_children`] of traits already [`scan`]ned.
pub(crate) fn capture_children_scanned(traits: &[(&str, &TraitScan)]) -> HashMap<String, Names> {
    let by_name: HashMap<&str, &TraitScan> = traits.iter().copied().collect();

    fn reaches_capture(
        name: &str,
        by_name: &HashMap<&str, &TraitScan>,
        seen: &mut HashSet<String>,
    ) -> bool {
        let Some(scan) = by_name.get(name) else {
            return false;
        };
        if !seen.insert(name.to_string()) {
            return false;
        }
        scan.callsite_payload || scan.refs.iter().any(|c| reaches_capture(c, by_name, seen))
    }

    let mut out = HashMap::new();
    for (referrer, scan) in traits {
        if scan.refs.is_empty() {
            continue;
        }
        let keep: Names = scan
            .refs
            .iter()
            .filter(|child| reaches_capture(child, &by_name, &mut HashSet::new()))
            .cloned()
            .collect();
        if !keep.is_empty() {
            out.insert((*referrer).to_string(), keep);
        }
    }
    out
}

/// The `@trait.X` children some fired effects compose: directly, or through an `@config.K` they render
/// whose value on `def` holds `@trait.X`.
pub fn embedded_by_effects(def: &TraitDefinition, effects: &[&SExpression]) -> Names {
    let mut refs = Names::new();
    trait_refs(effects, &mut refs);
    if let Some(config) = &def.config {
        let mut keys = Names::new();
        config_keys(effects, &mut keys);
        for key in keys {
            if let Some(field) = config.get(&key) {
                trait_refs(field, &mut refs);
            }
        }
    }
    refs.retain(|name| name != &def.name);
    refs
}

/// The lifecycle event an embedded child can be repainted with: the one it handles from `state`, provided
/// every matching arm stays in that state and only renders. A repaint never moves a trait (a loaded
/// list's `browsing -> loading` INIT) nor reloads it (a fetch plus spinner self-loop).
pub fn repaint_lifecycle_event(def: &TraitDefinition, state: &str) -> Option<&'static str> {
    for event in LIFECYCLE_EVENTS {
        let arms: Vec<_> = def
            .state_machine
            .transitions
            .iter()
            .filter(|t| t.event == event && t.from.matches(state))
            .collect();
        if arms.is_empty() {
            continue;
        }
        let repaints = arms.iter().all(|t| {
            t.to == state
                && t.effects.iter().flatten().all(|effect| {
                    matches!(effect, SExpression::Array(items)
                        if matches!(items.first(), Some(SExpression::String(head)) if head == "render-ui"))
                })
        });
        return repaints.then_some(event);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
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

    fn child(captures: bool) -> TraitDefinition {
        let label = if captures {
            "@callsitePayload.error"
        } else {
            "static"
        };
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
            if let Some(rest) = text.strip_prefix(TRAIT_BINDING_PREFIX) {
                let name = rest.split('.').next().unwrap_or_default();
                if !name.is_empty() {
                    add(&mut refs, name);
                }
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
                serde_walk::strings_and_calls(config, &mut visit, FOLD_HEAD, FOLD_WIDTH, &mut found);
            }
            serde_walk::strings_and_calls(&def.state_machine, &mut visit, FOLD_HEAD, FOLD_WIDTH, &mut found);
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
        for d in [host(), child(true), child(false), rich] {
            let (typed, serde) = (scan(&d), scan_by_serde(&d));
            assert_eq!((typed.refs, typed.callsite_payload), (serde.refs, serde.callsite_payload));
            assert_eq!(typed.folds, serde.folds);
        }
    }

    fn json_scan(d: &TraitDefinition) -> (Names, bool) {
        let config = d.config.as_ref().map(as_json);
        let machine = as_json(&d.state_machine);
        let mut refs = Names::new();
        if let Some(config) = &config {
            trait_refs(config, &mut refs);
        }
        trait_refs(&machine, &mut refs);
        refs.retain(|name| name != &d.name);
        let payload = config.as_ref().is_some_and(|c| contains_prefixed(c, CALLSITE_PAYLOAD_PREFIX)) || contains_prefixed(&machine, CALLSITE_PAYLOAD_PREFIX);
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
        let scanned = scan(&d);
        assert_eq!(((*scanned.refs).clone(), scanned.callsite_payload), json_scan(&d));
        assert_eq!(*scanned.refs, vec!["Panel".to_string(), "Child".to_string()], "a key never counts, nor the trait itself");
        assert!(scanned.callsite_payload);
        let plain = host();
        assert_eq!({ let s = scan(&plain); (Arc::unwrap_or_clone(s.refs), s.callsite_payload) }, json_scan(&plain), "control: the fixture host");
    }

    #[test]
    fn a_child_that_reads_the_capture_is_a_capture_child_of_its_referrer() {
        let (h, c) = (host(), child(true));
        let map = capture_children(&[&h, &c]);
        assert_eq!(map["Host"], vec!["Child".to_string()]);
    }

    #[test]
    fn control_a_child_that_never_reads_it_is_not() {
        let (h, c) = (host(), child(false));
        assert!(capture_children(&[&h, &c]).is_empty());
    }

    #[test]
    fn a_pass_through_to_a_capturing_descendant_counts() {
        let h = host();
        let mid = def(
            json!({ "name": "Child", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                "effects": [["render-ui", "main", { "children": ["@trait.Leaf"] }]] }] } }),
        );
        let leaf = def(
            json!({ "name": "Leaf", "config": { "c": { "type": "string", "default": "@callsitePayload.x" } },
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }),
        );
        let map = capture_children(&[&h, &mid, &leaf]);
        assert_eq!(map["Host"], vec!["Child".to_string()]);
        assert_eq!(map["Child"], vec!["Leaf".to_string()]);
    }

    #[test]
    fn the_children_a_transition_composes_are_those_its_effects_name() {
        let h = host();
        let effects: Vec<&SExpression> = h.state_machine.transitions[0]
            .effects
            .iter()
            .flatten()
            .collect();
        assert_eq!(embedded_by_effects(&h, &effects), vec!["Child".to_string()]);
        assert!(embedded_by_effects(&h, &[]).is_empty());
    }

    #[test]
    fn a_child_composed_through_a_rendered_knob_is_named_too() {
        let h = def(
            json!({ "name": "Host", "config": { "body": { "type": "unknown", "default": "@trait.Child" } },
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO",
                    "effects": [["render-ui", "main", "@config.body"]] }] } }),
        );
        let effects: Vec<&SExpression> = h.state_machine.transitions[0]
            .effects
            .iter()
            .flatten()
            .collect();
        assert_eq!(embedded_by_effects(&h, &effects), vec!["Child".to_string()]);
    }

    #[test]
    fn a_repaint_uses_a_lifecycle_arm_that_stays_and_only_renders() {
        assert_eq!(repaint_lifecycle_event(&child(true), "idle"), Some("INIT"));
    }

    #[test]
    fn a_repaint_never_moves_or_reloads_the_child() {
        let moves = def(
            json!({ "name": "C", "stateMachine": { "states": [{ "name": "browsing", "isInitial": true }, { "name": "loading" }],
            "transitions": [{ "from": "browsing", "to": "loading", "event": "INIT", "effects": [["render-ui", "main", {}]] }] } }),
        );
        assert_eq!(repaint_lifecycle_event(&moves, "browsing"), None);
        let reloads = def(
            json!({ "name": "C", "stateMachine": { "states": [{ "name": "a", "isInitial": true }],
            "transitions": [{ "from": "a", "to": "a", "event": "INIT", "effects": [["fetch", "X", {}], ["render-ui", "main", {}]] }] } }),
        );
        assert_eq!(repaint_lifecycle_event(&reloads, "a"), None);
        assert_eq!(repaint_lifecycle_event(&child(true), "elsewhere"), None);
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
        let mut folds = scan(&d).folds;
        folds.sort();
        assert_eq!(folds, ["config-fold", "effect-fold", "tick-fold"]);
        assert!(scan(&host()).folds.is_empty());
    }
}
