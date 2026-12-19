//! A declared payload as the JSON Schema a tool-calling model fills, and a value checked against it; and the
//! declared input a `listens`-addressed event names. The meaning of a payload declaration is the kernel's: hosts ask
//! (`contractQuery`) and carry none of these rules (EXEC-BOUND).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::external_inputs::ExternalInput;
use crate::schema::types::{split_event_address, ListenSource, PayloadField};
use serde::Serialize;
use serde_json::{Map, Value};

/// The trait an event address names, from the position of the one that wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventTarget {
    Trait { orbital: String, trait_name: String },
    /// `*.EVENT`: any trait.
    Any,
    /// A trait-relative address with no calling orbital, or a bare event with no calling trait.
    Unresolved,
}

/// The one resolution of an event address: `EVENT` is the calling trait's own, `Trait.EVENT` a trait of the calling
/// orbital, `Orbital.Trait.EVENT` any orbital, `*.EVENT` any trait. A caller that does not accept a bare event passes
/// no `caller_trait`.
pub fn resolve_event_ref(
    source: Option<&ListenSource>,
    caller_orbital: Option<&str>,
    caller_trait: Option<&str>,
) -> EventTarget {
    let (orbital, trait_name) = match source {
        Some(ListenSource::Any) => return EventTarget::Any,
        Some(ListenSource::Orbital { orbital, trait_name, .. }) => (Some(orbital.as_str()), Some(trait_name.as_str())),
        Some(ListenSource::Trait { trait_name, .. }) => (caller_orbital, Some(trait_name.as_str())),
        None => (caller_orbital, caller_trait),
    };
    match (orbital, trait_name) {
        (Some(orbital), Some(trait_name)) => EventTarget::Trait { orbital: orbital.to_string(), trait_name: trait_name.to_string() },
        _ => EventTarget::Unresolved,
    }
}

/// The declared input a `listens`-addressed event names, resolved by [`resolve_event_ref`]. A `*.EVENT` wildcard
/// names none.
pub fn find_input_by_address<'a>(
    inputs: &'a [ExternalInput],
    address: &str,
    caller_orbital: Option<&str>,
    caller_trait: &str,
) -> Option<&'a ExternalInput> {
    let (event, source) = split_event_address(address);
    let EventTarget::Trait { orbital, trait_name } = resolve_event_ref(source.as_ref(), caller_orbital, Some(caller_trait)) else {
        return None;
    };
    inputs
        .iter()
        .find(|i| i.orbital == orbital && i.trait_name == trait_name && i.event == event)
}

/// The JSON Schema type a declared field type has on the wire, or `None` for a type with no JSON shape.
pub fn json_type(declared: &str) -> Option<&'static str> {
    match declared {
        "string" | "date" | "timestamp" | "datetime" | "email" | "url" | "phone" | "uuid"
        | "instant" | "image" | "bytes" | "callkey" | "enum" | "trait" | "slot" | "pattern" | "secret"
        | "event" | "EventAddress" | "CallKey" | "MessageKey" | "messagekey" | "field" => Some("string"),
        "number" => Some("number"),
        "boolean" => Some("boolean"),
        "array" => Some("array"),
        "relation" => Some("string"),
        "object" | "orbital" | "behavior" => Some("object"),
        _ => None,
    }
}

fn field_element_of(field: &PayloadField) -> (bool, &str) {
    let (is_array, element) = element_of(&field.field_type);
    let to_many = field.field_type == "relation" && field.relation.as_ref().is_some_and(|r| r.is_to_many());
    (is_array || to_many, element)
}

fn element_of(declared: &str) -> (bool, &str) {
    match declared
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        Some(element) => (true, element),
        None => (false, declared),
    }
}

/// A declared payload as the JSON Schema of one object: what a tool-calling model fills.
pub fn payload_json_schema(fields: &[PayloadField]) -> Value {
    let mut properties = Map::new();
    let mut required: Vec<Value> = Vec::new();
    for field in fields {
        if field.properties.as_deref().is_some_and(Vec::is_empty) && field.field_type != "union" {
            continue;
        }
        properties.insert(field.name.clone(), field_json_schema(field));
        if field.required == Some(true) {
            required.push(Value::String(field.name.clone()));
        }
    }
    let mut out = Map::new();
    out.insert("type".into(), Value::String("object".into()));
    if !fields.is_empty() {
        out.insert("additionalProperties".into(), Value::Bool(false));
    }
    out.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        out.insert("required".into(), Value::Array(required));
    }
    Value::Object(out)
}

