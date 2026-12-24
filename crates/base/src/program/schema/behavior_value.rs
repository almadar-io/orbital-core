//! Behaviors as first-class values: the Rust twin of `@almadar/core`
//! `types/behavior-value.ts`.
//!
//! A trait value is the object `{"behavior": "<spec>", "trait": "<Pascal>", ...overrides}`;
//! its literal spelling is `<spec>.traits.<Pascal>`. An orbital value is
//! `{"behavior": "<spec>", "orbital": "<Pascal>", ...§8b import body}`, spelled
//! `<spec>.orbitals.<Pascal>`. A local embed (`@trait.X`) is a different, string
//! form and never a behavior value.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::value::Value;
use crate::value::ValueMap;

const TRAITS_SEGMENT: &str = ".traits.";
const ORBITALS_SEGMENT: &str = ".orbitals.";

use super::SExpression;
use super::types::{EventScope, ListenDefinition, OrbitalRefListen, PageModifiers, Persistence};
use crate::collections::IndexMap;
use serde::{Deserialize, Serialize};

/// The §8 call-site override surface a trait value records.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TraitOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<IndexMap<String, SExpression>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listens: Option<Vec<ListenDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emits_scope: Option<EventScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_entity: Option<String>,
}

/// A trait of an installed behavior plus its recorded overrides: the typed form of `{"behavior", "trait", ...overrides}`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraitValue {
    pub behavior: String,
    #[serde(rename = "trait")]
    pub trait_name: String,
    #[serde(flatten)]
    pub overrides: TraitOverrides,
}

// serde refuses `deny_unknown_fields` beside `flatten`, so the identity keys are taken out by hand and the
// rest is read strictly as the one override shape.
impl<'de> Deserialize<'de> for TraitValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let mut record = Value::deserialize(deserializer)?;
        let behavior = take_text(&mut record, "behavior", "a trait value")?;
        let trait_name = take_text(&mut record, "trait", "a trait value")?;
        let overrides = crate::value_deserialize::from_value_at_path(&record).map_err(D::Error::custom)?;
        Ok(Self { behavior, trait_name, overrides })
    }
}

fn take_text<E: serde::de::Error>(record: &mut Value, key: &str, what: &str) -> Result<String, E> {
    let Value::Object(fields) = record else {
        return Err(E::custom(format!("{what} is a record")));
    };
    match fields.shift_remove(key) {
        Some(Value::String(text)) => Ok(text.to_string()),
        _ => Err(E::custom(format!("{what} needs a text `{key}`"))),
    }
}

/// One import an orbital value's own sibling traits compose from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrbitalValueUse {
    pub from: String,
    #[serde(rename = "as")]
    pub alias: String,
}

/// A trait an orbital value's import orbital declares beside the imported ones.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OrbitalValueSibling {
    pub name: String,
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_entity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<IndexMap<String, SExpression>>,
}

/// An orbital of an installed behavior plus its recorded §8b import body: the typed form of `{"behavior", "orbital", ...body}`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitalValue {
    pub behavior: String,
    pub orbital: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uses: Option<Vec<OrbitalValueUse>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub siblings: Option<Vec<OrbitalValueSibling>>,
    #[serde(flatten)]
    pub body: OrbitalOverrides,
}

impl<'de> Deserialize<'de> for OrbitalValue {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let mut record = Value::deserialize(deserializer)?;
        let behavior = take_text(&mut record, "behavior", "an orbital value")?;
        let orbital = take_text(&mut record, "orbital", "an orbital value")?;
        let Value::Object(mut fields) = record else {
            return Err(D::Error::custom("an orbital value is a record"));
        };
        let mut take = |key: &str| fields.shift_remove(key);
        let uses = take("uses").map(|v| crate::value_deserialize::from_value_at_path(&v)).transpose().map_err(D::Error::custom)?;
        let siblings = take("siblings").map(|v| crate::value_deserialize::from_value_at_path(&v)).transpose().map_err(D::Error::custom)?;
        let body = crate::value_deserialize::from_value_at_path(&Value::object(fields)).map_err(D::Error::custom)?;
        Ok(Self { behavior, orbital, uses, siblings, body })
    }
}

/// A whole behavior named by its specifier alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BehaviorRef {
    pub behavior: String,
}

/// The identity of a trait value, without overrides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraitValueRef {
    pub behavior: String,
    pub trait_name: String,
}

fn is_name_segment(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn is_pascal(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_alphanumeric())
}

