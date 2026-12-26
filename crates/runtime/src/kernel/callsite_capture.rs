//! Call-site payload capture: which embedded children a transition re-renders under its own payload.
//!
//! A JSX-hoisted child trait reads `@callsitePayload.<field>` — the payload of the transition that
//! composed it (`@trait.Child` in that transition's `render-ui`). A child renders once at its own
//! lifecycle event and never again, so after the composing transition the server re-fires the child's
//! lifecycle arm under the composing payload. This module is the static half: the adjacency, the
//! children a set of fired effects compose, and the lifecycle event a repaint may use. JS twin:
//! `@almadar/core` `embedded-trait-config.ts` + `StateMachineCore.repaintLifecycleEvent`.
use std::prelude::v1::*;

use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::trait_scan::{add, scan, Names, TraitScan, CALLSITE_PAYLOAD_PREFIX};
use orbital_core_base::serde_walk::WalkError;
use orbital_core_base::value::Value;
use orbital_core_base::schema::types::TraitDefinition;
use std::collections::{HashMap, HashSet};

const CONFIG_BINDING_PREFIX: &str = "@config.";

/// The lifecycle events a trait runs when it enters a page, in the order a repaint tries them.
const LIFECYCLE_EVENTS: [&str; 3] = ["INIT", "LOAD", "$MOUNT"];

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
    fn a_resolved_value_names_the_capture_at_any_depth() {
        let held: Value = from_json_value(&json!({ "a": [{ "b": "@callsitePayload.id" }] })).unwrap();
        assert!(value_references_callsite_payload(&held));
        let plain: Value = from_json_value(&json!({ "@callsitePayload.key": [1, "static"] })).unwrap();
        assert!(!value_references_callsite_payload(&plain), "control: a key never counts");
    }
}
