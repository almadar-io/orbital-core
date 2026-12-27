//! A form's declared rules, the values it holds now, and what the kernel says to paint (`formOutcomes`).
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::schema::sexpr::SExpression;
use crate::value::{Value, ValueMap};

/// The rules of one rendered form: the render's props verbatim.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FormRulesWire {
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "{ [key in string]: JsonValue }"))]
    pub conditional_fields: BTreeMap<String, SExpression>,
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    pub sections: Vec<FormSectionRuleWire>,
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    pub hidden_calculations: Vec<FormCalculationWire>,
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    pub violation_triggers: Vec<FormViolationTriggerWire>,
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "{ [key in string]: JsonValue }"))]
    pub relation_options: BTreeMap<String, SExpression>,
    /// Plain conditions: each is met exactly when it is truthy, a literal `false` included.
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "{ [key in string]: JsonValue }"))]
    pub conditions: BTreeMap<String, SExpression>,
    /// The declared fields, a section's included: what a submit carries beside the values held.
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    pub fields: Vec<FormFieldRuleWire>,
}

/// The part of a declared field a submit reads.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormFieldRuleWire {
    pub name: String,
    /// A declared `null` is a default; only an absent key is none.
    #[serde(default, deserialize_with = "declared", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "JsonValue"))]
    pub default_value: Option<Value>,
    /// The declared type admits empty (`T?`); absent for a field with no declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub nullable: Option<bool>,
}

fn declared<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// The part of a form section a rule reads; its other keys are ignored.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormSectionRuleWire {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional, type = "JsonValue"))]
    pub condition: Option<SExpression>,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormCalculationWire {
    pub variable_name: String,
    #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
    pub expression: SExpression,
    pub trigger_fields: Vec<String>,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormViolationTriggerWire {
    #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
    pub condition: SExpression,
    #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
    pub violation: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_id: Option<String>,
}

/// What the form holds now.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FormValuesWire {
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "JsonObject"))]
    pub form_values: ValueMap,
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "JsonObject"))]
    pub global_variables: ValueMap,
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "JsonObject"))]
    pub local_variables: ValueMap,
    /// The host's `evaluationContext.entity`.
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "JsonObject"))]
    pub entity: ValueMap,
    /// The host's rows as handed; `relationOptions` reads them, and only what it answers must be an option.
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "{ [key in string]: Array<JsonObject> }"))]
    pub relations_data: BTreeMap<String, Vec<ValueMap>>,
    #[cfg_attr(feature = "ts-export", ts(optional = nullable))]
    pub relations_loading: BTreeMap<String, bool>,
    /// The field this change wrote; absent for a paint.
    pub changed: Option<String>,
    /// The row the form was bound to, keys it shows no field for included.
    #[cfg_attr(feature = "ts-export", ts(optional = nullable, type = "JsonObject"))]
    pub initial_values: ValueMap,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormOptionWire {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// What the form paints.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormOutcomesWire {
    pub hidden_fields: Vec<String>,
    pub hidden_sections: Vec<String>,
    pub options: BTreeMap<String, Vec<FormOptionWire>>,
    /// Fields whose picked value is no longer offered.
    pub cleared: Vec<String>,
    pub calculations: Vec<FormCalculationOutcomeWire>,
    pub violations: Vec<FormViolationOutcomeWire>,
    /// Keys of `conditions` that are not met, sorted.
    pub unmet: Vec<String>,
    /// Declared fields the viewer emptied whose type cannot be empty: a submit of them is refused as a required field's.
    pub emptied: Vec<String>,
    /// What a submit of these values carries.
    #[cfg_attr(feature = "ts-export", ts(type = "JsonObject"))]
    pub data: ValueMap,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormCalculationOutcomeWire {
    pub variable_name: String,
    #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
    pub value: Value,
}

#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormViolationOutcomeWire {
    pub field_id: String,
    #[cfg_attr(feature = "ts-export", ts(type = "JsonValue"))]
    pub violation: Value,
}
