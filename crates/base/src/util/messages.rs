//! Message catalogs for `(i18n/t "key" { params })`: every key a behavior
//! writes is qualified with the behavior's own name at lowering
//! (`"hero.title"` in `app std-almadar-home` → `"std-almadar-home:hero.title"`),
//! so one merged catalog per locale serves a whole program without two
//! behaviors' keys colliding, and nothing at runtime has to know which
//! behavior an expression came from.
use crate::json_value::from_json_value;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde_json::Value;
use crate::schema::sexpr::SExpression;

pub const TRANSLATE_OP: &str = "i18n/t";
/// The active locale's reading direction: render-time like `i18n/t`.
pub const DIRECTION_OP: &str = "i18n/direction";
pub const NAMESPACE_SEPARATOR: char = ':';

/// Why a key could not be qualified.
#[derive(Debug, Clone, PartialEq)]
pub enum MessageKeyIssue {
    /// The key is empty or already carries the reserved `:` separator.
    Invalid { path: String, key: String },
}

/// Qualifies every `["i18n/t", "<key>", …]` in `value` with `namespace`.
pub fn qualify_message_keys(value: &mut Value, namespace: &str) -> Vec<MessageKeyIssue> {
    let mut issues = Vec::new();
    walk(value, namespace, "", &mut issues);
    issues
}

fn walk(value: &mut Value, namespace: &str, path: &str, issues: &mut Vec<MessageKeyIssue>) {
    match value {
        Value::Array(items) => {
            if matches!(items.first(), Some(Value::String(op)) if op == TRANSLATE_OP) {
                if let Some(key @ Value::String(_)) = items.get_mut(1) {
                    issues.extend(qualify_message_key_value(key, namespace, &format!("{path}[1]")));
                }
            }
            for (i, item) in items.iter_mut().enumerate() {
                walk(item, namespace, &format!("{path}[{i}]"), issues);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                walk(v, namespace, &format!("{path}.{k}"), issues);
            }
        }
        _ => {}
    }
}

/// Whether `text` is a key the lowering qualified (`<behavior>:<key>`): every literal a program writes in a
/// `MessageKey` slot is one by the time it is validated, so an unqualified one came from a plain string.
pub fn is_qualified_key(text: &str) -> bool {
    text.split_once(NAMESPACE_SEPARATOR).is_some_and(|(ns, key)| !ns.is_empty() && !key.is_empty())
}

/// Qualifies one `MessageKey` written where it is declared or passed. A string literal is qualified; a `@` binding
/// reads a key already qualified where it was written, and any other expression is typed by the checker, so both pass
/// through.
pub fn qualify_message_key_value(value: &mut Value, namespace: &str, path: &str) -> Vec<MessageKeyIssue> {
    match value {
        Value::String(key) if key.starts_with('@') => Vec::new(),
        Value::String(key) if !key.is_empty() && !key.contains(NAMESPACE_SEPARATOR) => {
            *key = format!("{namespace}{NAMESPACE_SEPARATOR}{key}");
            Vec::new()
        }
        Value::String(key) => vec![MessageKeyIssue::Invalid { path: path.to_string(), key: key.clone() }],
        _ => Vec::new(),
    }
}

/// One step into a knob's value: every item of a list, or one member of a record.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyStep {
    Item,
    Field(String),
}

/// The positions in a knob's value that hold a catalog key, read off its declared shape: the value itself
/// (`MessageKey`), each item (`[MessageKey]`), or a `MessageKey` member of a record, at any depth of lists and records.
pub fn message_key_paths(field: &crate::schema::ConfigField) -> Vec<Vec<KeyStep>> {
    match field.field_type.as_str() {
        "MessageKey" => vec![Vec::new()],
        "[MessageKey]" => vec![vec![KeyStep::Item]],
        _ => carried_key_paths(field.items.as_deref(), field.properties.as_deref()),
    }
}

fn carried_key_paths(
    items: Option<&crate::schema::FieldDefinition>,
    properties: Option<&crate::collections::IndexMap<String, crate::schema::FieldDefinition>>,
) -> Vec<Vec<KeyStep>> {
    let mut paths = Vec::new();
    if let Some(item) = items {
        paths.extend(definition_key_paths(item).into_iter().map(|rest| prepend(KeyStep::Item, rest)));
    }
    for (name, member) in properties.into_iter().flatten() {
        paths.extend(definition_key_paths(member).into_iter().map(|rest| prepend(KeyStep::Field(name.clone()), rest)));
    }
    paths
}

fn definition_key_paths(def: &crate::schema::FieldDefinition) -> Vec<Vec<KeyStep>> {
    if matches!(def.field_type, crate::schema::FieldType::MessageKey) {
        return vec![Vec::new()];
    }
    carried_key_paths(def.items.as_deref(), def.properties.as_deref())
}

fn prepend(step: KeyStep, mut rest: Vec<KeyStep>) -> Vec<KeyStep> {
    rest.insert(0, step);
    rest
}

fn at_path<'v>(value: &'v mut Value, path: &[KeyStep], at: String, out: &mut Vec<(String, &'v mut Value)>) {
    match path.split_first() {
        None => out.push((at, value)),
        Some((KeyStep::Item, rest)) => {
            if let Value::Array(items) = value {
                for (i, item) in items.iter_mut().enumerate() {
                    at_path(item, rest, format!("{at}[{i}]"), out);
                }
            }
        }
        Some((KeyStep::Field(name), rest)) => {
            if let Some(member) = value.as_object_mut().and_then(|m| m.get_mut(name)) {
                at_path(member, rest, format!("{at}.{name}"), out);
            }
        }
    }
}

fn each_trait_config_mut(
    schema: &mut crate::schema::OrbitalSchema,
    mut visit: impl FnMut(String, &mut crate::schema::ConfigField),
) {
    use crate::schema::TraitReference;
    for orbital in &mut schema.orbitals {
        for (index, trait_ref) in orbital.traits.iter_mut().enumerate() {
            let (name, config) = match trait_ref {
                TraitReference::Inline(def) => {
                    if !def.config.iter().flatten().any(|(_, f)| !message_key_paths(f).is_empty()) {
                        continue;
                    }
                    let def = std::sync::Arc::make_mut(def);
                    (def.name.clone(), def.config.as_mut())
                }
                TraitReference::Reference { reference, binding, .. } => (
                    binding.name.clone().or_else(|| reference.clone()).unwrap_or_else(|| index.to_string()),
                    binding.config.as_mut(),
                ),
                TraitReference::Bound { body, binding } => {
                    let name = binding.name.clone().unwrap_or_else(|| body.name.clone());
                    (name, std::sync::Arc::make_mut(binding).config.as_mut())
                }
            };
            for (knob, field) in config.into_iter().flatten() {
                visit(format!("{}.{name}.config.{knob}", orbital.name), field);
            }
        }
        let overrides = orbital.reference.as_mut().and_then(|import| import.traits.as_mut());
        for (name, over) in overrides.into_iter().flatten() {
            for (knob, field) in over.0.config.iter_mut().flatten() {
                visit(format!("{}.{name}.config.{knob}", orbital.name), field);
            }
        }
    }
}

