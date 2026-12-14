//! Pattern registry — the single embed of the pattern→component / event-contract
//! / props-schema data the codegen shells consume.
//!
//! The three JSON files used to be baked byte-identically into EACH shell's
//! `src/` (orbital-shell-typescript, orbital-shell-python) plus a third copy of
//! `component-mapping.json` under `phases/validation/sync/`. pattern-sync wrote
//! them to 6 destinations, so a partial sync drifted codegen and the validator
//! against each other silently. They now live ONCE here and every consumer
//! imports this module (the shells re-export it; the std lint reads the
//! component names from the installed mapping). `registry.json` is the same data
//! as the patterns registry — reused, not re-read. All of it comes from the
//! installed `@almadar/core` (`crate::language_data`), not the binary.
use crate::json_value::from_json_str;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use serde::Deserialize;
use std::collections::HashMap;
use crate::sync::OnceLock;
use super::registry::{patterns, EmbeddedPattern, EmbeddedPatternProp};

fn language() -> &'static crate::language_data::LanguageData {
    crate::language_data::language_data_after_preflight()
}

/// Component mapping for a pattern.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentMapping {
    pub component: String,
    pub import_path: String,
    pub category: String,
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default)]
    pub replaced_by: Option<String>,
    /// Client identifier (e.g. "trait-wars") for game-specific patterns.
    #[serde(default)]
    pub client: Option<String>,
}

/// Event payload schema.
#[derive(Debug, Clone, Deserialize)]
pub struct PayloadSchema {
    #[serde(rename = "type")]
    pub payload_type: String,
    #[serde(default)]
    pub shape: Option<HashMap<String, String>>,
}

/// Event emitted by a component.
#[derive(Debug, Clone, Deserialize)]
pub struct RegistryEvent {
    pub event: String,
    pub trigger: String,
    pub payload: PayloadSchema,
    #[serde(default)]
    pub optional: bool,
}

/// Event contract for a pattern.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventContract {
    pub emits: Vec<RegistryEvent>,
    pub requires: Vec<String>,
    #[serde(default)]
    pub entity_aware: bool,
    #[serde(default)]
    pub config_driven: bool,
}

#[derive(Debug, Deserialize)]
struct ComponentMappingFile {
    mappings: HashMap<String, ComponentMapping>,
}

#[derive(Debug, Deserialize)]
struct EventContractsFile {
    contracts: HashMap<String, EventContract>,
}

fn component_mappings() -> &'static HashMap<String, ComponentMapping> {
    static PARSED: OnceLock<HashMap<String, ComponentMapping>> = OnceLock::new();
    PARSED.get_or_init(|| {
        let file: ComponentMappingFile =
            from_json_str(&language().component_mapping)
                .expect("installed component-mapping.json is corrupt — reinstall @almadar/core");
        file.mappings
    })
}

fn event_contracts() -> &'static HashMap<String, EventContract> {
    static PARSED: OnceLock<HashMap<String, EventContract>> = OnceLock::new();
    PARSED.get_or_init(|| {
        let file: EventContractsFile =
            from_json_str(&language().event_contracts)
                .expect("installed event-contracts.json is corrupt — reinstall @almadar/core");
        file.contracts
    })
}

/// Get component mapping for a pattern type.
pub fn get_component_mapping(pattern_type: &str) -> Option<&'static ComponentMapping> {
    component_mappings().get(pattern_type)
}

/// Get event contract for a pattern type.
pub fn get_event_contract(pattern_type: &str) -> Option<&'static EventContract> {
    event_contracts().get(pattern_type)
}

/// Get pattern definition (includes props schema): the one parse `registry::patterns()` holds.
pub fn get_pattern_definition(pattern_type: &str) -> Option<&'static EmbeddedPattern> {
    patterns().get(pattern_type)
}

/// Check if a pattern type is registered.
/// The pattern's declared `@fieldsContract` (`"form"` | `"display"`), or
/// None for patterns without entity-bound field lists. See
/// [`EmbeddedPattern::fields_contract`].
pub fn get_fields_contract(pattern_type: &str) -> Option<&'static str> {
    get_pattern_definition(pattern_type)?
        .fields_contract
        .as_deref()
}

/// The pattern's declared accessible-name props (`@accessibleName`), or None
/// when the pattern needs no name of its own.
pub fn get_accessible_name(pattern_type: &str) -> Option<&'static [String]> {
    get_pattern_definition(pattern_type)?
        .accessible_name
        .as_deref()
}

pub fn is_registered_pattern(pattern_type: &str) -> bool {
    component_mappings().contains_key(pattern_type)
}

/// Get all registered pattern types.
pub fn get_all_patterns() -> Vec<&'static str> {
    component_mappings().keys().map(|s| s.as_str()).collect()
}

/// True when the pattern binds exactly one record: its `entity` prop declares
/// `cardinality: "record"` (e.g. detail-panel). Declared registry data, never
/// a pattern-name list.
pub fn binds_single_record(pattern_type: &str) -> bool {
    get_props_schema(pattern_type).is_some_and(|props| {
        props.values().any(|p| {
            p.kind.as_deref() == Some("entity") && p.cardinality.as_deref() == Some("record")
        })
    })
}

/// Get the props schema for a pattern type.
pub fn get_props_schema(pattern_type: &str) -> Option<&'static indexmap::IndexMap<String, EmbeddedPatternProp>> {
    patterns().get(pattern_type).map(|p| &p.props_schema)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_component_mappings() {
        assert!(get_component_mapping("stat-card").is_some());
        assert!(get_component_mapping("table-view").is_some());
        assert!(get_component_mapping("form-section").is_some());
    }

    #[test]
    fn loads_event_contracts() {
        let form = get_event_contract("form").expect("form contract");
        assert!(form.requires.contains(&"SAVE".to_string()));
    }

    #[test]
    fn stat_card_mapping() {
        let mapping = get_component_mapping("stat-card").unwrap();
        assert_eq!(mapping.component, "StatCard");
        assert_eq!(mapping.category, "display");
    }

    #[test]
    fn loads_pattern_definitions() {
        let stats = get_pattern_definition("stat-card").unwrap();
        assert_eq!(stats.category, "display");
        assert!(stats.props_schema.contains_key("label"));
        assert!(stats.props_schema.contains_key("value"));
    }

    #[test]
    fn the_accessors_read_the_one_parse_the_registry_holds() {
        let held = patterns().get("stat-card").expect("stat-card is registered");
        assert!(std::ptr::eq(get_pattern_definition("stat-card").unwrap(), held), "one parse, not a second copy");
        assert!(std::ptr::eq(get_props_schema("stat-card").unwrap(), &held.props_schema));
        assert_eq!(get_fields_contract("stat-card"), held.fields_contract.as_deref());
        assert_eq!(get_accessible_name("stat-card"), held.accessible_name.as_deref());
        assert!(get_pattern_definition("no-such-pattern").is_none(), "control: an unregistered pattern has no definition");
    }

    #[test]
    fn props_schema_of_a_pattern() {
        let schema = get_props_schema("table-view").unwrap();
        assert!(schema.contains_key("columns"));
        assert!(schema.contains_key("entity"));
    }
}