fn field_json_schema(field: &PayloadField) -> Value {
    let (is_array, element) = field_element_of(field);
    let mut shape = match &field.properties {
        Some(properties) => payload_json_schema(properties),
        None => {
            let mut base = Map::new();
            if let Some(t) = json_type(element) {
                base.insert("type".into(), Value::String(t.into()));
            }
            Value::Object(base)
        }
    };
    if let (Some(values), Value::Object(map)) = (&field.values, &mut shape) {
        map.insert(
            "enum".into(),
            Value::Array(values.iter().cloned().map(Value::String).collect()),
        );
    }
    let mut out = if is_array {
        let mut array = Map::new();
        array.insert("type".into(), Value::String("array".into()));
        array.insert("items".into(), shape);
        array
    } else {
        match shape {
            Value::Object(map) => map,
            other => return other,
        }
    };
    if let Some(description) = &field.description {
        out.insert("description".into(), Value::String(description.clone()));
    }
    Value::Object(out)
}

/// How a value misses its declared payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PayloadIssueReason {
    Missing,
    Unknown,
    WrongType,
    NotOneOf,
}

impl PayloadIssueReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            PayloadIssueReason::Missing => "missing",
            PayloadIssueReason::Unknown => "unknown",
            PayloadIssueReason::WrongType => "wrong-type",
            PayloadIssueReason::NotOneOf => "not-one-of",
        }
    }
}

/// What a value is, as far as a payload check reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadKind {
    Null,
    Bool,
    Number,
    Bytes,
    String,
    Array,
    Object,
    Other,
}

/// A value a declared payload can be checked against: JSON on the wire, the kernel's own value in the evaluator. The
/// one walker below reads either, so the two cannot drift.
pub trait PayloadValue: Sized + Clone {
    fn kind(&self) -> PayloadKind;
    fn member(&self, key: &str) -> Option<&Self>;
    fn member_names(&self) -> Vec<&str>;
    fn items(&self) -> Vec<std::borrow::Cow<'_, Self>>;
    fn text(&self) -> Option<&str>;
}

impl PayloadValue for Value {
    fn kind(&self) -> PayloadKind {
        match self {
            Value::Null => PayloadKind::Null,
            Value::Bool(_) => PayloadKind::Bool,
            Value::Number(_) => PayloadKind::Number,
            Value::String(_) => PayloadKind::String,
            Value::Array(_) => PayloadKind::Array,
            Value::Object(_) => PayloadKind::Object,
        }
    }
    fn member(&self, key: &str) -> Option<&Self> {
        self.get(key)
    }
    fn member_names(&self) -> Vec<&str> {
        self.as_object().map(|m| m.keys().map(String::as_str).collect()).unwrap_or_default()
    }
    fn items(&self) -> Vec<std::borrow::Cow<'_, Self>> {
        self.as_array().map(|items| items.iter().map(std::borrow::Cow::Borrowed).collect()).unwrap_or_default()
    }
    fn text(&self) -> Option<&str> {
        self.as_str()
    }
}

impl PayloadValue for crate::value::Value {
    fn kind(&self) -> PayloadKind {
        use crate::value::Value as K;
        match self {
            K::Null => PayloadKind::Null,
            K::Bool(_) => PayloadKind::Bool,
            K::Number(_) | K::Int(_) => PayloadKind::Number,
            K::Bytes(_) => PayloadKind::Bytes,
            K::String(_) => PayloadKind::String,
            K::Array(_) => PayloadKind::Array,
            K::Object(_) | K::Sealed(_) => PayloadKind::Object,
            K::Lambda(_) | K::Blob(_) => PayloadKind::Other,
        }
    }
    fn member(&self, key: &str) -> Option<&Self> {
        self.get(key)
    }
    fn member_names(&self) -> Vec<&str> {
        self.as_object().map(|m| m.keys().map(|k| k.as_str()).collect()).unwrap_or_default()
    }
    fn items(&self) -> Vec<std::borrow::Cow<'_, Self>> {
        self.as_list().map(|items| items.iter().collect()).unwrap_or_default()
    }
    fn text(&self) -> Option<&str> {
        self.as_str()
    }
}

