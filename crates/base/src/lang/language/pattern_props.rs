//! Pattern vocabulary tables for the validator, derived once at first use from the
//! INSTALLED `@almadar/core` patterns registry (`crate::language_data`,
//! `docs/Almadar_Behavior_Packages.md` §14) — no longer a pattern-sync-generated
//! copy, so a new pattern or prop needs no compiler rebuild.
//!
//! The table names and accessor signatures are unchanged from the generated file
//! they replace; the derivation rules are the ones `tools/almadar-pattern-sync/
//! rust-codegen.ts` applied at generation time.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::sync::LazyLock;
use std::collections::{HashMap, HashSet};

use super::registry::{patterns, EmbeddedPattern};

/// Item-action props the validator always accepts; each pattern's declared
/// `itemActions` item properties are added to these.
const BASE_ITEM_ACTION_PROPS: [&str; 9] = [
    "label",
    "event",
    "icon",
    "variant",
    "disabled",
    "hidden",
    "confirm",
    "payload",
    "navigatesTo",
];

fn patterns_map() -> &'static HashMap<String, EmbeddedPattern> {
    patterns()
}

fn category_of(def: &'static EmbeddedPattern) -> &'static str {
    if def.category.is_empty() {
        "component"
    } else {
        def.category.as_str()
    }
}

fn leak(list: Vec<&'static str>) -> &'static [&'static str] {
    Box::leak(list.into_boxed_slice())
}

/// All valid pattern types
pub static PATTERN_TYPES: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| patterns_map().keys().map(String::as_str).collect());

/// Pattern categories
pub static PATTERN_CATEGORIES: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| patterns_map().values().map(category_of).collect());

/// Pattern to category mapping
pub static PATTERN_TO_CATEGORY: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| {
        patterns_map()
            .iter()
            .map(|(name, def)| (name.as_str(), category_of(def)))
            .collect()
    });

/// Valid itemAction props (to detect hallucinated props from LLMs)
pub static VALID_ITEM_ACTION_PROPS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    let mut out: HashSet<&'static str> = BASE_ITEM_ACTION_PROPS.into_iter().collect();
    for def in patterns_map().values() {
        let declared = def
            .props_schema
            .get("itemActions")
            .and_then(|prop| prop.items.as_ref())
            .and_then(|items| items.properties.as_ref());
        if let Some(properties) = declared {
            out.extend(properties.keys().map(String::as_str));
        }
    }
    out
});

/// Required props for patterns that need them
pub static PATTERN_REQUIRED_PROPS: LazyLock<HashMap<&'static str, Vec<&'static str>>> =
    LazyLock::new(|| {
        patterns_map()
            .iter()
            .filter_map(|(name, def)| {
                let required: Vec<&'static str> = def
                    .props_schema
                    .iter()
                    .filter(|(_, prop)| prop.required.required_on_parent())
                    .map(|(prop, _)| prop.as_str())
                    .collect();
                (!required.is_empty()).then_some((name.as_str(), required))
            })
            .collect()
    });

/// Valid props per pattern (from registry propsSchema)
pub static PATTERN_PROPS_SCHEMA: LazyLock<HashMap<&'static str, HashSet<&'static str>>> =
    LazyLock::new(|| {
        patterns_map()
            .iter()
            .filter(|(_, def)| !def.props_schema.is_empty())
            .map(|(name, def)| {
                (
                    name.as_str(),
                    def.props_schema.keys().map(String::as_str).collect(),
                )
            })
            .collect()
    });

/// Prop types per pattern (pattern_type -> prop_name -> allowed_types).
/// Only includes props with concrete types (not "unknown").
pub static PATTERN_PROP_TYPES: LazyLock<
    HashMap<&'static str, HashMap<&'static str, &'static [&'static str]>>,
> = LazyLock::new(|| {
    patterns_map()
        .iter()
        .filter_map(|(name, def)| {
            let props: HashMap<&'static str, &'static [&'static str]> = def
                .props_schema
                .iter()
                .filter_map(|(prop, prop_def)| {
                    let concrete: Vec<&'static str> = prop_def
                        .types
                        .iter()
                        .map(String::as_str)
                        .filter(|t| *t != "unknown")
                        .collect();
                    (!concrete.is_empty()).then(|| (prop.as_str(), leak(concrete)))
                })
                .collect();
            (!props.is_empty()).then_some((name.as_str(), props))
        })
        .collect()
});

/// Allowed string-literal values per pattern prop (pattern_type -> prop_name
/// -> allowed_values). Only present when the prop's declared TypeScript type
/// is a bounded union of string literals (e.g. StackJustify, AlertVariant).
/// The validator rejects any literal value that isn't in this set.
pub static PATTERN_PROP_ENUM_VALUES: LazyLock<
    HashMap<&'static str, HashMap<&'static str, &'static [&'static str]>>,
