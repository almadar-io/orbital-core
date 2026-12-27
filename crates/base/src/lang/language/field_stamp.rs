//! The render-ui fields walk, and the entity field stamp built on it. A pattern declaring a
//! `@fieldsContract` has its `fields` / `columns` entries stamped from the entity definition: `"form"` gives
//! editable SchemaFields (`name`, `label`, `type`, `required`, `nullable`, `hint`, `values`, `relation`), `"display"` gives
//! read-only meta (`key`, `type`, `values`, `relation`). Authored keys always win.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::pattern_registry::get_fields_contract;
use crate::ir::{OirObject, OirPattern, OirValue};
use crate::schema::sexpr::SExpression;
use crate::schema::types::{EntityDefinition, FieldDefinition};
use crate::value::{Value, ValueMap};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub enum FieldStampError {
    #[error("entity field `{field}`: its {what} does not serialize to a name")]
    NotAName { field: String, what: &'static str },
    #[error("a render-ui tree held a lambda where the IR carries plain values")]
    LambdaInTree,
    #[error("a render-ui tree held a sealed value where the IR carries plain values")]
    SealedInTree,
    #[error("a render-ui tree held a blob, which only a browser kernel's state holds, where the IR carries plain values")]
    BlobInTree,
    #[error("a render-ui tree held the int {0}, beyond 2^53, which the IR's number cannot carry exactly")]
    IntBeyondExact(i64),
}

/// Call `visit` with the declared `@fieldsContract` and the map of every node of a `render-ui` tree whose
/// pattern declares one; nodes nest through `children`.
pub fn walk_fields_nodes(node: &mut Value, visit: &mut impl FnMut(&'static str, &mut ValueMap)) {
    match node {
        Value::Array(items) => {
            for item in items.as_boxed_mut().into_iter().flatten() {
                walk_fields_nodes(item, visit);
            }
        }
        Value::Object(map) => {
            let contract = map
                .get("type")
                .and_then(Value::as_str)
                .and_then(get_fields_contract);
            if let Some(contract) = contract {
                visit(contract, map);
            }
            if let Some(children) = map.get_mut("children") {
                walk_fields_nodes(children, visit);
            }
        }
        _ => {}
    }
}

struct FieldMeta {
    type_name: String,
    required: bool,
    nullable: bool,
    description: Option<String>,
    values: Option<Vec<String>>,
    relation: Option<(String, Option<String>)>,
    default: Option<Value>,
}

fn wire_name<T: Serialize>(
    field: &str,
    what: &'static str,
    value: &T,
) -> Result<String, FieldStampError> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => Ok(name),
        _ => Err(FieldStampError::NotAName {
            field: field.to_string(),
            what,
        }),
    }
}

impl FieldMeta {
    fn of(name: &str, field: &FieldDefinition) -> Result<Self, FieldStampError> {
        let relation = match &field.relation {
            Some(relation) => Some((
                relation.entity.clone(),
                relation
                    .cardinality
                    .as_ref()
                    .map(|c| wire_name(name, "cardinality", c))
                    .transpose()?,
            )),
            None => None,
        };
        Ok(Self {
            type_name: wire_name(name, "type", &field.field_type)?,
            required: field.required.unwrap_or(false),
            nullable: field.nullable == Some(true),
            description: field.description.clone().filter(|d| !d.is_empty()),
            values: field.values.clone().filter(|v| !v.is_empty()),
            relation,
            default: literal_default(field),
        })
    }

    fn values_value(&self) -> Option<Value> {
        self.values.as_ref().map(|values| {
            Value::array(
                values
                    .iter()
                    .map(|v| Value::string(v.as_str()))
                    .collect::<Vec<_>>(),
            )
        })
    }

    fn relation_value(&self) -> Option<Value> {
        self.relation.as_ref().map(|(entity, cardinality)| {
            let mut map = ValueMap::default();
            map.insert("entity".into(), Value::string(entity.as_str()));
            if let Some(cardinality) = cardinality {
                map.insert("cardinality".into(), Value::string(cardinality.as_str()));
            }
            Value::object(map)
        })
    }
}

