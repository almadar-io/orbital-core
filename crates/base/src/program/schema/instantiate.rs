//! Per-use renames: the substitutions an import or trait reference applies to a copied trait body (entity names,
//! event keys, role literals, field paths, embed tokens, navigate targets). One owner for the compiler and the kernel.

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::entity_vocabulary::{user_field_of, EQUALITY_OPS};
use crate::language::pattern_props::{PATTERN_EVENT_LIST_PROPS, PATTERN_EVENT_PROPS};
use crate::language::registry::get_pattern;
use crate::persist_batch::persist_entity_index;
use crate::schema::{
    ConfigField, EntityDefinition, FieldDefinition, ListenSource, PayloadField, SExpression, TraitDefinition,
};
use crate::value_walk::all_sources;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// An unstamped program: a renamed event with no stable id to follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstantiateError {
    UnknownEventRef { trait_name: String, event: String, site: String },
    ListenKeyDropped { trait_name: String, trigger: String },
}

impl std::fmt::Display for InstantiateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstantiateError::UnknownEventRef { trait_name, event, site } => {
                write!(f, "trait `{trait_name}` binds event `{event}` at {site}, which its body does not declare")
            }
            InstantiateError::ListenKeyDropped { trait_name, trigger } => {
                write!(f, "trait `{trait_name}` rebinds the keyed listen `{trigger}` without its key")
            }
        }
    }
}

impl std::error::Error for InstantiateError {}

/// Fold an `events:` rename into the `event`-TYPED MEMBERS of a config knob
/// value (SCAN-DETAIL-PANEL-ACTIONS-UNTAGGED-1).
///
/// The scalar twin of this rule already lives in `inline/trait.rs`: *a knob
/// declared `: event` holds an event-name REFERENCE, so an `events:` rename
/// must rewrite its settled value.* A member of a struct-array knob
/// (`actions : [RecordAction]` where `RecordAction.event` is `event`-typed) is
/// the same reference, and was never folded — the effect walk cannot reach it
/// because the render-ui node only forwards `actions: "@config.actions"` as a
/// STRING, and the literal array lives on the knob.
///
/// Type-directed, never name-directed: the member may be called anything, and
/// a member named `event` that is not declared `event`-typed is left alone.
/// Descends the same `items.properties` schema `validation/config_type.rs`
/// walks for `ORB_T_INVALID_EVENT_DEFAULT`, so both agree on what an
/// event-typed member is.
pub fn fold_event_typed_members(
    value: &mut SExpression,
    items: Option<&crate::schema::FieldDefinition>,
    event_subs: &crate::collections::IndexMap<String, String>,
) -> bool {
    map_event_typed_members(value, items, None, &mut |current| {
        event_subs.get(current).cloned()
    })
}

/// Apply `f` to every literal value at an `event`-typed member of a config
/// knob value; `f` returns the replacement, or `None` to keep it. `@`-bindings
/// resolve elsewhere and `""` is the default-off outlet, so neither reaches `f`.
pub fn map_event_typed_members(
    value: &mut SExpression,
    items: Option<&crate::schema::FieldDefinition>,
    properties: Option<&crate::collections::IndexMap<String, FieldDefinition>>,
    f: &mut dyn FnMut(&str) -> Option<String>,
) -> bool {
    let properties = items
        .and_then(|schema| schema.properties.as_deref())
        .or(properties);
    match value {
        SExpression::Array(entries) => {
            let element_is_event = items.is_some_and(|schema| is_event_typed(&schema.field_type));
            let mut touched = false;
            for entry in entries.iter_mut() {
                if let (true, SExpression::String(current)) = (element_is_event, &mut *entry) {
                    if !current.is_empty() && !current.starts_with('@') {
                        if let Some(to) = f(current.as_str()) {
                            *current = to.into();
                            touched = true;
                        }
                    }
                    continue;
                }
                touched |= map_event_typed_members(entry, items, properties, f);
            }
            touched
        }
        SExpression::Object(map) => {
            let Some(properties) = properties else {
                return false;
            };
            // A union's `properties` are its VARIANTS; each element carries one
            // variant's members, so walk every variant's members, each key once.
            if items.is_some_and(|schema| {
                schema.field_type == crate::schema::FieldType::Union
            }) {
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                let mut touched = false;
                for variant in properties.values() {
                    let Some(members) = variant.properties.as_ref() else {
                        continue;
                    };
                    for (member, decl) in members.iter() {
                        if !is_event_typed(&decl.field_type) || !seen.insert(member.clone()) {
                            continue;
                        }
                        if let Some(SExpression::String(current)) = map.get_mut(member.as_str()) {
                            if !current.is_empty() && !current.starts_with('@') {
                                if let Some(to) = f(current.as_str()) {
                                    *current = to.into();
                                    touched = true;
                                }
                            }
                        }
                    }
                }
                return touched;
            }
            let mut touched = false;
            for (member, decl) in properties.iter() {
                if is_event_typed(&decl.field_type) {
                    if let Some(SExpression::String(current)) = map.get_mut(member.as_str()) {
                        if !current.is_empty() && !current.starts_with('@') {
                            if let Some(to) = f(current.as_str()) {
                                *current = to.into();
                                touched = true;
                            }
                        }
                    }
                    continue;
                }
                // A descriptor can hold descriptors.
                if decl.items.is_some() || decl.properties.is_some() {
                    if let Some(nested) = map.get_mut(member.as_str()) {
                        touched |= map_event_typed_members(
                            nested,
                            decl.items.as_deref(),
                            decl.properties.as_deref(),
                            f,
                        );
                    }
                }
            }
            touched
        }
        _ => false,
    }
}

fn is_event_typed(ft: &crate::schema::FieldType) -> bool {
    matches!(
        ft,
        crate::schema::FieldType::Event
            | crate::schema::FieldType::EventAddress
    )
}

fn is_event_type_name(name: &str) -> bool {
    name == "event" || name == "EventAddress"
}

/// Apply `f` to every `listens`-addressed event value (`Trait.EVENT`,
/// `Orbital.Trait.EVENT`) a trait's effects emit at an event-typed position of
/// the emitted event's declared payload schema. Type-directed: a string that
/// merely spells an address at a `string` position is left alone.
pub fn map_effect_event_addresses(td: &mut TraitDefinition, f: &mut AddressMap<'_>) {
    use crate::schema::{join_event_address, split_event_address};
    let Some(emits) = td.emits.as_ref() else {
        return;
    };
    let schemas: HashMap<String, crate::value::Shared<Vec<PayloadField>>> = emits
        .iter()
        .filter_map(|e| Some((e.event.clone(), e.payload_schema.clone()?)))
        .collect();
    if schemas.is_empty() {
        return;
    }
    let mut on_value = |current: &str| -> Option<String> {
        let (event, Some(source)) = split_event_address(current) else {
            return None;
        };
        if matches!(source, ListenSource::Any) {
            return None;
        }
        let (event, source) = f(&event, &source)?;
        Some(join_event_address(&event, Some(&source)))
    };
    for transition in td.state_machine.transitions.iter_mut() {
        for effect in transition.effects.iter_mut().flatten() {
            map_emitted_addresses(effect, &schemas, &mut on_value);
        }
    }
    for tick in td.ticks.iter_mut().flatten() {
        for effect in tick.effects.iter_mut() {
            map_emitted_addresses(effect, &schemas, &mut on_value);
        }
    }
}

fn map_emitted_addresses(
    expr: &mut SExpression,
    schemas: &HashMap<String, crate::value::Shared<Vec<PayloadField>>>,
    on_value: &mut dyn FnMut(&str) -> Option<String>,
) {
    let SExpression::Array(items) = expr else {
        return;
    };
    if let (Some(SExpression::String(head)), Some(SExpression::String(event))) =
        (items.first(), items.get(1))
    {
        if head.as_str() == "emit" {
            if let (Some(fields), Some(payload)) = (schemas.get(event.as_str()), items.get_mut(2)) {
                map_payload_addresses(payload, fields, on_value);
            }
        }
    }
    for item in items.iter_mut() {
        map_emitted_addresses(item, schemas, on_value);
    }
}

fn map_payload_addresses(
    value: &mut SExpression,
    fields: &[PayloadField],
    on_value: &mut dyn FnMut(&str) -> Option<String>,
) {
    match value {
        SExpression::Array(entries) => {
            for entry in entries.iter_mut() {
                map_payload_addresses(entry, fields, on_value);
            }
        }
        SExpression::Object(map) => {
            for field in fields {
                let Some(member) = map.get_mut(field.name.as_str()) else {
                    continue;
                };
                if is_event_type_name(&field.field_type) {
                    if let SExpression::String(current) = member {
                        if !current.is_empty() && !current.starts_with('@') {
                            if let Some(to) = on_value(current.as_str()) {
                                *current = to.into();
                            }
                        }
                    }
                } else if let Some(nested) = field.properties.as_deref() {
                    map_payload_addresses(member, nested, on_value);
                }
            }
        }
        _ => {}
    }
}

/// Maps a split event address to its replacement event and source, or `None` to keep it.
pub type AddressMap<'a> =
    dyn FnMut(&str, &ListenSource) -> Option<(String, ListenSource)> + 'a;

/// Apply `f` to every `listens`-addressed event value (`Trait.EVENT`,
/// `Orbital.Trait.EVENT`) in a trait's config — scalar `event` knobs and
/// `event`-typed struct members alike. `f` gets the split address and returns
/// the replacement source and event, or `None` to keep it.
pub fn map_config_event_addresses(td: &mut TraitDefinition, f: &mut AddressMap<'_>) {
    use crate::schema::{join_event_address, split_event_address};
    let mut on_value = |current: &str| -> Option<String> {
        let (event, Some(source)) = split_event_address(current) else {
            return None;
        };
        if matches!(source, ListenSource::Any) {
            return None;
        }
        let (event, source) = f(&event, &source)?;
        Some(join_event_address(&event, Some(&source)))
    };
    let Some(cfg) = td.config.as_mut() else {
        return;
    };
    map_fields_event_values(cfg, &mut on_value);
}

/// [`map_config_event_addresses`] over a bare knob map: an import's folded
/// orbital-level config, before its values are substituted into effects.
pub fn map_config_fields_event_addresses(
    cfg: &mut crate::collections::IndexMap<String, crate::schema::ConfigField>,
    f: &mut AddressMap<'_>,
) {
    use crate::schema::{join_event_address, split_event_address};
    let mut on_value = |current: &str| -> Option<String> {
        let (event, Some(source)) = split_event_address(current) else {
            return None;
        };
        if matches!(source, ListenSource::Any) {
            return None;
        }
        let (event, source) = f(&event, &source)?;
        Some(join_event_address(&event, Some(&source)))
    };
    map_fields_event_values(cfg, &mut on_value);
}

pub fn map_fields_event_values(
    cfg: &mut crate::collections::IndexMap<String, crate::schema::ConfigField>,
    on_value: &mut dyn FnMut(&str) -> Option<String>,
) {
    for field in cfg.values_mut() {
        if is_event_type_name(&field.field_type) {
            if let Some(SExpression::String(current)) = field.default.as_mut() {
                if !current.starts_with('@') {
                    if let Some(to) = on_value(current) {
                        *current = to.into();
                    }
                }
            }
        }
        if field.items.is_some() || field.properties.is_some() {
            let items = field.items.clone();
            let properties = field.properties.clone();
            if let Some(default) = field.default.as_mut() {
                map_event_typed_members(
                    default,
                    items.as_deref(),
                    properties.as_deref(),
                    &mut *on_value,
                );
            }
        }
    }
}

/// Phase F.3: Generic identifier-substitution walker for SExpressions.
///
/// Treats every imported orbital fragment as a function whose hardcoded
/// identifiers (entity names and event keys) are implicit parameters. The
/// caller-supplied substitution maps drive the rewrite.
///
/// Patterns recognized:
///
/// 1. **Entity binding root `@EntityName`** — when an `SExpression::String`
///    begins with `"@<from>"` AND the next character is `.` or end-of-string,
///    the binding root is rewritten to `@<to>` plus the trailing path. The
///    suffix-boundary check prevents matching `@EntityNameSomethingElse`.
///
/// 2. **Emit list `["emit", "EVENT_NAME", ...]`** — when the array's first
///    element is `"emit"` and the second is a string in `event_subs`, the
///    event name is rewritten. Matches both the bare 2-element form and
///    the 3-element form `["emit", "EVENT", payload]` where a payload
///    object trails. The walk falls through into the payload tail so any
///    nested `["fetch", X]` inside the payload still gets entity-rewritten.
///
/// 3. **Fetch effect `["fetch", "EntityName", ...]`** (GAP-COMP-11) — when
///    the array's first element is `"fetch"` and position 1 is a string in
///    `entity_subs`, the entity-name slot is rewritten. Walk continues into
///    trailing elements (criteria, etc.) so nested refs are still visited.
///
/// 4. **Persist effect `["persist", action, "EntityName", ...]`** (GAP-COMP-11)
///    — for single-record actions (`create` | `update` | `delete`), position
///    2 is a bare entity name and is rewritten via `entity_subs`. For the
///    `batch` action, position 2 is a rows array (not a bare entity name),
///    so the rewrite is skipped in that case — the generic recursion still
///    walks the rows so any nested refs inside them are handled.
///
/// All other variants (`Null`, `Bool`, `Number`, unrelated `String`,
/// `Array`, `Object`) are walked recursively so nested references inside
/// `render-ui` props or compound effects are also rewritten.
///
/// Both maps may be empty; an empty map produces an identity walk (still
/// recurses, but no rewrites fire).
pub fn rewrite_identifiers(
    expr: &mut SExpression,
    entity_subs: &crate::collections::IndexMap<String, String>,
    event_subs: &crate::collections::IndexMap<String, String>,
) {
    let names_a_sub = |text: &str| {
        entity_subs.contains_key(text)
            || event_subs.contains_key(text)
            || text.strip_prefix('@').is_some_and(|rest| {
                entity_subs.contains_key(&rest[..rest.find('.').unwrap_or(rest.len())])
            })
    };
    if expr.any_string(names_a_sub) {
        rewrite_identifiers_inner(expr, entity_subs, event_subs);
    }
}

fn rename_entity_slots(
    expr: &mut SExpression,
    entity_subs: &crate::collections::IndexMap<String, String>,
) {
    for site in crate::schema::entity_slot_sites(expr) {
        let Some(slot) = crate::schema::slot_mut(expr, &site.path) else {
            continue;
        };
        if site.prefixed {
            let rest = &slot.as_str()[1..];
            let split_at = rest.find('.').unwrap_or(rest.len());
            if let Some(to) = entity_subs.get(&rest[..split_at]) {
                let renamed = format!("@{to}{}", &rest[split_at..]);
                **slot = renamed;
            }
        } else if let Some(to) = entity_subs.get(slot.as_str()) {
            **slot = to.clone();
        }
    }
}

/// Rewrite a role literal crossing an orbital-import boundary. Mirrors
/// `validation::user_identity::check_comparison`'s shape rules for what
/// counts as a role-literal comparison — the two must stay shape-identical
/// (each cites the other in its doc comment):
///
/// (a) An equality node (`EQUALITY_OPS`) with exactly one operand a direct
///     `@user.<f>` where `f` is a role-vocabulary field (a key of
///     `role_fields`) and the other a non-`@` string literal that is a key
///     of `roles`: a single target swaps the literal in place; more than one
///     target replaces the WHOLE node with `["array/includes", [targets…],
///     "@user.<f>"]`, wrapped in `["not", …]` when the original op was a
///     negation (`!=`/`!==`/`neq`).
/// (b) An `array/includes` node whose first argument is an array of string
///     literals and whose second is a direct `@user.<f>` role field: each
///     literal is mapped through `roles` (a list target expands in place;
///     the result is deduped, first-seen order kept; an unmapped literal is
///     left as itself for `ORB_S_ROLE_LITERAL_NOT_MEMBER` to catch).
///
/// Recurses into every other array/object so a match anywhere in the tree is
/// found (transition/tick guards+effects, listen guard/payloadMapping, and
/// config-field defaults all funnel through here from `orbital.rs`).
pub fn rewrite_role_literals(
    expr: &mut SExpression,
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
    roles: &crate::collections::IndexMap<String, Vec<String>>,
) {
    if let SExpression::Array(items) = expr {
        if let Some(rewritten) = try_rewrite_role_equality(items, role_fields, roles) {
            *expr = rewritten;
            return;
        }
        if try_rewrite_role_includes(items, role_fields, roles) {
            return;
        }
        for item in items.iter_mut() {
            rewrite_role_literals(item, role_fields, roles);
        }
        return;
    }
    if let SExpression::Object(map) = expr {
        for v in map.values_mut() {
            rewrite_role_literals(v, role_fields, roles);
        }
    }
}

/// A direct `@user.<f>` read whose field is a role-vocabulary field —
/// `user_field_of` (the same string-shape check `check_comparison` uses)
/// filtered to fields `role_fields` actually declares.
fn direct_role_user_field<'a>(
    expr: &SExpression,
    role_fields: &'a crate::collections::IndexMap<String, Vec<String>>,
) -> Option<&'a str> {
    let SExpression::String(s) = expr else {
        return None;
    };
    let field = user_field_of(s)?;
    role_fields.keys().map(String::as_str).find(|k| *k == field)
}

/// Case (a): an equality/inequality node comparing a role field to a literal
/// that `roles` remaps. Returns the replacement node when it matches, `None`
/// (node untouched) otherwise.
fn try_rewrite_role_equality(
    items: &[SExpression],
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
    roles: &crate::collections::IndexMap<String, Vec<String>>,
) -> Option<SExpression> {
    let SExpression::String(op) = items.first()? else {
        return None;
    };
    if !EQUALITY_OPS.contains(&op.as_str()) || items.len() < 3 {
        return None;
    }
    let (sigil_idx, field) = [1usize, 2usize]
        .into_iter()
        .find_map(|i| direct_role_user_field(items.get(i)?, role_fields).map(|f| (i, f)))?;
    let literal_idx = if sigil_idx == 1 { 2 } else { 1 };
    let SExpression::String(literal) = items.get(literal_idx)? else {
        return None;
    };
    if literal.starts_with('@') {
        return None;
    }
    let targets = roles.get(literal.as_str())?;
    let is_negated = matches!(op.as_str(), "!=");
    let node = if targets.len() == 1 {
        let mut new_items = items.to_vec();
        new_items[literal_idx] = SExpression::string(targets[0].clone());
        SExpression::Array(new_items.into())
    } else {
        SExpression::Array(vec![
            SExpression::string("array/includes"),
            SExpression::Array(targets.iter().cloned().map(SExpression::string).collect()),
            SExpression::string(format!("@user.{field}")),
        ].into())
    };
    if targets.len() > 1 && is_negated {
        Some(SExpression::Array(vec![SExpression::string("not"), node].into()))
    } else {
        Some(node)
    }
}

/// Case (b): an `array/includes` node whose haystack (position 1) is a
/// literal string array and whose needle (position 2) is a direct role-field
/// read — each haystack literal is expanded through `roles` in place.
/// Returns `true` when this node matched the shape (rewritten, whether or
/// not any literal actually changed) so the caller does not also recurse
/// into a node this fn already fully handled.
fn try_rewrite_role_includes(
    items: &mut [SExpression],
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
    roles: &crate::collections::IndexMap<String, Vec<String>>,
) -> bool {
    if items.len() < 3 {
        return false;
    }
    let SExpression::String(op) = &items[0] else {
        return false;
    };
    if op != "array/includes" {
        return false;
    }
    if direct_role_user_field(&items[2], role_fields).is_none() {
        return false;
    }
    let SExpression::Array(haystack) = &items[1] else {
        return false;
    };
    // Mirror `validation::user_identity::literal_haystack_members` (the two
    // cite each other): a `list` call's TAIL is the literal member set (the
    // head is the array-construction marker `mark_literal_list_in_place`
    // wraps a config-array-override value with, not a member itself); a
    // bare array is literal only when EVERY element is a non-`@` string
    // literal — the shape this fn's own multi-target expansion produces
    // (`["array/includes", [targets…], "@user.<f>"]`). Any other shape — a
    // nested call like `["object/get", ["array/nth", …], "allowedRoles"]`, a
    // per-step dynamic role list — is left untouched.
    let is_list_call = matches!(haystack.first(), Some(SExpression::String(s)) if s == "list");
    let members: &[SExpression] = if is_list_call {
        &haystack[1..]
    } else {
        haystack
    };
    let all_literals = members
        .iter()
        .all(|v| matches!(v, SExpression::String(s) if !s.starts_with('@')));
    if !all_literals {
        return false;
    }
    let expanded = expand_role_members(members, roles);
    let mut new_haystack: Vec<SExpression> = Vec::with_capacity(expanded.len() + 1);
    if is_list_call {
        new_haystack.push(SExpression::string("list"));
    }
    new_haystack.extend(expanded);
    items[1] = SExpression::Array(new_haystack.into());
    true
}