> = LazyLock::new(|| {
    patterns_map()
        .iter()
        .filter_map(|(name, def)| {
            let props: HashMap<&'static str, &'static [&'static str]> = def
                .props_schema
                .iter()
                .filter_map(|(prop, prop_def)| {
                    let values: Vec<&'static str> = prop_def
                        .enum_values
                        .iter()
                        .flatten()
                        .map(String::as_str)
                        .collect();
                    (!values.is_empty()).then(|| (prop.as_str(), leak(values)))
                })
                .collect();
            (!props.is_empty()).then_some((name.as_str(), props))
        })
        .collect()
});

/// Event-valued prop names per pattern (pattern_type -> set of prop names whose
/// registry `kind` is "event", i.e. typed `EventKey` in `@almadar/core`). The
/// inline phase routes these props' string values through the trait-ref events
/// rename map. Type-derived by pattern-sync — no name heuristics.
pub static PATTERN_EVENT_PROPS: LazyLock<HashMap<&'static str, HashSet<&'static str>>> =
    LazyLock::new(|| {
        patterns_map()
            .iter()
            .filter_map(|(name, def)| {
                let props: HashSet<&'static str> = def
                    .props_schema
                    .iter()
                    .filter(|(_, prop)| prop.kind.as_deref() == Some("event"))
                    .map(|(prop, _)| prop.as_str())
                    .collect();
                (!props.is_empty()).then_some((name.as_str(), props))
            })
            .collect()
    });

/// One pattern's event-naming props: prop_name -> (registry kind, eventField).
pub type EventNameProps = HashMap<&'static str, (&'static str, &'static str)>;

/// Every prop that names a bus event, per pattern (pattern_type -> prop_name -> (registry kind, eventField)): the
/// kinds `event`, `event-ref`, `event-listen`, `callback` (a string value is the event the renderer emits, as
/// `@almadar/core`'s `EVENT_OUTLET_KINDS`), `event-list` (its `eventField`, default `event`) and `event-map` (its
/// values). Read from the registry's declared kinds, no name heuristics.
pub static PATTERN_EVENT_NAME_PROPS: LazyLock<HashMap<&'static str, EventNameProps>> = LazyLock::new(|| {
    const KINDS: [&str; 6] = [
        "event",
        "event-ref",
        "event-listen",
        "callback",
        "event-list",
        "event-map",
    ];
    patterns_map()
        .iter()
        .filter_map(|(name, def)| {
            let props: EventNameProps = def
                .props_schema
                .iter()
                .filter_map(|(prop, prop_def)| {
                    let kind = prop_def.kind.as_deref()?;
                    let kind = KINDS.iter().copied().find(|k| *k == kind)?;
                    let field = prop_def.event_field.as_deref().unwrap_or("event");
                    Some((prop.as_str(), (kind, field)))
                })
                .collect();
            (!props.is_empty()).then_some((name.as_str(), props))
        })
        .collect()
});

/// Event-list props per pattern (pattern_type -> prop_name -> eventField). The
/// inline phase walks the array and rewrites each item's eventField-named value.
/// The default eventField is "event".
pub static PATTERN_EVENT_LIST_PROPS: LazyLock<
    HashMap<&'static str, HashMap<&'static str, &'static str>>,
> = LazyLock::new(|| {
    patterns_map()
        .iter()
        .filter_map(|(name, def)| {
            let props: HashMap<&'static str, &'static str> = def
                .props_schema
                .iter()
                .filter(|(_, prop)| prop.kind.as_deref() == Some("event-list"))
                .map(|(prop, prop_def)| {
                    let field = prop_def.event_field.as_deref().unwrap_or("event");
                    (prop.as_str(), field)
                })
                .collect();
            (!props.is_empty()).then_some((name.as_str(), props))
        })
        .collect()
});

/// Patterns that require action/event props
pub static ACTION_REQUIRED_PATTERNS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| ["button", "icon-button", "link"].into_iter().collect());

// Canvas draw-host + neutral-drawable capability sets live in orbital-core
// (`crate::drawable`) — shared by the validator here and the
// orbital-client render_probe. Re-exported so `sync::patterns::*` imports resolve.
pub use crate::drawable::{is_draw_host, is_drawable, PATTERN_DRAWABLE, PATTERN_DRAW_HOST};