/// A declared default a form can start on: a literal, never a binding or an expression the create evaluates.
fn literal_default(field: &FieldDefinition) -> Option<Value> {
    match field.default.as_ref()? {
        SExpression::Bool(b) => Some(Value::Bool(*b)),
        SExpression::Number(n) => Some(crate::value::literal_number(*n)),
        SExpression::String(text) if !text.starts_with('@') => Some(Value::string(text.as_str())),
        _ => None,
    }
}

/// The changed paths of a tree, read before anything is borrowed mutably.
enum StampPlan {
    List(Vec<(usize, StampPlan)>),
    Node { contract: Option<&'static str>, children: Option<Box<StampPlan>> },
}

/// The stamp source of one entity: its named fields' meta.
pub struct EntityFieldStamps {
    fields: HashMap<String, FieldMeta>,
}

impl EntityFieldStamps {
    pub fn of(entity: &EntityDefinition) -> Result<Self, FieldStampError> {
        let mut fields = HashMap::new();
        for field in &entity.fields {
            if let Some(name) = field.name.as_deref().filter(|n| !n.is_empty()) {
                fields.insert(name.to_string(), FieldMeta::of(name, field)?);
            }
        }
        Ok(Self { fields })
    }

    /// Stamp every fields-contract node of a `render-ui` tree. Only a node a stamp would change is borrowed
    /// mutably, so an already-stamped tree keeps its shared allocations.
    pub fn stamp_tree(&self, node: &mut Value) {
        if let Some(plan) = self.plan_stamp(node) {
            self.apply_stamp(node, plan);
        }
    }

    fn apply_stamp(&self, node: &mut Value, plan: StampPlan) {
        match (node, plan) {
            (Value::Array(items), StampPlan::List(changed)) => {
                if let Some(items) = items.as_boxed_mut() {
                    for (at, plan) in changed {
                        self.apply_stamp(&mut items[at], plan);
                    }
                }
            }
            (Value::Object(map), StampPlan::Node { contract, children }) => {
                if let Some(contract) = contract {
                    self.stamp_node(contract, map);
                }
                if let Some(plan) = children {
                    if let Some(children) = map.get_mut("children") {
                        self.apply_stamp(children, *plan);
                    }
                }
            }
            _ => {}
        }
    }

    fn stamp_node(&self, contract: &str, map: &mut ValueMap) {
        match contract {
            "form" => self.stamp_prop(map, "fields", &["name", "field"], Self::form_entry),
            "display" => {
                self.stamp_prop(map, "fields", &["key", "name"], Self::display_entry);
                self.stamp_prop(map, "columns", &["key", "name"], Self::display_entry);
            }
            _ => {}
        }
    }

    fn plan_stamp(&self, node: &Value) -> Option<StampPlan> {
        match node {
            Value::Array(items) => {
                let changed: Vec<_> = items.as_boxed().into_iter().flatten().enumerate().filter_map(|(at, item)| Some((at, self.plan_stamp(item)?))).collect();
                (!changed.is_empty()).then_some(StampPlan::List(changed))
            }
            Value::Object(map) => {
                let contract = map
                    .get("type")
                    .and_then(Value::as_str)
                    .and_then(get_fields_contract)
                    .filter(|contract| self.node_changes(contract, map));
                let children = map.get("children").and_then(|children| self.plan_stamp(children)).map(Box::new);
                (contract.is_some() || children.is_some()).then_some(StampPlan::Node { contract, children })
            }
            _ => None,
        }
    }

    fn node_changes(&self, contract: &str, map: &ValueMap) -> bool {
        match contract {
            "form" => self.prop_changes(map, "fields", &["name", "field"], Self::form_entry_changes),
            "display" => {
                self.prop_changes(map, "fields", &["key", "name"], Self::display_entry_changes)
                    || self.prop_changes(map, "columns", &["key", "name"], Self::display_entry_changes)
            }
            _ => false,
        }
    }