/// Qualifies the literal values of every config knob typed `MessageKey` or `[MessageKey]` (a trait's own declaration
/// or a call-site wiring the lowering typed from the atom) with `namespace`, as `i18n/t` literals are.
pub fn qualify_config_message_keys(schema: &mut crate::schema::OrbitalSchema, namespace: &str) -> Vec<MessageKeyIssue> {
    let mut issues = Vec::new();
    each_config_key_slot_mut(schema, |at, slot| issues.extend(qualify_message_key_value(slot, namespace, at)));
    issues
}

/// The inverse of [`qualify_config_message_keys`]: a `MessageKey` knob literal qualified with `namespace` is written
/// back as the bare key its source spelled.
pub fn unqualify_config_message_keys(schema: &mut crate::schema::OrbitalSchema, namespace: &str) {
    let prefix = format!("{namespace}{NAMESPACE_SEPARATOR}");
    each_config_key_slot_mut(schema, |_, slot| {
        if let Value::String(key) = slot {
            if let Some(bare) = key.strip_prefix(&prefix) {
                *key = bare.to_string();
            }
        }
    });
}

fn each_config_key_slot_mut(schema: &mut crate::schema::OrbitalSchema, mut each: impl FnMut(&str, &mut Value)) {
    each_trait_config_mut(schema, |path, field| {
        let paths = message_key_paths(field);
        let Some(default) = field.default.as_mut().filter(|_| !paths.is_empty()) else {
            return;
        };
        let Ok(mut value) = serde_json::to_value(&*default) else { return };
        for key_path in &paths {
            let mut slots = Vec::new();
            at_path(&mut value, key_path, path.clone(), &mut slots);
            for (at, slot) in slots {
                each(&at, slot);
            }
        }
        if let Ok(qualified) = from_json_value(&value) {
            *default = qualified;
        }
    });
}