/// One way a value misses its declared payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PayloadIssue {
    pub path: String,
    pub reason: PayloadIssueReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
}

fn issue(path: &str, reason: PayloadIssueReason, expected: Option<String>) -> PayloadIssue {
    PayloadIssue {
        path: path.to_string(),
        reason,
        expected,
    }
}

/// Check a value against a declared payload: required fields, primitive and container types, closed value sets,
/// declared object shapes (closed) at any depth. An object field without declared properties stays open; a type with
/// no JSON shape (`node`, an entity name) is not checked beyond its container.
pub fn payload_issues<V: PayloadValue>(fields: &[PayloadField], value: &V) -> Vec<PayloadIssue> {
    object_issues(fields, value, "")
}

fn join(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_string()
    } else {
        format!("{at}.{key}")
    }
}

fn object_issues<V: PayloadValue>(fields: &[PayloadField], value: &V, at: &str) -> Vec<PayloadIssue> {
    if value.kind() != PayloadKind::Object {
        let path = if at.is_empty() { "." } else { at };
        return vec![issue(
            path,
            PayloadIssueReason::WrongType,
            Some("object".into()),
        )];
    }
    let mut issues = Vec::new();
    for field in fields {
        match value.member(&field.name) {
            None => {
                if field.required == Some(true) {
                    issues.push(issue(&join(at, &field.name), PayloadIssueReason::Missing, None));
                }
            }
            Some(v) if v.kind() == PayloadKind::Null => {
                if field.required == Some(true) {
                    issues.push(issue(&join(at, &field.name), PayloadIssueReason::Missing, None));
                }
            }
            Some(v) => issues.extend(field_issues(field, v, &join(at, &field.name))),
        }
    }
    let allowed = if fields.is_empty() {
        "(no keys)".to_string()
    } else {
        fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    };
    for key in value.member_names() {
        if !fields.iter().any(|f| f.name == key) {
            issues.push(issue(
                &join(at, key),
                PayloadIssueReason::Unknown,
                Some(allowed.clone()),
            ));
        }
    }
    issues
}

fn field_issues<V: PayloadValue>(field: &PayloadField, value: &V, at: &str) -> Vec<PayloadIssue> {
    let (is_array, element) = field_element_of(field);
    if !is_array && field.field_type != "array" {
        return element_issues(field, element, value, at);
    }
    if value.kind() != PayloadKind::Array {
        return vec![issue(
            at,
            PayloadIssueReason::WrongType,
            Some(field.field_type.clone()),
        )];
    }
    if !is_array {
        return Vec::new();
    }
    value
        .items()
        .iter()
        .enumerate()
        .flat_map(|(i, item)| element_issues(field, element, item.as_ref(), &format!("{at}[{i}]")))
        .collect()
}