    fn prop_changes(&self, map: &ValueMap, prop: &str, name_keys: &[&str], entry: fn(&Self, &Value, &[&str]) -> bool) -> bool {
        let Some(Value::Array(entries)) = map.get(prop) else {
            return false;
        };
        let Some(entries) = entries.as_boxed() else {
            return false;
        };
        entries.first().and_then(Value::as_str) != Some("fn") && entries.iter().any(|item| entry(self, item, name_keys))
    }

    fn form_entry_changes(&self, entry: &Value, name_keys: &[&str]) -> bool {
        match entry {
            Value::String(name) => self.fields.contains_key(&***name),
            Value::Object(map) => (!map.contains_key("nullable") || (!map.contains_key("type") && !map.contains_key("inputType"))) && self.meta_named(map, name_keys).is_some(),
            _ => false,
        }
    }

    fn display_entry_changes(&self, entry: &Value, name_keys: &[&str]) -> bool {
        match entry {
            Value::String(name) => self.fields.contains_key(&***name),
            Value::Object(map) => !map.contains_key("type") && self.meta_named(map, name_keys).is_some(),
            _ => false,
        }
    }

    /// Stamp a resolved `render-ui` pattern in place.
    pub fn stamp_pattern(&self, pattern: &mut OirPattern) -> Result<(), FieldStampError> {
        let mut node = ValueMap::default();
        node.insert("type".into(), Value::string(pattern.pattern_type.as_str()));
        for (key, value) in &pattern.config {
            node.insert(key.as_str().into(), value_of(value));
        }
        let mut node = Value::object(node);
        self.stamp_tree(&mut node);
        let Value::Object(map) = node else {
            return Ok(());
        };
        let mut config = OirObject::default();
        for (key, value) in map.iter() {
            if &**key != "type" {
                config.insert(key.to_string(), oir_of(value)?);
            }
        }
        pattern.config = config;
        Ok(())
    }

    fn stamp_prop(
        &self,
        map: &mut ValueMap,
        prop: &str,
        name_keys: &[&str],
        entry: fn(&Self, &mut Value, &[&str]),
    ) {
        let Some(Value::Array(entries)) = map.get_mut(prop) else {
            return;
        };
        let Some(entries) = entries.as_boxed_mut() else {
            return;
        };
        if entries.first().and_then(Value::as_str) == Some("fn") {
            return;
        }
        for item in entries.iter_mut() {
            entry(self, item, name_keys);
        }
    }

    fn form_entry(&self, entry: &mut Value, name_keys: &[&str]) {
        let stamped = match entry {
            Value::String(name) => self.fields.get(&***name).map(|meta| {
                let mut map = ValueMap::default();
                map.insert("name".into(), Value::string(name.clone()));
                map.insert("label".into(), Value::string(name.clone()));
                map.insert("type".into(), Value::string(meta.type_name.as_str()));
                map.insert("required".into(), Value::Bool(meta.required));
                map.insert("nullable".into(), Value::Bool(meta.nullable));
                if let Some(description) = &meta.description {
                    map.insert("hint".into(), Value::string(description.as_str()));
                }
                if let Some(values) = meta.values_value() {
                    map.insert("values".into(), values);
                }
                if let Some(relation) = meta.relation_value() {
                    map.insert("relation".into(), relation);
                }
                if let Some(default) = &meta.default {
                    map.insert("defaultValue".into(), default.clone());
                }
                Value::object(map)
            }),
            Value::Object(map) => {
                let Some(meta) = self.meta_named(map, name_keys) else {
                    return;
                };
                if !map.contains_key("nullable") {
                    map.insert("nullable".into(), Value::Bool(meta.nullable));
                }
                if map.contains_key("type") || map.contains_key("inputType") {
                    return;
                }
                map.insert("type".into(), Value::string(meta.type_name.as_str()));
                if meta.required && !map.contains_key("required") {
                    map.insert("required".into(), Value::Bool(true));
                }
                if let Some(description) = &meta.description {
                    if !map.contains_key("hint") && !map.contains_key("help") {
                        map.insert("hint".into(), Value::string(description.as_str()));
                    }
                }
                if !map.contains_key("values") && !map.contains_key("options") {
                    if let Some(values) = meta.values_value() {
                        map.insert("values".into(), values);
                    }
                }
                if !map.contains_key("relation") {
                    if let Some(relation) = meta.relation_value() {
                        map.insert("relation".into(), relation);
                    }
                }
                if !map.contains_key("defaultValue") {
                    if let Some(default) = &meta.default {
                        map.insert("defaultValue".into(), default.clone());
                    }
                }
                None
            }
            _ => None,
        };
        if let Some(stamped) = stamped {
            *entry = stamped;
        }
    }