/// The literal keys every `MessageKey` / `[MessageKey]` config knob holds: catalog keys the program uses through a
/// knob rather than an `i18n/t` literal.
pub fn config_message_keys(schema: &crate::schema::OrbitalSchema) -> Vec<String> {
    use crate::schema::TraitReference;
    let overrides = schema
        .orbitals
        .iter()
        .filter_map(|o| o.reference.as_ref().and_then(|import| import.traits.as_ref()))
        .flatten()
        .flat_map(|(_, over)| over.0.config.iter().flatten());
    let fields = schema
        .orbitals
        .iter()
        .flat_map(|o| &o.traits)
        .flat_map(|t| {
            let (own, body) = match t {
                TraitReference::Inline(def) => (&def.config, None),
                TraitReference::Reference { binding, .. } => (&binding.config, None),
                // A use of a shared body holds only what it overrides: every other knob is the body's.
                TraitReference::Bound { body, binding } => (&binding.config, body.config.as_ref()),
            };
            let kept = body.into_iter().flatten().filter(|(name, _)| !own.as_ref().is_some_and(|own| own.contains_key(*name)));
            own.iter().flatten().chain(kept)
        })
        .chain(overrides);
    let mut keys = Vec::new();
    for (_, field) in fields {
        let paths = message_key_paths(field);
        let Some(default) = field.default.as_ref().filter(|_| !paths.is_empty()) else {
            continue;
        };
        let Ok(mut value) = serde_json::to_value(default) else { continue };
        for key_path in &paths {
            let mut slots = Vec::new();
            at_path(&mut value, key_path, String::new(), &mut slots);
            keys.extend(slots.into_iter().filter_map(|(_, v)| v.as_str()).filter(|k| !k.starts_with('@')).map(str::to_string));
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_str;
    use serde_json::json;

    #[test]
    fn a_literal_key_is_qualified_with_the_behavior_name() {
        let mut v = json!(["render-ui", "main", { "type": "typography", "content": ["i18n/t", "hero.title"] }]);
        assert!(qualify_message_keys(&mut v, "std-almadar-home").is_empty());
        assert_eq!(v[2]["content"], json!(["i18n/t", "std-almadar-home:hero.title"]));
    }

    #[test]
    fn params_are_kept_and_nested_calls_are_qualified() {
        let mut v = json!(["i18n/t", "posts.count", { "n": ["array/len", "@entity.posts"], "label": ["i18n/t", "posts.label"] }]);
        assert!(qualify_message_keys(&mut v, "blog").is_empty());
        assert_eq!(v[1], json!("blog:posts.count"));
        assert_eq!(v[2]["label"], json!(["i18n/t", "blog:posts.label"]));
        assert_eq!(v[2]["n"], json!(["array/len", "@entity.posts"]));
    }

    #[test]
    fn control_other_operators_and_plain_strings_are_untouched() {
        let mut v = json!(["str/concat", "i18n/t", "hero.title"]);
        let before = v.clone();
        assert!(qualify_message_keys(&mut v, "home").is_empty());
        assert_eq!(v, before);
    }

    #[test]
    fn a_binding_or_computed_key_is_left_for_the_type_checker() {
        let mut v = json!({ "a": ["i18n/t", "@config.label"], "b": ["i18n/t", "@n.textKey"], "c": ["i18n/t", ["str/concat", "post.", "@entity.slug"]] });
        let before = v.clone();
        assert!(qualify_message_keys(&mut v, "home").is_empty());
        assert_eq!(v, before);
    }

    #[test]
    fn edge_a_missing_key_is_left_for_the_arity_check() {
        let mut v = json!(["i18n/t"]);
        assert!(qualify_message_keys(&mut v, "home").is_empty());
        assert_eq!(v, json!(["i18n/t"]));
    }

    #[test]
    fn a_qualified_key_has_a_namespace_and_a_key() {
        assert!(is_qualified_key("panel:begin"));
        for text in ["begin", ":begin", "panel:", ""] {
            assert!(!is_qualified_key(text), "{text:?}");
        }
    }

    #[test]
    fn a_message_key_value_qualifies_a_literal() {
        let mut one = json!("begin");
        assert!(qualify_message_key_value(&mut one, "panel", "label").is_empty());
        assert_eq!(one, json!("panel:begin"));

    }

    #[test]
    fn control_a_message_key_binding_or_expression_value_is_untouched() {
        for v in [json!("@config.label"), json!(["str/concat", "a", "b"]), json!(null)] {
            let mut got = v.clone();
            assert!(qualify_message_key_value(&mut got, "panel", "label").is_empty());
            assert_eq!(got, v);
        }
    }

    #[test]
    fn edge_an_empty_or_qualified_message_key_value_is_invalid() {
        let (mut empty, mut qualified) = (json!(""), json!("x:y"));
        assert_eq!(
            qualify_message_key_value(&mut empty, "panel", "labels[0]"),
            vec![MessageKeyIssue::Invalid { path: "labels[0]".into(), key: "".into() }]
        );
        assert_eq!(
            qualify_message_key_value(&mut qualified, "panel", "labels[1]"),
            vec![MessageKeyIssue::Invalid { path: "labels[1]".into(), key: "x:y".into() }]
        );
    }

    #[test]
    fn edge_an_empty_or_already_qualified_key_is_invalid() {
        let mut v = json!([["i18n/t", ""], ["i18n/t", "other:hero.title"]]);
        assert_eq!(
            qualify_message_keys(&mut v, "home"),
            vec![
                MessageKeyIssue::Invalid { path: "[0][1]".into(), key: "".into() },
                MessageKeyIssue::Invalid { path: "[1][1]".into(), key: "other:hero.title".into() },
            ]
        );
    }
}

/// A catalog rule a program breaks. Each maps to one `ORB_I18N_*` code.
#[derive(Debug, Clone, PartialEq)]
pub enum CatalogIssue {
    /// `i18n/t` is used but the program declares no `locales`, or they omit `en`.
    NoLocales,
    /// A catalog file is not a flat object of strings, or names an undeclared locale.
    CatalogInvalid { locale: String, detail: String },
    /// A key is absent from the `en` catalog.
    KeyMissing { key: String },
    /// A key is absent from a declared locale other than `en`.
    KeyUntranslated { key: String, locale: String },
    /// The `{{placeholders}}` of a message differ from the params passed.
    ParamMismatch { key: String, locale: String, expected: Vec<String>, passed: Vec<String> },
    /// The params of an `i18n/t` call are not an object literal.
    ParamsNotLiteral { key: String },
    /// A catalog key no call uses.
    KeyUnused { key: String, locale: String },
    /// An `i18n/t` call names a literal `locale` the app does not declare.
    LocaleUndeclared { key: String, locale: String },
}

impl CatalogIssue {
    pub fn code(&self) -> &'static str {
        match self {
            CatalogIssue::NoLocales => "ORB_I18N_NO_LOCALES",
            CatalogIssue::CatalogInvalid { .. } => "ORB_I18N_CATALOG_INVALID",
            CatalogIssue::KeyMissing { .. } => "ORB_I18N_KEY_MISSING",
            CatalogIssue::KeyUntranslated { .. } => "ORB_I18N_KEY_UNTRANSLATED",
            CatalogIssue::ParamMismatch { .. } | CatalogIssue::ParamsNotLiteral { .. } => {
                "ORB_I18N_PARAM_MISMATCH"
            }
            CatalogIssue::KeyUnused { .. } => "ORB_I18N_KEY_UNUSED",
            CatalogIssue::LocaleUndeclared { .. } => "ORB_I18N_LOCALE_UNDECLARED",
        }
    }

    pub fn message(&self) -> String {
        match self {
            CatalogIssue::NoLocales => {
                "`i18n/t` is used, so the app must declare `locales [en, …]` (including `en`)".to_string()
            }
            CatalogIssue::CatalogInvalid { locale, detail } => format!("catalog `{locale}`: {detail}"),
            CatalogIssue::KeyMissing { key } => format!("key `{key}` is not in the `en` catalog"),
            CatalogIssue::KeyUntranslated { key, locale } => format!("key `{key}` is not in the `{locale}` catalog"),
            CatalogIssue::ParamMismatch { key, locale, expected, passed } => format!(
                "key `{key}` in `{locale}` expects params [{}] but the call passes [{}]",
                expected.join(", "),
                passed.join(", ")
            ),
            CatalogIssue::ParamsNotLiteral { key } => {
                format!("the params of `{key}` must be an object literal so its placeholders can be checked")
            }
            CatalogIssue::KeyUnused { key, locale } => format!("catalog `{locale}` key `{key}` is used by no `i18n/t` call"),
            CatalogIssue::LocaleUndeclared { key, locale } => {
                format!("key `{key}` asks for locale `{locale}`, which the app does not declare in `locales`")
            }
        }
    }
}

struct Call {
    key: String,
    params: Option<Vec<String>>,
    /// The catalog a literal `locale` option names; a computed one is not known before run time.
    locale: Option<String>,
    /// The call passes `count`, so it reads a plural form before the bare key.
    counted: bool,
}

/// The `i18n/t` option naming the catalog to read instead of the active one; never a placeholder.
const LOCALE_OPTION: &str = "locale";

fn collect_calls(value: &Value, prefix: &str, out: &mut Vec<Call>, issues: &mut Vec<CatalogIssue>) {
    match value {
        Value::Array(items) => {
            if let (Some(Value::String(op)), Some(Value::String(qualified))) = (items.first(), items.get(1)) {
                if op == TRANSLATE_OP {
                    if let Some(key) = qualified.strip_prefix(prefix) {
                        let params = match items.get(2) {
                            None => Some(Vec::new()),
                            Some(Value::Object(map)) => {
                                Some(map.keys().filter(|k| k.as_str() != LOCALE_OPTION).cloned().collect())
                            }
                            Some(_) => {
                                issues.push(CatalogIssue::ParamsNotLiteral { key: key.to_string() });
                                None
                            }
                        };
                        let locale = match items.get(2) {
                            Some(Value::Object(map)) => match map.get(LOCALE_OPTION) {
                                Some(Value::String(locale)) if !locale.starts_with('@') => Some(locale.clone()),
                                _ => None,
                            },
                            _ => None,
                        };
                        let counted = matches!(items.get(2), Some(Value::Object(map)) if map.contains_key(COUNT_PARAM));
                        out.push(Call { key: key.to_string(), params, locale, counted });
                    }
                }
            }
            for item in items {
                collect_calls(item, prefix, out, issues);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_calls(v, prefix, out, issues);
            }
        }
        _ => {}
    }
}

fn placeholders(message: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = message;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        let name = after[..end].trim().to_string();
        if !names.contains(&name) {
            names.push(name);
        }
        rest = &after[end + 2..];
    }
    names.sort();
    names
}

