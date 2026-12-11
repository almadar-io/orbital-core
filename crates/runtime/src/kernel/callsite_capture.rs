//! Call-site payload capture: which embedded children a transition re-renders under its own payload.
//!
//! A JSX-hoisted child trait reads `@callsitePayload.<field>` — the payload of the transition that
//! composed it (`@trait.Child` in that transition's `render-ui`). A child renders once at its own
//! lifecycle event and never again, so after the composing transition the server re-fires the child's
//! lifecycle arm under the composing payload. This module is the static half: the adjacency, the
//! children a set of fired effects compose, and the lifecycle event a repaint may use. JS twin:
//! `@almadar/core` `embedded-trait-config.ts` + `StateMachineCore.repaintLifecycleEvent`.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::schema::types::TraitDefinition;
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

fn as_json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

fn trait_refs(value: &serde_json::Value, into: &mut Names) {
    match value {
        serde_json::Value::String(s) => {
            if let Some(rest) = s.strip_prefix(TRAIT_BINDING_PREFIX) {
                let name = rest.split('.').next().unwrap_or_default();
                if !name.is_empty() {
                    add(into, name);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| trait_refs(v, into)),
        serde_json::Value::Object(map) => map.values().for_each(|v| trait_refs(v, into)),
        _ => {}
    }
}

fn config_keys(value: &serde_json::Value, into: &mut Names) {
    match value {
        serde_json::Value::String(s) => {
            if let Some(rest) = s.strip_prefix(CONFIG_BINDING_PREFIX) {
                let key = rest.split('.').next().unwrap_or_default();
                if !key.is_empty() {
                    add(into, key);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| config_keys(v, into)),
        serde_json::Value::Object(map) => map.values().for_each(|v| config_keys(v, into)),
        _ => {}
    }
}

fn contains_prefixed(value: &serde_json::Value, prefix: &str) -> bool {
    match value {
        serde_json::Value::String(s) => s.starts_with(prefix),
        serde_json::Value::Array(items) => items.iter().any(|v| contains_prefixed(v, prefix)),
        serde_json::Value::Object(map) => map.values().any(|v| contains_prefixed(v, prefix)),
        _ => false,
    }
}

/// Whether a resolved config value holds an `@callsitePayload.<field>` binding.
pub fn config_references_callsite_payload(config: &serde_json::Value) -> bool {
    contains_prefixed(config, CALLSITE_PAYLOAD_PREFIX)
}

/// Whether the trait's own config or state machine reads `@callsitePayload.<field>`.
pub fn references_callsite_payload(def: &TraitDefinition) -> bool {
    def.config
        .as_ref()
        .is_some_and(|config| contains_prefixed(&as_json(config), CALLSITE_PAYLOAD_PREFIX))
        || contains_prefixed(&as_json(&def.state_machine), CALLSITE_PAYLOAD_PREFIX)
}

/// Every `@trait.X` a trait names in its config or state machine, in the order first met, itself excluded.
pub(crate) fn embedded_trait_refs(def: &TraitDefinition) -> Names {
    scan(def).refs
}

/// What registration reads from a trait's body, from one JSON reading of its config and state machine.
#[derive(Debug, Clone, Default)]
pub(crate) struct TraitScan {
    /// [`embedded_trait_refs`].
    pub(crate) refs: Names,
    /// [`references_callsite_payload`].
    pub(crate) callsite_payload: bool,
    /// The refs named only beneath a conditional head (`if`, `when`, `cond`, `match`): a gated embed, mounted only once its
    /// composer's fired effects compose it.
    pub(crate) gated: Names,
}

const GATING_HEADS: [&str; 3] = ["if", "when", "match"];

fn split_gated(value: &serde_json::Value, under_gate: bool, open: &mut Names, gated: &mut Names) {
    match value {
        serde_json::Value::String(s) => {
            if let Some(rest) = s.strip_prefix(TRAIT_BINDING_PREFIX) {
                let name = rest.split('.').next().unwrap_or_default();
                if !name.is_empty() {
                    add(if under_gate { gated } else { open }, name);
                }
            }
        }
        serde_json::Value::Array(items) => {
            let gates = under_gate || items.first().and_then(serde_json::Value::as_str).is_some_and(|head| GATING_HEADS.contains(&head));
            items.iter().for_each(|v| split_gated(v, gates, open, gated));
        }
        serde_json::Value::Object(map) => map.values().for_each(|v| split_gated(v, under_gate, open, gated)),
        _ => {}
    }
}

fn gated_only(def: &TraitDefinition) -> Names {
    let (mut open, mut gated) = (Names::new(), Names::new());
    if let Some(config) = &def.config {
        split_gated(&as_json(config), false, &mut open, &mut gated);
    }
    split_gated(&as_json(&def.state_machine), false, &mut open, &mut gated);
    gated.retain(|name| name != &def.name && !open.contains(name));
    gated
}

pub(crate) fn scan(def: &TraitDefinition) -> TraitScan {
    let mut refs = Names::new();
    let mut callsite_payload = false;
    let mut visit = |text: &str| {
        if let Some(rest) = text.strip_prefix(TRAIT_BINDING_PREFIX) {
            let name = rest.split('.').next().unwrap_or_default();
            if !name.is_empty() {
                add(&mut refs, name);
            }
        }
        callsite_payload |= text.starts_with(CALLSITE_PAYLOAD_PREFIX);
    };
    if let Some(config) = &def.config {
        string_values::visit(config, &mut visit);
    }
    string_values::visit(&def.state_machine, &mut visit);
    refs.retain(|name| name != &def.name);
    let gated = if refs.is_empty() { Names::new() } else { gated_only(def) };
    TraitScan { refs, callsite_payload, gated }
}

/// Every string value a type serializes, in order, read without building its JSON: what `serde_json::to_value`
/// would hold as a string value (map keys excluded, a unit variant's name included).
mod string_values {
    #[cfg(not(feature = "std"))]
    use std::prelude::v1::*;

    use serde::ser::{self, Serialize};

    #[derive(Debug)]
    pub(super) struct Never;

    impl core::fmt::Display for Never {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("string visit failed")
        }
    }

    impl std::error::Error for Never {}

    impl ser::Error for Never {
        fn custom<T: core::fmt::Display>(_msg: T) -> Self {
            Never
        }
    }

    pub(super) fn visit<T: Serialize + ?Sized>(value: &T, f: &mut dyn FnMut(&str)) {
        let _ = value.serialize(Visitor { f });
    }

    struct Visitor<'a> {
        f: &'a mut dyn FnMut(&str),
    }

    impl<'a> Visitor<'a> {
        fn again(&mut self) -> Visitor<'_> {
            Visitor { f: &mut *self.f }
        }
    }

    impl<'a> ser::Serializer for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        type SerializeSeq = Self;
        type SerializeTuple = Self;
        type SerializeTupleStruct = Self;
        type SerializeTupleVariant = Self;
        type SerializeMap = Self;
        type SerializeStruct = Self;
        type SerializeStructVariant = Self;

        fn serialize_bool(self, _: bool) -> Result<(), Never> { Ok(()) }
        fn serialize_i8(self, _: i8) -> Result<(), Never> { Ok(()) }
        fn serialize_i16(self, _: i16) -> Result<(), Never> { Ok(()) }
        fn serialize_i32(self, _: i32) -> Result<(), Never> { Ok(()) }
        fn serialize_i64(self, _: i64) -> Result<(), Never> { Ok(()) }
        fn serialize_u8(self, _: u8) -> Result<(), Never> { Ok(()) }
        fn serialize_u16(self, _: u16) -> Result<(), Never> { Ok(()) }
        fn serialize_u32(self, _: u32) -> Result<(), Never> { Ok(()) }
        fn serialize_u64(self, _: u64) -> Result<(), Never> { Ok(()) }
        fn serialize_f32(self, _: f32) -> Result<(), Never> { Ok(()) }
        fn serialize_f64(self, _: f64) -> Result<(), Never> { Ok(()) }
        fn serialize_char(self, v: char) -> Result<(), Never> {
            let mut buf = [0u8; 4];
            (self.f)(v.encode_utf8(&mut buf));
            Ok(())
        }
        fn serialize_str(self, v: &str) -> Result<(), Never> {
            (self.f)(v);
            Ok(())
        }
        fn serialize_bytes(self, _: &[u8]) -> Result<(), Never> { Ok(()) }
        fn serialize_none(self) -> Result<(), Never> { Ok(()) }
        fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Never> { value.serialize(self) }
        fn serialize_unit(self) -> Result<(), Never> { Ok(()) }
        fn serialize_unit_struct(self, _: &'static str) -> Result<(), Never> { Ok(()) }
        fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result<(), Never> {
            (self.f)(variant);
            Ok(())
        }
        fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Result<(), Never> {
            value.serialize(self)
        }
        fn serialize_newtype_variant<T: Serialize + ?Sized>(self, _: &'static str, _: u32, _: &'static str, value: &T) -> Result<(), Never> {
            value.serialize(self)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self, Never> { Ok(self) }
        fn serialize_tuple(self, _: usize) -> Result<Self, Never> { Ok(self) }
        fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, Never> { Ok(self) }
        fn serialize_tuple_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Self, Never> { Ok(self) }
        fn serialize_map(self, _: Option<usize>) -> Result<Self, Never> { Ok(self) }
        fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, Never> { Ok(self) }
        fn serialize_struct_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Self, Never> { Ok(self) }
    }

    impl<'a> ser::SerializeSeq for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> { value.serialize(self.again()) }
        fn end(self) -> Result<(), Never> { Ok(()) }
    }

    impl<'a> ser::SerializeTuple for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> { value.serialize(self.again()) }
        fn end(self) -> Result<(), Never> { Ok(()) }
    }

    impl<'a> ser::SerializeTupleStruct for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> { value.serialize(self.again()) }
        fn end(self) -> Result<(), Never> { Ok(()) }
    }

    impl<'a> ser::SerializeTupleVariant for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> { value.serialize(self.again()) }
        fn end(self) -> Result<(), Never> { Ok(()) }
    }

    impl<'a> ser::SerializeMap for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        fn serialize_key<T: Serialize + ?Sized>(&mut self, _: &T) -> Result<(), Never> { Ok(()) }
        fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Never> { value.serialize(self.again()) }
        fn end(self) -> Result<(), Never> { Ok(()) }
    }

    impl<'a> ser::SerializeStruct for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, _: &'static str, value: &T) -> Result<(), Never> { value.serialize(self.again()) }
        fn end(self) -> Result<(), Never> { Ok(()) }
    }

    impl<'a> ser::SerializeStructVariant for Visitor<'a> {
        type Ok = ();
        type Error = Never;
        fn serialize_field<T: Serialize + ?Sized>(&mut self, _: &'static str, value: &T) -> Result<(), Never> { value.serialize(self.again()) }
        fn end(self) -> Result<(), Never> { Ok(()) }
    }
}