    fn display_entry(&self, entry: &mut Value, name_keys: &[&str]) {
        let stamped = match entry {
            Value::String(name) => self.fields.get(&***name).map(|meta| {
                let mut map = ValueMap::default();
                map.insert("key".into(), Value::string(name.clone()));
                map.insert("type".into(), Value::string(meta.type_name.as_str()));
                if let Some(values) = meta.values_value() {
                    map.insert("values".into(), values);
                }
                if let Some(relation) = meta.relation_value() {
                    map.insert("relation".into(), relation);
                }
                Value::object(map)
            }),
            Value::Object(map) => {
                if map.contains_key("type") {
                    return;
                }
                let Some(meta) = self.meta_named(map, name_keys) else {
                    return;
                };
                map.insert("type".into(), Value::string(meta.type_name.as_str()));
                if !map.contains_key("values") {
                    if let Some(values) = meta.values_value() {
                        map.insert("values".into(), values);
                    }
                }
                if !map.contains_key("relation") {
                    if let Some(relation) = meta.relation_value() {
                        map.insert("relation".into(), relation);
                    }
                }
                None
            }
            _ => None,
        };
        if let Some(stamped) = stamped {
            *entry = stamped;
        }
    }

    fn meta_named(&self, entry: &ValueMap, name_keys: &[&str]) -> Option<&FieldMeta> {
        let name = name_keys
            .iter()
            .find_map(|k| entry.get(*k).and_then(Value::as_str))?;
        self.fields.get(name)
    }
}

fn value_of(value: &OirValue) -> Value {
    match value {
        OirValue::Null => Value::Null,
        OirValue::Bool(b) => Value::Bool(*b),
        OirValue::Number(n) => Value::Number(*n),
        OirValue::String(s) => Value::string(s.as_str()),
        OirValue::Array(items) => Value::array(items.iter().map(value_of).collect::<Vec<_>>()),
        OirValue::Object(map) => {
            let mut out = ValueMap::default();
            for (key, value) in map {
                out.insert(key.as_str().into(), value_of(value));
            }
            Value::object(out)
        }
    }
}

fn oir_of(value: &Value) -> Result<OirValue, FieldStampError> {
    Ok(match value {
        Value::Null => OirValue::Null,
        Value::Bool(b) => OirValue::Bool(*b),
        Value::Number(n) => OirValue::Number(*n),
        Value::Int(i) => OirValue::Number(crate::value::exact_float(*i).ok_or(FieldStampError::IntBeyondExact(*i))?),
        Value::Bytes(b) => OirValue::String(crate::codec::base64_encode(b)),
        Value::String(s) => OirValue::String(s.to_string()),
        Value::Array(items) => OirValue::Array(items.view().iter().map(|item| oir_of(&item)).collect::<Result<_, _>>()?),
        Value::Object(map) => {
            let mut out = OirObject::default();
            for (key, value) in map.iter() {
                out.insert(key.to_string(), oir_of(value)?);
            }
            OirValue::Object(out)
        }
        Value::Lambda(_) => return Err(FieldStampError::LambdaInTree),
        Value::Sealed(_) => return Err(FieldStampError::SealedInTree),
        Value::Blob(_) => return Err(FieldStampError::BlobInTree),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_value::from_json_value;

    fn entity() -> EntityDefinition {
        from_json_value(&(serde_json::json!({
            "name": "Task",
            "fields": [
                { "name": "title", "type": "string", "required": true, "description": "What to do" },
                { "name": "status", "type": "string", "values": ["open", "done"] },
                { "name": "note", "type": "string" },
                { "name": "owner", "type": "relation", "nullable": true, "relation": { "entity": "User", "cardinality": "many-to-one" } }
            ]
        })))
        .expect("entity parses")
    }

    fn tree(json: serde_json::Value) -> Value {
        from_json_value(&json).expect("tree parses")
    }

    fn stamped(json: serde_json::Value) -> serde_json::Value {
        let mut node = tree(json);
        EntityFieldStamps::of(&entity())
            .expect("stamps")
            .stamp_tree(&mut node);
        serde_json::to_value(&node).expect("serializes")
    }

    #[test]
    fn form_bare_name_is_stamped_from_the_entity() {
        let out =
            stamped(serde_json::json!({ "type": "form", "fields": ["title", "status", "owner"] }));
        assert_eq!(
            out["fields"],
            serde_json::json!([
                { "name": "title", "label": "title", "type": "string", "required": true, "nullable": false, "hint": "What to do" },
                { "name": "status", "label": "status", "type": "string", "required": false, "nullable": false, "values": ["open", "done"] },
                { "name": "owner", "label": "owner", "type": "relation", "required": false, "nullable": true,
                  "relation": { "entity": "User", "cardinality": "many-to-one" } }
            ])
        );
    }

    #[test]
    fn form_fields_carry_the_declared_literal_default_so_a_create_form_starts_on_it() {
        let entity: EntityDefinition = from_json_value(&serde_json::json!({
            "name": "Task",
            "fields": [
                { "name": "status", "type": "string", "values": ["todo", "done"], "default": "todo" },
                { "name": "points", "type": "number", "default": 3 },
                { "name": "owner", "type": "string", "default": "@user.id" },
                { "name": "note", "type": "string" }
            ]
        }))
        .expect("entity parses");
        let mut node = tree(serde_json::json!({ "type": "form", "fields": ["status", "points", { "name": "owner" }, "note", { "name": "status", "defaultValue": "done" }] }));
        EntityFieldStamps::of(&entity).expect("stamps").stamp_tree(&mut node);
        let out = serde_json::to_value(&node).expect("serializes");
        assert_eq!(out["fields"][0]["defaultValue"], serde_json::json!("todo"));
        assert_eq!(out["fields"][1]["defaultValue"], serde_json::json!(3));
        assert!(out["fields"][2].get("defaultValue").is_none(), "a binding is not a literal default");
        assert!(out["fields"][3].get("defaultValue").is_none(), "control: no declared default, none stamped");
        assert_eq!(out["fields"][4]["defaultValue"], serde_json::json!("done"), "an authored default wins");
    }

    #[test]
    fn form_object_with_a_type_is_told_only_whether_the_field_may_be_empty() {
        let entry = serde_json::json!({ "name": "title", "type": "textarea", "label": "Title", "nullable": false });
        let out = stamped(serde_json::json!({ "type": "form", "fields": [{ "name": "title", "type": "textarea", "label": "Title" }] }));
        assert_eq!(out["fields"][0], entry);
        let by_input = serde_json::json!({ "name": "title", "inputType": "text", "nullable": false });
        let out = stamped(serde_json::json!({ "type": "form", "fields": [{ "name": "title", "inputType": "text" }] }));
        assert_eq!(out["fields"][0], by_input);
    }

    #[test]
    fn form_partial_object_keeps_authored_keys_and_fills_the_rest() {
        let out = stamped(serde_json::json!({
            "type": "form",
            "fields": [
                { "name": "title", "label": "Heading", "help": "mine", "required": false },
                { "name": "status", "options": ["x"] }
            ]
        }));
        assert_eq!(
            out["fields"][0],
            serde_json::json!({ "name": "title", "label": "Heading", "help": "mine", "required": false, "nullable": false, "type": "string" })
        );
        assert_eq!(
            out["fields"][1],
            serde_json::json!({ "name": "status", "options": ["x"], "nullable": false, "type": "string" })
        );
    }

    #[test]
    fn unknown_names_and_lambda_fields_are_left_as_authored() {
        let out = stamped(
            serde_json::json!({ "type": "form", "fields": ["ghost", { "name": "ghost2" }] }),
        );
        assert_eq!(
            out["fields"],
            serde_json::json!(["ghost", { "name": "ghost2" }])
        );
        let lambda = serde_json::json!(["fn", ["f"], "title"]);
        let out = stamped(serde_json::json!({ "type": "form", "fields": lambda.clone() }));
        assert_eq!(out["fields"], lambda);
    }

    #[test]
    fn display_fields_and_columns_are_stamped_author_wins() {
        let out = stamped(serde_json::json!({
            "type": "detail-panel",
            "fields": ["status", { "key": "owner", "values": ["mine"] }, { "key": "note", "type": "html" }],
            "columns": ["title"]
        }));
        assert_eq!(
            out["fields"][0],
            serde_json::json!({ "key": "status", "type": "string", "values": ["open", "done"] })
        );
        assert_eq!(
            out["fields"][1],
            serde_json::json!({ "key": "owner", "values": ["mine"], "type": "relation",
                "relation": { "entity": "User", "cardinality": "many-to-one" } })
        );
        assert_eq!(
            out["fields"][2],
            serde_json::json!({ "key": "note", "type": "html" })
        );
        assert_eq!(
            out["columns"],
            serde_json::json!([{ "key": "title", "type": "string" }])
        );
    }

    #[test]
    fn children_nest_and_non_contract_patterns_are_untouched() {
        let out = stamped(serde_json::json!({
            "type": "stat-card",
            "fields": ["title"],
            "children": [{ "type": "form", "fields": ["note"] }]
        }));
        assert_eq!(out["fields"], serde_json::json!(["title"]));
        assert_eq!(out["children"][0]["fields"][0]["type"], "string");
    }

    #[test]
    fn stamping_an_already_stamped_shared_tree_keeps_every_allocation() {
        let stamps = EntityFieldStamps::of(&entity()).expect("stamps");
        let mut node = tree(serde_json::json!({ "type": "stack", "children": [{ "type": "form", "fields": ["title"] }] }));
        stamps.stamp_tree(&mut node);
        let held = node.clone();
        stamps.stamp_tree(&mut node);
        assert!(node.shares_allocation(&held), "the root allocation stays shared");
        let (before, after) = (held.get("children").unwrap(), node.get("children").unwrap());
        assert!(after.shares_allocation(before), "the children list stays shared");
        let (before, after) = (&before.as_boxed_list().unwrap()[0], &after.as_boxed_list().unwrap()[0]);
        assert!(after.shares_allocation(before), "the form node stays shared");
        assert!(after.get("fields").unwrap().shares_allocation(before.get("fields").unwrap()), "the stamped fields stay shared");
    }

    #[test]
    fn stamping_an_unstamped_tree_leaves_the_other_holder_untouched() {
        let mut node = tree(serde_json::json!({ "type": "stack", "children": [{ "type": "form", "fields": ["title"] }] }));
        let held = node.clone();
        EntityFieldStamps::of(&entity()).expect("stamps").stamp_tree(&mut node);
        let form = |v: &Value| v.get("children").unwrap().as_boxed_list().unwrap()[0].clone();
        assert!(form(&node).get("fields").unwrap().as_boxed_list().unwrap()[0].is_object(), "control: the bare name is stamped");
        assert_eq!(form(&held).get("fields").unwrap().as_boxed_list().unwrap()[0].as_str(), Some("title"));
    }
}