/// Checks a program's own `i18n/t` calls (keys qualified with `namespace`)
/// against its catalogs: `catalogs[locale]` is the parsed JSON of that
/// locale's catalog file, or `None` when the file is absent.
pub fn check_catalogs(
    program: &Value,
    knob_keys: &[String],
    namespace: &str,
    locales: Option<&[String]>,
    catalogs: &std::collections::BTreeMap<String, Option<Value>>,
) -> Vec<CatalogIssue> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut issues = Vec::new();
    let mut calls = Vec::new();
    let prefix = format!("{namespace}{NAMESPACE_SEPARATOR}");
    collect_calls(program, &prefix, &mut calls, &mut issues);
    calls.extend(
        knob_keys
            .iter()
            .filter_map(|k| k.strip_prefix(&prefix))
            .map(|key| Call { key: key.to_string(), params: None, locale: None, counted: false }),
    );

    let declared: Vec<String> = locales.map(|l| l.to_vec()).unwrap_or_default();
    if !declared.iter().any(|l| l == "en") {
        if !calls.is_empty() {
            issues.push(CatalogIssue::NoLocales);
        }
        return issues;
    }

    let mut parsed: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (locale, file) in catalogs {
        if !declared.contains(locale) {
            issues.push(CatalogIssue::CatalogInvalid {
                locale: locale.clone(),
                detail: "a catalog for a locale the app does not declare".to_string(),
            });
            continue;
        }
        let Some(file) = file else { continue };
        let Value::Object(map) = file else {
            issues.push(CatalogIssue::CatalogInvalid {
                locale: locale.clone(),
                detail: "must be a JSON object of key → string".to_string(),
            });
            continue;
        };
        let mut messages = BTreeMap::new();
        for (key, v) in map {
            match v {
                Value::String(s) => {
                    messages.insert(key.clone(), s.clone());
                }
                _ => issues.push(CatalogIssue::CatalogInvalid {
                    locale: locale.clone(),
                    detail: format!("key `{key}` must map to a string"),
                }),
            }
        }
        parsed.insert(locale.clone(), messages);
    }

    for call in &calls {
        if let Some(locale) = &call.locale {
            if !declared.contains(locale) {
                issues.push(CatalogIssue::LocaleUndeclared { key: call.key.clone(), locale: locale.clone() });
            }
        }
    }
    let used: BTreeSet<String> = calls.iter().flat_map(|c| plural_lookup_keys(&c.key, c.counted)).collect();
    for locale in &declared {
        let messages = parsed.get(locale);
        for call in &calls {
            let other = format!("{}_other", call.key);
            let fallback = messages.and_then(|m| m.get(&call.key).or_else(|| if call.counted { m.get(&other) } else { None }));
            if fallback.is_none() {
                if locale == "en" {
                    issues.push(CatalogIssue::KeyMissing { key: call.key.clone() });
                } else {
                    issues.push(CatalogIssue::KeyUntranslated { key: call.key.clone(), locale: locale.clone() });
                }
                continue;
            }
            let Some(passed) = &call.params else { continue };
            for form in plural_lookup_keys(&call.key, call.counted) {
                let Some(message) = messages.and_then(|m| m.get(&form)) else { continue };
                let mut passed = passed.clone();
                let mut expected = placeholders(message);
                if form != call.key {
                    passed.retain(|p| p != COUNT_PARAM);
                    expected.retain(|p| p != COUNT_PARAM);
                }
                passed.sort();
                if expected != passed {
                    issues.push(CatalogIssue::ParamMismatch { key: form, locale: locale.clone(), expected, passed });
                }
            }
        }
        for key in messages.into_iter().flat_map(|m| m.keys()) {
            if !used.contains(key.as_str()) {
                issues.push(CatalogIssue::KeyUnused {
                    key: key.clone(),
                    locale: locale.clone(),
                });
            }
        }
    }
    let mut seen = BTreeSet::new();
    issues.retain(|i| seen.insert(format!("{i:?}")));
    issues
}