/// The states `def` shows `child` in: the target of each transition whose effects embed it (`@trait.<child>`, or
/// `@config.<k>` whose config value names it), in declaration order. Empty when only config names it.
pub(super) fn embedding_states(def: &TraitDefinition, child: &str) -> Names {
    let mut via_config = Names::new();
    for (key, field) in def.config.iter().flatten() {
        let mut refs = Names::new();
        trait_refs(&as_json(field), &mut refs);
        if refs.iter().any(|r| r == child) {
            add(&mut via_config, key);
        }
    }
    let mut states = Names::new();
    for transition in &def.state_machine.transitions {
        let effects = as_json(&transition.effects);
        let mut refs = Names::new();
        trait_refs(&effects, &mut refs);
        let mut keys = Names::new();
        config_keys(&effects, &mut keys);
        if refs.iter().any(|r| r == child) || keys.iter().any(|k| via_config.contains(k)) {
            add(&mut states, &transition.to);
        }
    }
    states
}

/// Whether any transition of `def` paints a slot (`render-ui`).
pub(super) fn renders(def: &TraitDefinition) -> bool {
    fn paints(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::Array(items) => {
                items.first().and_then(serde_json::Value::as_str) == Some("render-ui") || items.iter().any(paints)
            }
            serde_json::Value::Object(map) => map.values().any(paints),
            _ => false,
        }
    }
    def.state_machine.transitions.iter().any(|t| paints(&as_json(&t.effects)))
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
        if !seen.insert(name.to_string()) {
            return false;
        }
        let Some(scan) = by_name.get(name) else {
            return false;
        };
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
            .filter(|child| scan.gated.contains(child) || reaches_capture(child, &by_name, &mut HashSet::new()))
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
    let effects_json = serde_json::Value::Array(effects.iter().map(|e| as_json(*e)).collect());
    let mut refs = Names::new();
    trait_refs(&effects_json, &mut refs);
    if let Some(config) = &def.config {
        let mut keys = Names::new();
        config_keys(&effects_json, &mut keys);
        for key in keys {
            if let Some(field) = config.get(&key) {
                trait_refs(&as_json(field), &mut refs);
            }
        }
    }
    refs.retain(|name| name != &def.name);
    refs
}