/// Check if a pattern type is valid
pub fn is_valid_pattern(pattern_type: &str) -> bool {
    PATTERN_TYPES.contains(pattern_type)
}

/// Get the category for a pattern
pub fn get_pattern_category(pattern_type: &str) -> Option<&'static str> {
    PATTERN_TO_CATEGORY.get(pattern_type).copied()
}

/// Get required props for a pattern
pub fn get_pattern_props(pattern_type: &str) -> Option<&'static Vec<&'static str>> {
    PATTERN_REQUIRED_PROPS.get(pattern_type)
}

/// Check if a pattern requires action prop
pub fn requires_action(pattern_type: &str) -> bool {
    ACTION_REQUIRED_PATTERNS.contains(pattern_type)
}

/// Check if an itemAction prop is valid
pub fn is_valid_item_action_prop(prop: &str) -> bool {
    VALID_ITEM_ACTION_PROPS.contains(prop)
}

/// Get valid props for a pattern (from PATTERN_PROPS_SCHEMA)
pub fn get_pattern_valid_props(pattern_type: &str) -> Option<&'static HashSet<&'static str>> {
    PATTERN_PROPS_SCHEMA.get(pattern_type)
}

/// Get expected types for a specific prop on a pattern.
/// Returns None if the pattern or prop is not in the registry, or if types are unknown.
pub fn get_prop_types(pattern_type: &str, prop_name: &str) -> Option<&'static [&'static str]> {
    PATTERN_PROP_TYPES
        .get(pattern_type)
        .and_then(|props| props.get(prop_name))
        .copied()
}

/// The registry types of one nested property of a record-typed prop (`propsSchema[prop].properties[property].types`).
pub fn get_prop_property_types(
    pattern_type: &str,
    prop_name: &str,
    property: &str,
) -> Option<Vec<&'static str>> {
    let prop = patterns_map().get(pattern_type)?.props_schema.get(prop_name)?;
    let nested = prop.properties.as_ref()?.get(property)?;
    Some(nested.types.iter().map(String::as_str).collect())
}

/// Get the allowed string-literal enum values for a prop on a pattern.
/// Returns Some(&["start","center",...]) when the prop's TS type is a
/// bounded union of string literals; None when the prop is unbounded or the
/// pattern/prop is unknown.
pub fn get_prop_enum_values(
    pattern_type: &str,
    prop_name: &str,
) -> Option<&'static [&'static str]> {
    PATTERN_PROP_ENUM_VALUES
        .get(pattern_type)
        .and_then(|props| props.get(prop_name))
        .copied()
}

fn is_ui_prop(prop: &super::registry::EmbeddedPatternProp) -> bool {
    prop.types.iter().any(|t| t == "node" || t == "function")
}