/// Every catalog key `schema` names as written: each literal `i18n/t` key and each `MessageKey` knob literal. A key
/// read through a binding was written as one of these where it was declared.
pub fn used_message_keys(schema: &crate::schema::OrbitalSchema) -> Result<std::collections::BTreeSet<String>, crate::serde_walk::WalkError> {
    let mut keys: std::collections::BTreeSet<String> = config_message_keys(schema).into_iter().collect();
    {
        use crate::serde_walk::{walk, Step};
        struct Frame {
            hit: bool,
            record: bool,
            counted: bool,
            key: Option<String>,
        }
        let mut stack: Vec<Frame> = Vec::new();
        walk(schema, &mut |step| match step {
            Step::Open => stack.push(Frame { hit: false, record: false, counted: false, key: None }),
            Step::Key(name) => {
                let Some(top) = stack.len().checked_sub(1) else { return };
                stack[top].record = true;
                if name == COUNT_PARAM && top >= 1 && stack[top - 1].hit {
                    stack[top - 1].counted = true;
                }
            }
            Step::Str { at, text } => {
                if let (Some(at), Some(top)) = (at, stack.last_mut()) {
                    if at == 0 {
                        top.hit = text == TRANSLATE_OP;
                    } else if at == 1 && top.hit {
                        top.key = Some(text.to_string());
                    }
                }
            }
            Step::Close => {
                if let Some(frame) = stack.pop().filter(|f| f.hit && !f.record) {
                    if let Some(key) = frame.key.filter(|key| !key.starts_with('@')) {
                        keys.extend(plural_lookup_keys(&key, frame.counted));
                    }
                }
            }
        })?;
    }
    Ok(keys)
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    use crate::json_value::from_json_str;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn program() -> Value {
        json!(["do",
            ["i18n/t", "home:hero.title"],
            ["i18n/t", "home:posts.count", { "n": 3 }],
            ["i18n/t", "atom:other.key"]])
    }
    fn locales() -> Vec<String> {
        vec!["en".into(), "ar".into()]
    }
    fn catalogs(en: Value, ar: Value) -> BTreeMap<String, Option<Value>> {
        [("en".to_string(), Some(en)), ("ar".to_string(), Some(ar))].into_iter().collect()
    }
    fn codes(issues: &[CatalogIssue]) -> Vec<&'static str> {
        issues.iter().map(|i| i.code()).collect()
    }
    fn complete() -> BTreeMap<String, Option<Value>> {
        catalogs(
            json!({ "hero.title": "Hello", "posts.count": "{{n}} posts" }),
            json!({ "hero.title": "مرحبا", "posts.count": "{{n}} مقالات" }),
        )
    }

    fn counted_program() -> Value {
        json!(["do", ["i18n/t", "home:fix.fields", { "count": 2 }]])
    }

    #[test]
    fn a_counted_call_is_satisfied_by_its_plural_forms_and_uses_them() {
        let c = catalogs(
            json!({ "fix.fields_one": "Fix 1 field", "fix.fields_other": "Fix {{count}} fields" }),
            json!({ "fix.fields_other": "{{count}} حقول" }),
        );
        assert!(check_catalogs(&counted_program(), &[], "home", Some(&locales()), &c).is_empty());
    }

    #[test]
    fn control_an_uncounted_call_is_not_satisfied_by_plural_forms() {
        let program = json!(["do", ["i18n/t", "home:fix.fields"]]);
        let c = catalogs(json!({ "fix.fields_other": "Fix fields" }), json!({ "fix.fields_other": "حقول" }));
        let found = codes(&check_catalogs(&program, &[], "home", Some(&locales()), &c));
        assert!(found.contains(&"ORB_I18N_KEY_MISSING"));
        assert!(found.contains(&"ORB_I18N_KEY_UNUSED"));
    }

    #[test]
    fn a_counted_call_needs_an_other_form_or_the_bare_key() {
        let c = catalogs(json!({ "fix.fields_one": "Fix 1 field" }), json!({ "fix.fields_one": "حقل" }));
        let found = codes(&check_catalogs(&counted_program(), &[], "home", Some(&locales()), &c));
        assert!(found.contains(&"ORB_I18N_KEY_MISSING"));
    }

    #[test]
    fn a_plural_form_with_a_stray_placeholder_is_a_mismatch() {
        let c = catalogs(
            json!({ "fix.fields_other": "Fix {{count}} {{thing}}" }),
            json!({ "fix.fields_other": "{{count}} حقول" }),
        );
        assert_eq!(codes(&check_catalogs(&counted_program(), &[], "home", Some(&locales()), &c)), vec!["ORB_I18N_PARAM_MISMATCH"]);
    }

    #[test]
    fn plural_lookup_keys_list_every_form_only_for_a_counted_call() {
        assert_eq!(plural_lookup_keys("k", false), vec!["k".to_string()]);
        let counted = plural_lookup_keys("k", true);
        assert_eq!(counted.len(), PLURAL_CATEGORIES.len() + 1);
        assert!(counted.contains(&"k_few".to_string()) && counted.contains(&"k".to_string()));
    }

    #[test]
    fn control_complete_catalogs_pass_and_other_namespaces_are_ignored() {
        assert!(check_catalogs(&program(), &[], "home", Some(&locales()), &complete()).is_empty());
    }

    #[test]
    fn a_key_missing_from_en_is_reported() {
        let mut c = complete();
        c.insert("en".into(), Some(json!({ "posts.count": "{{n}} posts" })));
        assert_eq!(codes(&check_catalogs(&program(), &[], "home", Some(&locales()), &c)), vec!["ORB_I18N_KEY_MISSING"]);
    }

    #[test]
    fn a_key_missing_from_another_declared_locale_is_untranslated() {
        let mut c = complete();
        c.insert("ar".into(), Some(json!({ "hero.title": "مرحبا" })));
        assert_eq!(codes(&check_catalogs(&program(), &[], "home", Some(&locales()), &c)), vec!["ORB_I18N_KEY_UNTRANSLATED"]);
    }

    #[test]
    fn edge_an_absent_catalog_file_reports_every_key() {
        let mut c = complete();
        c.insert("ar".into(), None);
        assert_eq!(
            codes(&check_catalogs(&program(), &[], "home", Some(&locales()), &c)),
            vec!["ORB_I18N_KEY_UNTRANSLATED", "ORB_I18N_KEY_UNTRANSLATED"]
        );
    }

    #[test]
    fn placeholders_must_match_the_params_in_every_locale() {
        let mut c = complete();
        c.insert("ar".into(), Some(json!({ "hero.title": "مرحبا", "posts.count": "{{count}} مقالات" })));
        let issues = check_catalogs(&program(), &[], "home", Some(&locales()), &c);
        assert_eq!(codes(&issues), vec!["ORB_I18N_PARAM_MISMATCH"]);
    }

    #[test]
    fn a_locale_option_is_not_a_placeholder() {
        let p = json!(["do", ["i18n/t", "home:hero.title", { "locale": "ar" }], ["i18n/t", "home:posts.count", { "n": 3, "locale": "ar" }]]);
        assert!(check_catalogs(&p, &[], "home", Some(&locales()), &complete()).is_empty());
    }

    #[test]
    fn a_literal_locale_the_app_does_not_declare_is_refused() {
        let p = json!(["do", ["i18n/t", "home:hero.title", { "locale": "fr" }], ["i18n/t", "home:posts.count", { "n": 3 }]]);
        let issues = check_catalogs(&p, &[], "home", Some(&locales()), &complete());
        assert_eq!(codes(&issues), vec!["ORB_I18N_LOCALE_UNDECLARED"]);
        assert!(issues[0].message().contains("`fr`"), "{}", issues[0].message());
    }

    #[test]
    fn control_a_computed_locale_is_not_checked_statically() {
        let p = json!(["do", ["i18n/t", "home:hero.title", { "locale": "@entity.lang" }], ["i18n/t", "home:posts.count", { "n": 3 }]]);
        assert!(check_catalogs(&p, &[], "home", Some(&locales()), &complete()).is_empty());
    }

    #[test]
    fn edge_params_that_are_not_an_object_literal_are_rejected() {
        let p = json!(["i18n/t", "home:posts.count", "@config.counts"]);
        let c = catalogs(json!({ "posts.count": "{{n}}" }), json!({ "posts.count": "{{n}}" }));
        assert_eq!(codes(&check_catalogs(&p, &[], "home", Some(&locales()), &c)), vec!["ORB_I18N_PARAM_MISMATCH"]);
    }

    #[test]
    fn an_unused_catalog_key_is_reported() {
        let mut c = complete();
        c.insert("en".into(), Some(json!({ "hero.title": "Hello", "posts.count": "{{n}} posts", "stale": "x" })));
        assert_eq!(codes(&check_catalogs(&program(), &[], "home", Some(&locales()), &c)), vec!["ORB_I18N_KEY_UNUSED"]);
    }

    #[test]
    fn using_i18n_without_locales_is_rejected_and_control_without_calls_is_fine() {
        assert_eq!(codes(&check_catalogs(&program(), &[], "home", None, &BTreeMap::new())), vec!["ORB_I18N_NO_LOCALES"]);
        assert!(check_catalogs(&json!(["do"]), &[], "home", None, &BTreeMap::new()).is_empty());
    }

    #[test]
    fn edge_locales_without_en_are_rejected() {
        let only_ar = vec!["ar".to_string()];
        assert_eq!(codes(&check_catalogs(&program(), &[], "home", Some(&only_ar), &BTreeMap::new())), vec!["ORB_I18N_NO_LOCALES"]);
    }

    #[test]
    fn a_malformed_or_undeclared_catalog_is_invalid() {
        let mut c = complete();
        c.insert("ar".into(), Some(json!({ "hero.title": { "nested": "x" }, "posts.count": "{{n}}" })));
        c.insert("sl".into(), Some(json!({})));
        let found = codes(&check_catalogs(&program(), &[], "home", Some(&locales()), &c));
        assert!(found.iter().filter(|c| **c == "ORB_I18N_CATALOG_INVALID").count() == 2, "{found:?}");
    }

    #[test]
    fn a_knob_key_is_used_and_checked_like_a_literal() {
        let knobs = vec!["home:begin".to_string(), "atom:ignored".to_string()];
        let mut c = complete();
        c.insert("en".into(), Some(json!({ "hero.title": "Hello", "posts.count": "{{n}} posts", "begin": "Begin" })));
        c.insert("ar".into(), Some(json!({ "hero.title": "مرحبا", "posts.count": "{{n}} مقالات", "begin": "ابدأ" })));
        assert!(check_catalogs(&program(), &knobs, "home", Some(&locales()), &c).is_empty());
        assert_eq!(
            codes(&check_catalogs(&program(), &[], "home", Some(&locales()), &c)),
            vec!["ORB_I18N_KEY_UNUSED", "ORB_I18N_KEY_UNUSED"],
            "control: without the knob the key is unused"
        );
    }

    #[test]
    fn edge_a_knob_key_missing_from_en_is_reported() {
        let knobs = vec!["home:begin".to_string()];
        assert_eq!(
            codes(&check_catalogs(&program(), &knobs, "home", Some(&locales()), &complete())),
            vec!["ORB_I18N_KEY_MISSING", "ORB_I18N_KEY_UNTRANSLATED"]
        );
    }

    fn knob_schema() -> crate::schema::OrbitalSchema {
        from_json_value(&json!({
            "name": "panel",
            "orbitals": [{
                "name": "Panel",
                "entity": { "name": "PanelView", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Own", "linkedEntity": "PanelView", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] },
                      "config": {
                        "label": { "type": "MessageKey", "default": "title" },
                        "seasons": { "type": "[MessageKey]", "default": ["spring", "summer"], "items": { "type": "MessageKey" } },
                        "plain": { "type": "string", "default": "not a key" },
                        "options": { "type": "[RasmOption]", "default": [{ "value": "spring", "label": "season.spring" }, { "value": "@x", "label": "@config.other" }],
                          "items": { "type": "object", "properties": {
                            "value": { "name": "value", "type": "string" },
                            "label": { "name": "label", "type": "MessageKey" } } } }
                      } },
                    { "ref": "Button.traits.RasmPressable", "name": "Begin", "config": {
                        "label": { "type": "MessageKey", "default": "begin" },
                        "bound": { "type": "MessageKey", "default": "@config.label" },
                        "id": { "type": "unknown", "default": "begin" }
                    } }
                ]
            }]
        }))
        .expect("schema")
    }

    #[test]
    fn config_knobs_typed_message_key_are_qualified_and_collected() {
        let mut schema = knob_schema();
        assert!(qualify_config_message_keys(&mut schema, "panel").is_empty());
        let json = serde_json::to_string(&schema).unwrap();
        let mut keys = config_message_keys(&schema);
        keys.sort();
        assert_eq!(keys, vec!["panel:begin", "panel:season.spring", "panel:spring", "panel:summer", "panel:title"]);
        assert!(json.contains(r#""value":"spring","label":"panel:season.spring""#), "a key inside a record of a list: {json}");
        assert!(json.contains(r#""value":"@x","label":"@config.other""#), "control: a record's string member and a binding are untouched: {json}");
        assert!(json.contains(r#""default":"not a key""#), "control: a string knob is untouched: {json}");
        assert!(json.contains(r#""default":"@config.label""#), "control: a binding is untouched: {json}");
        assert!(json.contains(r#""id":{"type":"unknown","default":"begin"}"#), "control: an untyped wiring is untouched: {json}");
    }

    #[test]
    fn the_keys_a_program_uses_are_its_literal_calls_and_its_knob_literals() {
        let mut schema = knob_schema();
        assert!(qualify_config_message_keys(&mut schema, "panel").is_empty());
        let crate::schema::TraitReference::Inline(own) = &mut schema.orbitals[0].traits[0] else { panic!("an inline trait") };
        let own = std::sync::Arc::make_mut(own);
        own.state_machine = from_json_value(&json!({ "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "typography",
              "content": ["i18n/t", "panel:hero.title"], "hint": ["i18n/t", "@config.label"] }]] }] })).expect("machine");
        let keys: Vec<String> = used_message_keys(&schema).unwrap().into_iter().collect();
        assert_eq!(keys, vec!["panel:begin", "panel:hero.title", "panel:season.spring", "panel:spring", "panel:summer", "panel:title"]);
    }

    #[test]
    fn a_use_of_a_shared_body_uses_the_keys_the_body_holds_and_its_own_in_place_of_them() {
        use crate::schema::{TraitBinding, TraitReference};
        let mut schema = knob_schema();
        assert!(qualify_config_message_keys(&mut schema, "panel").is_empty());
        let TraitReference::Inline(body) = schema.orbitals[0].traits[0].clone() else { panic!("an inline trait") };
        let whole = config_message_keys(&schema);
        schema.orbitals[0].traits[0] = TraitReference::Bound { body: body.clone(), binding: Default::default() };
        assert_eq!(config_message_keys(&schema), whole, "a use that overrides nothing uses the body's keys");

        let (name, field) = body.config.iter().flatten().find(|(_, f)| message_key_paths(f) == [Vec::new()] && f.default.is_some()).expect("a key knob");
        let replaced = serde_json::to_value(&field.default).unwrap();
        let mut own = field.clone();
        own.default = Some(from_json_value(&json!("panel:own")).expect("default"));
        let binding = TraitBinding { config: Some([(name.clone(), own)].into_iter().collect()), ..Default::default() };
        schema.orbitals[0].traits[0] = TraitReference::Bound { body, binding: std::sync::Arc::new(binding) };
        let keys = config_message_keys(&schema);
        assert!(keys.contains(&"panel:own".to_string()), "{keys:?}");
        assert_eq!(keys.len(), whole.len(), "the replaced key {replaced} is not used: {keys:?}");
    }

    #[test]
    fn control_a_program_with_no_calls_and_no_key_knobs_uses_no_key() {
        let schema: crate::schema::OrbitalSchema = from_json_value(&json!({ "name": "bare", "orbitals": [{ "name": "Bare",
            "entity": { "name": "BareView", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": [] }] }))
            .expect("schema");
        assert!(used_message_keys(&schema).unwrap().is_empty());
    }

    #[test]
    fn unqualifying_config_knobs_restores_the_bare_keys_the_source_wrote() {
        let original = serde_json::to_string(&knob_schema()).unwrap();
        let mut schema = knob_schema();
        assert!(qualify_config_message_keys(&mut schema, "panel").is_empty());
        unqualify_config_message_keys(&mut schema, "panel");
        assert_eq!(serde_json::to_string(&schema).unwrap(), original);

        let mut other = knob_schema();
        assert!(qualify_config_message_keys(&mut other, "panel").is_empty());
        unqualify_config_message_keys(&mut other, "elsewhere");
        assert!(config_message_keys(&other).iter().all(|k| k.starts_with("panel:")), "control: another namespace's keys stay qualified");
    }

    #[test]
    fn edge_a_qualified_knob_value_is_invalid() {
        let mut schema = knob_schema();
        let json = serde_json::to_string(&schema).unwrap().replace(r#""default":"title""#, r#""default":"x:title""#);
        schema = from_json_str(&json).unwrap();
        assert_eq!(
            qualify_config_message_keys(&mut schema, "panel"),
            vec![MessageKeyIssue::Invalid { path: "Panel.Own.config.label".into(), key: "x:title".into() }]
        );
    }
}

/// `i18n/t` and `@locale` are render-time: the client's I18nProvider holds
/// the active locale's catalog. Every use outside a `render-ui` effect (a
/// guard, a `set`, an emit payload, a tick) is reported by path.
pub fn render_only_violations(program: &crate::schema::types::OrbitalSchema) -> Vec<String> {
    use crate::schema::types::TraitReference;
    let mut out = Vec::new();
    for (oi, orbital) in program.orbitals.iter().enumerate() {
        for (ti, tr) in orbital.traits.iter().enumerate() {
            let TraitReference::Inline(tr) = tr else {
                continue;
            };
            let base = format!("orbitals[{oi}].traits[{ti}]");
            for (ri, row) in tr.state_machine.transitions.iter().enumerate() {
                let at = format!("{base}.stateMachine.transitions[{ri}]");
                scan_row(row.guard.as_ref(), row.effects.iter().flatten(), &at, &mut out);
            }
            for (ri, row) in tr.ticks.iter().flatten().enumerate() {
                scan_row(row.guard.as_ref(), row.effects.iter(), &format!("{base}.ticks[{ri}]"), &mut out);
            }
            for (ri, row) in tr.listens.iter().flat_map(|l| l.iter()).enumerate() {
                scan_row(row.guard.as_ref(), std::iter::empty(), &format!("{base}.listens[{ri}]"), &mut out);
            }
        }
    }
    out
}

fn scan_row<'a>(
    guard: Option<&SExpression>,
    effects: impl Iterator<Item = &'a SExpression>,
    at: &str,
    out: &mut Vec<String>,
) {
    if let Some(guard) = guard {
        scan(guard, &format!("{at}.guard"), out);
    }
    for (ei, effect) in effects.enumerate() {
        if effect.as_array().and_then(|items| items.first()).and_then(SExpression::as_str) != Some("render-ui") {
            scan(effect, &format!("{at}.effects[{ei}]"), out);
        }
    }
}

fn scan(value: &SExpression, path: &str, out: &mut Vec<String>) {
    match value {
        SExpression::String(s) if s.as_str() == "@locale" || s.starts_with("@locale.") => out.push(path.to_string()),
        SExpression::Array(items) => {
            if items.first().and_then(SExpression::as_str) == Some("render-ui") {
                return;
            }
            if matches!(items.first().and_then(SExpression::as_str), Some(TRANSLATE_OP | DIRECTION_OP)) {
                out.push(path.to_string());
                return;
            }
            for (i, item) in items.iter().enumerate() {
                scan(item, &format!("{path}[{i}]"), out);
            }
        }
        SExpression::Object(map) => {
            for (k, v) in map.iter() {
                scan(v, &format!("{path}.{k}"), out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod render_only_tests {
    use super::*;
    use crate::json_value::from_json_value;
    use crate::schema::types::OrbitalSchema;
    use serde_json::{json, Value};

    fn schema(trait_body: Value) -> OrbitalSchema {
        let mut body = json!({ "name": "T", "stateMachine": { "states": [{ "name": "s", "isInitial": true }], "transitions": [] } });
        for (k, v) in trait_body.as_object().unwrap() {
            body[k] = v.clone();
        }
        from_json_value(&json!({
            "name": "app", "typeContractVersion": 1,
            "orbitals": [{ "name": "O", "entity": { "name": "E", "fields": [{ "name": "id", "type": "string" }] }, "traits": [body] }]
        }))
        .unwrap()
    }

    fn program(transition: Value) -> OrbitalSchema {
        let mut t = json!({ "from": "s", "to": "s", "event": "GO" });
        for (k, v) in transition.as_object().unwrap() {
            t[k] = v.clone();
        }
        schema(json!({ "stateMachine": { "states": [{ "name": "s", "isInitial": true }], "transitions": [t] } }))
    }

    #[test]
    fn control_inside_render_ui_is_allowed() {
        let p = program(json!({ "effects": [["render-ui", "main", { "content": ["i18n/t", "a:b"], "dir": "@locale" }]] }));
        assert!(render_only_violations(&p).is_empty());
    }

    #[test]
    fn the_locale_direction_outside_render_ui_is_reported() {
        let p = program(json!({ "effects": [["set", "@entity.dir", ["i18n/direction"]]] }));
        assert_eq!(render_only_violations(&p).len(), 1);
        let ok = program(json!({ "effects": [["render-ui", "main", { "type": "canvas", "direction": ["i18n/direction"] }]] }));
        assert!(render_only_violations(&ok).is_empty(), "control: inside render-ui");
    }

    #[test]
    fn inside_a_set_effect_is_reported() {
        let p = program(json!({ "effects": [["set", "@entity.title", ["i18n/t", "a:b"]]] }));
        assert_eq!(render_only_violations(&p), vec!["orbitals[0].traits[0].stateMachine.transitions[0].effects[0][2]"]);
    }

    #[test]
    fn a_guard_reading_locale_is_reported() {
        let p = program(json!({ "guard": ["=", "@locale", "ar"], "effects": [] }));
        assert_eq!(render_only_violations(&p), vec!["orbitals[0].traits[0].stateMachine.transitions[0].guard[1]"]);
    }

    #[test]
    fn edge_render_ui_nested_in_do_is_allowed() {
        let p = program(json!({ "effects": [["do", ["render-ui", "main", { "content": ["i18n/t", "a:b"] }]]] }));
        assert!(render_only_violations(&p).is_empty());
    }

    #[test]
    fn a_tick_effect_and_a_listen_guard_are_read_at_their_paths() {
        let p = schema(json!({
            "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.t", { "label": ["i18n/t", "a:b"] }]] }],
            "listens": [{ "event": "X", "triggers": "Y", "guard": ["=", "@locale.code", "ar"] }]
        }));
        assert_eq!(
            render_only_violations(&p),
            vec!["orbitals[0].traits[0].ticks[0].effects[0][2].label", "orbitals[0].traits[0].listens[0].guard[1]"]
        );
    }
}

/// Locales written right to left; every other locale is left to right.
pub const RTL_LOCALES: &[&str] = &["ar", "he", "fa", "ur"];

pub fn locale_direction(locale: &str) -> &'static str {
    if RTL_LOCALES.contains(&locale) {
        "rtl"
    } else {
        "ltr"
    }
}

/// The `i18n/t` param whose number picks a plural form: `key_<category>`, then `key_other`, then `key`.
pub const COUNT_PARAM: &str = "count";

/// Every CLDR cardinal category a `key_<category>` form may name.
pub const PLURAL_CATEGORIES: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

/// The catalog keys an `i18n/t` call of `key` may read: with a `count` param its plural forms and the bare key.
pub fn plural_lookup_keys(key: &str, counted: bool) -> Vec<String> {
    let mut keys: Vec<String> =
        if counted { PLURAL_CATEGORIES.iter().map(|c| format!("{key}_{c}")).collect() } else { Vec::new() };
    keys.push(key.to_string());
    keys
}

/// The CLDR cardinal plural category of `n` in `locale` (its language subtag):
/// `zero`, `one`, `two`, `few`, `many` or `other`, as `Intl.PluralRules` gives it.
pub fn plural_category(locale: &str, n: f64) -> &'static str {
    let language = locale.split(['-', '_']).next().unwrap_or("");
    let integer = n.fract() == 0.0 && n.is_finite();
    let i = n.abs().trunc();
    match language {
        "sl" => {
            if !integer {
                return "few";
            }
            match i % 100.0 {
                1.0 => "one",
                2.0 => "two",
                r if r == 3.0 || r == 4.0 => "few",
                _ => "other",
            }
        }
        "ar" => {
            if !integer {
                return "other";
            }
            let r = i % 100.0;
            match i {
                0.0 => "zero",
                1.0 => "one",
                2.0 => "two",
                _ if (3.0..=10.0).contains(&r) => "few",
                _ if (11.0..=99.0).contains(&r) => "many",
                _ => "other",
            }
        }
        _ => {
            if integer && i == 1.0 {
                "one"
            } else {
                "other"
            }
        }
    }
}

#[cfg(test)]
mod plural_tests {
    use super::plural_category;

    #[test]
    fn slovenian_arabic_and_english_categories() {
        assert_eq!(plural_category("sl", 1.0), "one");
        assert_eq!(plural_category("sl", 2.0), "two");
        assert_eq!(plural_category("sl", 4.0), "few");
        assert_eq!(plural_category("sl", 5.0), "other");
        assert_eq!(plural_category("sl", 101.0), "one");
        assert_eq!(plural_category("ar", 0.0), "zero");
        assert_eq!(plural_category("ar", 7.0), "few");
        assert_eq!(plural_category("ar", 11.0), "many");
        assert_eq!(plural_category("ar", 100.0), "other");
        assert_eq!(plural_category("en", 1.0), "one");
        assert_eq!(plural_category("en", 2.0), "other");
        assert_eq!(plural_category("en", 1.5), "other");
    }
}

/// The locale a page path renders under: the declared locale its first segment names, else the viewer's when it is a
/// declared one, else the first declared (`None` with no locales).
pub fn viewer_locale_of_path<'a>(locales: &'a [String], path: &str, viewer: Option<&str>) -> Option<&'a str> {
    let first = path.split(['?', '#']).next().unwrap_or("").trim_start_matches('/').split('/').next().unwrap_or("");
    let declared = |name: &str| locales.iter().find(|l| l.as_str() == name);
    declared(first)
        .or_else(|| viewer.and_then(declared))
        .or_else(|| locales.first())
        .map(String::as_str)
}

/// The locale a page path belongs to with no viewer: the one its first segment names, else the first declared.
pub fn locale_of_path<'a>(locales: &'a [String], path: &str) -> Option<&'a str> {
    viewer_locale_of_path(locales, path, None)
}

/// Every explicit translation group (`translationOf`) in which one locale holds
/// more than one page, as `(group, locale, paths)` in first-seen order — such a
/// group has no single page per language to link as an alternate.
pub fn duplicate_translation_locales<'a>(
    pages: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    locales: &[String],
) -> Vec<(String, String, Vec<String>)> {
    let mut seen: Vec<(String, String, Vec<String>)> = Vec::new();
    for (path, group) in pages {
        let (Some(group), Some(locale)) = (group, locale_of_path(locales, path)) else {
            continue;
        };
        match seen.iter_mut().find(|(g, l, _)| g == group && l == locale) {
            Some((_, _, paths)) => paths.push(path.to_string()),
            None => seen.push((group.to_string(), locale.to_string(), vec![path.to_string()])),
        }
    }
    seen.retain(|(_, _, paths)| paths.len() > 1);
    seen
}