/// Map each literal member through `roles` (a list target expands in place),
/// deduped with first-seen order kept; an unmapped literal stays as itself
/// for `ORB_S_ROLE_LITERAL_NOT_MEMBER` to catch. Non-string members are
/// dropped by callers' all-literal precheck, never reached here.
fn expand_role_members(
    members: &[SExpression],
    roles: &crate::collections::IndexMap<String, Vec<String>>,
) -> Vec<SExpression> {
    let mut expanded: Vec<String> = Vec::new();
    for v in members.iter() {
        let SExpression::String(lit) = v else {
            continue;
        };
        let mapped: Vec<String> = roles
            .get(lit.as_str())
            .cloned()
            .unwrap_or_else(|| vec![lit.clone().into_inner()]);
        for m in mapped {
            if !expanded.contains(&m) {
                expanded.push(m);
            }
        }
    }
    expanded.into_iter().map(SExpression::string).collect()
}

/// Where a role list lives inside a config knob: the knob, the object keys
/// walked from the knob's array elements down to the array whose elements
/// carry the list, and the key holding it (`None` = the knob itself is the
/// list).
#[derive(PartialEq)]
pub struct RoleListSite {
    pub knob: String,
    pub path: Vec<String>,
    pub key: Option<String>,
    /// The role-vocabulary identity field the list is tested against.
    pub field: String,
}

/// A role source: a direct `@user.<f>` read of a role-vocabulary field, or
/// `@config.<v>` whose settled default is exactly such a read (the
/// `viewerRole: @user.role` binding).
fn role_source_field<'a>(
    expr: &SExpression,
    cfg: &crate::collections::IndexMap<String, ConfigField>,
    role_fields: &'a crate::collections::IndexMap<String, Vec<String>>,
) -> Option<&'a str> {
    if let Some(f) = direct_role_user_field(expr, role_fields) {
        return Some(f);
    }
    let SExpression::String(s) = expr else {
        return None;
    };
    let knob = s.strip_prefix("@config.")?;
    let default = cfg.get(knob)?.default.as_ref()?;
    direct_role_user_field(default, role_fields)
}

type ItemScope = HashMap<String, (String, Vec<String>)>;

/// The knob (and object-key path below its elements) a collection expression
/// denotes: `@config.<knob>`, a pass-through of one (an operator declaring
/// `identity-of-arg<N>` only narrows or reorders, so it denotes the same
/// elements), or `(object/get @<param> <key> …)` where `<param>` is bound to an
/// element of a resolved collection.
fn resolve_role_collection(expr: &SExpression, scope: &ItemScope) -> Option<(String, Vec<String>)> {
    if let Some(inner) = expr.passthrough_arg(&all_sources()) {
        return resolve_role_collection(inner, scope);
    }
    match expr {
        SExpression::String(s) => {
            let knob = s.strip_prefix("@config.")?;
            (!knob.contains('.')).then(|| (knob.to_string(), Vec::new()))
        }
        SExpression::Array(items) => match items.first()? {
            SExpression::String(op) if op == "object/get" => {
                let SExpression::String(param) = items.get(1)? else {
                    return None;
                };
                let SExpression::String(key) = items.get(2)? else {
                    return None;
                };
                let (knob, mut path) = scope.get(param.strip_prefix('@')?)?.clone();
                path.push(key.clone().into_inner());
                Some((knob, path))
            }
            _ => None,
        },
        _ => None,
    }
}

