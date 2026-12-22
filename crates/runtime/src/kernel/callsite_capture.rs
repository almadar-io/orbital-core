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
use orbital_core_base::serde_walk::{self, WalkError};
use orbital_core_base::value::Value;
use orbital_core_base::schema::types::{ConfigField, StateDefinition, StateMachine, TraitDefinition, TransitionDefinition};
use std::collections::{HashMap, HashSet};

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

/// Every string value an expression holds, read from the tree: nothing to serialize, so nothing can fail.
fn expr_strings(expr: &SExpression, visit: &mut dyn FnMut(&str)) {
    expr.walk_strings_and_calls(visit, "", 0, &mut |_| {});
}

fn trait_refs(expr: &SExpression, into: &mut Names) {
    expr_strings(expr, &mut |s| {
        if let Some(name) = orbital_core_base::schema::trait_ref_name(s) {
            add(into, name);
        }
    });
}

pub(super) fn config_keys(expr: &SExpression, into: &mut Names) {
    expr_strings(expr, &mut |s| {
        if let Some(rest) = s.strip_prefix(CONFIG_BINDING_PREFIX) {
            let key = rest.split('.').next().unwrap_or_default();
            if !key.is_empty() {
                add(into, key);
            }
        }
    });
}

/// Whether a knob's default holds an `@callsitePayload.<field>` binding.
pub fn config_references_callsite_payload(default: &SExpression) -> bool {
    let mut found = false;
    expr_strings(default, &mut |s| found |= s.starts_with(CALLSITE_PAYLOAD_PREFIX));
    found
}

/// Whether a resolved config value holds an `@callsitePayload.<field>` binding.
pub(super) fn value_references_callsite_payload(value: &Value) -> bool {
    match value {
        Value::String(s) => s.starts_with(CALLSITE_PAYLOAD_PREFIX),
        Value::Array(items) => items.as_boxed().is_some_and(|items| items.iter().any(value_references_callsite_payload)),
        Value::Object(map) => map.values().any(value_references_callsite_payload),
        Value::Sealed(sealed) => sealed.fields().values().any(value_references_callsite_payload),
        Value::Lambda(lambda) => {
            lambda.params.iter().any(|p| p.starts_with(CALLSITE_PAYLOAD_PREFIX)) || config_references_callsite_payload(&lambda.body)
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Int(_) | Value::Bytes(_) | Value::Blob(_) => false,
    }
}

/// Every `@trait.X` a trait names in its config or state machine, in the order first met, itself excluded.
pub(crate) fn embedded_trait_refs(def: &TraitDefinition) -> Result<Names, WalkError> {
    scan(def).map(|scan| Arc::unwrap_or_clone(scan.refs))
}

/// What registration reads from a trait's body, from one JSON reading of its config and state machine.
#[derive(Debug, Clone, Default)]
pub(crate) struct TraitScan {
    /// [`embedded_trait_refs`].
    pub(crate) refs: Arc<Names>,
    /// Whether the trait's own config or state machine reads `@callsitePayload.<field>`.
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

pub(crate) fn scan(def: &TraitDefinition) -> Result<TraitScan, WalkError> {
    let mut refs = Names::new();
    let mut callsite_payload = false;
    let mut folds = Vec::new();
    let mut visit = |text: &str| {
        if let Some(name) = orbital_core_base::schema::trait_ref_name(text) {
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

/// The states `def` shows `child` in: the target of each transition whose effects embed it (`@trait.<child>`, or
/// `@config.<k>` whose config value names it), in declaration order. Empty when only config names it.
pub(super) fn embedding_states(def: &TraitDefinition, child: &str) -> Names {
    let mut via_config = Names::new();
    for (key, field) in def.config.iter().flatten() {
        let mut refs = Names::new();
        field.default.iter().for_each(|default| trait_refs(default, &mut refs));
        if refs.iter().any(|r| r == child) {
            add(&mut via_config, key);
        }
    }
    let mut states = Names::new();
    for transition in &def.state_machine.transitions {
        let mut refs = Names::new();
        let mut keys = Names::new();
        for effect in transition.effects.iter().flatten() {
            trait_refs(effect, &mut refs);
            config_keys(effect, &mut keys);
        }
        if refs.iter().any(|r| r == child) || keys.iter().any(|k| via_config.contains(k)) {
            add(&mut states, &transition.to);
        }
    }
    states
}

/// Whether any transition of `def` paints a slot (`render-ui`).
pub(super) fn renders(def: &TraitDefinition) -> bool {
    let mut paints = false;
    for effects in def.state_machine.transitions.iter().filter_map(|t| t.effects.as_ref()) {
        SExpression::walk_list_strings_and_calls(effects, &mut |_| {}, "render-ui", 1, &mut |_| paints = true);
    }
    paints
}

/// Referrer trait -> the embedded children (`@trait.X` in its config or state machine) whose subtree
/// needs a re-render under the referrer's payload: a child that reads `@callsitePayload`, or is a
/// pass-through to a descendant that does. One orbital's traits, so same-named traits of sibling
/// orbitals never alias.
pub fn capture_children(traits: &[&TraitDefinition]) -> Result<HashMap<String, Names>, WalkError> {
    let scans = traits.iter().map(|t| Ok((t.name.as_str(), scan(t)?))).collect::<Result<Vec<_>, WalkError>>()?;
    Ok(capture_children_scanned(&scans.iter().map(|(name, scan)| (*name, scan)).collect::<Vec<_>>()))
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
    let mut keys = Names::new();
    for effect in effects {
        trait_refs(effect, &mut refs);
        config_keys(effect, &mut keys);
    }
    if let Some(config) = &def.config {
        for default in keys.iter().filter_map(|key| config.get(key)?.default.as_ref()) {
            trait_refs(default, &mut refs);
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
            if let Some(name) = orbital_core_base::schema::trait_ref_name(text) {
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
        for d in [host(), child(true), child(false), rich] {
            let (typed, serde) = (scan(&d).unwrap(), scan_by_serde(&d));
            assert_eq!((typed.refs, typed.callsite_payload), (serde.refs, serde.callsite_payload));
            assert_eq!(typed.folds, serde.folds);
        }
    }

    fn json_scan(d: &TraitDefinition) -> (Names, bool) {
        let mut refs = Names::new();
        let mut payload = false;
        let mut visit = |text: &str| {
            if let Some(name) = orbital_core_base::schema::trait_ref_name(text) {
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
    fn a_child_that_reads_the_capture_is_a_capture_child_of_its_referrer() {
        let (h, c) = (host(), child(true));
        let map = capture_children(&[&h, &c]).unwrap();
        assert_eq!(map["Host"], vec!["Child".to_string()]);
    }

    #[test]
    fn control_a_child_that_never_reads_it_is_not() {
        let (h, c) = (host(), child(false));
        assert!(capture_children(&[&h, &c]).unwrap().is_empty());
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
        let map = capture_children(&[&h, &mid, &leaf]).unwrap();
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
        let mut folds = scan(&d).unwrap().folds;
        folds.sort();
        assert_eq!(folds, ["config-fold", "effect-fold", "tick-fold"]);
        assert!(scan(&host()).unwrap().folds.is_empty());
    }

    #[test]
    fn a_resolved_value_names_the_capture_at_any_depth() {
        let held: Value = from_json_value(&json!({ "a": [{ "b": "@callsitePayload.id" }] })).unwrap();
        assert!(value_references_callsite_payload(&held));
        let plain: Value = from_json_value(&json!({ "@callsitePayload.key": [1, "static"] })).unwrap();
        assert!(!value_references_callsite_payload(&plain), "control: a key never counts");
    }
}