/// The changed paths of a tree, read before anything is borrowed mutably.
enum NullStrip {
    List(Vec<(usize, NullStrip)>),
    Node { def: &'static EmbeddedPattern, children: Vec<(crate::value::Shared<String>, NullStrip)> },
}

fn plan_null_strip(node: &crate::value::Value) -> Option<NullStrip> {
    use crate::value::Value;
    match node {
        Value::Array(items) => {
            let changed: Vec<_> = items.as_boxed().into_iter().flatten().enumerate().filter_map(|(at, item)| Some((at, plan_null_strip(item)?))).collect();
            (!changed.is_empty()).then_some(NullStrip::List(changed))
        }
        Value::Object(map) => {
            let def = map.get("type").and_then(Value::as_str).and_then(|t| patterns_map().get(t))?;
            let mut drops = false;
            let mut children = Vec::new();
            for (key, value) in map.iter() {
                let Some(prop) = def.props_schema.get(&**key) else { continue };
                if matches!(value, Value::Null) && !prop.required.required_on_parent() {
                    drops = true;
                } else if is_ui_prop(prop) {
                    // Only a prop the registry types as a node or a render function holds UI nodes; every other prop is data.
                    if let Some(plan) = plan_null_strip(value) {
                        children.push((key.clone(), plan));
                    }
                }
            }
            (drops || !children.is_empty()).then_some(NullStrip::Node { def, children })
        }
        _ => None,
    }
}

fn apply_null_strip(node: &mut crate::value::Value, plan: NullStrip) {
    use crate::value::Value;
    match (node, plan) {
        (Value::Array(items), NullStrip::List(changed)) => {
            if let Some(items) = items.as_boxed_mut() {
                for (at, plan) in changed {
                    apply_null_strip(&mut items[at], plan);
                }
            }
        }
        (Value::Object(map), NullStrip::Node { def, children }) => {
            map.retain(|key, value| !(matches!(value, Value::Null) && def.props_schema.get(&**key).is_some_and(|prop| !prop.required.required_on_parent())));
            for (key, plan) in children {
                if let Some(value) = map.get_mut(key.as_str()) {
                    apply_null_strip(value, plan);
                }
            }
        }
        _ => {}
    }
}

/// Remove, from every pattern node of a finalized `render-ui` tree, each key that holds null and that the
/// registry marks optional: null on an optional prop means "absent" (G-ORBITAL-CORE-210). Objects whose `type`
/// does not name a registry pattern are data and keep their nulls. A tree with nothing to strip is not borrowed
/// mutably, so a shared allocation stays shared.
pub fn strip_null_optional_props(node: &mut crate::value::Value) {
    if let Some(plan) = plan_null_strip(node) {
        apply_null_strip(node, plan);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_types() {
        assert!(is_valid_pattern("table-view"));
        assert!(is_valid_pattern("form"));
        assert!(is_valid_pattern("canvas-2d"));
        assert!(!is_valid_pattern("nonexistent-pattern"));
    }

    #[test]
    fn test_pattern_category() {
        assert_eq!(get_pattern_category("table-view"), Some("display"));
        assert_eq!(get_pattern_category("form"), Some("form"));
        assert_eq!(get_pattern_category("canvas-2d"), Some("game"));
        assert_eq!(get_pattern_category("nonexistent"), None);
    }

    #[test]
    fn test_item_action_props() {
        assert!(is_valid_item_action_prop("label"));
        assert!(is_valid_item_action_prop("event"));
        assert!(!is_valid_item_action_prop("condition"));
    }

    #[test]
    fn test_all_patterns_have_category() {
        for pattern in PATTERN_TYPES.iter() {
            assert!(
                PATTERN_TO_CATEGORY.contains_key(pattern),
                "Pattern '{}' missing from PATTERN_TO_CATEGORY",
                pattern
            );
        }
    }

    #[test]
    fn test_all_categorized_patterns_are_valid() {
        for (pattern, _) in PATTERN_TO_CATEGORY.iter() {
            assert!(
                PATTERN_TYPES.contains(pattern),
                "Pattern '{}' in PATTERN_TO_CATEGORY but not in PATTERN_TYPES",
                pattern
            );
        }
    }

    fn strip_fixture() -> (&'static str, &'static str, &'static str) {
        patterns_map()
            .iter()
            .filter_map(|(name, def)| {
                let ui = def.props_schema.iter().find(|(_, p)| is_ui_prop(p)).map(|(k, _)| k.as_str())?;
                let optional = def.props_schema.iter().find(|(_, p)| !is_ui_prop(p) && !p.required.required_on_parent()).map(|(k, _)| k.as_str())?;
                Some((name.as_str(), optional, ui))
            })
            .min()
            .expect("a pattern with an optional data prop and a node prop")
    }

    fn strip_tree(json: serde_json::Value) -> crate::value::Value {
        crate::json_value::from_json_value(&json).expect("tree parses")
    }

    #[test]
    fn stripping_a_clean_shared_tree_keeps_every_allocation() {
        let (pattern, _, ui) = strip_fixture();
        let clean = strip_tree(serde_json::json!({ "type": pattern, ui: { "type": pattern } }));
        let held = clean.clone();
        let mut stripped = clean;
        strip_null_optional_props(&mut stripped);
        assert!(stripped.shares_allocation(&held), "the root allocation stays shared");
        assert!(stripped.get(ui).unwrap().shares_allocation(held.get(ui).unwrap()), "the nested node stays shared");
    }

    #[test]
    fn stripping_a_null_optional_prop_leaves_the_other_holder_untouched() {
        let (pattern, optional, ui) = strip_fixture();
        let dirty = strip_tree(serde_json::json!({ "type": pattern, optional: null, ui: { "type": pattern, optional: null } }));
        let held = dirty.clone();
        let mut stripped = dirty;
        strip_null_optional_props(&mut stripped);
        assert!(stripped.get(optional).is_none() && stripped.get(ui).unwrap().get(optional).is_none());
        assert!(held.get(optional).is_some() && held.get(ui).unwrap().get(optional).is_some(), "control: the other holder keeps its nulls");
    }
}