/// The children a fired step composes: [`embedded_by_effects`], where a child `gated` on this trait counts only when
/// the step's evaluated `render-ui` content holds it (its gate decided), not when an effect merely names it.
pub fn embedded_by_step(
    def: &TraitDefinition,
    effects: &[&SExpression],
    results: &[orbital_core_base::effect_types::EffectResult],
    gated: &[String],
) -> Names {
    let mut composed = embedded_by_effects(def, effects);
    if gated.is_empty() {
        return composed;
    }
    let mut rendered = Names::new();
    for result in results {
        if result.is_failed() {
            continue;
        }
        if let orbital_core_base::effect_types::Effect::RenderUi { content, .. } = &result.effect {
            trait_refs(&as_json(content), &mut rendered);
        }
    }
    composed.retain(|child| !gated.contains(child) || rendered.contains(child));
    composed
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
        assert_eq!((scanned.refs.clone(), scanned.callsite_payload), json_scan(&d));
        assert_eq!(scanned.refs, vec!["Panel".to_string(), "Child".to_string()], "a key never counts, nor the trait itself");
        assert!(scanned.callsite_payload);
        let plain = host();
        assert_eq!({ let s = scan(&plain); (s.refs, s.callsite_payload) }, json_scan(&plain), "control: the fixture host");
    }

    #[test]
    fn a_child_named_only_under_a_conditional_is_gated_and_one_named_in_the_open_is_not() {
        let d = def(json!({
            "name": "Host",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                    ["render-ui", "main", { "type": "stack", "children": [
                        ["if", ["=", "@user.role", "admin"], "@trait.Admin", "@trait.Both"], "@trait.Both", "@trait.Open"
                    ] }]
                ] }]
            }
        }));
        assert_eq!(scan(&d).gated, vec!["Admin".to_string()], "control: Both is also named in the open, Open never gated");
        assert!(scan(&host()).gated.is_empty(), "edge: an ungated host gates nothing");
    }

    #[test]
    fn a_gated_child_counts_as_composed_only_when_the_evaluated_render_holds_it() {
        use orbital_core_base::effect_types::{Effect, EffectResult};
        let d = def(json!({
            "name": "Host",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }] }
        }));
        let authored: SExpression = orbital_core_base::json_value::from_json_value(
            &json!(["render-ui", "main", { "children": [["if", ["=", "@user.role", "admin"], "@trait.Admin"]] }]),
        )
        .unwrap();
        let rendered = |content: serde_json::Value| {
            vec![EffectResult::noop(
                Effect::RenderUi { slot: "main".into(), content: orbital_core_base::json_value::from_json_value(&content).unwrap() },
                "x",
            )]
        };
        let gated = vec!["Admin".to_string()];
        let taken = rendered(json!({ "children": ["@trait.Admin"] }));
        let not_taken = rendered(json!({ "children": [] }));
        assert_eq!(embedded_by_step(&d, &[&authored], &taken, &gated), vec!["Admin".to_string()]);
        assert!(embedded_by_step(&d, &[&authored], &not_taken, &gated).is_empty(), "a false branch composes nothing");
        assert_eq!(embedded_by_step(&d, &[&authored], &not_taken, &[]), vec!["Admin".to_string()], "control: an ungated name still counts");
    }

    #[test]
    fn a_gated_child_is_a_capture_child_so_its_composer_mounts_it() {
        let d = def(json!({
            "name": "Host",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                    "effects": [["render-ui", "main", { "children": [["when", "@user.admin", "@trait.Admin"]] }]] }] }
        }));
        let admin = child(false);
        let admin = def(json!({ "name": "Admin", "stateMachine": admin.state_machine }));
        assert_eq!(capture_children(&[&d, &admin])["Host"], vec!["Admin".to_string()]);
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
}