fn collect_role_list_sites(
    expr: &SExpression,
    scope: &ItemScope,
    cfg: &crate::collections::IndexMap<String, ConfigField>,
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
    out: &mut Vec<RoleListSite>,
) {
    match expr {
        SExpression::Array(items) => {
            if let (Some(SExpression::String(op)), true) = (items.first(), items.len() == 3) {
                let role_field = role_source_field(&items[2], cfg, role_fields);
                if let (true, Some(role_field)) = (op == "array/includes", role_field) {
                    let field = role_field.to_string();
                    match &items[1] {
                        SExpression::String(_) => {
                            if let Some((knob, path)) = resolve_role_collection(&items[1], scope) {
                                if path.is_empty() {
                                    out.push(RoleListSite {
                                        knob,
                                        path,
                                        key: None,
                                        field: field.clone(),
                                    });
                                }
                            }
                        }
                        SExpression::Array(get) if matches!(get.first(), Some(SExpression::String(o)) if o == "object/get") => {
                            if let (
                                Some(SExpression::String(param)),
                                Some(SExpression::String(key)),
                            ) = (get.get(1), get.get(2))
                            {
                                if let Some((knob, path)) =
                                    param.strip_prefix('@').and_then(|p| scope.get(p)).cloned()
                                {
                                    out.push(RoleListSite {
                                        knob,
                                        path,
                                        key: Some(key.clone().into_inner()),
                                        field: field.clone(),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            if items.len() >= 3 {
                if let SExpression::Array(lambda) = &items[2] {
                    if let (
                        Some(SExpression::String(head)),
                        Some(SExpression::String(param)),
                        Some(body),
                    ) = (lambda.first(), lambda.get(1), lambda.get(2))
                    {
                        if head == "fn" {
                            if let Some(coll) = resolve_role_collection(&items[1], scope) {
                                collect_role_list_sites(&items[1], scope, cfg, role_fields, out);
                                let mut inner = scope.clone();
                                inner.insert(param.clone().into_inner(), coll);
                                collect_role_list_sites(body, &inner, cfg, role_fields, out);
                                return;
                            }
                        }
                    }
                }
            }
            for item in items {
                collect_role_list_sites(item, scope, cfg, role_fields, out);
            }
        }
        SExpression::Object(map) => {
            for v in map.values() {
                collect_role_list_sites(v, scope, cfg, role_fields, out);
            }
        }
        _ => {}
    }
}

fn list_members_mut(value: &mut SExpression) -> Option<&mut [SExpression]> {
    let SExpression::Array(items) = value else {
        return None;
    };
    let is_list_call = matches!(items.first(), Some(SExpression::String(s)) if s == "list");
    Some(if is_list_call { &mut items[1..] } else { items })
}

/// The all-literal members of a role list (`["list", …]` marker skipped);
/// `None` when any member is a non-literal (dynamic) value.
fn literal_role_members(value: &SExpression) -> Option<&[SExpression]> {
    let SExpression::Array(items) = value else {
        return None;
    };
    let is_list_call = matches!(items.first(), Some(SExpression::String(s)) if s == "list");
    let members = if is_list_call {
        &items[1..]
    } else {
        &items[..]
    };
    members
        .iter()
        .all(|v| matches!(v, SExpression::String(s) if !s.starts_with('@')))
        .then_some(members)
}

fn expand_role_list_in_place(value: &mut SExpression, roles: &crate::collections::IndexMap<String, Vec<String>>) {
    let Some(members) = literal_role_members(value) else {
        return;
    };
    let mut expanded = expand_role_members(members, roles);
    let SExpression::Array(items) = value else {
        return;
    };
    if matches!(items.first(), Some(SExpression::String(s)) if s == "list") {
        expanded.insert(0, SExpression::string("list"));
    }
    *items = expanded.into();
}

fn visit_role_lists_at(
    value: &mut SExpression,
    path: &[String],
    key: Option<&str>,
    f: &mut dyn FnMut(&mut SExpression),
) {
    let Some(key) = key else {
        f(value);
        return;
    };
    let Some(elements) = list_members_mut(value) else {
        return;
    };
    for elem in elements.iter_mut() {
        let SExpression::Object(map) = elem else {
            continue;
        };
        match path.split_first() {
            Some((head, rest)) => {
                if let Some(child) = map.get_mut(head) {
                    visit_role_lists_at(child, rest, Some(key), f);
                }
            }
            None => {
                if let Some(list) = map.get_mut(key) {
                    f(list);
                }
            }
        }
    }
}

/// Every deduped config-held role-list site of `td`: a knob list the trait
/// tests membership in against a role source. The one detector behind both the
/// import remap (`rewrite_role_literals_in_config_lists`) and the validator's
/// literal-membership check.
pub fn role_list_sites(
    td: &TraitDefinition,
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
) -> Vec<RoleListSite> {
    let Some(cfg) = td.config.as_ref() else {
        return Vec::new();
    };
    let scope = ItemScope::new();
    let mut sites: Vec<RoleListSite> = Vec::new();
    let mut walk =
        |e: &SExpression| collect_role_list_sites(e, &scope, cfg, role_fields, &mut sites);
    for t in &td.state_machine.transitions {
        t.guard.iter().for_each(&mut walk);
        t.effects.iter().flatten().for_each(&mut walk);
    }
    for tick in td.ticks.iter().flatten() {
        tick.guard.iter().for_each(&mut walk);
        tick.effects.iter().for_each(&mut walk);
    }
    for l in td.listens.iter().flatten() {
        l.guard.iter().for_each(&mut walk);
        l.payload_mapping
            .iter()
            .flat_map(|m| m.values())
            .for_each(&mut walk);
    }
    // Role checks inside another knob's default — a detail-panel action's
    // `when: (fn row (array/includes @config.K @config.viewerRole))` held in
    // `detailActions` — reach the render through config folding.
    cfg.values()
        .filter_map(|field| field.default.as_ref())
        .for_each(&mut walk);
    let mut unique: Vec<RoleListSite> = Vec::new();
    for site in sites {
        if !unique.contains(&site) {
            unique.push(site);
        }
    }
    unique
}

/// Stage B `roles {}` over config-held role lists. A role literal sitting in a
/// knob value is only a role COMPARISON once the trait's own guard/render
/// reads it against a role source, so `rewrite_role_literals` (which needs the
/// literal inside the comparison node) cannot see it.
///
/// Structural rule: a knob list is remapped exactly when the trait tests
/// membership in it against a role source (`role_source_field`) — either
/// `(array/includes @config.K <role source>)` (the knob IS the list), or
/// `(array/includes (object/get @p <key> …) <role source>)` inside a
/// `(fn p …)` over a collection that resolves to knob `K` (each element's
/// `<key>` list, nested through `(object/get @p <k> …)` child collections).
/// Members expand through `roles` exactly as `try_rewrite_role_includes`
/// does (dedupe, order kept, unmapped literal untouched so
/// `ORB_S_ROLE_LITERAL_NOT_MEMBER` still fires). Runs after the config
/// forward; knobs that resolved out to the CONSUMER's own `config {}`
/// (`schema_only_keys`) are the consumer's vocabulary and are never touched.
pub fn rewrite_role_literals_in_config_lists(
    td: &mut TraitDefinition,
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
    roles: &crate::collections::IndexMap<String, Vec<String>>,
    schema_only_keys: &HashSet<String>,
) {
    if roles.is_empty() {
        return;
    }
    let unique = role_list_sites(td, role_fields);
    let Some(cfg) = td.config.as_mut() else {
        return;
    };
    for site in unique {
        if schema_only_keys.contains(&site.knob) {
            continue;
        }
        let Some(default) = cfg.get_mut(&site.knob).and_then(|f| f.default.as_mut()) else {
            continue;
        };
        visit_role_lists_at(default, &site.path, site.key.as_deref(), &mut |list| {
            expand_role_list_in_place(list, roles)
        });
    }
}

fn rewrite_identifiers_inner(
    expr: &mut SExpression,
    entity_subs: &crate::collections::IndexMap<String, String>,
    event_subs: &crate::collections::IndexMap<String, String>,
) {
    rename_entity_slots(expr, entity_subs);
    match expr {
        SExpression::Null
        | SExpression::Bool(_)
        | SExpression::Number(_)
        | SExpression::String(_) => {}
        SExpression::Array(items) => {
            // Detect `["emit", "EVENT", ...]` and rewrite the event name in
            // position 1. The form is canonically 2 or 3 elements (`emit
            // EVENT` or `emit EVENT payload`); both must be rewritten when
            // the event is in `event_subs`. Falling through to the
            // recursive walk below ensures any nested `["fetch", X]` inside
            // a payload tail still gets entity-rewritten.
            if items.len() >= 2 {
                if let (SExpression::String(op), SExpression::String(arg)) = (&items[0], &items[1])
                {
                    if op == "emit" {
                        if let Some(to) = event_subs.get(arg.as_str()) {
                            items[1] = SExpression::string(to.clone());
                            // Don't return — let the recursive walk visit
                            // any payload tail so nested entity refs in
                            // `(emit EVENT { ref: [...] })` still rewrite.
                        }
                    }
                }
            }
            for item in items.iter_mut() {
                rewrite_identifiers_inner(item, entity_subs, event_subs);
            }
        }
        SExpression::Object(map) => {
            // Keys whose string value is an entity name that must be
            // rewritten when the enclosing trait is rebound to a new entity
            // via `linkedEntity:`. These correspond to render-ui pattern
            // props that address the entity store: `data-grid`/`data-list`
            // use `entity: "X"`; some patterns use `source` or
            // `entityType`; trait-ref objects use `linkedEntity`.
            // Without this rewrite, an imported atom's render-ui keeps
            // reading from the atom-era store key, so molecules built via
            // `@trait.X` + `linkedEntity:` show `No items` even when the
            // new entity's store is populated.
            const ENTITY_VALUED_PROPS: &[&str] =
                &["entity", "source", "entityType", "linkedEntity"];

            // Detect the pattern type at this render-ui node. When an object
            // has `type: "<pattern>"` and the pattern is in the registry,
            // rewrite event-valued props per `PATTERN_EVENT_PROPS` (direct
            // EventKey string) and `PATTERN_EVENT_LIST_PROPS` (array of
            // descriptor objects, each with a `<field>` holding an event
            // key). When no pattern type is present or the type is unknown,
            // the inline phase falls back to recursive walking without any
            // event-key rewriting — absence-of-schema means we can't prove
            // intent, so we don't guess.
            let pattern_type = match map.get("type") {
                Some(SExpression::String(ty)) => Some(ty.to_string()),
                _ => None,
            };
            let event_props_for_pattern: Option<&HashSet<&'static str>> = pattern_type
                .as_deref()
                .and_then(|t| PATTERN_EVENT_PROPS.get(t));
            let event_list_for_pattern: Option<&HashMap<&'static str, &'static str>> = pattern_type
                .as_deref()
                .and_then(|t| PATTERN_EVENT_LIST_PROPS.get(t));

            // C1 plan: dynamic registry lookup as the canonical source
            // for "is this prop an event-name reference?" The static
            // PATTERN_EVENT_PROPS table covers `kind: "event"` (legacy
            // EventKey alias) but misses F1's new kinds (`event-ref`
            // for `EventEmit<P>`, `callback` for function-typed event
            // bindings). Consulting `get_pattern(...).props_schema`
            // directly picks up every kind pattern-sync writes, so
            // events-override rewrites stay in sync with whatever the
            // registry says is event-bearing today and tomorrow.
            let pattern_meta = pattern_type.as_deref().and_then(get_pattern);

            for (k, v) in map.iter_mut() {
                // 0) Effect emit-options map. fetch/persist/call-service/
                //    os-watch/set effects carry `emit: {success|failure|
                //    on_message|cancelled: "EVENT"}` (the slot-key universe of
                //    every `validate_emit_config` call site) and the string
                //    form `emit: "EVENT"`. A call-site `events {OLD: NEW}`
                //    rename that skips these leaves the atom's fetch success
                //    emit firing the pre-rename name →
                //    ORB_EFF_EMIT_UNDECLARED_EVENT per fetch site
                //    (C-EVENTS-RENAME-MISSES-FETCH-EMIT-MAP).
                if k == "emit" {
                    match v {
                        SExpression::String(ev) => {
                            if let Some(to) = event_subs.get(ev.as_str()) {
                                *ev = to.clone().into();
                            }
                        }
                        SExpression::Object(emit_map) => {
                            let slots = crate::language::registry::emit_slots();
                            for (slot, slot_v) in emit_map.iter_mut() {
                                if slots.contains(slot.as_str()) {
                                    if let SExpression::String(ev) = slot_v {
                                        if let Some(to) = event_subs.get(ev.as_str()) {
                                            *ev = to.clone().into();
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                // 1) Direct event-valued prop (kind: "event" / "event-ref" /
                //    "event-listen" / "callback" in registry). Rewrite the
                //    string value via event_subs unless it's a binding
                //    placeholder (leading `@`), in which case the runtime
                //    resolves it at render time and we must not substitute
                //    here.
                let is_event_prop = match pattern_meta {
                    Some(p) => p
                        .props_schema
                        .get(k.as_str())
                        .and_then(|prop| prop.kind.as_deref())
                        .map(|kind| {
                            matches!(kind, "event" | "event-ref" | "event-listen" | "callback")
                        })
                        .unwrap_or(false),
                    None => false,
                };
                if is_event_prop
                    || event_props_for_pattern.is_some_and(|set| set.contains(k.as_str()))
                {
                    if let SExpression::String(s) = v {
                        if !s.starts_with('@') {
                            if let Some(to) = event_subs.get(s.as_str()) {
                                *s = to.clone().into();
                                continue;
                            }
                        }
                    }
                }
                // 2) Event-list prop (kind: "event-list"). The value is an
                //    array; each item is a descriptor object with a field
                //    (default "event", override via registry.eventField)
                //    holding a declared event key. Rewrite per-item.
                if let Some(map_field) = event_list_for_pattern {
                    if let Some(field) = map_field.get(k.as_str()) {
                        // A conditional (`if`-wrapped) event-list value must
                        // have BOTH branches' descriptors renamed — the
                        // runtime picks a branch at render time, so a rename
                        // reaching only one branch would leave the other's
                        // descriptor pointing at the stale event name.
                        if matches!(v, SExpression::Array(_)) {
                            for leaf in v.value_leaves_mut(&all_sources()) {
                                let items = match leaf {
                                    SExpression::Array(items) => items.as_mut_slice(),
                                    SExpression::Object(_) => std::slice::from_mut(leaf),
                                    _ => &mut [],
                                };
                                for item in items.iter_mut() {
                                    if let SExpression::Object(entry) = item {
                                        if let Some(SExpression::String(s)) = entry.get_mut(*field)
                                        {
                                            if !s.starts_with('@') {
                                                if let Some(to) = event_subs.get(s.as_str()) {
                                                    *s = to.clone().into();
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                    }
                }
                if ENTITY_VALUED_PROPS.contains(&k.as_str()) {
                    if let SExpression::String(s) = v {
                        if let Some(to) = entity_subs.get(s.as_str()) {
                            *s = to.clone().into();
                            continue;
                        }
                    }
                }
                rewrite_identifiers_inner(v, entity_subs, event_subs);
            }
        }
    }
}

/// Sigils whose `.field` suffix addresses a field of the trait's bound
/// entity/row — `@entity` (the bound entity itself) plus `@item`/`@row`,
/// the two row-iteration binding roots a `*Binding`-suffixed config default
/// hands out for override (`cardTitleBinding : string = @item.title`,
/// `Board.traits.BoardItemBoard`; `filter: (fn row (= @row.stage won))`,
/// `Stats.traits.StatsItemStats`) — the only two named alongside `@entity`
/// in `Almadar_LOLO.md`'s own sigil list (§ "Bindings": "`@user.*`,
/// `@row.*`, …"; ELOLO_MATCH_EXPR_SCRUTINEE_IMPURE). An atom-specific
/// lambda alias picked by that atom's own author (`@card`, `@line`, `@bar`,
/// … — `fn`/`lambda` parameter names are open-ended, not a fixed sigil
/// vocabulary) is out of scope: there is no enumerable "every row alias"
/// set to dispatch on, only the two orbital-core documents by name.
const ROW_ALIAS_SIGILS: &[&str] = &["@entity.", "@item.", "@row.", "@fromEntity."];

/// Rewrite `@entity.<old>` / `@item.<old>` / `@row.<old>` reads to their
/// `<new>` counterpart per the call-site `fields` remap map (G3, `docs/
/// Almadar_Compiler_Gaps.md` §82 — `@item.<f>` widened the original
/// `@entity.`-only scope). Mirrors the entity-root rewrite in
/// `rewrite_identifiers` but targets the FIELD segment (the part after the
/// sigil) rather than the entity root. Boundary-checked on the field name so
/// `@entity.titleSuffix` is left alone when remapping `title`; nested paths
/// (`@entity.title.x`) and array indices (`@entity.title[0]`) are preserved.
/// Also rewrites the call-form of the same read, `(object/get <sigil>
/// "<old>")` (an access-policy/guard comparison like `(object/get @entity
/// csm)`, which never reaches the sigil-string case above since the field
/// name sits in its own positional argument) — mirrors the shape
/// `collect_extend_field_reads`/`check_object_get` already treat as the
/// canonical `object/get` field-read recognizer, generalized from
/// `@entity`-only to the same sigil set above. And rewrites a struct
/// descriptor's `key`/`name`/`field` member (`{ field: "title", header:
/// "Title" }` — a `ColumnSpec`/`AppSearchFieldSpec`-style column/form/metric
/// entry) when its value matches — the SAME member-key set
/// `collect_extend_field_reads`/`config_value_names_field` already treat as
/// the canonical "this object entry names a field" shape, generalized here
/// from detection to rewriting. Empty map = identity walk.
pub fn rewrite_entity_field_paths(
    expr: &mut SExpression,
    field_subs: &crate::collections::IndexMap<String, String>,
) {
    if field_subs.is_empty()
        || !expr.any_string(|text| {
            field_subs.contains_key(text)
                || ROW_ALIAS_SIGILS.iter().any(|sigil| {
                    text.strip_prefix(sigil).is_some_and(|rest| {
                        field_subs.contains_key(&rest[..rest.find(['.', '[']).unwrap_or(rest.len())])
                    })
                })
        })
    {
        return;
    }
    rewrite_entity_field_paths_inner(expr, field_subs);
}

fn rewrite_entity_field_paths_inner(
    expr: &mut SExpression,
    field_subs: &crate::collections::IndexMap<String, String>,
) {
    match expr {
        SExpression::Null | SExpression::Bool(_) | SExpression::Number(_) => {}
        SExpression::String(s) => {
            for sigil in ROW_ALIAS_SIGILS {
                let Some(rest) = s.strip_prefix(sigil) else {
                    continue;
                };
                // Split off the first segment (field name), keeping any nested
                // path / index suffix intact.
                let split_at = rest.find(['.', '[']).unwrap_or(rest.len());
                let (field, suffix) = rest.split_at(split_at);
                if let Some(to) = field_subs.get(field) {
                    *s = format!("{sigil}{to}{suffix}").into();
                }
                break;
            }
        }
        SExpression::Array(items) => {
            if let [SExpression::String(op), SExpression::String(root), SExpression::String(f), ..] =
                items.as_mut_slice()
            {
                if op == "object/get" && ROW_ALIAS_SIGILS.contains(&format!("{root}.").as_str()) {
                    if let Some(to) = field_subs.get(f.as_str()) {
                        *f = to.clone().into();
                    }
                }
            }
            for item in items.iter_mut() {
                rewrite_entity_field_paths_inner(item, field_subs);
            }
        }
        SExpression::Object(map) => {
            for key in ["key", "name", "field"] {
                if let Some(SExpression::String(v)) = map.get_mut(key) {
                    if let Some(to) = field_subs.get(v.as_str()) {
                        *v = to.clone().into();
                    }
                }
            }
            for v in map.values_mut() {
                rewrite_entity_field_paths_inner(v, field_subs);
            }
        }
    }
}

/// A `fields {}` remap renames the keys of the data literal of a `persist` that writes the bound entity, so the
/// written columns follow the `@entity.<field>` reads rewritten beside them. A persist to another entity keeps its keys.
pub fn rewrite_persist_data_keys(
    expr: &mut SExpression,
    field_subs: &crate::collections::IndexMap<String, String>,
    bound_entity: &str,
) {
    if field_subs.is_empty() {
        return;
    }
    match expr {
        SExpression::Array(items) => {
            if matches!(items.first(), Some(SExpression::String(op)) if op == "persist") {
                let entity_index = persist_entity_index(items);
                let writes_bound = matches!(
                    items.get(entity_index),
                    Some(SExpression::String(name)) if name == bound_entity
                );
                if writes_bound {
                    if let Some(SExpression::Object(data)) = items.get_mut(entity_index + 1) {
                        let renamed: Vec<(String, String)> = data
                            .keys()
                            .filter_map(|k| field_subs.get(k.as_str()).map(|to| (k.to_string(), to.clone())))
                            .collect();
                        for (from, to) in renamed {
                            if let Some(value) = data.shift_remove(from.as_str()) {
                                data.insert(to.into(), value);
                            }
                        }
                    }
                }
            }
            for item in items.iter_mut() {
                rewrite_persist_data_keys(item, field_subs, bound_entity);
            }
        }
        SExpression::Object(map) => {
            for v in map.values_mut() {
                rewrite_persist_data_keys(v, field_subs, bound_entity);
            }
        }
        _ => {}
    }
}

/// A `fields {}` rename must also reach a config knob's OWN default value
/// when the default value itself IS the field-name reference: a bare
/// string equal to the renamed field (`searchField : string = title`,
/// `std-app-search`) or a bare list of them (`formFields : [string] =
/// (title contactId amount stage closedAt)`, `std-board`) — G3, `docs/
/// Almadar_Compiler_Gaps.md` §82. The struct/array-of-struct case
/// (`columns : [ColumnSpec]`, `resultFields : [AppSearchFieldSpec]`,
/// `metrics : [MetricSpec]`) is already covered by
/// `rewrite_entity_field_paths`'s `key`/`name`/`field` member rule above,
/// which every call site of this function also runs on the same default.
///
/// A call-site `config {}` override collapses the atom's own declared
/// `field_type` to `"unknown"` on the materialized trait (a separate,
/// pre-existing gap in the override fold, not this one — the type is
/// genuinely unrecoverable here), so this dispatches on the DEFAULT
/// VALUE's shape (bare string / bare array of strings), not the declared
/// type string. Deliberately scoped to config DEFAULTS ONLY — never
/// guards/effects, where a bare string literal is far more likely to be an
/// unrelated comparison value than a field name. `field_subs`'s domain is
/// the small, closed set of field names actually being renamed on THIS
/// import, so the residual risk this accepts is a config default whose
/// value happens to literally equal one of those few old names.
pub fn rewrite_bare_field_name_config_default(
    default: &mut SExpression,
    field_subs: &crate::collections::IndexMap<String, String>,
) {
    if field_subs.is_empty() {
        return;
    }
    match default {
        SExpression::String(s) => {
            if !s.is_empty() && !s.starts_with('@') {
                if let Some(to) = field_subs.get(s.as_str()) {
                    *s = to.clone().into();
                }
            }
        }
        SExpression::Array(items) if items.iter().all(|i| matches!(i, SExpression::String(_))) => {
            for item in items.iter_mut() {
                if let SExpression::String(s) = item {
                    if !s.is_empty() && !s.starts_with('@') {
                        if let Some(to) = field_subs.get(s.as_str()) {
                            *s = to.clone().into();
                        }
                    }
                }
            }
        }
        _ => {}
    }
}


/// Phase A.1 backwards-compatibility shim: rewrite a single entity name in
/// an SExpression. New code should call `rewrite_identifiers` directly with
/// a HashMap. This function is preserved for any callers that still depend
/// on the positional `(from, to)` API.
#[allow(dead_code)]
pub fn rewrite_entity_refs(expr: &mut SExpression, from_entity: &str, to_entity: &str) {
    let mut entity_subs = crate::collections::IndexMap::default();
    entity_subs.insert(from_entity.to_string(), to_entity.to_string());
    rewrite_identifiers(expr, &entity_subs, &crate::collections::IndexMap::default());
}

macro_rules! machine_positions {
    ($machine:expr, $props:expr, $iter:ident, $opt:ident, $visit:ident) => {
        for p in $props {
            $visit(p);
        }
        for transition in $machine.transitions.$iter() {
            if let Some(guard) = transition.guard.$opt() {
                $visit(guard);
            }
            if let Some(effects) = transition.effects.$opt() {
                for effect in effects.$iter() {
                    $visit(effect);
                }
            }
        }
    };
}

macro_rules! tick_positions {
    ($ticks:expr, $iter:ident, $opt:ident, $visit:ident) => {
        for tick in $ticks.$iter() {
            if let Some(guard) = tick.guard.$opt() {
                $visit(guard);
            }
            for effect in tick.effects.$iter() {
                $visit(effect);
            }
        }
    };
}

macro_rules! listen_positions {
    ($listens:expr, $iter:ident, $opt:ident, $visit:ident) => {
        for listen in $listens.$iter() {
            if let Some(guard) = listen.guard.$opt() {
                $visit(guard);
            }
            if let Some(key) = listen.key.$opt() {
                $visit(key);
            }
        }
    };
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static TRAIT_REWRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static TRAIT_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "test-hooks")]
pub fn reset_trait_rewrites() {
    TRAIT_REWRITES.with(|n| n.set(0));
}

#[cfg(feature = "test-hooks")]
pub fn trait_rewrites() -> usize {
    TRAIT_REWRITES.with(|n| n.get())
}

/// `rewrite` over every expression of the trait for which `needs` holds; `needs` is a read-only test of the rule's own
/// trigger, so an expression the rewrite would leave alone is never copied.
pub fn rewrite_trait_expressions(
    trait_def: &mut TraitDefinition,
    needs: impl Fn(&SExpression) -> bool,
    rewrite: &mut impl FnMut(&mut SExpression),
) {
    #[cfg(any(test, feature = "test-hooks"))]
    TRAIT_REWRITES.with(|n| n.set(n.get() + 1));
    let mut rewrite = |e: &mut SExpression| rewrite(e);
    fn planned(
        needs: &impl Fn(&SExpression) -> bool,
        rewrite: &mut impl FnMut(&mut SExpression),
        plans: &mut Vec<Option<SExpression>>,
        e: &SExpression,
    ) {
        if !needs(e) {
            plans.push(None);
            return;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        TRAIT_CLONES.with(|n| n.set(n.get() + 1));
        let mut copy = e.clone();
        rewrite(&mut copy);
        plans.push((copy != *e).then_some(copy));
    }
    trait_def.state_machine.edit_if(
        |machine| {
            let mut plans = Vec::new();
            let mut visit = |e: &SExpression| planned(&needs, &mut rewrite, &mut plans, e);
            machine_positions!(
                machine,
                machine
                    .states
                    .iter()
                    .filter_map(|s| s.holds.as_ref())
                    .chain(machine.transitions.iter().flat_map(|t| t.ensures.iter().flatten())),
                iter, as_ref,
                visit
            );
            plans.iter().any(Option::is_some).then_some(plans)
        },
        |machine, plans| {
            let mut plans = plans.into_iter();
            let mut visit = |e: &mut SExpression| {
                if let Some(Some(new)) = plans.next() {
                    *e = new;
                }
            };
            machine_positions!(machine, machine.propositions_mut(), iter_mut, as_mut, visit);
        },
    );
    if let Some(ticks) = trait_def.ticks.as_mut() {
        let mut visit = |e: &mut SExpression| {
            if needs(e) {
                rewrite(e);
            }
        };
        tick_positions!(ticks, iter_mut, as_mut, visit);
    }
    if let Some(listens) = trait_def.listens.as_mut() {
        listens.edit_if(
            |listens| {
                let mut plans = Vec::new();
                let mut visit = |e: &SExpression| planned(&needs, &mut rewrite, &mut plans, e);
                listen_positions!(listens, iter, as_ref, visit);
                plans.iter().any(Option::is_some).then_some(plans)
            },
            |listens, plans| {
                let mut plans = plans.into_iter();
                let mut visit = |e: &mut SExpression| {
                    if let Some(Some(new)) = plans.next() {
                        *e = new;
                    }
                };
                listen_positions!(listens, iter_mut, as_mut, visit);
            },
        );
    }
}

pub fn any_trait_expression(
    trait_def: &TraitDefinition,
    mut pred: impl FnMut(&SExpression) -> bool,
) -> bool {
    let mut found = false;
    let mut visit = |e: &SExpression| {
        if !found && pred(e) {
            found = true;
        }
    };
    let machine = &trait_def.state_machine;
    machine_positions!(
        machine,
        machine
            .states
            .iter()
            .filter_map(|s| s.holds.as_ref())
            .chain(machine.transitions.iter().flat_map(|t| t.ensures.iter().flatten())),
        iter, as_ref,
        visit
    );
    if let Some(ticks) = trait_def.ticks.as_ref() {
        tick_positions!(ticks, iter, as_ref, visit);
    }
    if let Some(listens) = trait_def.listens.as_ref() {
        listen_positions!(listens, iter, as_ref, visit);
    }
    found
}


/// Rewrite whole-word entity-name occurrences inside a `PayloadField.field_type`
/// string. Field types are short type expressions like `Matter`, `[Matter]`,
/// `Matter?`, `{ data: [Matter], cursor: string }`. We substitute on word
/// boundaries so `MatterStub` (a fictitious sibling type) doesn't get mauled
/// into `MatterCaseStub` when the rebind is `Matter → MatterCase`.
fn rewrite_entity_in_type_string(s: &str, entity_subs: &crate::collections::IndexMap<String, String>) -> String {
    if entity_subs.is_empty() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut buf = String::new();
    fn is_ident(c: char) -> bool {
        c.is_alphanumeric() || c == '_' || c == '$'
    }
    for c in s.chars() {
        if is_ident(c) {
            buf.push(c);
            continue;
        }
        if !buf.is_empty() {
            if let Some(to) = entity_subs.get(&buf) {
                out.push_str(to);
            } else {
                out.push_str(&buf);
            }
            buf.clear();
        }
        out.push(c);
    }
    if !buf.is_empty() {
        if let Some(to) = entity_subs.get(&buf) {
            out.push_str(to);
        } else {
            out.push_str(&buf);
        }
    }
    out
}

/// Apply entity-name substitutions to every `PayloadField.field_type` AND
/// `PayloadField.entity` in the trait's emits / state-machine event
/// declarations, recursing into nested `properties` (an entity marker can
/// sit on a field several levels deep inside an anonymous struct payload).
///
/// Without this, an organism that rebinds an atom's trait via
/// `linkedEntity: NewName` keeps the OLD type literal in the declared payload
/// schema (`data: [OldName]`), and downstream codegen produces
/// `payload as { data: OldName[] }` — a reference to a type that no longer
/// exists. Live symptom from std-legal-case: handlers.ts emitting
/// `payload as { data: Matter[] }` after the `Matter → MatterCase` rebind.
///
/// `PayloadField.entity` is a SEPARATE, later-added marker (B4-C: "the
/// declared entity this field's value IS an instance of") — `field_type`
/// alone flattens to `"object"`/`"[object]"` and carries no entity name once
/// lowering flattens an entity-typed field, so `entity` is the only surviving
/// identity a consumer (e.g. `wholeRow: f.entity === entityName`) can read.
/// Missing this rewrite left a rebound trait's payload field naming its
/// ATOM's original entity after the rebind (std-notes' `NoteDelete`, rebound
/// `ConfirmAction → Note`, still had `DELETE.row.entity == "ConfirmAction"`).
/// ONE owner for both markers, so a future third one lands here too.
pub fn rewrite_payload_entity_refs(
    trait_def: &mut TraitDefinition,
    entity_subs: &crate::collections::IndexMap<String, String>,
) {
    if entity_subs.is_empty() {
        return;
    }
    fn fields_name_any(fields: &[PayloadField], entity_subs: &crate::collections::IndexMap<String, String>) -> bool {
        fields.iter().any(|field| {
            rewrite_entity_in_type_string(&field.field_type, entity_subs) != field.field_type
                || field.entity.as_ref().is_some_and(|e| entity_subs.contains_key(e.as_str()))
                || field.projected_from.as_ref().is_some_and(|p| entity_subs.contains_key(&p.type_name))
                || field.properties.as_ref().is_some_and(|props| fields_name_any(props, entity_subs))
                || field.items.as_ref().is_some_and(|items| fields_name_any(std::slice::from_ref(&**items), entity_subs))
        })
    }
    fn rewrite_fields(fields: &mut [PayloadField], entity_subs: &crate::collections::IndexMap<String, String>) {
        for field in fields.iter_mut() {
            field.field_type = rewrite_entity_in_type_string(&field.field_type, entity_subs);
            if let Some(entity) = field.entity.as_ref() {
                if let Some(renamed) = entity_subs.get(entity.as_str()) {
                    field.entity = entity_text(renamed).or(field.entity.take());
                }
            }
            if let Some(projection) = field.projected_from.as_mut() {
                if let Some(renamed) = entity_subs.get(&projection.type_name) {
                    projection.type_name = renamed.clone();
                }
            }
            if let Some(props) = field.properties.as_mut() {
                rewrite_fields(props, entity_subs);
            }
            if let Some(items) = field.items.as_mut() {
                rewrite_fields(std::slice::from_mut(&mut **items), entity_subs);
            }
        }
    }
    if let Some(emits) = trait_def.emits.as_mut() {
        emits.edit(|emits| {
            for emit in emits.iter_mut() {
                if let Some(schema) = emit.payload_schema.as_mut() {
                    rewrite_fields(schema, entity_subs);
                }
                if let Some(name) = emit.payload_entity.as_ref() {
                    if let Some(renamed) = entity_subs.get(name) {
                        emit.payload_entity = Some(renamed.clone());
                    }
                }
            }
        });
    }
    trait_def.state_machine.edit_if(
        |machine| {
            machine
                .events
                .iter()
                .flatten()
                .any(|ev| {
                    ev.payload_schema.as_ref().is_some_and(|s| fields_name_any(s, entity_subs))
                        || ev.payload_entity.as_ref().is_some_and(|n| entity_subs.contains_key(n))
                })
                .then_some(())
        },
        |machine, ()| {
            for ev in machine.events.iter_mut().flatten() {
                if let Some(schema) = ev.payload_schema.as_mut() {
                    rewrite_fields(schema, entity_subs);
                }
                if let Some(name) = ev.payload_entity.as_ref() {
                    if let Some(renamed) = entity_subs.get(name) {
                        ev.payload_entity = Some(renamed.clone());
                    }
                }
            }
        },
    );
    let mut memo = RecordedShapeMemo::new();
    rewrite_trait_expressions(trait_def, declares_a_shape, &mut |expr| {
        rewrite_recorded_shapes(expr, &mut memo, &mut |shape| {
            let old = shape.clone();
            let mut renamed = BTreeMap::new();
            let referenced = std::cell::RefCell::new(HashSet::new());
            let replace = |ty: &crate::ir::OirType| match ty {
                crate::ir::OirType::Reference { entity } => {
                    entity_subs.get(entity).map(|name| {
                        referenced.borrow_mut().insert(entity.clone());
                        crate::ir::OirType::Reference {
                            entity: name.clone(),
                        }
                    })
                }
                crate::ir::OirType::Row { entity } => {
                    entity_subs.get(entity).map(|name| {
                        referenced.borrow_mut().insert(entity.clone());
                        crate::ir::OirType::Row {
                            entity: name.clone(),
                        }
                    })
                }
                _ => None,
            };
            if let crate::ir::OirType::Reference { entity }
            | crate::ir::OirType::Row { entity } = &shape.ty
            {
                if let Some(name) = entity_subs.get(entity) {
                    if shape.name.as_ref() == Some(entity) {
                        shape.name = Some(name.clone());
                    }
                }
            }
            shape.ty.rewrite(&replace);
            for ty in shape.named.values_mut() {
                ty.rewrite(&replace);
            }
            for (name, ty) in std::mem::take(&mut shape.named) {
                let rewritten_name = if referenced.borrow().contains(&name) {
                    entity_subs
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| name.clone())
                } else {
                    name
                };
                renamed.insert(rewritten_name, ty);
            }
            shape.named = renamed;
            *shape != old
        });
    });
}

/// Rewrite `TraitDefinition.entity_ref_ids` (the V4 leverage-id side-map:
/// token NAME → the entity's stable id) the same way every other entity
/// substitution site is applied: a key naming an entity `entity_subs`
/// renamed becomes the RENAMED name; EVERY key (renamed or not) then has its
/// value refreshed to that (possibly renamed) name's CURRENT id in
/// `entity_ids` (the consumer-scope name→id map `linked_entity_id` is
/// re-stamped from at every call site) — never the stale id the map
/// originally carried.
///
/// The by-name lookup runs even for a key `entity_subs` does not touch:
/// `entity_subs` only covers entries a REBIND resolved (the trait's own
/// `linked_entity`, or an id-equality join via
/// `consumer_known_entity_rebind_subs`/`stale_entity_rebind_subs`). A
/// SECONDARY reference whose name happens to be unchanged between the atom
/// and the consumer (e.g. an atom's own `WikiPage` next to a consumer that
/// also declares a `WikiPage`, but as a DIFFERENT declaration with a
/// DIFFERENT id — std-wiki's `WikiAttachmentList = PageAtom.traits.
/// WikiAttachmentList -> WikiAttachment`, whose secondary `entityRefIds
/// [WikiPage]` names the ATOM's own foreign `WikiPage` id) is exactly this
/// case: no rename happens (same name both sides), so `entity_subs` never
/// carries a "WikiPage" entry, yet the id is genuinely foreign and must
/// still be joined by NAME against the consumer roster. A name `entity_ids`
/// does not know at all (a true atom-internal reference no consumer node
/// covers) falls back to the old id unchanged — the only honest choice left.
///
/// Every entity-rename call site in this crate (orbital-import splice,
/// aux-clone/`entities {}` remap, and the ordinary trait-ref `entity X`
/// rebind) must call this alongside `rewrite_identifiers`/
/// `rewrite_payload_entity_refs`/`rewrite_entity_typed_config_values`, or the
/// side-map goes stale: its keys keep naming an entity the renamed trait no
/// longer declares, and its values keep pointing at that entity's OLD id —
/// both of which `identity_normalize.rs` (and `inline/mod.rs`'s documented
/// "side-maps always cover their nodes" invariant) assume never happens.
pub fn rewrite_entity_ref_ids(
    trait_def: &mut TraitDefinition,
    entity_subs: &crate::collections::IndexMap<String, String>,
    entity_ids: &crate::collections::IndexMap<String, String>,
) {
    let Some(refs) = trait_def.entity_ref_ids.take() else {
        return;
    };
    let mut out: crate::collections::IndexMap<String, String> = crate::collections::IndexMap::with_capacity_and_hasher(refs.len(), Default::default());
    for (from, old_id) in refs {
        let name = entity_subs
            .get(&from)
            .cloned()
            .unwrap_or_else(|| from.clone());
        match entity_ids.get(&name) {
            Some(id) => {
                out.insert(name, id.clone());
            }
            // A renamed key never inherits its predecessor's id: the id-first
            // reader would resolve it straight back to the pre-rename entity.
            None if name == from => {
                out.insert(name, old_id);
            }
            None => {}
        }
    }
    trait_def.entity_ref_ids = (!out.is_empty()).then_some(out);
}

/// Rewrite a trait's `config[].default` VALUE for every knob whose DECLARED
/// type is `entity` (`targetEntity : entity`, `Almadar_LOLO.md` §12) through
/// the same `entity_subs` map every other entity-rename call site applies —
/// dispatch is on `field.field_type`, never on the knob's NAME (G2,
/// `docs/Almadar_Compiler_Gaps.md` §82: `entity <Name>` renamed the primary
/// but left `targetEntity: TimeOff` naming the pre-rename upstream entity).
/// An `entity`-typed knob's default is a bare entity-name string, so a plain
/// substitution is the whole rewrite. A rewritten field's V4-W5 dual-carry
/// `ref_id` (`identity_normalize.rs`) is refreshed to the RENAMED entity's
/// current id from `entity_ids` (or cleared, same "no reliable id to carry"
/// rule `rewrite_entity_ref_ids` already applies) — never left pointing at
/// the pre-rename upstream entity's id. Belongs alongside
/// `rewrite_identifiers`/`rewrite_payload_entity_refs`/`rewrite_entity_ref_ids`
/// at every call site that builds an `entity_subs` map — the orbital-import
/// splice's `rename_entities_in_trait` and the ordinary trait-ref `entity X`
/// rebind's `apply_overrides_to_trait` both call this now, one owner.
pub fn rewrite_entity_typed_config_values(
    trait_def: &mut TraitDefinition,
    entity_subs: &crate::collections::IndexMap<String, String>,
    entity_ids: &crate::collections::IndexMap<String, String>,
) {
    if entity_subs.is_empty() {
        return;
    }
    let Some(config) = trait_def.config.as_mut() else {
        return;
    };
    for field in config.values_mut() {
        if field.field_type != "entity" {
            continue;
        }
        if let Some(SExpression::String(name)) = field.default.as_ref() {
            if let Some(to) = entity_subs.get(name.as_str()) {
                field.default = Some(SExpression::string(to.clone()));
                field.ref_id = entity_ids.get(to).cloned();
            }
        }
    }
}

/// One `events { FROM: TO }` rename resolved to the declaring event's stable id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventIdRename {
    pub id: String,
    pub from: String,
    pub to: String,
}

/// An `events { FROM: TO }` map resolved once, at the scope it is declared,
/// to the stable ids of the events it renames.
#[derive(Debug, Clone, Default)]
pub struct EventScopeRenames {
    pub renames: Vec<EventIdRename>,
    to_by_id: crate::collections::IndexMap<String, String>,
    renamed_from: HashSet<String>,
}

/// Resolve `event_subs` against every trait of one scope (a single trait for a
/// trait-scope rename, every kept trait of an import for an orbital-scope one).
/// A FROM resolves to the id of each `state_machine.events[]` declaration keyed
/// FROM and of each `emits[]` entry named FROM that carries an id. A declaration
/// keyed FROM without an id is an unstamped program: a typed error.
pub fn resolve_event_scope_renames<'a>(
    traits: impl IntoIterator<Item = &'a TraitDefinition>,
    event_subs: &crate::collections::IndexMap<String, String>,
) -> Result<EventScopeRenames, InstantiateError> {
    let mut scope = EventScopeRenames::default();
    if event_subs.is_empty() {
        return Ok(scope);
    }
    for td in traits {
        for ev in td.state_machine.events.iter().flatten() {
            if let Some(to) = event_subs.get(&ev.key) {
                let id = ev.id.clone().ok_or_else(|| InstantiateError::UnknownEventRef {
                    trait_name: td.name.clone(),
                    event: ev.key.clone(),
                    site: "stateMachine.events[].id".to_string(),
                })?;
                scope.add(id, &ev.key, to);
            }
        }
        for emit in td.emits.iter().flatten() {
            if let (Some(to), Some(id)) = (event_subs.get(&emit.event), emit.event_id.as_ref()) {
                scope.add(id.clone(), &emit.event, to);
            }
        }
    }
    Ok(scope)
}

impl EventScopeRenames {
    fn add(&mut self, id: String, from: &str, to: &str) {
        if self.to_by_id.insert(id.clone(), to.to_string()).is_none() {
            self.renames.push(EventIdRename {
                id,
                from: from.to_string(),
                to: to.to_string(),
            });
        }
        self.renamed_from.insert(from.to_string());
    }

    fn to_for<T: AsRef<str>>(&self, id: Option<&T>) -> Option<&String> {
        id.and_then(|id| self.to_by_id.get(id.as_ref()))
    }
}

/// Apply a resolved event rename to one `TraitDefinition`. Every structured
/// reference (`state_machine.events[].id`, `transition.event_id`,
/// `emits[].event_id`, `listens[].event_id`, `listens[].triggers_id`) is
/// matched by id, never by its name string; ids are unchanged. A sourced
/// listen's `event` is renamed only when its source trait's name is in
/// `sourced_in_scope`. A transition, emit or trigger with no id whose name is a
/// renamed FROM is an unstamped program: a typed error, no name fallback; the
/// trait is untouched on error.
pub fn rewrite_trait_event_fields(
    trait_def: &mut TraitDefinition,
    scope: &EventScopeRenames,
    sourced_in_scope: Option<&HashSet<&str>>,
) -> Result<(), InstantiateError> {
    if scope.to_by_id.is_empty() {
        return Ok(());
    }
    let unresolved = |site: &str, event: &str| InstantiateError::UnknownEventRef {
        trait_name: trait_def.name.clone(),
        event: event.to_string(),
        site: site.to_string(),
    };
    let is_renamed_from = |name: &str| scope.renamed_from.contains(name);

    for t in trait_def.state_machine.transitions.iter() {
        if t.event_id.is_none() && is_renamed_from(&t.event) {
            return Err(unresolved("transitions[].eventId", &t.event));
        }
    }
    for emit in trait_def.emits.iter().flatten() {
        if emit.event_id.is_none() && is_renamed_from(&emit.event) {
            return Err(unresolved("emits[].eventId", &emit.event));
        }
    }
    for listen in trait_def.listens.iter().flatten() {
        if let (Some(triggers), None) = (listen.triggers.as_deref(), listen.triggers_id.as_ref()) {
            if is_renamed_from(triggers) {
                return Err(unresolved("listens[].triggersId", triggers));
            }
        }
    }

    trait_def.state_machine.edit(|machine| {
        if let Some(events) = machine.events.as_mut() {
            for ev in events.iter_mut() {
                if let Some(to) = scope.to_for(ev.id.as_ref()) {
                    ev.key = to.clone();
                }
            }
        }
        for transition in machine.transitions.iter_mut() {
            if let Some(to) = scope.to_for(transition.event_id.as_ref()) {
                transition.event = to.clone();
            }
        }
    });
    if let Some(emits) = trait_def.emits.as_mut() {
        emits.edit(|emits| {
            for emit in emits.iter_mut() {
                if let Some(to) = scope.to_for(emit.event_id.as_ref()) {
                    emit.event = to.clone();
                }
            }
        });
    }
    if let Some(listens) = trait_def.listens.as_mut() {
        listens.edit(|listens| {
            for listen in listens.iter_mut() {
                let event_in_scope = match listen.source.as_ref() {
                    Some(ListenSource::Trait { trait_name, .. })
                    | Some(ListenSource::Orbital { trait_name, .. }) => {
                        sourced_in_scope.is_some_and(|names| names.contains(trait_name.as_str()))
                    }
                    Some(ListenSource::Any) | None => true,
                };
                if event_in_scope {
                    if let Some(to) = scope.to_for(listen.event_id.as_ref()) {
                        if let Ok(to) = crate::schema::NonEmptyText::new(to.clone()) {
                            listen.event = to;
                        }
                    }
                }
                if let Some(to) = scope.to_for(listen.triggers_id.as_ref()) {
                    listen.triggers = crate::schema::NonEmptyText::new(to.clone()).ok().or(listen.triggers.take());
                }
            }
        });
    }
    Ok(())
}


/// Apply a `@trait.<from>` → `@trait.<to>` substitution map across every token
/// position a trait body carries: transition effects, tick effects, AND
/// config-field defaults (std-browse's `bodyContent`/`denseBodyContent` shape —
/// `apply_inline_config_defaults`/`rewrite_config_bindings` substitute defaults
/// into effect trees, so a rename that skips them leaves dangling tokens in the
/// default and in every substituted copy). Shared by the id-driven
/// normalization above and the name-driven uniquify rename in `inline/mod.rs`
/// (whose Reference-trait siblings carry no embed id to normalize by).
pub fn rewrite_trait_embed_tokens(
    td: &mut TraitDefinition,
    trait_subs: &crate::collections::IndexMap<String, String>,
) {
    let names_an_embed = |text: &str| {
        crate::schema::trait_ref_name(text).is_some_and(|name| trait_subs.contains_key(name))
    };
    td.state_machine.edit_if(
        |machine| {
            machine
                .transitions
                .iter()
                .filter_map(|t| t.effects.as_ref())
                .flatten()
                .any(|e| e.any_string(names_an_embed))
                .then_some(())
        },
        |machine, ()| {
            for transition in machine.transitions.iter_mut() {
                if let Some(effects) = transition.effects.as_mut() {
                    for effect in effects.iter_mut() {
                        rewrite_trait_embed_in_sexpr(effect, trait_subs);
                    }
                }
            }
        },
    );
    if let Some(ticks) = td.ticks.as_mut() {
        for tick in ticks.iter_mut() {
            for effect in tick.effects.iter_mut() {
                rewrite_trait_embed_in_sexpr(effect, trait_subs);
            }
        }
    }
    if let Some(config) = td.config.as_mut() {
        for cf in config.values_mut() {
            if let Some(default) = cf.default.as_mut() {
                rewrite_trait_embed_in_sexpr(default, trait_subs);
            }
        }
    }
}

/// Rewrite `@trait.<from>` embed roots to `@trait.<to>` in an S-expression tree.
/// Boundary-checked (next char `.`/`[`/end) so `@trait.FooBar` is not matched by
/// a `Foo` sub.
/// `@trait.<X>` embeds inside config defaults (a composed trait's call-site
/// `config {}` override, e.g. an `AppLayout`'s `contentTrait`).
pub fn rewrite_config_embed_tokens(
    config: &mut crate::collections::IndexMap<String, ConfigField>,
    trait_subs: &crate::collections::IndexMap<String, String>,
) {
    for cf in config.values_mut() {
        if let Some(default) = cf.default.as_mut() {
            rewrite_trait_embed_in_sexpr(default, trait_subs);
        }
    }
}

fn rewrite_trait_embed_in_sexpr(expr: &mut SExpression, subs: &crate::collections::IndexMap<String, String>) {
    match expr {
        SExpression::String(s) => {
            if let Some(renamed) = crate::schema::trait_ref_parts(s).and_then(|(name, suffix)| subs.get(name).map(|to| format!("@trait.{to}{suffix}"))) {
                *s = renamed.into();
            }
        }
        SExpression::Array(items) => {
            for item in items.iter_mut() {
                rewrite_trait_embed_in_sexpr(item, subs);
            }
        }
        SExpression::Object(map) => {
            for v in map.values_mut() {
                rewrite_trait_embed_in_sexpr(v, subs);
            }
        }
        SExpression::Null | SExpression::Bool(_) | SExpression::Number(_) => {}
    }
}

pub fn rename_entities_in_trait(
    td: &mut TraitDefinition,
    entity_subs: &crate::collections::IndexMap<String, String>,
    entity_ids: &crate::collections::IndexMap<String, String>,
) {
    if entity_subs.is_empty() {
        return;
    }
    if let Some(le) = td.linked_entity.clone() {
        if let Some(to) = entity_subs.get(&le) {
            td.linked_entity = Some(to.clone());
            td.linked_entity_id = entity_ids.get(to).cloned();
        }
    }
    let no_events: crate::collections::IndexMap<String, String> = crate::collections::IndexMap::default();
    let live: crate::collections::IndexMap<String, String> =
        entity_subs.iter().filter(|(from, to)| from != to).map(|(f, t)| (f.clone(), t.clone())).collect();
    let names_a_live_sub = |text: &str| {
        live.contains_key(text)
            || text.strip_prefix('@').is_some_and(|rest| live.contains_key(&rest[..rest.find('.').unwrap_or(rest.len())]))
    };
    if !live.is_empty() && any_trait_expression(td, |e| e.any_string(names_a_live_sub)) {
        td.state_machine.edit(|machine| {
            for p in machine.propositions_mut() {
                rewrite_identifiers(p, entity_subs, &no_events);
            }
            for t in machine.transitions.iter_mut() {
                if let Some(guard) = t.guard.as_mut() {
                    rewrite_identifiers(guard, entity_subs, &no_events);
                }
                if let Some(effects) = t.effects.as_mut() {
                    for e in effects.iter_mut() {
                        rewrite_identifiers(e, entity_subs, &no_events);
                    }
                }
            }
        });
    }
    if let Some(ticks) = td.ticks.as_mut() {
        for tick in ticks.iter_mut() {
            if let Some(guard) = tick.guard.as_mut() {
                rewrite_identifiers(guard, entity_subs, &no_events);
            }
            for e in tick.effects.iter_mut() {
                rewrite_identifiers(e, entity_subs, &no_events);
            }
        }
    }
    rewrite_payload_entity_refs(td, entity_subs);
    rewrite_entity_ref_ids(td, entity_subs, entity_ids);
    // G2 (`docs/Almadar_Compiler_Gaps.md` §82): a config knob declared
    // `: entity` (`std-calendar-sync`'s `targetEntity`) holds an entity-name
    // VALUE, not a token the identifier walk above reaches.
    rewrite_entity_typed_config_values(td, entity_subs, entity_ids);
}

/// Rewrite every config default in `cfg` through the field-rename map — the
/// two-rewriter pair (`rewrite_entity_field_paths` +
/// `rewrite_bare_field_name_config_default`) `rewrite_entity_fields_in_trait`
/// applies to a trait's OWN declared config. Factored out so the SAME pass
/// can ALSO run a second time, AFTER the per-trait loop's config-forward
/// steps resolve a knob's `@config.<parent>` reference into a literal value
/// (§6 of that loop, three call sites: embedder rung, multi-hop fallback,
/// no-embedder fallback) — those steps read from `parent_configs`, a
/// snapshot taken BEFORE this loop's own field rewrite ran (comment above
/// `parent_configs`'s declaration), so a forward can hand a trait a
/// brand-new literal that still names the PRE-rename field, invisible to
/// this trait's OWN earlier rewrite pass (G3, `docs/
/// Almadar_Compiler_Gaps.md` §82: a JSX-hoisted `InlineTableViewRender6`'s
/// `columns: @config.columns` forward pulled in `[{field: hourlyRate, key:
/// hourlyRate, …}]` from its embedder's declared default, verbatim,
/// AFTER `InlineTableViewRender6` itself had already been field-rewritten —
/// field renames). Idempotent — re-running it on already-correct config is
/// a no-op — so calling it twice in the loop is safe.
pub fn rewrite_entity_fields_in_config(
    cfg: &mut crate::collections::IndexMap<String, ConfigField>,
    field_subs: &crate::collections::IndexMap<String, String>,
) {
    if field_subs.is_empty() {
        return;
    }
    for f in cfg.values_mut() {
        if let Some(default) = f.default.as_mut() {
            rewrite_entity_field_paths(default, field_subs);
            // G3: the knob's OWN default value IS the field-name reference
            // for a `string`/`[string]`-shaped knob (`searchField`/
            // `formFields`-style) — see the function doc for why this
            // dispatches on VALUE SHAPE, not the (post-override-fold, often
            // `"unknown"`) declared type.
            rewrite_bare_field_name_config_default(default, field_subs);
        }
    }
}

/// Apply an `OrbitalRefObject.fields` rename (`{ up: local }`) to every
/// `@entity.<field>` token a trait carries: transition guards/effects, tick
/// guards/effects, listen guards/payloadMapping, and config-field defaults —
/// matches the JS twin's `rewriteEntityFieldsInTrait` scope, plus the
/// `entity_contract.requires`/`provides` rewrite `apply_overrides_to_trait`
/// already does for the ordinary trait-ref `fields {}` surface (kept for
/// parity with that call site; not present in the JS twin, which has no
/// `entity_contract` concept).
pub fn rewrite_entity_fields_in_trait(td: &mut TraitDefinition, field_subs: &crate::collections::IndexMap<String, String>) {
    if field_subs.is_empty() {
        return;
    }
    for p in td.propositions_mut() {
        rewrite_entity_field_paths(p, field_subs);
    }
    for t in td.state_machine.transitions.iter_mut() {
        if let Some(guard) = t.guard.as_mut() {
            rewrite_entity_field_paths(guard, field_subs);
        }
        if let Some(effects) = t.effects.as_mut() {
            for e in effects.iter_mut() {
                rewrite_entity_field_paths(e, field_subs);
            }
        }
    }
    if let Some(ticks) = td.ticks.as_mut() {
        for tick in ticks.iter_mut() {
            if let Some(guard) = tick.guard.as_mut() {
                rewrite_entity_field_paths(guard, field_subs);
            }
            for e in tick.effects.iter_mut() {
                rewrite_entity_field_paths(e, field_subs);
            }
        }
    }
    if let Some(listens) = td.listens.as_mut() {
        for l in listens.iter_mut() {
            if let Some(guard) = l.guard.as_mut() {
                rewrite_entity_field_paths(guard, field_subs);
            }
            if let Some(pm) = l.payload_mapping.as_mut() {
                for v in pm.values_mut() {
                    rewrite_entity_field_paths(v, field_subs);
                }
            }
        }
    }
    if let Some(cfg) = td.config.as_mut() {
        rewrite_entity_fields_in_config(cfg, field_subs);
    }
    if let Some(contract) = td.entity_contract.as_mut() {
        for f in contract.requires.iter_mut() {
            if let Some(to) = field_subs.get(f) {
                *f = to.clone();
            }
        }
        for f in contract.provides.iter_mut() {
            if let Some(to) = field_subs.get(f) {
                *f = to.clone();
            }
        }
    }
}

/// Stage B `roles {}`: rewrite role literals across an entity's four access
/// policies — the same four `rewrite_entity_fields_in_entity` covers, just
/// for role-literal comparisons instead of `@entity.<field>` reads. Applied
/// to the primary entity, every auxiliary entity, and (via
/// `rewrite_role_literals_in_trait`) a trait's `source_entity_definition`
/// copy.
pub fn rewrite_role_literals_in_entity(
    entity: &mut EntityDefinition,
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
    roles: &crate::collections::IndexMap<String, Vec<String>>,
) {
    if roles.is_empty() {
        return;
    }
    if let Some(p) = entity.read_policy.as_mut() {
        rewrite_role_literals(p, role_fields, roles);
    }
    if let Some(p) = entity.create_policy.as_mut() {
        rewrite_role_literals(p, role_fields, roles);
    }
    if let Some(p) = entity.update_policy.as_mut() {
        rewrite_role_literals(p, role_fields, roles);
    }
    if let Some(p) = entity.delete_policy.as_mut() {
        rewrite_role_literals(p, role_fields, roles);
    }
}

/// Stage B `roles {}`: rewrite role literals across a trait's whole
/// guard/effect surface — transition + tick guards/effects, listen
/// guard/payloadMapping, config-field defaults, and (recursively)
/// `source_entity_definition`'s own four access policies. Same scope
/// `rewrite_entity_fields_in_trait` covers for the `fields {}` surface.
pub fn rewrite_role_literals_in_trait(
    td: &mut TraitDefinition,
    role_fields: &crate::collections::IndexMap<String, Vec<String>>,
    roles: &crate::collections::IndexMap<String, Vec<String>>,
) {
    if roles.is_empty() {
        return;
    }
    for p in td.propositions_mut() {
        rewrite_role_literals(p, role_fields, roles);
    }
    for t in td.state_machine.transitions.iter_mut() {
        if let Some(guard) = t.guard.as_mut() {
            rewrite_role_literals(guard, role_fields, roles);
        }
        if let Some(effects) = t.effects.as_mut() {
            for e in effects.iter_mut() {
                rewrite_role_literals(e, role_fields, roles);
            }
        }
    }
    if let Some(ticks) = td.ticks.as_mut() {
        for tick in ticks.iter_mut() {
            if let Some(guard) = tick.guard.as_mut() {
                rewrite_role_literals(guard, role_fields, roles);
            }
            for e in tick.effects.iter_mut() {
                rewrite_role_literals(e, role_fields, roles);
            }
        }
    }
    if let Some(listens) = td.listens.as_mut() {
        for l in listens.iter_mut() {
            if let Some(guard) = l.guard.as_mut() {
                rewrite_role_literals(guard, role_fields, roles);
            }
            if let Some(pm) = l.payload_mapping.as_mut() {
                for v in pm.values_mut() {
                    rewrite_role_literals(v, role_fields, roles);
                }
            }
        }
    }
    if let Some(cfg) = td.config.as_mut() {
        for f in cfg.values_mut() {
            if let Some(default) = f.default.as_mut() {
                rewrite_role_literals(default, role_fields, roles);
            }
        }
    }
    if let Some(src) = td.source_entity_definition.as_mut() {
        rewrite_role_literals_in_entity(Arc::make_mut(src), role_fields, roles);
    }
}

/// Apply an `OrbitalRefObject.events` rename (`{ UP: LOCAL }`) to every
/// event-bearing position a trait carries: `(emit …)` effect forms and
/// event-valued render-ui props (via `rewrite_identifiers`'s `event_subs`
/// arm), the structured event-key fields (`stateMachine.events[*].key`,
/// `transitions[*].event`, `emits[*].event`, `listens[*].event/triggers` —
/// via `rewrite_trait_event_fields`), a declared config knob typed `event`
/// whose literal default names a renamed event (the JS twin's
/// `renameEventsInDeclaredConfig` main branch — its struct-member/array form
/// is not replicated here, a documented gap since no W3-R test exercises it),
/// and (G3, `docs/Almadar_Compiler_Gaps.md` §82) a SOURCED listen's `event`
/// field (the upstream key a cross-trait/cross-orbital `listens` reads,
/// distinct from `triggers`, the LOCAL key it fires) when the source trait
/// is itself one of THIS import's kept traits — `event_subs` is scoped to
/// one orbital reference, so within it every trait shares the SAME renamed
/// vocabulary, unlike the ordinary (non-import) trait-ref path's
/// `rewrite_trait_event_fields`, which deliberately leaves a sourced
/// listen's `event` alone because there the source trait's rename is an
/// INDEPENDENT call site's own `events {}` (reconciled instead via
/// `event_renames_by_trait` in `inline_traits`). `kept_final_names` is
/// `subs`'s value set (every kept trait's post-prefix name) — a listen
/// sourced from a SIBLING trait (Stage B, never prefixed, never subject to
/// this rename) is correctly excluded since its name can never collide with
/// a `{local_name}{upstream_name}` value.
pub fn rename_events_in_trait(
    td: &mut TraitDefinition,
    event_subs: &crate::collections::IndexMap<String, String>,
    subs: &crate::collections::IndexMap<String, String>,
    event_scope: &EventScopeRenames,
) -> Result<(), InstantiateError> {
    if event_subs.is_empty() {
        return Ok(());
    }
    {
        let kept_final_names: HashSet<&str> = subs.values().map(String::as_str).collect();
        map_config_event_addresses(td, &mut |event, source| {
            let trait_name = match source {
                ListenSource::Trait { trait_name, .. }
                | ListenSource::Orbital { trait_name, .. } => trait_name,
                ListenSource::Any => return None,
            };
            if !kept_final_names.contains(trait_name.as_str()) {
                return None;
            }
            event_subs.get(event).map(|to| (to.clone(), source.clone()))
        });
    }
    let no_entities: crate::collections::IndexMap<String, String> = crate::collections::IndexMap::default();
    for p in td.propositions_mut() {
        rewrite_identifiers(p, &no_entities, event_subs);
    }
    for t in td.state_machine.transitions.iter_mut() {
        if let Some(guard) = t.guard.as_mut() {
            rewrite_identifiers(guard, &no_entities, event_subs);
        }
        if let Some(effects) = t.effects.as_mut() {
            for e in effects.iter_mut() {
                rewrite_identifiers(e, &no_entities, event_subs);
            }
        }
    }
    if let Some(ticks) = td.ticks.as_mut() {
        for tick in ticks.iter_mut() {
            if let Some(guard) = tick.guard.as_mut() {
                rewrite_identifiers(guard, &no_entities, event_subs);
            }
            for e in tick.effects.iter_mut() {
                rewrite_identifiers(e, &no_entities, event_subs);
            }
        }
    }
    let kept_final_names: HashSet<&str> = subs.values().map(String::as_str).collect();
    rewrite_trait_event_fields(td, event_scope, Some(&kept_final_names))?;
    if let Some(cfg) = td.config.as_mut() {
        for f in cfg.values_mut() {
            if f.field_type == "event" {
                if let Some(SExpression::String(s)) = f.default.as_ref() {
                    if let Some(to) = event_subs.get(s.as_str()) {
                        f.default = Some(SExpression::string(to.clone()));
                    }
                }
            }
            // (f): the STRUCT-MEMBER twin of the scalar fold above — a knob
            // declared `[RecordAction]` whose element schema types a member
            // `event` holds event-name REFERENCES too. Exact port of
            // `trait.rs:404-445`'s member-fold, reused (not copied) via the
            // shared `fold_event_typed_members`.
            if f.items.is_some() {
                if let Some(default) = f.default.as_mut() {
                    fold_event_typed_members(default, f.items.as_deref(), event_subs);
                }
            }
        }
    }
    Ok(())
}

/// Segments of a URL path, ignoring empty leading/trailing slashes.
fn navigate_path_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// The prefix a `str/concat`-built navigate target can be compared against: a
/// page path with its trailing `:param` segment stripped. Only a TRAILING
/// param segment yields a prefix; a mid-path param has none. Mirrors
/// `navigateParamStrippedPrefix` (`reference-resolver.ts:1564`).
fn navigate_param_stripped_prefix(path: &str) -> Option<String> {
    let segments = navigate_path_segments(path);
    let last = segments.last()?;
    if !last.starts_with(':') {
        return None;
    }
    Some(format!("/{}/", segments[..segments.len() - 1].join("/")))
}

/// The local prefix a `str/concat`-built navigate target's literal head
/// rewrites to, given the upstream→local page-path map. Mirrors
/// `rewriteConcatPrefix` (`reference-resolver.ts:1578`).
fn rewrite_concat_prefix(
    literal_prefix: &str,
    path_map: &crate::collections::IndexMap<String, String>,
) -> Option<String> {
    let normalized = if literal_prefix.ends_with('/') {
        literal_prefix.to_string()
    } else {
        format!("{literal_prefix}/")
    };
    for (upstream_path, final_path) in path_map {
        let Some(stripped) = navigate_param_stripped_prefix(upstream_path) else {
            continue;
        };
        if stripped != normalized {
            continue;
        }
        if let Some(final_stripped) = navigate_param_stripped_prefix(final_path) {
            return Some(final_stripped);
        }
    }
    None
}

/// Rewrite `(navigate "<upstream>")` literals — all three arities
/// (`(navigate path)`, `(navigate path payload)`, `(navigate path payload
/// crumb)`) — plus the `(navigate (str/concat "<prefix>" …) …)` form, against
/// an upstream→local page-path map. New: no existing Rust helper rewrites
/// navigate targets (the JS twin's `rewriteNavigateTargets`,
/// `reference-resolver.ts:1595`, is the only prior implementation — ported
/// here node-shape-for-node-shape since the compiled path had none yet).
fn rewrite_navigate_targets(expr: &mut SExpression, path_map: &crate::collections::IndexMap<String, String>) {
    let SExpression::Array(items) = expr else {
        if let SExpression::Object(map) = expr {
            for v in map.values_mut() {
                rewrite_navigate_targets(v, path_map);
            }
        }
        return;
    };
    let is_navigate = items.len() >= 2
        && matches!(items.first(), Some(SExpression::String(op)) if op == "navigate");
    if is_navigate {
        if let SExpression::String(target) = &items[1] {
            if let Some(to) = path_map.get(target.as_str()) {
                items[1] = SExpression::string(to.clone());
                for item in items.iter_mut().skip(2) {
                    rewrite_navigate_targets(item, path_map);
                }
                return;
            }
        }
        let concat_prefix = match &items[1] {
            SExpression::Array(concat) if concat.len() >= 2 => match (&concat[0], &concat[1]) {
                (SExpression::String(cop), SExpression::String(prefix))
                    if cop == "str/concat" && prefix.starts_with('/') =>
                {
                    Some(prefix.clone())
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(prefix) = concat_prefix {
            if let Some(rewritten) = rewrite_concat_prefix(&prefix, path_map) {
                if let SExpression::Array(concat) = &mut items[1] {
                    concat[1] = SExpression::string(rewritten);
                }
            }
            for item in items.iter_mut().skip(2) {
                rewrite_navigate_targets(item, path_map);
            }
            return;
        }
    }
    for item in items.iter_mut() {
        rewrite_navigate_targets(item, path_map);
    }
}

/// Apply {@link rewrite_navigate_targets} across a trait's whole effect
/// surface — transitions and ticks only; `navigate` is an effect, never a
/// guard.
pub fn rewrite_trait_navigate_targets(td: &mut TraitDefinition, path_map: &crate::collections::IndexMap<String, String>) {
    if path_map.is_empty() {
        return;
    }
    td.state_machine.edit(|machine| {
        for t in machine.transitions.iter_mut() {
            if let Some(effects) = t.effects.as_mut() {
                for e in effects.iter_mut() {
                    rewrite_navigate_targets(e, path_map);
                }
            }
        }
    });
    if let Some(ticks) = td.ticks.as_mut() {
        for tick in ticks.iter_mut() {
            for e in tick.effects.iter_mut() {
                rewrite_navigate_targets(e, path_map);
            }
        }
    }
}

/// Rewritten text per recorded declaration text (`None`: left unchanged), valid for one fixed rewrite closure.
pub type RecordedShapeMemo = HashMap<String, Option<String>>;

pub fn declares_a_shape(expr: &SExpression) -> bool {
    expr.any_string(|text| text == "let")
}

pub fn rewrite_recorded_shapes(
    expr: &mut SExpression,
    memo: &mut RecordedShapeMemo,
    rewrite: &mut impl FnMut(&mut crate::ir::types::DeclaredShape) -> bool,
) -> bool {
    use crate::schema::RewriteVisit;
    let mut changed = false;
    let output: Result<_, std::convert::Infallible> = expr.try_rewrite(
        |node| {
            Ok(if matches!(node.operator(), Some("quote" | "quasiquote")) {
                RewriteVisit::Keep
            } else {
                RewriteVisit::Descend
            })
        },
        |mut node| {
            if let SExpression::Array(items) = &mut node {
                if items.first().and_then(SExpression::as_str) == Some("let") {
                    if let Some(SExpression::Array(bindings)) = items.get_mut(1) {
                        for binding in bindings {
                            let SExpression::Array(parts) = binding else {
                                continue;
                            };
                            if let [_, _, SExpression::String(declaration)] = parts.as_mut_slice() {
                                let outcome = memo.entry(declaration.to_string()).or_insert_with(|| {
                                    let mut shape =
                                        crate::ir::types::DeclaredShape::parse(declaration)?;
                                    rewrite(&mut shape).then(|| {
                                        serde_json::to_string(&shape).expect("declared shape serializes")
                                    })
                                });
                                if let Some(text) = outcome {
                                    *declaration = text.as_str().into();
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
            Ok(node)
        },
    );
    match output {
        Ok(output) => *expr = output,
        Err(never) => match never {},
    }
    changed
}

pub fn entity_text(name: &str) -> Option<crate::schema::NonEmptyText> {
    crate::schema::NonEmptyText::new(name.to_string()).ok()
}

type TextMap = Option<crate::collections::IndexMap<crate::schema::NonEmptyText, crate::schema::NonEmptyText>>;

fn live_renames(map: &TextMap) -> crate::collections::IndexMap<String, String> {
    map.iter()
        .flatten()
        .filter(|(from, to)| from.as_str() != to.as_str())
        .map(|(from, to)| (from.to_string(), to.to_string()))
        .collect()
}

fn changes_nothing(body: &TraitDefinition, binding: &crate::schema::TraitBinding) -> bool {
    binding.name.as_ref().is_none_or(|name| *name == body.name)
        && binding.id.as_ref().is_none_or(|id| body.id.as_ref() == Some(id))
        && binding.linked_entity.as_ref().is_none_or(|e| body.linked_entity.as_ref() == Some(e))
        && binding.linked_entity_id.as_ref().is_none_or(|id| body.linked_entity_id.as_ref() == Some(id))
        && binding.config.as_ref().is_none_or(|config| config.is_empty())
        && live_renames(&binding.entities).is_empty()
        && live_renames(&binding.events).is_empty()
        && live_renames(&binding.fields).is_empty()
        && live_renames(&binding.trait_refs).is_empty()
        && live_renames(&binding.page_paths).is_empty()
        && binding.roles.as_ref().is_none_or(|roles| roles.is_empty())
        && binding.listens.is_none()
        && binding.emits_scope.is_none()
        && binding.source_behavior.is_none()
        && live_renames(&binding.event_id_renames).is_empty()
        && binding.event_names.as_ref().is_none_or(|names| names.is_empty())
        && binding.dispatch.is_none_or(|mode| body.dispatch == Some(mode))
}

/// A slot that holds an event id: a plain string or a non-empty text.
pub trait IdSlot: Sized {
    fn id(&self) -> &str;
    fn make(text: &str) -> Option<Self>;
}

impl IdSlot for String {
    fn id(&self) -> &str {
        self
    }
    fn make(text: &str) -> Option<Self> {
        Some(text.to_string())
    }
}

impl IdSlot for crate::schema::NonEmptyText {
    fn id(&self) -> &str {
        self.as_str()
    }
    fn make(text: &str) -> Option<Self> {
        Self::new(text.to_string()).ok()
    }
}

fn swap_id<T: IdSlot>(slot: &mut Option<T>, to: &dyn Fn(&str) -> Option<String>) {
    if let Some(new) = slot.as_ref().and_then(|id| to(id.id())).and_then(|new| T::make(&new)) {
        *slot = Some(new);
    }
}

/// Replace every event id the trait holds for which `to` answers a new id: the event list, each transition, each
/// emit, each listen's `eventId` and `triggersId`, and each config knob's `refId`. The one owner of those positions.
pub fn swap_event_ids(td: &mut TraitDefinition, to: &dyn Fn(&str) -> Option<String>) {
    td.state_machine.edit(|machine| {
        for ev in machine.events.iter_mut().flatten() {
            swap_id(&mut ev.id, to);
        }
        for t in machine.transitions.iter_mut() {
            swap_id(&mut t.event_id, to);
        }
    });
    if let Some(emits) = td.emits.as_mut() {
        emits.edit(|emits| {
            for e in emits.iter_mut() {
                swap_id(&mut e.event_id, to);
            }
        });
    }
    if let Some(listens) = td.listens.as_mut() {
        listens.edit(|listens| {
            for l in listens.iter_mut() {
                swap_id(&mut l.event_id, to);
                swap_id(&mut l.triggers_id, to);
            }
        });
    }
    for cf in td.config.iter_mut().flat_map(|c| c.values_mut()) {
        swap_id(&mut cf.ref_id, to);
    }
}

/// The trait a use of `body` stands for: the body copied once and rewritten by the use's binding. A binding that
/// changes nothing answers the body itself.
pub fn instantiate(
    body: &Arc<TraitDefinition>,
    binding: &crate::schema::TraitBinding,
) -> Result<Arc<TraitDefinition>, InstantiateError> {
    if changes_nothing(body, binding) {
        return Ok(Arc::clone(body));
    }
    let mut td = (**body).clone();
    let original_name = td.name.clone();
    if let Some(name) = &binding.name {
        td.name = name.clone();
    }
    if let Some(id) = &binding.id {
        td.id = Some(id.clone());
    }
    let renamed = td.name != original_name;
    if renamed {
        let new_name = td.name.clone();
        map_config_event_addresses(&mut td, &mut |event, source| {
            let ListenSource::Trait { trait_name, .. } = source else {
                return None;
            };
            if *trait_name != original_name {
                return None;
            }
            Some((event.to_string(), ListenSource::Trait { trait_name: new_name.clone(), trait_id: None }))
        });
    }

    let trait_refs = live_renames(&binding.trait_refs);
    if !trait_refs.is_empty() {
        rewrite_trait_embed_tokens(&mut td, &trait_refs);
    }

    let mut entity_subs = live_renames(&binding.entities);
    if let (Some(to), Some(from)) = (&binding.linked_entity, &td.linked_entity) {
        if to != from {
            entity_subs.insert(from.clone(), to.clone());
        }
    }
    let mut entity_ids = live_renames(&binding.entity_ids);
    if let (Some(name), Some(id)) = (&binding.linked_entity, &binding.linked_entity_id) {
        entity_ids.insert(name.clone(), id.clone());
    }
    rename_entities_in_trait(&mut td, &entity_subs, &entity_ids);
    if let Some(entity) = &binding.linked_entity {
        td.linked_entity = Some(entity.clone());
        td.linked_entity_id = binding.linked_entity_id.clone().or_else(|| entity_ids.get(entity).cloned());
    } else if binding.linked_entity_id.is_some() {
        td.linked_entity_id = binding.linked_entity_id.clone();
    }

    if let Some(roles) = &binding.roles {
        let role_fields = binding.role_fields.clone().unwrap_or_default();
        rewrite_role_literals_in_trait(&mut td, &role_fields, roles);
    }

    let field_subs = live_renames(&binding.fields);
    if !field_subs.is_empty() {
        rewrite_entity_fields_in_trait(&mut td, &field_subs);
        if let Some(bound) = td.linked_entity.clone() {
            td.state_machine.edit(|machine| {
                for transition in machine.transitions.iter_mut() {
                    for effect in transition.effects.iter_mut().flatten() {
                        rewrite_persist_data_keys(effect, &field_subs, &bound);
                    }
                }
            });
            for tick in td.ticks.iter_mut().flatten() {
                for effect in tick.effects.iter_mut() {
                    rewrite_persist_data_keys(effect, &field_subs, &bound);
                }
            }
        }
    }

    let page_paths = live_renames(&binding.page_paths);
    if !page_paths.is_empty() {
        rewrite_trait_navigate_targets(&mut td, &page_paths);
    }

    if let Some(config) = &binding.config {
        if let Some(declared) = td.config.as_mut() {
            for (knob, call_site) in config {
                let Some(field) = declared.get_mut(knob) else {
                    continue;
                };
                crate::schema::override_fold::fold_call_site_knob(field, call_site);
            }
        }
        for (knob, call_site) in config {
            let declared = td.config.as_ref().is_some_and(|m| m.contains_key(knob));
            if !declared && call_site.is_declaration_form() {
                td.config.get_or_insert_with(Default::default).insert(knob.clone(), call_site.clone());
            }
        }
    }

    let event_subs = live_renames(&binding.events);
    if !event_subs.is_empty() {
        if let Some(ids) = &binding.event_ids {
            td.state_machine.edit_if(
                |machine| {
                    machine
                        .events
                        .iter()
                        .flatten()
                        .any(|event| event.id.is_none() && ids.contains_key(event.key.as_str()))
                        .then_some(())
                },
                |machine, ()| {
                    for event in machine.events.iter_mut().flatten() {
                        if event.id.is_none() {
                            event.id = ids.get(event.key.as_str()).map(|id| id.to_string());
                        }
                    }
                },
            );
        }
        let scope = resolve_event_scope_renames([&td], &event_subs)?;
        let mut subs: crate::collections::IndexMap<String, String> = crate::collections::IndexMap::default();
        if renamed {
            subs.insert(original_name, td.name.clone());
        }
        rename_events_in_trait(&mut td, &event_subs, &subs, &scope)?;
    }

    crate::schema::override_fold::apply_post_subst_overrides(
        &mut td,
        binding.listens.as_ref(),
        binding.emits_scope.as_ref(),
    )?;
    td.dispatch = binding.dispatch.or(td.dispatch);
    if let Some(names) = binding.event_names.as_ref().filter(|names| !names.is_empty()) {
        td.state_machine.edit(|machine| {
            for event in machine.events.iter_mut().flatten() {
                if let Some(name) = names.get(event.key.as_str()) {
                    event.name = name.clone();
                }
            }
        });
    }
    if let Some(source) = &binding.source_behavior {
        td.source_behavior = Some(source.clone());
    }
    let id_renames = live_renames(&binding.event_id_renames);
    if !id_renames.is_empty() {
        swap_event_ids(&mut td, &|id| id_renames.get(id).cloned());
    }
    Ok(Arc::new(td))
}

fn differs<T: serde::Serialize>(a: &T, b: &T) -> bool {
    serde_json::to_value(a).ok() != serde_json::to_value(b).ok()
}

fn text(value: &str) -> Option<crate::schema::NonEmptyText> {
    crate::schema::NonEmptyText::new(value.to_string()).ok()
}

/// The binding that turns `body` into `linked` when the two differ only in name, id, entity, event keys and ids,
/// config values and provenance; `None` when they differ in shape (event count, or a knob the use dropped).
pub fn bind_by_diff(body: &TraitDefinition, linked: &TraitDefinition) -> Option<crate::schema::TraitBinding> {
    let body_events = body.state_machine.events.as_deref().unwrap_or_default();
    let linked_events = linked.state_machine.events.as_deref().unwrap_or_default();
    if body_events.len() != linked_events.len() {
        return None;
    }
    let mut binding = crate::schema::TraitBinding::default();
    if linked.name != body.name {
        binding.name = Some(linked.name.clone());
    }
    if linked.id != body.id {
        binding.id = linked.id.clone();
    }
    if linked.linked_entity != body.linked_entity {
        binding.linked_entity = linked.linked_entity.clone();
    }
    if linked.linked_entity_id != body.linked_entity_id {
        binding.linked_entity_id = linked.linked_entity_id.clone();
    }
    let mut events = crate::collections::IndexMap::default();
    let mut names = crate::collections::IndexMap::default();
    let mut id_renames = crate::collections::IndexMap::default();
    for (from, to) in body_events.iter().zip(linked_events) {
        if from.name != to.name {
            names.insert(text(to.key.as_str())?, to.name.clone());
        }
        if from.key != to.key {
            events.insert(text(from.key.as_str())?, text(to.key.as_str())?);
        }
        if from.id != to.id {
            id_renames.insert(text(from.id.as_deref()?)?, text(to.id.as_deref()?)?);
        }
    }
    if !events.is_empty() {
        binding.events = Some(events);
    }
    if !id_renames.is_empty() {
        binding.event_id_renames = Some(id_renames);
    }
    if !names.is_empty() {
        binding.event_names = Some(names);
    }
    let body_config = body.config.as_ref();
    let linked_config = linked.config.as_ref();
    if body_config.is_some_and(|config| config.keys().any(|key| !linked_config.is_some_and(|l| l.contains_key(key)))) {
        return None;
    }
    let mut config = crate::collections::IndexMap::default();
    for (key, field) in linked_config.into_iter().flatten() {
        if body_config.and_then(|b| b.get(key)).is_none_or(|declared| differs(declared, field)) {
            config.insert(key.clone(), field.clone());
        }
    }
    if !config.is_empty() {
        binding.config = Some(config);
    }
    if differs(&body.source_behavior, &linked.source_behavior) {
        binding.source_behavior = linked.source_behavior.clone();
    }
    Some(binding)
}

/// What `share_uses` did to a program's trait uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareCount {
    pub shared: usize,
    pub kept_inline: usize,
}

/// Turn the uses of one trait declaration (the traits that carry one `sourceDeclaration`, at least two of them) into
/// `Bound` uses of one shared body when a binding reproduces each use exactly; a use it cannot reproduce stays inline.
pub fn share_uses(schema: &mut crate::schema::OrbitalSchema) -> Result<ShareCount, InstantiateError> {
    use crate::schema::TraitReference;
    let declaration = |td: &TraitDefinition| td.source_declaration.as_ref().map(|d| (d.trait_id.clone(), d.fingerprint.clone()));
    let mut uses: HashMap<(String, String), usize> = HashMap::new();
    for reference in schema.orbitals.iter().flat_map(|o| &o.traits) {
        match reference {
            TraitReference::Inline(td) => {
                if let Some(key) = declaration(td) {
                    *uses.entry(key).or_default() += 1;
                }
            }
            TraitReference::Bound { .. } | TraitReference::Reference { .. } => {}
        }
    }
    // The shared body of a declaration is its first use, so what every use gained from the passes after the copy
    // (effect rows, stamps) is held once and the bindings hold only what differs between uses.
    let mut bodies: HashMap<(String, String), Arc<TraitDefinition>> = HashMap::new();
    let mut count = ShareCount { shared: 0, kept_inline: 0 };
    for orbital in &mut schema.orbitals {
        for reference in &mut orbital.traits {
            let TraitReference::Inline(td) = reference else {
                continue;
            };
            let Some(key) = declaration(td) else {
                continue;
            };
            if uses.get(&key).is_none_or(|n| *n < 2) {
                continue;
            }
            let body = Arc::clone(bodies.entry(key).or_insert_with(|| Arc::clone(td)));
            let bound = match bind_by_diff(&body, td) {
                Some(binding) if serde_json::to_value(&*instantiate(&body, &binding)?).ok() == serde_json::to_value(&**td).ok() => {
                    Some(binding)
                }
                _ => None,
            };
            match bound {
                Some(binding) => {
                    *reference = TraitReference::Bound { body, binding: Arc::new(binding) };
                    count.shared += 1;
                }
                None => count.kept_inline += 1,
            }
        }
    }
    tracing::info!(shared = count.shared, kept_inline = count.kept_inline, "share_uses");
    Ok(count)
}

/// Run `edit` on one use's linked trait. An inline trait is edited in place; a bound use stays bound unless `edit`
/// changed what its binding makes, and then it becomes that changed trait, inline (materialize on change).
pub fn edit_linked(
    reference: &mut crate::schema::TraitReference,
    edit: impl FnOnce(&mut Arc<TraitDefinition>),
) -> Result<(), InstantiateError> {
    use crate::schema::TraitReference;
    match reference {
        TraitReference::Inline(td) => edit(td),
        TraitReference::Bound { body, binding } => {
            let linked = instantiate(body, binding)?;
            let mut edited = Arc::clone(&linked);
            edit(&mut edited);
            if !Arc::ptr_eq(&edited, &linked) {
                *reference = TraitReference::Inline(edited);
            }
        }
        TraitReference::Reference { .. } => {}
    }
    Ok(())
}

/// Run `edit` once per trait body of the program: each inline trait, and each distinct shared body however many uses
/// bind it, so a body-only pass keeps every use of one body pointing at the one edited body.
pub fn edit_bodies(schema: &mut crate::schema::OrbitalSchema, mut edit: impl FnMut(&mut Arc<TraitDefinition>)) {
    use crate::schema::TraitReference;
    // The original body is held beside its edit so its address is never reused while it keys the map.
    let mut edited: HashMap<*const TraitDefinition, (Arc<TraitDefinition>, Arc<TraitDefinition>)> = HashMap::new();
    for orbital in &mut schema.orbitals {
        for reference in &mut orbital.traits {
            match reference {
                TraitReference::Inline(td) => edit(td),
                TraitReference::Bound { body, .. } => {
                    let key = Arc::as_ptr(body);
                    let (_, next) = edited.entry(key).or_insert_with(|| {
                        let mut copy = Arc::clone(body);
                        edit(&mut copy);
                        (Arc::clone(body), copy)
                    });
                    *body = Arc::clone(next);
                }
                TraitReference::Reference { .. } => {}
            }
        }
    }
}

/// Turn every `Bound` trait of the program into the `Inline` trait its binding makes, then settle what depends on the
/// bodies as they now stand: unlinked traits bind their host's entity and embed ids follow the resolved embeds.
pub fn link(schema: &mut crate::schema::OrbitalSchema) -> Result<(), InstantiateError> {
    use crate::schema::TraitReference;
    let mut linked_any = false;
    for orbital in &mut schema.orbitals {
        for reference in &mut orbital.traits {
            let linked = match reference {
                TraitReference::Bound { body, binding } => Some(instantiate(body, binding)?),
                _ => None,
            };
            if let Some(td) = linked {
                *reference = TraitReference::Inline(td);
                linked_any = true;
            }
        }
    }
    schema.bind_unlinked_traits_to_host_entity()?;
    if linked_any {
        crate::stamp::refresh_trait_embed_ids(schema)?;
    }
    Ok(())
}

#[cfg(test)]
mod conditional_event_list_tests {
    use super::*;

    fn descriptor(event: &str) -> SExpression {
        let mut dm = crate::schema::SObject::new();
        dm.insert(
            "name".into(),
            SExpression::String(("Edit".to_string()).into()),
        );
        dm.insert(
            "event".into(),
            SExpression::String(event.to_string().into()),
        );
        SExpression::object(dm)
    }

    fn data_list_with_item_actions(item_actions: SExpression) -> SExpression {
        let mut node = crate::schema::SObject::new();
        node.insert(
            "type".into(),
            SExpression::String(("data-list".to_string()).into()),
        );
        node.insert("itemActions".into(), item_actions);
        SExpression::object(node)
    }

    /// A call-site `events { EDIT_ITEM: EditRow }` rename must reach the
    /// descriptor's `event` field inside BOTH branches of a conditional
    /// (`if`-wrapped) `itemActions` config — not just a literal list.
    #[test]
    fn rename_reaches_descriptors_in_both_conditional_branches() {
        let item_actions = SExpression::Array(vec![
            SExpression::String(("if".to_string()).into()),
            SExpression::String(("@user.role".to_string()).into()),
            SExpression::Array(vec![descriptor("EDIT_ITEM")].into()),
            SExpression::Array(vec![descriptor("VIEW_ITEM")].into()),
        ].into());
        let mut expr = data_list_with_item_actions(item_actions);

        let entity_subs = crate::collections::IndexMap::default();
        let mut event_subs = crate::collections::IndexMap::default();
        event_subs.insert("EDIT_ITEM".to_string(), "EditRow".to_string());
        event_subs.insert("VIEW_ITEM".to_string(), "ViewRow".to_string());
        rewrite_identifiers(&mut expr, &entity_subs, &event_subs);

        let SExpression::Object(node) = &expr else {
            panic!("expected object");
        };
        let SExpression::Array(cond) = &node["itemActions"] else {
            panic!("expected the conditional array to survive the rewrite intact");
        };
        assert_eq!(cond[0], SExpression::String(("if".to_string()).into()));
        let then_event = match &cond[2] {
            SExpression::Array(items) => match &items[0] {
                SExpression::Object(dm) => dm.get("event").cloned(),
                _ => None,
            },
            _ => None,
        };
        let else_event = match &cond[3] {
            SExpression::Array(items) => match &items[0] {
                SExpression::Object(dm) => dm.get("event").cloned(),
                _ => None,
            },
            _ => None,
        };
        assert_eq!(
            then_event,
            Some(SExpression::String(("EditRow".to_string()).into()))
        );
        assert_eq!(
            else_event,
            Some(SExpression::String(("ViewRow".to_string()).into()))
        );
    }

    /// Literal (non-conditional) `itemActions` rename is unaffected — the
    /// conditional-aware walk must be byte-identical to the old direct-array
    /// path for the common case.
    #[test]
    fn rename_still_reaches_literal_item_actions_list() {
        let item_actions = SExpression::Array(vec![descriptor("EDIT_ITEM")].into());
        let mut expr = data_list_with_item_actions(item_actions);

        let entity_subs = crate::collections::IndexMap::default();
        let mut event_subs = crate::collections::IndexMap::default();
        event_subs.insert("EDIT_ITEM".to_string(), "EditRow".to_string());
        rewrite_identifiers(&mut expr, &entity_subs, &event_subs);

        let SExpression::Object(node) = &expr else {
            panic!("expected object");
        };
        let SExpression::Array(items) = &node["itemActions"] else {
            panic!("expected array");
        };
        let SExpression::Object(dm) = &items[0] else {
            panic!("expected descriptor object");
        };
        assert_eq!(
            dm["event"],
            SExpression::String(("EditRow".to_string()).into())
        );
    }
}

#[cfg(test)]
mod role_literal_tests {
    use crate::json_value::{from_json_value};
    use super::*;
    use serde_json::json;

    fn role_fields() -> crate::collections::IndexMap<String, Vec<String>> {
        <crate::collections::IndexMap<_, _>>::from_iter([(
            "role".to_string(),
            vec!["employee".to_string(), "approver".to_string()],
        )])
    }

    fn roles_single() -> crate::collections::IndexMap<String, Vec<String>> {
        <crate::collections::IndexMap<_, _>>::from_iter([("approver".to_string(), vec!["owner".to_string()])])
    }

    fn roles_list() -> crate::collections::IndexMap<String, Vec<String>> {
        <crate::collections::IndexMap<_, _>>::from_iter([(
            "approver".to_string(),
            vec!["owner".to_string(), "project_manager".to_string()],
        )])
    }

    fn sexpr(v: serde_json::Value) -> SExpression {
        from_json_value(&v).expect("valid SExpression fixture")
    }

    /// A single-target remap swaps the literal in place — the op and the
    /// sigil operand are untouched.
    #[test]
    fn equality_single_target_swaps_literal_in_place() {
        let mut expr = sexpr(json!(["=", "@user.role", "approver"]));
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(expr, sexpr(json!(["=", "@user.role", "owner"])));
    }

    /// A multi-target remap replaces the WHOLE comparison node with
    /// `array/includes`.
    #[test]
    fn equality_list_target_becomes_array_includes() {
        let mut expr = sexpr(json!(["=", "@user.role", "approver"]));
        rewrite_role_literals(&mut expr, &role_fields(), &roles_list());
        assert_eq!(
            expr,
            sexpr(json!([
                "array/includes",
                ["owner", "project_manager"],
                "@user.role"
            ]))
        );
    }

    /// The sigil may be on EITHER side of the equality.
    #[test]
    fn equality_sigil_on_the_left_is_also_matched() {
        let mut expr = sexpr(json!(["==", "approver", "@user.role"]));
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(expr, sexpr(json!(["==", "owner", "@user.role"])));
    }

    /// `!=`/`!==`/`neq` with a multi-target remap wraps the produced
    /// `array/includes` in `not` — a single-target remap keeps the original
    /// negated op untouched (the op itself already encodes the negation).
    #[test]
    fn negated_equality_list_target_wraps_in_not() {
        for op in ["!="] {
            let mut expr = sexpr(json!([op, "@user.role", "approver"]));
            rewrite_role_literals(&mut expr, &role_fields(), &roles_list());
            assert_eq!(
                expr,
                sexpr(json!([
                    "not",
                    ["array/includes", ["owner", "project_manager"], "@user.role"]
                ])),
                "op {op}"
            );
        }
    }

    #[test]
    fn negated_equality_single_target_keeps_op_no_wrap() {
        let mut expr = sexpr(json!(["!=", "@user.role", "approver"]));
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(expr, sexpr(json!(["!=", "@user.role", "owner"])));
    }

    /// `array/includes` whose haystack is a literal array and whose needle
    /// is a direct role field: each haystack literal is mapped through
    /// `roles` (a list target expands in place); an unmapped literal is
    /// left as itself; duplicates introduced by the expansion are deduped,
    /// first-seen order kept.
    #[test]
    fn array_includes_haystack_literals_expand_through_roles() {
        let mut roles = roles_list();
        roles.insert("viewer".to_string(), vec!["project_manager".to_string()]);
        let mut expr = sexpr(json!([
            "array/includes",
            ["approver", "viewer", "ghost"],
            "@user.role"
        ]));
        rewrite_role_literals(&mut expr, &role_fields(), &roles);
        assert_eq!(
            expr,
            sexpr(json!([
                "array/includes",
                ["owner", "project_manager", "ghost"],
                "@user.role"
            ])),
            "approver+viewer both expand to project_manager, deduped to one occurrence; \
             unmapped \"ghost\" survives for ORB_S_ROLE_LITERAL_NOT_MEMBER to catch"
        );
    }

    /// A literal not present in `roles` is left completely alone.
    #[test]
    fn unmapped_literal_is_untouched() {
        let mut expr = sexpr(json!(["=", "@user.role", "ghost"]));
        let before = expr.clone();
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(expr, before);
    }

    /// A field not in `role_fields` (not a role-vocabulary field) is never
    /// touched even if the literal happens to match a `roles` key.
    #[test]
    fn non_role_field_is_untouched() {
        let mut expr = sexpr(json!(["=", "@user.email", "approver"]));
        let before = expr.clone();
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(expr, before);
    }

    /// The rewrite recurses into every nested position — an `and`-wrapped
    /// guard tree still finds the role comparison inside it.
    #[test]
    fn recurses_into_nested_structures() {
        let mut expr = sexpr(json!([
            "and",
            ["=", "@user.role", "approver"],
            ["=", "@entity.active", true]
        ]));
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(
            expr,
            sexpr(json!([
                "and",
                ["=", "@user.role", "owner"],
                ["=", "@entity.active", true]
            ]))
        );
    }

    /// A dynamic per-step haystack (std-step-flow's role guard idiom,
    /// `(object/get (array/nth @config.steps i) "allowedRoles")`) is not a
    /// literal role list — the node is left completely untouched. Mirrors
    /// `validation::user_identity::literal_haystack_members` returning
    /// `None` for the identical shape.
    #[test]
    fn array_includes_dynamic_object_get_haystack_is_untouched() {
        let mut expr = sexpr(json!([
            "array/includes",
            [
                "object/get",
                ["array/nth", "@config.steps", 0],
                "allowedRoles"
            ],
            "@user.role"
        ]));
        let before = expr.clone();
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(
            expr, before,
            "a nested call in the haystack must never be treated as literal members"
        );
    }

    /// A `["list", …]` array-construction wrap (`mark_literal_list_in_place`
    /// disambiguating a config-array-override default from an operator
    /// call — both `.lolo` spellings `(a b)`/`[a, b]` lower through it) is a
    /// literal haystack whose TAIL is the member set: the `list` head is
    /// re-emitted on the rewritten node, never fed through `roles` as if it
    /// were a role name itself.
    #[test]
    fn array_includes_list_call_haystack_expands_tail_and_keeps_wrap() {
        let mut expr = sexpr(json!([
            "array/includes",
            ["list", "approver", "ghost"],
            "@user.role"
        ]));
        rewrite_role_literals(&mut expr, &role_fields(), &roles_single());
        assert_eq!(
            expr,
            sexpr(json!([
                "array/includes",
                ["list", "owner", "ghost"],
                "@user.role"
            ])),
            "\"list\" itself must never be treated as a member; \"approver\" maps to \
             \"owner\", unmapped \"ghost\" survives, and the wrap is preserved so the \
             evaluator still reads the result as inert data"
        );
    }

    fn hr_roles() -> crate::collections::IndexMap<String, Vec<String>> {
        <crate::collections::IndexMap<_, _>>::from_iter([
            (
                "hr-director".to_string(),
                vec!["owner".to_string(), "operations_director".to_string()],
            ),
            ("cfo".to_string(), vec!["owner".to_string()]),
        ])
    }

    /// A trait whose guard tests `@config.allowedRoles` against the
    /// `viewerRole` knob (bound to `@user.role`) and whose render filters
    /// `@config.navItems` by each item's (and child's) `roles`.
    fn gated_trait(
        allowed: serde_json::Value,
        nav: serde_json::Value,
        viewer_default: &str,
    ) -> TraitDefinition {
        let includes_item = |p: &str| {
            json!([
                "array/includes",
                ["object/get", format!("@{p}"), "roles", []],
                "@config.viewerRole"
            ])
        };
        from_json_value(&json!({
            "name": "Layout",
            "linkedEntity": "Person",
            "config": {
                "allowedRoles": { "type": "unknown", "default": allowed },
                "viewerRole": { "type": "unknown", "default": viewer_default },
                "navItems": { "type": "unknown", "default": nav }
            },
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "INIT" } ],
                "transitions": [ {
                    "from": "idle", "to": "idle", "event": "INIT",
                    "guard": ["or",
                        ["=", ["array/len", "@config.allowedRoles"], 0],
                        ["array/includes", "@config.allowedRoles", "@config.viewerRole"]],
                    "effects": [ ["render-ui", "main", {
                        "type": "app-layout",
                        "navItems": ["array/filter", "@config.navItems",
                            ["fn", "item", ["or", ["=", ["array/len", ["object/get", "@item", "roles", []]], 0],
                                includes_item("item"),
                                ["array/some",
                                    ["array/filter", ["object/get", "@item", "children", []],
                                        ["fn", "child", includes_item("child")]],
                                    ["fn", "c", true]]]]]
                    }] ]
                } ]
            }
        }))
        .expect("valid trait fixture")
    }

    fn knob(td: &TraitDefinition, name: &str) -> serde_json::Value {
        serde_json::to_value(td.config.as_ref().unwrap()[name].default.clone().unwrap()).unwrap()
    }

    /// The knob feeding `(array/includes @config.K @config.viewerRole)` is
    /// remapped: list targets expand in place, deduped, order kept; an
    /// unmapped literal is left for `ORB_S_ROLE_LITERAL_NOT_MEMBER`.
    #[test]
    fn config_role_list_compared_to_role_source_is_remapped() {
        let mut td = gated_trait(
            json!(["hr-director", "cfo", "ghost"]),
            json!([]),
            "@user.role",
        );
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &hr_roles(),
            &HashSet::new(),
        );
        assert_eq!(
            knob(&td, "allowedRoles"),
            json!(["owner", "operations_director", "ghost"])
        );
    }

    /// A role knob read only inside ANOTHER knob's default — a detail-panel
    /// action's `when: (fn row (array/includes @config.K @config.viewerRole))`
    /// in `detailActions` — is a role-list site too, so the import remap
    /// rewrites it before config folding copies it into the render.
    fn action_gated_trait(roles: serde_json::Value, other: serde_json::Value) -> TraitDefinition {
        from_json_value(&json!({
            "name": "Ledger",
            "linkedEntity": "Person",
            "config": {
                "reconcileRoles": { "type": "unknown", "default": roles },
                "otherList": { "type": "unknown", "default": other },
                "viewerRole": { "type": "unknown", "default": "@user.role" },
                "detailActions": { "type": "unknown", "default": [{
                    "label": "Reconcile",
                    "event": "RECONCILE",
                    "when": ["fn", "row", ["or",
                        ["=", ["array/len", "@config.reconcileRoles"], 0],
                        ["array/includes", "@config.reconcileRoles", "@config.viewerRole"]]]
                }] }
            },
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "INIT" } ],
                "transitions": [ {
                    "from": "idle", "to": "idle", "event": "INIT",
                    "effects": [ ["render-ui", "main", { "type": "detail-panel", "actions": "@config.detailActions" }] ]
                } ]
            }
        }))
        .expect("valid trait fixture")
    }

    #[test]
    fn role_knob_read_inside_an_action_when_is_remapped() {
        let mut td = action_gated_trait(json!(["cfo", "hr-director"]), json!(["cfo"]));
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &hr_roles(),
            &HashSet::new(),
        );
        assert_eq!(
            knob(&td, "reconcileRoles"),
            json!(["owner", "operations_director"])
        );
        // Control: a list no role check reads is data, not a role list.
        assert_eq!(knob(&td, "otherList"), json!(["cfo"]));
    }

    /// The `["list", …]` array-construction wrap keeps its marker.
    #[test]
    fn config_role_list_keeps_list_marker() {
        let mut td = gated_trait(
            json!(["list", "cfo", "hr-director"]),
            json!([]),
            "@user.role",
        );
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &hr_roles(),
            &HashSet::new(),
        );
        assert_eq!(
            knob(&td, "allowedRoles"),
            json!(["list", "owner", "operations_director"])
        );
    }

    /// Item `roles` (and nested child `roles`) inside `array/filter … (fn …)`
    /// over the nav knob are remapped; items without `roles` and sibling
    /// keys are untouched.
    #[test]
    fn config_item_roles_through_filter_are_remapped() {
        let nav = json!([
            { "label": "A", "href": "/a", "roles": ["hr-director"],
              "children": [ { "label": "A1", "roles": ["cfo", "hr-director"] } ] },
            { "label": "B", "href": "/b" }
        ]);
        let mut td = gated_trait(json!([]), nav, "@user.role");
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &hr_roles(),
            &HashSet::new(),
        );
        assert_eq!(
            knob(&td, "navItems"),
            json!([
                { "label": "A", "href": "/a", "roles": ["owner", "operations_director"],
                  "children": [ { "label": "A1", "roles": ["owner", "operations_director"] } ] },
                { "label": "B", "href": "/b" }
            ])
        );
    }

    /// Paired control: the same lists compared against something that is not
    /// a role source (a plain string knob) are never touched.
    #[test]
    fn config_lists_not_compared_to_role_source_are_untouched() {
        let mut td = gated_trait(
            json!(["hr-director"]),
            json!([{ "label": "A", "roles": ["hr-director"] }]),
            "not-a-user-read",
        );
        let before_allowed = knob(&td, "allowedRoles");
        let before_nav = knob(&td, "navItems");
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &hr_roles(),
            &HashSet::new(),
        );
        assert_eq!(knob(&td, "allowedRoles"), before_allowed);
        assert_eq!(knob(&td, "navItems"), before_nav);
    }

    /// A non-role `@user` field (`email`) as needle is not a role source.
    #[test]
    fn config_list_compared_to_non_role_user_field_is_untouched() {
        let mut td = gated_trait(json!(["hr-director"]), json!([]), "@user.email");
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &hr_roles(),
            &HashSet::new(),
        );
        assert_eq!(knob(&td, "allowedRoles"), json!(["hr-director"]));
    }

    /// A knob that resolved out to the consumer's own app config is the
    /// consumer's vocabulary — skipped; other knobs still remap.
    #[test]
    fn schema_only_knobs_are_skipped() {
        let mut td = gated_trait(
            json!(["hr-director"]),
            json!([{ "label": "A", "roles": ["hr-director"] }]),
            "@user.role",
        );
        let skip = HashSet::from(["navItems".to_string()]);
        rewrite_role_literals_in_config_lists(&mut td, &role_fields(), &hr_roles(), &skip);
        assert_eq!(
            knob(&td, "navItems"),
            json!([{ "label": "A", "roles": ["hr-director"] }])
        );
        assert_eq!(
            knob(&td, "allowedRoles"),
            json!(["owner", "operations_director"])
        );
    }

    /// An empty `roles` map is a no-op; a non-list knob value is left alone.
    #[test]
    fn empty_roles_map_and_non_list_values_are_noops() {
        let mut td = gated_trait(
            json!(["hr-director"]),
            json!("@config.navItems"),
            "@user.role",
        );
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &crate::collections::IndexMap::default(),
            &HashSet::new(),
        );
        assert_eq!(knob(&td, "allowedRoles"), json!(["hr-director"]));
        rewrite_role_literals_in_config_lists(
            &mut td,
            &role_fields(),
            &hr_roles(),
            &HashSet::new(),
        );
        assert_eq!(knob(&td, "navItems"), json!("@config.navItems"));
    }
}

#[cfg(test)]
mod entity_slot_tests {
    use crate::json_value::{from_json_value};
    use super::*;
    use serde_json::json;

    fn sexpr(v: serde_json::Value) -> SExpression {
        from_json_value(&v).expect("valid SExpression fixture")
    }

    /// A batch's literal op tuples and an `array/map` lambda's tuple name entities that
    /// rename with the rest of the program; entity-less shapes are left alone.
    #[test]
    fn persist_batch_op_tuples_are_entity_slots() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("Other".to_string(), "Renamed".to_string());
        let mut literal = sexpr(json!([
            "persist",
            "batch",
            [["create", "Other", {}], ["delete", "Other", "i"]]
        ]));
        rewrite_identifiers(&mut literal, &subs, &crate::collections::IndexMap::default());
        assert_eq!(
            literal,
            sexpr(json!([
                "persist",
                "batch",
                [["create", "Renamed", {}], ["delete", "Renamed", "i"]]
            ]))
        );
        let mut mapped = sexpr(json!([
            "persist",
            "batch",
            [
                "array/map",
                "@payload.rows",
                ["fn", "r", ["update", "Other", "@r", {}]]
            ]
        ]));
        rewrite_identifiers(&mut mapped, &subs, &crate::collections::IndexMap::default());
        assert_eq!(
            mapped,
            sexpr(json!([
                "persist",
                "batch",
                [
                    "array/map",
                    "@payload.rows",
                    ["fn", "r", ["update", "Renamed", "@r", {}]]
                ]
            ]))
        );
    }

    /// Op tuples a batch builds by combining lists (concat, prepend, append, flatten) or from a lambda body that
    /// wraps its tuple in let or if are entity slots too: a composed program must not write to the atom's bare names.
    #[test]
    fn persist_batch_op_tuples_inside_combined_lists_and_wrapped_bodies_are_entity_slots() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("Other".to_string(), "Renamed".to_string());
        subs.insert("Edge".to_string(), "RenamedEdge".to_string());
        let none = crate::collections::IndexMap::default();
        let mut combined = sexpr(json!([
            "persist",
            "batch",
            [
                "array/concat",
                [["create", "Edge", {}]],
                ["array/prepend", ["array/map", "@entity.es", ["fn", "e", ["delete", "Edge", "@e"]]], ["delete", "Other", "n"]],
                ["array/append", [["delete", "Edge", "x"]], ["update", "Other", "y", {}]],
                ["array/flatten", [[["create", "Other", {}]]]],
                ["array/map", "@entity.us", ["fn", "u", ["let", [["k", "@u"]], ["update", "Other", "@k", {}]]]],
                ["array/map", "@entity.vs", ["fn", "v", ["if", "@v", ["update", "Other", "@v", {}], ["delete", "Other", "@v"]]]],
                ["array/prepend", ["array/map", "@entity.ws", ["fn", "w", ["list", "delete", "Edge", "@w"]]], ["list", "delete", "Other", "@entity.n"]],
                [["list", "delete", "Edge", "@entity.e"]]
            ]
        ]));
        rewrite_identifiers(&mut combined, &subs, &none);
        let text = format!("{combined:?}");
        assert!(!text.contains("\"Other\""), "every Other renamed: {text}");
        assert!(!text.contains("\"Edge\""), "every Edge renamed: {text}");
        assert_eq!(text.matches("\"Renamed\"").count(), 7, "{text}");
        assert_eq!(text.matches("\"RenamedEdge\"").count(), 5, "{text}");
    }

    /// Control: a string that is not an op tuple's entity position keeps its spelling.
    #[test]
    fn control_a_non_tuple_string_inside_a_combined_batch_is_not_renamed() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("Other".to_string(), "Renamed".to_string());
        let mut expr = sexpr(json!(["persist", "batch", ["array/concat", [["create", "Other", { "note": "Other" }]], ["array/map", "@entity.xs", ["fn", "x", ["str/concat", "Other", "@x"]]]]]));
        rewrite_identifiers(&mut expr, &subs, &crate::collections::IndexMap::default());
        let text = format!("{expr:?}");
        assert_eq!(text.matches("\"Other\"").count(), 2, "the note and the str/concat literal stay: {text}");
    }

    /// A batch whose ops are built in a `let` binding (a mapped list, a literal list, a list built from an earlier binding,
    /// a tuple appended from another binding) names its entities there: they rename with the rest of the program.
    #[test]
    fn persist_batch_op_tuples_built_in_let_bindings_are_entity_slots() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("Other".to_string(), "Renamed".to_string());
        subs.insert("Edge".to_string(), "RenamedEdge".to_string());
        let none = crate::collections::IndexMap::default();
        let mut mapped = sexpr(json!([
            "let",
            [["todo", ["array/map", "@entity.rows", ["fn", "r", ["create", "Other", "@r"]]]]],
            ["persist", "batch", "@todo"]
        ]));
        rewrite_identifiers(&mut mapped, &subs, &none);
        assert_eq!(
            mapped,
            sexpr(json!([
                "let",
                [["todo", ["array/map", "@entity.rows", ["fn", "r", ["create", "Renamed", "@r"]]]]],
                ["persist", "batch", "@todo"]
            ]))
        );
        let mut chained = sexpr(json!([
            "let",
            [
                ["head", ["create", "Edge", {}]],
                ["mapped", ["array/map", "@entity.rows", ["fn", "r", ["delete", "Other", "@r"]]]],
                ["all", ["array/prepend", "@mapped", "@head"]]
            ],
            ["do", ["persist", "batch", "@all", { "emit": { "success": "DONE" } }]]
        ]));
        rewrite_identifiers(&mut chained, &subs, &none);
        let text = format!("{chained:?}");
        assert!(!text.contains("\"Other\"") && !text.contains("\"Edge\""), "both renamed through the bindings: {text}");
        assert_eq!(text.matches("\"Renamed\"").count(), 1, "{text}");
        assert_eq!(text.matches("\"RenamedEdge\"").count(), 1, "{text}");
    }

    /// G-ORB-719: std-graph's apply arm with its rows bound by `let` (`(let ((rows (array/concat …))) (persist batch @rows))`)
    /// renames every tuple's entity, a literal tuple and a mapped one alike.
    #[test]
    fn g_orb_719_a_let_bound_concat_of_batch_rows_is_renamed() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("GraphEdge".to_string(), "GraphGraphEdge".to_string());
        subs.insert("GraphNode".to_string(), "GraphGraphNode".to_string());
        let none = crate::collections::IndexMap::default();
        let mut arm = sexpr(json!([
            "let",
            [["rows", ["array/concat",
                [["delete", "GraphEdge", "@entity.edgeId"]],
                ["array/map", "@entity.pendingUpdates", ["fn", "u", ["update", "GraphNode", "@u.rowId", {"depth": 1}]]]]]],
            ["persist", "batch", "@rows"]
        ]));
        rewrite_identifiers(&mut arm, &subs, &none);
        let text = format!("{arm:?}");
        assert!(!text.contains("\"GraphEdge\"") && !text.contains("\"GraphNode\""), "{text}");
        assert_eq!(text.matches("\"GraphGraphEdge\"").count(), 1, "{text}");
        assert_eq!(text.matches("\"GraphGraphNode\"").count(), 1, "{text}");
        let mut unread = sexpr(json!([
            "let",
            [["rows", ["array/concat", [["delete", "GraphEdge", "@entity.edgeId"]]]]],
            ["set", "@entity.count", 1]
        ]));
        rewrite_identifiers(&mut unread, &subs, &none);
        assert!(format!("{unread:?}").contains("\"GraphEdge\""), "control: a binding no batch reads keeps its literal");
    }

    /// A tuple an `if`/`let` yields as an element of a list literal (also nested in concat, or via a binding) is renamed.
    #[test]
    fn persist_batch_if_and_let_elements_of_list_literals_are_entity_slots() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("Other".to_string(), "Renamed".to_string());
        subs.insert("Edge".to_string(), "RenamedEdge".to_string());
        let none = crate::collections::IndexMap::default();
        let mut literal_if = sexpr(json!(["persist", "batch", ["array/concat",
            [["if", "@entity.c", ["update", "Other", "a", {}], ["create", "Other", {}]]],
            [["delete", "Edge", "x"]]]]));
        rewrite_identifiers(&mut literal_if, &subs, &none);
        let text = format!("{literal_if:?}");
        assert!(!text.contains("\"Other\"") && !text.contains("\"Edge\""), "{text}");
        assert_eq!(text.matches("\"Renamed\"").count(), 2, "{text}");
        assert_eq!(text.matches("\"RenamedEdge\"").count(), 1, "{text}");
        let mut nested = sexpr(json!(["persist", "batch", ["array/concat",
            ["array/concat", [["let", [["k", "@entity.k"]], ["update", "Other", "@k", {}]]], []],
            ["array/filter", [["if", "@entity.c", ["create", "Edge", {}], ["delete", "Edge", "y"]]], ["fn", "o", true]]]]));
        rewrite_identifiers(&mut nested, &subs, &none);
        let text = format!("{nested:?}");
        assert!(!text.contains("\"Other\"") && !text.contains("\"Edge\""), "{text}");
        let mut bound = sexpr(json!(["let", [["a", ["create", "Other", {}]], ["b", ["delete", "Other", "z"]]],
            ["persist", "batch", [["if", "@entity.c", "@a", "@b"]]]]));
        rewrite_identifiers(&mut bound, &subs, &none);
        assert_eq!(format!("{bound:?}").matches("\"Renamed\"").count(), 2);
        let mut flat = sexpr(json!(["persist", "batch", ["array/flatten", [["if", "@entity.c", [["create", "Other", {}]], []]]]]));
        rewrite_identifiers(&mut flat, &subs, &none);
        assert_eq!(format!("{flat:?}").matches("\"Renamed\"").count(), 1);
    }

    /// Control: non-tuple strings in an `if` element, and an unread let binding, keep their spelling.
    #[test]
    fn control_if_element_without_tuple_and_unread_binding_keep_their_names() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("Other".to_string(), "Renamed".to_string());
        let none = crate::collections::IndexMap::default();
        let mut expr = sexpr(json!(["let", [["unused", ["create", "Other", {}]]],
            ["persist", "batch", [["if", "@entity.c", ["str/concat", "Other", "x"], "Other"], ["create", "Other", {}]]]]));
        rewrite_identifiers(&mut expr, &subs, &none);
        let text = format!("{expr:?}");
        assert_eq!(text.matches("\"Renamed\"").count(), 1, "only the real tuple renames: {text}");
        assert_eq!(text.matches("\"Other\"").count(), 3, "unused binding, concat literal, bare branch string stay: {text}");
    }

    /// Control: a `let` binding the batch does not read keeps its tuples' spelling, as does a binding a batch reads
    /// only through a field path.
    #[test]
    fn control_a_let_binding_no_batch_reads_is_not_renamed() {
        let mut subs = crate::collections::IndexMap::default();
        subs.insert("Other".to_string(), "Renamed".to_string());
        let none = crate::collections::IndexMap::default();
        let mut expr = sexpr(json!([
            "let",
            [
                ["unused", [["create", "Other", {}]]],
                ["used", [["create", "Other", {}]]]
            ],
            ["persist", "batch", "@used"]
        ]));
        rewrite_identifiers(&mut expr, &subs, &none);
        let text = format!("{expr:?}");
        assert_eq!(text.matches("\"Other\"").count(), 1, "the unread binding stays: {text}");
        assert_eq!(text.matches("\"Renamed\"").count(), 1, "{text}");
        let mut by_path = sexpr(json!(["let", [["xs", [["create", "Other", {}]]]], ["persist", "batch", "@xs.rows"]]));
        rewrite_identifiers(&mut by_path, &subs, &none);
        assert_eq!(format!("{by_path:?}").matches("\"Other\"").count(), 1);
    }
}

#[cfg(test)]
mod cancelled_event_rename_tests {
    use crate::json_value::{from_json_value};
    use super::*;
    use serde_json::json;

    #[test]
    fn events_rename_reaches_the_cancelled_emit_slot() {
        let mut effect: SExpression = from_json_value(&json!([
            "call-service", "svc", "run", {},
            { "key": "k", "emit": { "success": "DONE", "cancelled": "STOPPED" } }
        ]))
        .unwrap();
        let event_subs: crate::collections::IndexMap<String, String> = [
            ("DONE".to_string(), "FINISHED".to_string()),
            ("STOPPED".to_string(), "ABORTED".to_string()),
        ]
        .into_iter()
        .collect();
        rewrite_identifiers(&mut effect, &crate::collections::IndexMap::default(), &event_subs);
        let expected: SExpression = from_json_value(&json!([
            "call-service", "svc", "run", {},
            { "key": "k", "emit": { "success": "FINISHED", "cancelled": "ABORTED" } }
        ]))
        .unwrap();
        assert_eq!(effect, expected);
    }
}

#[cfg(test)]
mod event_typed_union_fold_tests {
    use crate::json_value::{from_json_value};
    use super::*;

    fn def(json: serde_json::Value) -> crate::schema::FieldDefinition {
        from_json_value(&json).expect("field definition")
    }

    fn agent_tool_items() -> crate::schema::FieldDefinition {
        def(
            serde_json::json!({ "type": "union", "values": ["Scope", "Input", "Read"], "properties": {
            "Scope": { "name": "Scope", "type": "object", "properties": {
                "scope": { "name": "scope", "type": "string", "required": true, "values": ["declared"] } } },
            "Input": { "name": "Input", "type": "object", "properties": {
                "event": { "name": "event", "type": "EventAddress", "required": true } } },
            "Read": { "name": "Read", "type": "object", "properties": {
                "read": { "name": "read", "type": "string", "required": true } } }
        } }),
        )
    }

    fn entry(k: &str, v: &str) -> SExpression {
        let mut m = crate::schema::SObject::new();
        m.insert(k.into(), SExpression::String(v.to_string().into()));
        SExpression::object(m)
    }

    fn get(value: &SExpression, i: usize, k: &str) -> String {
        match value {
            SExpression::Array(a) => match &a[i] {
                SExpression::Object(m) => match m.get(k) {
                    Some(SExpression::String(s)) => s.clone().into_inner(),
                    _ => String::new(),
                },
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    #[test]
    fn an_event_address_inside_a_union_element_is_folded_once() {
        let items = agent_tool_items();
        let mut value = SExpression::Array(vec![
            entry("event", "Proposal.PROPOSE"),
            entry("scope", "declared"),
            entry("read", "Task"),
        ].into());
        let mut calls = 0;
        let touched = map_event_typed_members(&mut value, Some(&items), None, &mut |cur| {
            calls += 1;
            Some(format!("ImportEN.{cur}"))
        });
        assert!(touched);
        assert_eq!(calls, 1);
        assert_eq!(get(&value, 0, "event"), "ImportEN.Proposal.PROPOSE");
        assert_eq!(get(&value, 1, "scope"), "declared");
        assert_eq!(get(&value, 2, "read"), "Task");
    }

    fn strings(value: &SExpression) -> Vec<String> {
        match value {
            SExpression::Array(a) => a
                .iter()
                .map(|e| match e {
                    SExpression::String(s) => s.clone().into_inner(),
                    _ => String::new(),
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn every_address_in_a_list_of_event_addresses_is_folded() {
        let items = def(serde_json::json!({ "type": "EventAddress" }));
        let text = |s: &str| SExpression::String(s.to_string().into());
        let mut value = SExpression::Array(vec![text("Tools.ASK_KB"), text("Tools.SEARCH_KB"), text(""), text("@config.more")].into());
        let touched = map_event_typed_members(&mut value, Some(&items), None, &mut |cur| Some(format!("Desk{cur}")));
        assert!(touched);
        assert_eq!(strings(&value), vec!["DeskTools.ASK_KB", "DeskTools.SEARCH_KB", "", "@config.more"]);
    }

    #[test]
    fn control_a_list_of_plain_strings_is_left_alone() {
        let items = def(serde_json::json!({ "type": "string" }));
        let mut value = SExpression::Array(vec![SExpression::String("Tools.ASK_KB".to_string().into())].into());
        let touched = map_event_typed_members(&mut value, Some(&items), None, &mut |cur| Some(format!("Desk{cur}")));
        assert!(!touched);
        assert_eq!(strings(&value), vec!["Tools.ASK_KB"]);
    }

    #[test]
    fn control_an_event_member_of_a_plain_struct_is_still_folded() {
        let items = def(serde_json::json!({ "type": "object", "properties": {
            "event": { "name": "event", "type": "event" } } }));
        let mut value = SExpression::Array(vec![entry("event", "SAVE")].into());
        map_event_typed_members(&mut value, Some(&items), None, &mut |cur| {
            Some(format!("{cur}_X"))
        });
        assert_eq!(get(&value, 0, "event"), "SAVE_X");
    }
}

#[cfg(test)]
mod trait_rewrite_sharing_tests {
    use super::*;
    use crate::json_value::from_json_value;
    use serde_json::json;

    fn shared_trait() -> TraitDefinition {
        from_json_value(&json!({
            "name": "T",
            "linkedEntity": "Task",
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "GO" } ],
                "transitions": [ {
                    "from": "idle", "to": "idle", "event": "GO",
                    "guard": ["=", "@a", 1],
                    "effects": [ ["set", "@entity.x", "@a"] ]
                } ]
            }
        }))
        .expect("trait fixture deserializes")
    }

    #[test]
    fn an_unchanged_rewrite_keeps_a_shared_machine_shared() {
        let mut t = shared_trait();
        let other = t.state_machine.clone();
        let mut calls = 0;
        rewrite_trait_expressions(&mut t, |_| true, &mut |_| calls += 1);
        assert!(calls > 0);
        assert!(crate::value::Shared::ptr_eq(&t.state_machine, &other));
    }

    #[test]
    fn a_changing_rewrite_copies_and_leaves_the_other_holder_alone() {
        let mut t = shared_trait();
        let other = t.state_machine.clone();
        let before = serde_json::to_value(&t).unwrap();
        rewrite_trait_expressions(&mut t, |_| true, &mut |e| {
            if e.any_string(|s| s == "@a") {
                *e = SExpression::string("@b");
            }
        });
        assert!(!crate::value::Shared::ptr_eq(&t.state_machine, &other));
        assert_eq!(serde_json::to_value(&TraitDefinition { state_machine: other, ..t.clone() }).unwrap(), before);
        let after = serde_json::to_string(&t).unwrap();
        assert!(after.contains("@b") && !after.contains("@a"));
    }

    #[test]
    fn only_the_expression_a_rule_needs_is_copied() {
        let mut t = shared_trait();
        TRAIT_CLONES.with(|n| n.set(0));
        rewrite_trait_expressions(
            &mut t,
            |e| e.any_string(|s| s == "@a") && matches!(e, SExpression::Array(_)) && e.any_string(|s| s == "="),
            &mut |e| {
                *e = SExpression::string("@b");
            },
        );
        assert_eq!(TRAIT_CLONES.with(|n| n.get()), 1);
        assert!(serde_json::to_string(&t).unwrap().contains("@b"));
    }
}

#[cfg(test)]
mod entity_ref_id_tests {
    use super::*;
    use crate::json_value::from_json_value;

    /// A rebind onto an entity whose id is not in scope must not keep the
    /// atom's entity id under the new name (JS twin: reference-resolver
    /// `rewriteEntityRefIds`; project-friday's imported chat rail resolved
    /// back to `BrowseItem`).
    #[test]
    fn renamed_entity_ref_without_known_id_drops_the_predecessor_id() {
        let mut t: TraitDefinition = from_json_value(&serde_json::json!({
            "name": "Rail",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
            "entityRefIds": { "BrowseItem": "ent_browse", "Other": "ent_other" }
        }))
        .expect("trait");
        let subs: crate::collections::IndexMap<String, String> =
            [("BrowseItem".to_string(), "ChannelMember".to_string())]
                .into_iter()
                .collect();
        rewrite_entity_ref_ids(&mut t, &subs, &crate::collections::IndexMap::default());
        let refs = t.entity_ref_ids.expect("refs");
        assert!(!refs.contains_key("ChannelMember"), "{refs:?}");
        assert_eq!(refs.get("Other").map(String::as_str), Some("ent_other"));
    }
}

#[cfg(test)]
mod link_tests {
    use super::*;
    use crate::json_value::{from_json_value, program_document};
    use crate::schema::{OrbitalSchema, TraitBinding, TraitReference};

    fn body_json() -> serde_json::Value {
        serde_json::json!({
            "name": "Rail",
            "linkedEntity": "E",
            "description": "unique-body-marker",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "OPEN", "name": "OPEN", "id": "ev_open" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "eventId": "ev_open", "effects": [["emit", "OPEN"]] }]
            },
            "emits": [{ "event": "OPEN", "eventId": "ev_open" }]
        })
    }

    fn body() -> Arc<TraitDefinition> {
        Arc::new(from_json_value(&body_json()).expect("body"))
    }

    fn binding(wire: serde_json::Value) -> TraitBinding {
        match from_json_value::<TraitReference>(&serde_json::json!({ "body": body_json(), "binding": wire })).expect("bound") {
            TraitReference::Bound { binding, .. } => (*binding).clone(),
            _ => panic!("bound"),
        }
    }

    fn schema_of(traits: Vec<serde_json::Value>) -> OrbitalSchema {
        from_json_value(&serde_json::json!({
            "name": "P",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": traits,
                "pages": []
            }]
        }))
        .expect("schema")
    }

    fn bound(binding: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "body": body_json(), "binding": binding })
    }

    fn inline_of(schema: &OrbitalSchema, at: usize) -> Arc<TraitDefinition> {
        match &schema.orbitals[0].traits[at] {
            TraitReference::Inline(td) => Arc::clone(td),
            _ => panic!("inline"),
        }
    }

    fn configured_body_json() -> serde_json::Value {
        let mut value = body_json();
        value["config"] = serde_json::json!({ "label": { "type": "string", "default": "Open" } });
        value
    }

    fn renamed_copy_json(name: &str, id: &str) -> serde_json::Value {
        let mut value = configured_body_json();
        value["name"] = serde_json::json!(name);
        value["config"]["label"]["default"] = serde_json::json!("Add");
        value["stateMachine"]["events"] = serde_json::json!([{ "key": "ADD", "name": "ADD", "id": id }]);
        value["stateMachine"]["transitions"] = serde_json::json!([{ "from": "idle", "to": "idle", "event": "ADD", "eventId": id, "effects": [["emit", "ADD"]] }]);
        value["emits"] = serde_json::json!([{ "event": "ADD", "eventId": id }]);
        value["sourceBehavior"] = serde_json::json!({ "behavior": "std-rail", "alias": "R", "originalName": "Rail" });
        value["sourceDeclaration"] = serde_json::json!({ "traitId": "trt_rail", "fingerprint": "rail-print" });
        value
    }

    fn trait_of(value: &serde_json::Value) -> TraitDefinition {
        from_json_value(value).expect("trait")
    }

    #[test]
    fn bind_by_diff_of_a_renamed_copy_reproduces_it() {
        let mut declared = configured_body_json();
        declared["sourceDeclaration"] = serde_json::json!({ "traitId": "trt_rail", "fingerprint": "rail-print" });
        let body = Arc::new(trait_of(&declared));
        let copy = trait_of(&renamed_copy_json("SideRail", "ev_add"));
        let binding = bind_by_diff(&body, &copy).expect("binding");
        assert!(binding.event_id_renames.is_some() && binding.events.is_some() && binding.source_behavior.is_some());
        let out = instantiate(&body, &binding).expect("instantiate");
        assert_eq!(serde_json::to_value(&*out).unwrap(), serde_json::to_value(&copy).unwrap());
    }

    #[test]
    fn share_uses_shares_two_copies_of_one_body() {
        let copies = vec![renamed_copy_json("First", "ev_a"), renamed_copy_json("Second", "ev_b")];
        let mut schema = schema_of(copies.clone());
        let count = share_uses(&mut schema).expect("share");
        assert_eq!(count, ShareCount { shared: 2, kept_inline: 0 });
        let (TraitReference::Bound { body: a, .. }, TraitReference::Bound { body: b, .. }) =
            (&schema.orbitals[0].traits[0], &schema.orbitals[0].traits[1])
        else {
            panic!("bound")
        };
        assert!(Arc::ptr_eq(a, b));
        link(&mut schema).expect("link");
        for (at, copy) in copies.iter().enumerate() {
            assert_eq!(serde_json::to_value(&*inline_of(&schema, at)).unwrap(), serde_json::to_value(trait_of(copy)).unwrap());
        }
    }

    #[test]
    fn control_a_copy_the_binding_cannot_reproduce_stays_inline() {
        let mut differs = renamed_copy_json("Second", "ev_b");
        differs["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["emit", "ADD"], ["emit", "ADD"]]);
        let mut schema = schema_of(vec![renamed_copy_json("First", "ev_a"), differs]);
        let count = share_uses(&mut schema).expect("share");
        assert_eq!(count, ShareCount { shared: 1, kept_inline: 1 });
        assert!(matches!(schema.orbitals[0].traits[1], TraitReference::Inline(_)));
    }

    #[test]
    fn an_identity_binding_returns_the_same_body() {
        let body = body();
        let same = binding(serde_json::json!({ "name": "Rail", "linkedEntity": "E" }));
        let out = instantiate(&body, &same).expect("instantiate");
        assert!(Arc::ptr_eq(&body, &out));
    }

    #[test]
    fn a_name_and_event_rename_binding_renames_only_the_copy() {
        let body = body();
        let renamed = binding(serde_json::json!({ "name": "SideRail", "events": { "OPEN": "ADD" } }));
        let out = instantiate(&body, &renamed).expect("instantiate");
        assert_eq!(out.name, "SideRail");
        assert_eq!(out.state_machine.transitions[0].event, "ADD");
        assert_eq!(out.emits.as_ref().expect("emits")[0].event, "ADD");
        assert_eq!(body.name, "Rail");
        assert_eq!(body.state_machine.transitions[0].event, "OPEN");
        assert_eq!(body.emits.as_ref().expect("emits")[0].event, "OPEN");
    }

    #[test]
    fn a_bound_reference_round_trips_and_two_uses_share_one_body() {
        let schema = schema_of(vec![bound(serde_json::json!({ "name": "First" })), bound(serde_json::json!({ "name": "Second" }))]);
        let (a, b) = match (&schema.orbitals[0].traits[0], &schema.orbitals[0].traits[1]) {
            (TraitReference::Bound { body: a, .. }, TraitReference::Bound { body: b, .. }) => (Arc::clone(a), Arc::clone(b)),
            _ => panic!("bound"),
        };
        assert!(!Arc::ptr_eq(&a, &b));
        let shared = {
            let mut schema = schema;
            let TraitReference::Bound { body, .. } = schema.orbitals[0].traits[0].clone() else { panic!("bound") };
            schema.orbitals[0].traits[1] = match schema.orbitals[0].traits[1].clone() {
                TraitReference::Bound { binding, .. } => TraitReference::Bound { body, binding },
                other => other,
            };
            schema
        };
        let text = program_document(&shared).expect("document");
        assert_eq!(text.matches("unique-body-marker").count(), 1, "{text}");
        let back: OrbitalSchema = crate::json_value::program_from_json(text.as_bytes()).expect("read back");
        let (x, y) = match (&back.orbitals[0].traits[0], &back.orbitals[0].traits[1]) {
            (TraitReference::Bound { body: x, .. }, TraitReference::Bound { body: y, .. }) => (Arc::clone(x), Arc::clone(y)),
            _ => panic!("bound"),
        };
        assert!(Arc::ptr_eq(&x, &y));
    }

    #[test]
    fn link_is_idempotent() {
        let mut schema = schema_of(vec![bound(serde_json::json!({ "name": "First", "events": { "OPEN": "ADD" } }))]);
        link(&mut schema).expect("link");
        let once = program_document(&schema).expect("document");
        link(&mut schema).expect("link again");
        assert_eq!(once, program_document(&schema).expect("document"));
    }

    #[test]
    fn link_turns_every_bound_into_inline() {
        let mut schema = schema_of(vec![bound(serde_json::json!({ "name": "First" })), bound(serde_json::json!({ "name": "Second" }))]);
        link(&mut schema).expect("link");
        assert!(schema.orbitals[0].traits.iter().all(|t| matches!(t, TraitReference::Inline(_))));
        assert_eq!(inline_of(&schema, 0).name, "First");
        assert_eq!(inline_of(&schema, 1).name, "Second");
    }

    fn one_body_twice() -> OrbitalSchema {
        let mut schema = schema_of(vec![bound(serde_json::json!({ "name": "First" })), bound(serde_json::json!({ "name": "Second" }))]);
        let TraitReference::Bound { body, .. } = schema.orbitals[0].traits[0].clone() else { panic!("bound") };
        if let TraitReference::Bound { body: second, .. } = &mut schema.orbitals[0].traits[1] {
            *second = body;
        }
        schema
    }

    fn body_of(schema: &OrbitalSchema, at: usize) -> Arc<TraitDefinition> {
        match &schema.orbitals[0].traits[at] {
            TraitReference::Bound { body, .. } => Arc::clone(body),
            _ => panic!("bound"),
        }
    }

    #[test]
    fn an_edit_that_changes_nothing_keeps_the_use_bound() {
        let mut schema = one_body_twice();
        edit_linked(&mut schema.orbitals[0].traits[0], |td| assert_eq!(td.name, "First")).expect("edit");
        assert!(matches!(schema.orbitals[0].traits[0], TraitReference::Bound { .. }));
    }

    #[test]
    fn an_edit_that_changes_a_use_makes_only_that_use_inline() {
        let mut schema = one_body_twice();
        edit_linked(&mut schema.orbitals[0].traits[0], |td| Arc::make_mut(td).description = Some("changed".into())).expect("edit");
        assert_eq!(inline_of(&schema, 0).description.as_deref(), Some("changed"));
        assert_eq!(inline_of(&schema, 0).name, "First");
        assert!(matches!(schema.orbitals[0].traits[1], TraitReference::Bound { .. }));
        assert_eq!(body_of(&schema, 1).description.as_deref(), Some("unique-body-marker"));
    }

    #[test]
    fn a_body_edit_runs_once_per_shared_body_and_both_uses_keep_sharing_it() {
        let mut schema = one_body_twice();
        let mut runs = 0;
        edit_bodies(&mut schema, |td| {
            runs += 1;
            Arc::make_mut(td).description = Some("edited".into());
        });
        assert_eq!(runs, 1);
        assert!(Arc::ptr_eq(&body_of(&schema, 0), &body_of(&schema, 1)));
        assert_eq!(body_of(&schema, 0).description.as_deref(), Some("edited"));
    }
}