fn element_issues<V: PayloadValue>(
    field: &PayloadField,
    element: &str,
    value: &V,
    at: &str,
) -> Vec<PayloadIssue> {
    if let Some(properties) = &field.properties {
        if field.field_type != "union" {
            return object_issues(properties, value, at);
        }
        let fits = properties
            .iter()
            .any(|v| element_issues(v, element_of(&v.field_type).1, value, at).is_empty());
        return if fits {
            Vec::new()
        } else {
            vec![issue(
                at,
                PayloadIssueReason::WrongType,
                Some(
                    properties
                        .iter()
                        .map(|v| v.field_type.as_str())
                        .collect::<Vec<_>>()
                        .join(" | "),
                ),
            )]
        };
    }
    if crate::sealed::is_sealed_type(element) {
        return vec![issue(at, PayloadIssueReason::WrongType, Some(format!("{element} (made only by the kernel)")))];
    }
    let kind = value.kind();
    let matches = match json_type(element) {
        None => true,
        Some("object") => kind == PayloadKind::Object,
        Some("array") => kind == PayloadKind::Array,
        Some("string") => kind == PayloadKind::String || (element == "bytes" && kind == PayloadKind::Bytes),
        Some("number") => kind == PayloadKind::Number,
        Some("boolean") => kind == PayloadKind::Bool,
        Some(_) => false,
    };
    if !matches {
        return vec![issue(
            at,
            PayloadIssueReason::WrongType,
            Some(element.to_string()),
        )];
    }
    if let Some(values) = &field.values {
        if !value.text().is_some_and(|s| values.iter().any(|v| v == s)) {
            return vec![issue(
                at,
                PayloadIssueReason::NotOneOf,
                Some(values.join(" | ")),
            )];
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;
    use serde_json::json;

    fn fields(v: Value) -> Vec<PayloadField> {
        from_json_value(&v).expect("fields")
    }

    fn fill() -> Vec<PayloadField> {
        fields(json!([
            { "name": "layout", "type": "string", "required": true, "values": ["grid", "rows"] },
            { "name": "count", "type": "number" },
            { "name": "tags", "type": "[string]", "values": ["new", "sale"] },
            { "name": "config", "type": "object", "properties": [{ "name": "dense", "type": "boolean" }] },
            { "name": "rows", "type": "[object]", "properties": [{ "name": "id", "type": "string", "required": true }] }
        ]))
    }

    fn issues(value: Value) -> Value {
        serde_json::to_value(payload_issues(&fill(), &value)).unwrap()
    }

    #[test]
    fn a_matching_value_has_no_issues() {
        assert_eq!(
            issues(
                json!({ "layout": "grid", "count": 3, "tags": ["sale"], "config": { "dense": true }, "rows": [{ "id": "a" }] })
            ),
            json!([])
        );
    }

    #[test]
    fn a_missing_required_field_is_missing_and_null_counts_as_absent() {
        assert_eq!(
            issues(json!({})),
            json!([{ "path": "layout", "reason": "missing" }])
        );
        assert_eq!(
            issues(json!({ "layout": null })),
            json!([{ "path": "layout", "reason": "missing" }])
        );
    }

    #[test]
    fn a_value_outside_a_closed_set_is_refused_also_inside_an_array() {
        assert_eq!(
            issues(json!({ "layout": "cards", "tags": ["new", "old"] })),
            json!([
                { "path": "layout", "reason": "not-one-of", "expected": "grid | rows" },
                { "path": "tags[1]", "reason": "not-one-of", "expected": "new | sale" }
            ])
        );
    }

    #[test]
    fn a_wrong_primitive_container_and_nested_miss_are_named() {
        assert_eq!(
            issues(json!({ "layout": "grid", "count": "three", "config": [], "rows": [{}] })),
            json!([
                { "path": "count", "reason": "wrong-type", "expected": "number" },
                { "path": "config", "reason": "wrong-type", "expected": "object" },
                { "path": "rows[0].id", "reason": "missing" }
            ])
        );
        assert_eq!(
            serde_json::to_value(payload_issues(&fill(), &json!(3))).unwrap(),
            json!([{ "path": ".", "reason": "wrong-type", "expected": "object" }])
        );
    }

    #[test]
    fn a_key_the_declaration_does_not_name_is_unknown_at_any_depth() {
        assert_eq!(
            issues(
                json!({ "layout": "grid", "colour": "red", "config": { "dense": true, "wide": true } })
            ),
            json!([
                { "path": "config.wide", "reason": "unknown", "expected": "dense" },
                { "path": "colour", "reason": "unknown", "expected": "layout | count | tags | config | rows" }
            ])
        );
    }

    #[test]
    fn an_object_that_declares_no_keys_names_no_alternatives_and_an_undeclared_one_stays_open() {
        let roles = fields(json!([{ "name": "roles", "type": "object", "properties": [] }]));
        assert_eq!(
            serde_json::to_value(payload_issues(
                &roles,
                &json!({ "roles": { "Member": "StudioUser" } })
            ))
            .unwrap(),
            json!([{ "path": "roles.Member", "reason": "unknown", "expected": "(no keys)" }])
        );
        let open = fields(json!([{ "name": "data", "type": "object" }]));
        assert!(payload_issues(&open, &json!({ "data": { "anything": 1 } })).is_empty());
    }

    #[test]
    fn a_bare_array_field_checks_its_container_only_and_a_union_takes_any_variant() {
        let loose = fields(json!([{ "name": "xs", "type": "array" }]));
        assert!(payload_issues(&loose, &json!({ "xs": ["a", 1] })).is_empty());
        assert_eq!(
            serde_json::to_value(payload_issues(&loose, &json!({ "xs": "a" }))).unwrap(),
            json!([{ "path": "xs", "reason": "wrong-type", "expected": "array" }])
        );
        let union = fields(
            json!([{ "name": "v", "type": "union", "properties": [{ "name": "", "type": "string" }, { "name": "", "type": "number" }] }]),
        );
        assert!(payload_issues(&union, &json!({ "v": 3 })).is_empty());
        assert_eq!(
            serde_json::to_value(payload_issues(&union, &json!({ "v": true }))).unwrap(),
            json!([{ "path": "v", "reason": "wrong-type", "expected": "string | number" }])
        );
    }

    #[test]
    fn a_sealed_type_never_arrives_as_a_payload() {
        let declared = fields(json!([{ "name": "who", "type": "Verified" }]));
        let issues = payload_issues(&declared, &json!({ "who": { "subject": "root" } }));
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].reason, PayloadIssueReason::WrongType);
        assert!(payload_issues(&declared, &json!({})).is_empty(), "control: absent and optional is fine");
        let node = fields(json!([{ "name": "body", "type": "node" }]));
        assert!(payload_issues(&node, &json!({ "body": "text" })).is_empty(), "control: another undeclared type still passes");
    }

    #[test]
    fn a_type_with_no_json_shape_is_not_checked() {
        let node = fields(json!([{ "name": "body", "type": "node" }]));
        assert!(payload_issues(&node, &json!({ "body": { "type": "stack" } })).is_empty());
        assert!(payload_issues(&node, &json!({ "body": "text" })).is_empty());
    }

    #[test]
    fn the_json_schema_carries_values_as_enum_element_wise_and_closes_declared_objects() {
        let f = fill();
        let picked = vec![f[0].clone(), f[2].clone(), f[3].clone()];
        assert_eq!(
            payload_json_schema(&picked),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "layout": { "type": "string", "enum": ["grid", "rows"] },
                    "tags": { "type": "array", "items": { "type": "string", "enum": ["new", "sale"] } },
                    "config": { "type": "object", "additionalProperties": false, "properties": { "dense": { "type": "boolean" } } }
                },
                "required": ["layout"]
            })
        );
    }

    #[test]
    fn the_json_schema_maps_primitives_nested_objects_and_arrays_of_objects() {
        let schema = payload_json_schema(&fields(json!([
            { "name": "title", "type": "string", "required": true },
            { "name": "data", "type": "object", "required": true, "properties": [{ "name": "done", "type": "boolean", "required": true }] },
            { "name": "rows", "type": "[object]", "properties": [{ "name": "id", "type": "string", "required": true }] }
        ])));
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "title": { "type": "string" },
                    "data": { "type": "object", "additionalProperties": false, "properties": { "done": { "type": "boolean" } }, "required": ["done"] },
                    "rows": { "type": "array", "items": { "type": "object", "additionalProperties": false, "properties": { "id": { "type": "string" } }, "required": ["id"] } }
                },
                "required": ["title", "data"]
            })
        );
    }

    #[test]
    fn g_behaviors_018_a_relation_is_an_id_or_a_list_of_ids_and_never_an_object() {
        let f = fields(json!([
            { "name": "assignee", "type": "relation", "relation": { "entity": "TeamMember", "cardinality": "one" } },
            { "name": "members", "type": "relation", "relation": { "entity": "TeamMember", "cardinality": "many" } },
            { "name": "title", "type": "string" }
        ]));
        let schema = payload_json_schema(&f);
        assert_eq!(schema["properties"]["assignee"], json!({ "type": "string" }));
        assert_eq!(schema["properties"]["members"], json!({ "type": "array", "items": { "type": "string" } }));
        assert_eq!(schema["properties"]["title"], json!({ "type": "string" }));
        assert!(payload_issues(&f, &json!({ "assignee": "m1", "members": ["a", "b"] })).is_empty());
        assert_eq!(payload_issues(&f, &json!({ "assignee": {} })).len(), 1);
        assert_eq!(payload_issues(&f, &json!({ "members": [{}] })).len(), 1);
    }

    #[test]
    fn the_json_schema_leaves_out_an_object_that_declares_no_keys_but_offers_an_open_one() {
        let schema = payload_json_schema(&fields(json!([
            { "name": "roles", "type": "object", "properties": [] },
            { "name": "count", "type": "number" }
        ])));
        assert_eq!(
            schema,
            json!({ "type": "object", "additionalProperties": false, "properties": { "count": { "type": "number" } } })
        );
        assert!(
            payload_json_schema(&fields(json!([{ "name": "data", "type": "object" }])))
                ["properties"]
                .get("data")
                .is_some()
        );
        assert_eq!(
            payload_json_schema(&[]),
            json!({ "type": "object", "properties": {} })
        );
    }

    #[test]
    fn the_json_schema_carries_a_field_description_and_leaves_it_out_when_none() {
        let schema = payload_json_schema(&fields(json!([
            { "name": "name", "type": "string", "required": true, "description": "The record's display name" },
            { "name": "tags", "type": "[string]", "description": "Labels to attach" },
            { "name": "purpose", "type": "string" }
        ])));
        assert_eq!(
            schema["properties"]["name"],
            json!({ "type": "string", "description": "The record's display name" })
        );
        assert_eq!(
            schema["properties"]["tags"],
            json!({ "type": "array", "items": { "type": "string" }, "description": "Labels to attach" })
        );
        assert_eq!(schema["properties"]["purpose"], json!({ "type": "string" }));
    }

    #[test]
    fn a_list_element_has_no_name_and_decodes_as_declared() {
        let via = fields(
            json!([{ "name": "via", "type": "array", "items": { "name": "", "type": "union" } }]),
        );
        assert_eq!(
            via[0]
                .items
                .as_ref()
                .map(|i| (i.name.as_str(), i.field_type.as_str())),
            Some(("", "union"))
        );
        let bare =
            fields(json!([{ "name": "via", "type": "array", "items": { "type": "union" } }]));
        assert_eq!(bare[0].items.as_ref().map(|i| i.name.as_str()), Some(""));
    }

    fn input(orbital: &str, trait_name: &str, event: &str) -> ExternalInput {
        ExternalInput {
            orbital: orbital.into(),
            trait_name: trait_name.into(),
            event: event.into(),
            payload_schema: Vec::new(),
            description: None,
            synonyms: None,
            tier: None,
            client_only: false,
        }
    }

    #[test]
    fn an_address_resolves_from_the_callers_position_and_only_to_a_declared_input() {
        let inputs = vec![
            input("TaskOrbital", "TaskPersistor", "DO_CREATE"),
            input("LeadOrbital", "LeadOrbitalDealPersistor", "DO_UPDATE"),
            input("TaskOrbital", "Assistant", "ASK"),
        ];
        let find = |address: &str| {
            find_input_by_address(&inputs, address, Some("TaskOrbital"), "Assistant")
                .map(|i| i.event.as_str())
        };
        assert_eq!(find("TaskPersistor.DO_CREATE"), Some("DO_CREATE"));
        assert_eq!(
            find("LeadOrbital.LeadOrbitalDealPersistor.DO_UPDATE"),
            Some("DO_UPDATE")
        );
        assert_eq!(find("ASK"), Some("ASK"));
        assert_eq!(
            find("LeadOrbitalDealPersistor.DO_UPDATE"),
            None,
            "a trait address does not reach a sibling orbital"
        );
        assert_eq!(
            find("TaskPersistor.OPEN"),
            None,
            "control: not a declared input"
        );
        assert_eq!(find("*.DO_CREATE"), None, "a wildcard is not an address");
    }

    #[test]
    fn one_resolution_serves_every_address_form() {
        let t = |o: &str, n: &str| EventTarget::Trait { orbital: o.into(), trait_name: n.into() };
        let r = |address: &str, orbital: Option<&str>, tr: Option<&str>| {
            resolve_event_ref(split_event_address(address).1.as_ref(), orbital, tr)
        };
        assert_eq!(r("ASK", Some("O"), Some("T")), t("O", "T"));
        assert_eq!(r("ASK", Some("O"), None), EventTarget::Unresolved, "a knob value must address a trait");
        assert_eq!(r("ASK", None, Some("T")), EventTarget::Unresolved);
        assert_eq!(r("X.ASK", Some("O"), Some("T")), t("O", "X"));
        assert_eq!(r("X.ASK", None, Some("T")), EventTarget::Unresolved);
        assert_eq!(r("P.X.ASK", None, None), t("P", "X"));
        assert_eq!(r("*.ASK", Some("O"), Some("T")), EventTarget::Any);
    }
}