fn is_path_segment(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn is_relative_specifier(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("./") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    parts.len() >= 2
        && parts.iter().all(|p| is_path_segment(p))
        && parts
            .last()
            .is_some_and(|n| n.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

/// The mounts a browse specifier is written under, each with the loader prefix it maps to.
pub const BROWSE_MOUNTS: [(&str, &str); 2] = [("@std/", "std/behaviors/"), ("@behaviors/", "almadar-behaviors/")];

/// `specifier` as what is located and the `.traits.<Pascal>` / `.orbitals.<Pascal>` member it names in it (or nothing).
pub fn specifier_member(specifier: &str) -> (&str, &str) {
    for segment in [TRAITS_SEGMENT, ORBITALS_SEGMENT] {
        match specifier.rfind(segment) {
            Some(at) if at > 0 && is_pascal(&specifier[at + segment.len()..]) => return specifier.split_at(at),
            _ => {}
        }
    }
    (specifier, "")
}

/// Where the loader reads what a specifier names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecifierSource<'a> {
    /// An installed package's behavior, looked up by name or inside the std library.
    Installed,
    /// A file: absolute, `./`, `../`, or a bare name under the base folder.
    File(&'a str),
    /// A file under a host-configured `@scope` root, which the specifier alone does not place.
    Scoped,
}

pub fn specifier_source(specifier: &str) -> SpecifierSource<'_> {
    let (path, _) = specifier_member(specifier);
    if BROWSE_MOUNTS.iter().any(|(mount, _)| path.starts_with(mount)) {
        SpecifierSource::Installed
    } else if path.starts_with('@') {
        SpecifierSource::Scoped
    } else if path.starts_with('/')
        || path.starts_with("./")
        || path.starts_with("../")
        || path.as_bytes().get(1) == Some(&b':')
        || !path.contains('/')
    {
        SpecifierSource::File(path)
    } else {
        SpecifierSource::Installed
    }
}

/// `<prefix>/<name>` (canonical), the `uses` std spelling `std/behaviors/<name>`,
/// or a workspace-relative `./<dir>/<name>` (no `../`, no absolute paths).
pub fn is_behavior_specifier(s: &str) -> bool {
    if is_relative_specifier(s) {
        return true;
    }
    let parts: Vec<&str> = s.split('/').collect();
    match parts.as_slice() {
        [prefix, name] => is_name_segment(prefix) && is_name_segment(name),
        [prefix, "behaviors", name] => is_name_segment(prefix) && is_name_segment(name),
        _ => false,
    }
}

impl TraitValueRef {
    /// Parse `<prefix>/<name>.traits.<Trait>`; `None` for anything else (a local `@trait.X` included).
    pub fn parse(raw: &str) -> Option<Self> {
        let at = raw.rfind(TRAITS_SEGMENT)?;
        if at == 0 {
            return None;
        }
        let behavior = &raw[..at];
        let trait_name = &raw[at + TRAITS_SEGMENT.len()..];
        (is_behavior_specifier(behavior) && is_pascal(trait_name)).then(|| Self {
            behavior: behavior.to_string(),
            trait_name: trait_name.to_string(),
        })
    }

    /// Inverse of [`TraitValueRef::parse`].
    pub fn format(&self) -> String {
        format!("{}{}{}", self.behavior, TRAITS_SEGMENT, self.trait_name)
    }

    /// The wire object `{"behavior", "trait"}`.
    pub fn to_value(&self) -> Value {
        Value::object(ValueMap::from_iter([
            ("behavior".into(), Value::String(self.behavior.clone().into())),
            ("trait".into(), Value::String(self.trait_name.clone().into())),
        ]))
    }

    /// The identity of `value` when it is a trait value.
    pub fn from_value(value: &Value) -> Option<Self> {
        let Value::Object(map) = value else {
            return None;
        };
        let (Some(Value::String(behavior)), Some(Value::String(trait_name))) =
            (map.get("behavior"), map.get("trait"))
        else {
            return None;
        };
        (is_behavior_specifier(behavior) && is_pascal(trait_name)).then(|| Self {
            behavior: behavior.clone().into_inner(),
            trait_name: trait_name.clone().into_inner(),
        })
    }
}

/// Parse a trait-value literal straight to its wire object.
pub fn parse_trait_value_literal(raw: &str) -> Option<Value> {
    TraitValueRef::parse(raw).map(|r| r.to_value())
}

/// Structural guard for a trait value carried as data.
pub fn is_trait_value(value: &Value) -> bool {
    read_typed::<TraitValue>(value, "trait value")
        .is_ok_and(|t| is_behavior_specifier(&t.behavior) && is_pascal(&t.trait_name))
}

/// The §8b call-site body an orbital value's `behavior/apply` records: every orbital value key but its identity, `uses` and `siblings`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OrbitalOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_modifiers: Option<std::collections::BTreeMap<String, PageModifiers>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omit: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<IndexMap<String, SExpression>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<IndexMap<String, SExpression>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles: Option<IndexMap<String, Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entities: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mounts: Option<IndexMap<String, Vec<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extend: Option<Vec<SExpression>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mock: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retype: Option<Vec<SExpression>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistence: Option<Persistence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traits: Option<IndexMap<String, TraitOverrides>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listens: Option<Vec<OrbitalRefListen>>,
}

fn read_typed<T: serde::de::DeserializeOwned>(value: &Value, what: &str) -> Result<T, String> {
    crate::value_deserialize::from_value_at_path(value).map_err(|e| format!("{what}: {e}"))
}

fn typed_to_value<T: Serialize>(typed: &T) -> Result<Value, String> {
    crate::value_serialize::to_value(typed).map_err(|e| e.to_string())
}

fn merge_map<M: IntoIterator + Extend<<M as IntoIterator>::Item>>(base: &mut Option<M>, new: Option<M>) {
    if let Some(new) = new {
        match base.as_mut() {
            Some(existing) => existing.extend(new),
            None => *base = Some(new),
        }
    }
}

fn replace<T>(base: &mut Option<T>, new: Option<T>) {
    if new.is_some() {
        *base = new;
    }
}

fn sexpr_field_name(field: &SExpression) -> Option<&str> {
    match field {
        SExpression::Object(map) => match map.get("name") {
            Some(SExpression::String(name)) => Some(name.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn merge_fields_by_name(base: &mut Option<Vec<SExpression>>, new: Option<Vec<SExpression>>) {
    let Some(new) = new else {
        return;
    };
    let out = base.get_or_insert_with(Vec::new);
    for field in new {
        let at = sexpr_field_name(&field)
            .and_then(|name| out.iter().position(|f| sexpr_field_name(f) == Some(name)));
        match at {
            Some(i) => out[i] = field,
            None => out.push(field),
        }
    }
}

impl TraitOverrides {
    fn merge(&mut self, new: TraitOverrides) {
        merge_map(&mut self.config, new.config);
        merge_map(&mut self.events, new.events);
        merge_map(&mut self.fields, new.fields);
        replace(&mut self.listens, new.listens);
        replace(&mut self.emits_scope, new.emits_scope);
        replace(&mut self.linked_entity, new.linked_entity);
    }
}

fn merge_orbital_overrides(base: &mut OrbitalValue, new: OrbitalOverrides) {
    merge_map(&mut base.body.app, new.app);
    merge_map(&mut base.body.config, new.config);
    merge_map(&mut base.body.events, new.events);
    merge_map(&mut base.body.fields, new.fields);
    merge_map(&mut base.body.pages, new.pages);
    merge_map(&mut base.body.page_modifiers, new.page_modifiers);
    merge_map(&mut base.body.roles, new.roles);
    merge_map(&mut base.body.entities, new.entities);
    merge_map(&mut base.body.mounts, new.mounts);
    merge_map(&mut base.body.mock, new.mock);
    merge_fields_by_name(&mut base.body.extend, new.extend);
    merge_fields_by_name(&mut base.body.retype, new.retype);
    replace(&mut base.body.name, new.name);
    replace(&mut base.body.entity, new.entity);
    replace(&mut base.body.persistence, new.persistence);
    replace(&mut base.body.collection, new.collection);
    replace(&mut base.body.only, new.only);
    replace(&mut base.body.omit, new.omit);
    replace(&mut base.body.listens, new.listens);
    replace(&mut base.body.shared, new.shared);
    replace(&mut base.body.identity, new.identity);
    replace(&mut base.body.browser, new.browser);
    if let Some(new_traits) = new.traits {
        let traits = base.body.traits.get_or_insert_with(Default::default);
        for (name, over) in new_traits {
            traits.entry(name).or_default().merge(over);
        }
    }
}

/// `behavior/apply` on a trait value: `config`, `events` and `fields` merge
/// key-wise with the later value winning; `listens`, `emitsScope` and
/// `linkedEntity` replace. Pure; an `Err` names the key and value refused.
pub fn try_apply_trait_overrides(value: &Value, overrides: &Value) -> Result<Value, String> {
    let mut base: TraitValue = read_typed(value, "behavior/apply: trait value")?;
    if !is_behavior_specifier(&base.behavior) || !is_pascal(&base.trait_name) {
        return Err(format!(
            "behavior/apply: trait value `{}` `{}` is not a behavior specifier and a PascalCase trait",
            base.behavior, base.trait_name
        ));
    }
    let over: TraitOverrides = read_typed(
        overrides,
        &format!("behavior/apply: overrides of trait {}.traits.{}", base.behavior, base.trait_name),
    )?;
    base.overrides.merge(over);
    typed_to_value(&base)
}

/// [`try_apply_trait_overrides`] as an `Option`.
pub fn apply_trait_overrides(value: &Value, overrides: &Value) -> Option<Value> {
    try_apply_trait_overrides(value, overrides).ok()
}

/// `behavior/apply` on an orbital value, the §8b merge table: map fields
/// merge key-wise, `traits` per trait with the trait rules, `extend`/`retype`
/// by field name, the rest replaces. An `Err` names the key and value refused.
pub fn try_apply_orbital_overrides(value: &Value, overrides: &Value) -> Result<Value, String> {
    let mut base: OrbitalValue = read_typed(value, "behavior/apply: orbital value")?;
    if !is_behavior_specifier(&base.behavior) || !is_pascal(&base.orbital) {
        return Err(format!(
            "behavior/apply: orbital value `{}` `{}` is not a behavior specifier and a PascalCase orbital",
            base.behavior, base.orbital
        ));
    }
    let over: OrbitalOverrides = read_typed(
        overrides,
        &format!("behavior/apply: overrides of orbital {}.orbitals.{}", base.behavior, base.orbital),
    )?;
    merge_orbital_overrides(&mut base, over);
    typed_to_value(&base)
}

/// [`try_apply_orbital_overrides`] as an `Option`.
pub fn apply_orbital_overrides(value: &Value, overrides: &Value) -> Option<Value> {
    try_apply_orbital_overrides(value, overrides).ok()
}

/// `behavior/apply` on a trait value or an orbital value; a whole behavior value takes no override.
pub fn try_apply_behavior_overrides(value: &Value, overrides: &Value) -> Result<Value, String> {
    if is_behavior_ref_value(value) {
        Err("behavior/apply: a whole behavior value takes no override".to_string())
    } else if OrbitalValueRef::from_value(value).is_some() {
        try_apply_orbital_overrides(value, overrides)
    } else {
        try_apply_trait_overrides(value, overrides)
    }
}

/// [`try_apply_behavior_overrides`] as an `Option`.
pub fn apply_behavior_overrides(value: &Value, overrides: &Value) -> Option<Value> {
    try_apply_behavior_overrides(value, overrides).ok()
}

/// The identity of an orbital value, without its recorded body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrbitalValueRef {
    pub behavior: String,
    pub orbital: String,
}

impl OrbitalValueRef {
    /// Parse `<prefix>/<name>.orbitals.<Orbital>`; `None` for anything else.
    pub fn parse(raw: &str) -> Option<Self> {
        let at = raw.rfind(ORBITALS_SEGMENT)?;
        if at == 0 {
            return None;
        }
        let behavior = &raw[..at];
        let orbital = &raw[at + ORBITALS_SEGMENT.len()..];
        (is_behavior_specifier(behavior) && is_pascal(orbital)).then(|| Self {
            behavior: behavior.to_string(),
            orbital: orbital.to_string(),
        })
    }

    /// Inverse of [`OrbitalValueRef::parse`].
    pub fn format(&self) -> String {
        format!("{}{}{}", self.behavior, ORBITALS_SEGMENT, self.orbital)
    }

    /// The wire object `{"behavior", "orbital"}`.
    pub fn to_value(&self) -> Value {
        Value::object(ValueMap::from_iter([
            ("behavior".into(), Value::String(self.behavior.clone().into())),
            ("orbital".into(), Value::String(self.orbital.clone().into())),
        ]))
    }

    /// The identity of `value` when it is an orbital value.
    pub fn from_value(value: &Value) -> Option<Self> {
        let Value::Object(map) = value else {
            return None;
        };
        let (Some(Value::String(behavior)), Some(Value::String(orbital))) =
            (map.get("behavior"), map.get("orbital"))
        else {
            return None;
        };
        (is_behavior_specifier(behavior) && is_pascal(orbital)).then(|| Self {
            behavior: behavior.clone().into_inner(),
            orbital: orbital.clone().into_inner(),
        })
    }
}

/// The alias an orbital value's import names its source behavior by (`Source.orbitals.<Orbital>`).
pub const ORBITAL_VALUE_IMPORT_ALIAS: &str = "Source";

fn is_call_site_declaration(entry: &Value) -> bool {
    entry.get("type").is_some_and(Value::is_string) && entry.get("default").is_some()
}

/// Call-site config values as declarations: a declaration stays, any other value becomes `{ type: "unknown", default }`.
fn config_declarations(config: &Value) -> Value {
    Value::object(
        config
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| {
                let declared = if is_call_site_declaration(v) {
                    v.clone()
                } else {
                    Value::object(ValueMap::from_iter([
                        ("type".into(), Value::from("unknown")),
                        ("default".into(), v.clone()),
                    ]))
                };
                (k.clone(), declared)
            })
            .collect::<ValueMap>(),
    )
}

/// Structural guard for an orbital value held as JSON: a behavior specifier and a PascalCase orbital.
pub fn is_json_orbital_value(value: &serde_json::Value) -> bool {
    let (Some(behavior), Some(orbital)) = (
        value.get("behavior").and_then(serde_json::Value::as_str),
        value.get("orbital").and_then(serde_json::Value::as_str),
    ) else {
        return false;
    };
    value.is_object() && is_behavior_specifier(behavior) && is_pascal(orbital)
}

/// The import orbital an orbital value stands for (LOLO §8b): its source behavior used as `Source`, the value's
/// overrides as the import body, its siblings as the orbital's own traits. Twin of `@almadar/core`
/// `orbitalImportFromValue`.
pub fn orbital_import_from_value(value: &Value) -> Result<Value, String> {
    let typed = read_typed::<OrbitalValue>(value, "orbital value")?;
    let orbital = typed.orbital.as_str();
    let reference_ref = format!("{ORBITAL_VALUE_IMPORT_ALIAS}.orbitals.{orbital}");
    let uses = typed.uses.clone().unwrap_or_default();
    if let Some(clash) = uses.iter().find(|u| u.alias == ORBITAL_VALUE_IMPORT_ALIAS) {
        return Err(format!(
            "orbital value {orbital}: an import aliased '{ORBITAL_VALUE_IMPORT_ALIAS}' (from {}) collides with the value's own source alias",
            clash.from
        ));
    }
    let body = typed_to_value(&typed.body)?;
    let mut source_use = ValueMap::from_iter([
        ("from".into(), Value::from(typed.behavior.as_str())),
        ("as".into(), Value::from(ORBITAL_VALUE_IMPORT_ALIAS)),
    ]);
    if let Some(app) = body.get("app") {
        source_use.insert("config".into(), config_declarations(app));
    }
    let mut all_uses = vec![Value::object(source_use)];
    for u in &uses {
        all_uses.push(typed_to_value(u)?);
    }
    let mut traits = Vec::new();
    for sibling in typed.siblings.iter().flatten() {
        let sibling = typed_to_value(sibling)?;
        let mut t = ValueMap::from_iter([
            ("name".into(), sibling.get("name").cloned().unwrap_or(Value::Null)),
            ("ref".into(), sibling.get("ref").cloned().unwrap_or(Value::Null)),
        ]);
        if let Some(linked) = sibling.get("linkedEntity") {
            t.insert("linkedEntity".into(), linked.clone());
        }
        if let Some(config) = sibling.get("config") {
            t.insert("config".into(), config_declarations(config));
        }
        traits.push(Value::object(t));
    }
    let mut reference = ValueMap::from_iter([("ref".into(), Value::from(reference_ref.as_str()))]);
    for (k, v) in body.as_object().into_iter().flatten() {
        if !matches!(k.as_str(), "name" | "app" | "config" | "traits") {
            reference.insert(k.clone(), v.clone());
        }
    }
    if let Some(config) = body.get("config") {
        reference.insert("config".into(), config_declarations(config));
    }
    if let Some(trait_overrides) = body.get("traits").and_then(Value::as_object) {
        let overrides: ValueMap = trait_overrides
            .iter()
            .map(|(name, over)| {
                let mut next: ValueMap = over
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(k, _)| k.as_str() != "config")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                if let Some(config) = over.get("config") {
                    next.insert("config".into(), config_declarations(config));
                }
                (name.clone(), Value::object(next))
            })
            .collect();
        reference.insert("traits".into(), Value::object(overrides));
    }
    Ok(Value::object(ValueMap::from_iter([
        ("name".into(), Value::from(typed.body.name.as_deref().unwrap_or(orbital))),
        ("uses".into(), Value::array(all_uses)),
        ("entity".into(), Value::from(format!("{reference_ref}.entity"))),
        ("traits".into(), Value::array(traits)),
        ("pages".into(), Value::array(Vec::new())),
        ("reference".into(), Value::object(reference)),
    ])))
}

/// A program held as data with every orbital value at `orbitals[i]` replaced by the import orbital it stands for.
/// Twin of `@almadar/core` `parseProgram`'s value step.
pub fn program_with_orbital_imports(program: &Value) -> Result<Value, String> {
    into_program_with_orbital_imports(program.clone())
}

fn is_value_orbital_literal(value: &Value) -> bool {
    matches!(
        (value.get("behavior").and_then(Value::as_str), value.get("orbital").and_then(Value::as_str)),
        (Some(behavior), Some(orbital)) if value.is_object() && is_behavior_specifier(behavior) && is_pascal(orbital)
    )
}

/// [`program_with_orbital_imports`] for a program the caller hands over: converted in place, so no orbital is copied.
pub fn into_program_with_orbital_imports(mut program: Value) -> Result<Value, String> {
    let at: Vec<usize> = match program.get("orbitals").and_then(Value::as_boxed_list) {
        Some(orbitals) => orbitals
            .iter()
            .enumerate()
            .filter(|(_, entry)| is_value_orbital_literal(entry))
            .map(|(i, _)| i)
            .collect(),
        None => return Ok(program),
    };
    for i in at {
        let slot = program["orbitals"].as_list_mut().map(crate::array_data::ArrayData::boxed_mut).and_then(|items| items.get_mut(i));
        if let Some(slot) = slot {
            *slot = orbital_import_from_value(slot)?;
        }
    }
    Ok(program)
}

/// Parse an orbital-value literal straight to its wire object.
pub fn parse_orbital_value_literal(raw: &str) -> Option<Value> {
    OrbitalValueRef::parse(raw).map(|r| r.to_value())
}

/// Structural guard for an orbital value carried as data.
pub fn is_orbital_value(value: &Value) -> bool {
    read_typed::<OrbitalValue>(value, "orbital value")
        .is_ok_and(|o| is_behavior_specifier(&o.behavior) && is_pascal(&o.orbital))
}

/// A whole behavior as a value (`.lolo` type `behavior`): `{"behavior"}` for a
/// valid specifier, `None` otherwise. Twin of `@almadar/core` `behaviorRef`.
pub fn behavior_ref(specifier: &str) -> Option<Value> {
    is_behavior_specifier(specifier).then(|| {
        Value::object(ValueMap::from_iter([(
            "behavior".into(),
            Value::String(specifier.to_string().into()),
        )]))
    })
}

/// Structural guard for a behavior value: exactly its specifier.
pub fn is_behavior_ref_value(value: &Value) -> bool {
    crate::json_value::from_json_value::<BehaviorRef>(&crate::json_value::value_to_json(value))
        .is_ok_and(|r| is_behavior_specifier(&r.behavior))
}

/// Parse either literal form.
pub fn parse_behavior_value_literal(raw: &str) -> Option<Value> {
    parse_trait_value_literal(raw).or_else(|| parse_orbital_value_literal(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;

    fn val(json: serde_json::Value) -> Value {
        from_json_value(&json).expect("literal")
    }

    fn orbital_at(program: &Value, at: usize) -> Value {
        program["orbitals"].as_list().expect("orbitals list").get(at).expect("orbital").into_owned()
    }

    #[test]
    fn an_orbital_value_in_a_program_is_the_import_orbital_it_stands_for() {
        let program = val(serde_json::json!({ "name": "App", "orbitals": [
            { "behavior": "almadar-behaviors/std-crm", "orbital": "ContactOrbital", "name": "Contacts",
              "config": { "pageSize": 20 }, "app": { "appName": "Crm" },
              "traits": { "ContactList": { "config": { "dense": { "type": "boolean", "default": true } }, "events": { "OPEN": "VIEW" } } },
              "siblings": [{ "name": "Extra", "ref": "Ui.traits.Card", "linkedEntity": "Contact" }],
              "entities": { "Person": "Customer" } },
            { "name": "Plain", "entity": { "name": "Thing", "fields": [] }, "traits": [], "pages": [] }
        ] }));
        let out = program_with_orbital_imports(&program).unwrap();
        assert_eq!(
            orbital_at(&out, 0),
            val(serde_json::json!({
                "name": "Contacts",
                "uses": [{ "from": "almadar-behaviors/std-crm", "as": "Source", "config": { "appName": { "type": "unknown", "default": "Crm" } } }],
                "entity": "Source.orbitals.ContactOrbital.entity",
                "traits": [{ "name": "Extra", "ref": "Ui.traits.Card", "linkedEntity": "Contact" }],
                "pages": [],
                "reference": {
                    "ref": "Source.orbitals.ContactOrbital",
                    "entities": { "Person": "Customer" },
                    "config": { "pageSize": { "type": "unknown", "default": 20 } },
                    "traits": { "ContactList": { "events": { "OPEN": "VIEW" }, "config": { "dense": { "type": "boolean", "default": true } } } }
                }
            }))
        );
        assert_eq!(
            orbital_at(&out, 1), orbital_at(&program, 1),
            "control: an IR orbital is untouched"
        );
    }

    #[test]
    fn a_program_handed_over_converts_in_place_to_what_the_borrowed_form_returns() {
        let program = val(serde_json::json!({ "name": "App", "orbitals": [
            { "behavior": "almadar-behaviors/std-crm", "orbital": "ContactOrbital", "name": "Contacts" },
            { "name": "Plain", "entity": { "name": "Thing", "fields": [] }, "traits": [], "pages": [] }
        ] }));
        let borrowed = program_with_orbital_imports(&program).unwrap();
        assert_eq!(into_program_with_orbital_imports(program.clone()).unwrap(), borrowed);
        assert_ne!(orbital_at(&borrowed, 0), orbital_at(&program, 0), "the value became its import orbital");
        let no_orbitals = val(serde_json::json!({ "name": "App" }));
        assert_eq!(into_program_with_orbital_imports(no_orbitals.clone()).unwrap(), no_orbitals, "control: no orbitals list, nothing to convert");
    }

    #[test]
    fn a_program_holding_no_orbital_value_is_returned_unchanged_and_unshared_copies_stay_shared() {
        let program = val(serde_json::json!({ "name": "App", "orbitals": [{ "name": "Plain", "pages": [] }] }));
        let out = into_program_with_orbital_imports(program.clone()).unwrap();
        assert_eq!(out, program);
        let (Value::Object(a), Value::Object(b)) = (&program, &out) else { panic!("objects") };
        assert!(crate::value::Shared::ptr_eq(a, b), "nothing converted, nothing copied");
    }

    #[test]
    fn edge_a_refused_orbital_value_fails_the_whole_program_handed_over() {
        let program = val(serde_json::json!({ "name": "App", "orbitals": [
            { "behavior": "std/behaviors/std-x", "orbital": "XOrbital", "uses": [{ "from": "std/behaviors/std-y", "as": "Source" }] }
        ] }));
        assert!(into_program_with_orbital_imports(program).is_err());
    }

    #[test]
    fn edge_an_orbital_value_using_the_source_alias_itself_is_refused() {
        let value = val(serde_json::json!({ "behavior": "std/behaviors/std-x", "orbital": "XOrbital", "uses": [{ "from": "std/behaviors/std-y", "as": "Source" }] }));
        let err = orbital_import_from_value(&value).unwrap_err();
        assert!(
            err.contains("collides with the value's own source alias"),
            "{err}"
        );
        assert!(
            !is_json_orbital_value(
                &serde_json::json!({ "behavior": "not a spec", "orbital": "X" })
            ),
            "control: a non-specifier is no value"
        );
    }

    fn roundtrips<T: serde::Serialize + serde::de::DeserializeOwned>(json: serde_json::Value) {
        let typed: T = crate::json_value::from_json_value(&json).expect("deserialize");
        assert_eq!(serde_json::to_value(&typed).expect("serialize"), json);
    }

    #[test]
    fn a_ts_shaped_trait_value_roundtrips_and_refuses_an_unknown_key() {
        let json = serde_json::json!({
            "behavior": "std/std-kanban", "trait": "KanbanBoard",
            "config": { "pageSize": 20, "dense": { "type": "boolean", "default": true } },
            "events": { "OPEN": "VIEW" }, "fields": { "title": "name" },
            "listens": [{ "event": "SAVED", "triggers": "REFRESH" }],
            "emitsScope": "external", "linkedEntity": "Card"
        });
        roundtrips::<TraitValue>(json.clone());
        let mut extra = json;
        extra["bogus"] = serde_json::json!(1);
        assert!(crate::json_value::from_json_value::<TraitValue>(&extra).is_err());
        assert!(crate::json_value::from_json_value::<TraitValue>(&serde_json::json!({ "behavior": "std/std-kanban" })).is_err());
        assert!(crate::json_value::from_json_value::<TraitOverrides>(&serde_json::json!({ "dispatch": "client" })).is_err());
    }

    #[test]
    fn a_trait_value_is_its_identity_beside_the_flattened_overrides() {
        let json = serde_json::json!({ "behavior": "std/std-kanban", "trait": "KanbanBoard", "linkedEntity": "Card", "events": { "OPEN": "VIEW" } });
        let typed: TraitValue = crate::json_value::from_json_value(&json).expect("deserialize");
        assert_eq!(typed.overrides.linked_entity.as_deref(), Some("Card"));
        assert_eq!(serde_json::to_value(&typed).expect("serialize"), json);
    }

    #[test]
    fn a_ts_shaped_orbital_value_roundtrips_and_refuses_an_unknown_key() {
        let json = serde_json::json!({
            "behavior": "almadar-behaviors/std-crm", "orbital": "ContactOrbital", "name": "Contacts",
            "entity": "Person", "fields": { "a": "b" }, "pages": { "/x": "/y" },
            "pageModifiers": { "/x": { "label": "X" } }, "omit": ["A"], "only": ["B"],
            "app": { "appName": "Crm" }, "config": { "pageSize": 20 }, "events": { "E": "F" },
            "roles": { "admin": ["owner"] }, "entities": { "Person": "Customer" },
            "mounts": { "/x": ["Extra"] }, "mock": { "a": "1, 2" },
            "extend": [{ "name": "age", "type": "number" }], "retype": [{ "name": "a", "type": "string" }],
            "persistence": "runtime", "collection": "people", "shared": true, "identity": false, "browser": true,
            "traits": { "ContactList": { "config": { "dense": true }, "events": { "OPEN": "VIEW" }, "linkedEntity": "Contact", "emitsScope": "internal" } },
            "listens": [{ "trait": "ContactList", "event": "SAVED", "triggers": "REFRESH" }],
            "uses": [{ "from": "std/std-y", "as": "Y" }],
            "siblings": [{ "name": "Extra", "ref": "Y.traits.Card", "linkedEntity": "Contact", "config": { "k": 1 } }]
        });
        roundtrips::<OrbitalValue>(json.clone());
        let mut extra = json;
        extra["bogus"] = serde_json::json!(1);
        assert!(crate::json_value::from_json_value::<OrbitalValue>(&extra).is_err());
        assert!(crate::json_value::from_json_value::<OrbitalValue>(&serde_json::json!({ "behavior": "std/std-y", "orbital": "X", "uses": [{ "from": "a", "as": "B", "x": 1 }] })).is_err());
    }

    #[test]
    fn the_value_guards_read_the_typed_shape_strictly() {
        let trait_ok = val(serde_json::json!({ "behavior": "std/std-kanban", "trait": "KanbanBoard", "linkedEntity": "Card" }));
        assert!(is_trait_value(&trait_ok));
        assert!(!is_trait_value(&val(serde_json::json!({ "behavior": "std/std-kanban", "trait": "KanbanBoard", "linkedEntity": 5 }))));
        assert!(!is_trait_value(&val(serde_json::json!({ "behavior": "std/std-kanban", "trait": "KanbanBoard", "bogus": 1 }))));
        assert!(!is_trait_value(&val(serde_json::json!({ "behavior": "std/std-kanban", "trait": "lower" }))));
        let orbital_ok = val(serde_json::json!({ "behavior": "std/std-kanban", "orbital": "KanbanOrbital", "name": "K" }));
        assert!(is_orbital_value(&orbital_ok));
        assert!(!is_orbital_value(&val(serde_json::json!({ "behavior": "std/std-kanban", "orbital": "KanbanOrbital", "name": 5 }))));
        assert!(!is_orbital_value(&val(serde_json::json!({ "behavior": "std/std-kanban", "orbital": "KanbanOrbital", "bogus": 1 }))));
        assert!(!is_orbital_value(&val(serde_json::json!({ "behavior": "not a spec", "orbital": "KanbanOrbital" }))));
    }

    #[test]
    fn an_orbital_value_with_a_bad_key_still_reports_through_the_orbital_apply_path() {
        let bad = val(serde_json::json!({ "behavior": "std/std-kanban", "orbital": "KanbanOrbital", "name": 5 }));
        let err = try_apply_behavior_overrides(&bad, &val(serde_json::json!({}))).unwrap_err();
        assert!(err.contains("orbital"), "{err}");
    }

    #[test]
    fn a_behavior_ref_roundtrips_and_refuses_an_unknown_key() {
        roundtrips::<BehaviorRef>(serde_json::json!({ "behavior": "std/std-kanban" }));
        assert!(crate::json_value::from_json_value::<BehaviorRef>(&serde_json::json!({ "behavior": "std/std-kanban", "trait": "X" })).is_err());
    }

    #[test]
    fn a_trait_override_of_the_wrong_type_is_refused_naming_its_key() {
        let base = val(serde_json::json!({ "behavior": "std/std-kanban", "trait": "KanbanBoard" }));
        let err = try_apply_trait_overrides(&base, &val(serde_json::json!({ "linkedEntity": 5 }))).unwrap_err();
        assert!(err.contains("linkedEntity"), "{err}");
        let err = try_apply_behavior_overrides(&base, &val(serde_json::json!({ "dispatch": "client" }))).unwrap_err();
        assert!(err.contains("dispatch") && err.contains("KanbanBoard"), "{err}");
    }

    #[test]
    fn an_orbital_import_keeps_every_config_value_as_written() {
        use serde_json::json;
        let value = val(json!({
            "behavior": "std/std-list",
            "orbital": "ListOrbital",
            "app": { "title": "Tasks", "limit": { "type": "number", "default": 5 }, "tags": ["a", "b"], "look": { "dense": true } },
            "siblings": [{ "name": "Pager", "ref": "Source.traits.Pager", "config": { "size": 20 } }],
            "traits": { "ListBrowse": { "config": { "columns": ["name"] } } }
        }));
        let import = crate::json_value::value_to_json(&orbital_import_from_value(&value).expect("imports"));
        assert_eq!(
            import["uses"][0]["config"],
            json!({
                "title": { "type": "unknown", "default": "Tasks" },
                "limit": { "type": "number", "default": 5 },
                "tags": { "type": "unknown", "default": ["a", "b"] },
                "look": { "type": "unknown", "default": { "dense": true } }
            })
        );
        assert_eq!(import["traits"][0]["config"], json!({ "size": { "type": "unknown", "default": 20 } }));
        assert_eq!(import["reference"]["traits"]["ListBrowse"]["config"], json!({ "columns": { "type": "unknown", "default": ["name"] } }));
        assert_eq!(import["entity"], json!(format!("{ORBITAL_VALUE_IMPORT_ALIAS}.orbitals.ListOrbital.entity")));
    }

    #[test]
    fn an_unknown_key_on_an_orbital_override_is_refused_naming_it() {
        let base = val(serde_json::json!({ "behavior": "std/std-kanban", "orbital": "KanbanOrbital" }));
        let err = try_apply_orbital_overrides(&base, &val(serde_json::json!({ "bogus": 1 }))).unwrap_err();
        assert!(err.contains("bogus"), "{err}");
        let err = try_apply_orbital_overrides(&base, &val(serde_json::json!({ "uses": [] }))).unwrap_err();
        assert!(err.contains("uses"), "{err}");
    }

    #[test]
    fn control_a_well_formed_override_merges_and_replaces_as_before() {
        let base = val(serde_json::json!({
            "behavior": "std/std-kanban", "trait": "KanbanBoard",
            "config": { "a": 1, "b": 2 }, "linkedEntity": "Task"
        }));
        let out = try_apply_trait_overrides(
            &base,
            &val(serde_json::json!({ "config": { "b": 3 }, "linkedEntity": "Card" })),
        )
        .unwrap();
        assert_eq!(
            out,
            val(serde_json::json!({
                "behavior": "std/std-kanban", "trait": "KanbanBoard",
                "config": { "a": 1, "b": 3 }, "linkedEntity": "Card"
            }))
        );
    }
}
