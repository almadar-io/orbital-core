//! Schema types for Orbital
//!
//! These types mirror the TypeScript OrbitalSchema and can deserialize `.orb` files.

pub mod format;
pub mod fingerprint;
pub use fingerprint::{capture_trait_source_declaration, expression_fingerprint, trait_execution_fingerprint};
pub mod behavior_value;
pub mod config_use;
pub mod non_empty;
pub mod primary_entity;
pub mod quote;
pub mod row_route;
pub mod sexpr;
pub mod entity_slots;
pub mod instantiate;
pub mod trait_scan;
pub mod trait_use;
pub mod type_rename;
pub mod types;

pub use entity_slots::{entity_accesses, entity_slot_sites, slot_mut, AccessVia, EntityAccess, SlotSite, UNKNOWN_ACCESS};
pub use trait_scan::{embedded_trait_refs, trait_refs_from, Names, TraitScan};
pub use trait_use::{trait_ref_name, trait_ref_parts, TraitUse};
pub use format::format_sexpr;
pub use behavior_value::is_pascal;
pub use non_empty::{
    deserialize_absolute_url_opt, deserialize_non_empty_list_opt, deserialize_pascal_name, EmptyText, NonEmptyText,
};
pub use sexpr::{SObject, 
    json_value_leaves, json_value_leaves_mut, MappedChildren, OperatorLookup, OperatorReturn,
    RewriteVisit, SExpression, SequentialBindings, ValueSlot, ValueSourceSlots, ValueWalk,
};
pub use types::*;

use crate::error::Result;

/// Parse an OrbitalSchema from a JSON string.
///
/// Wraps the deserialize in `serde_path_to_error` so a failure names the JSON
/// path of the offending node (e.g. `orbitals[0].traits[3].listens[0].source`)
/// instead of a bare line/column. Combined with `TraitReference`'s tag-dispatched
/// deserialize, the message names both the path AND the offending field.
pub fn parse_schema(json: &str) -> Result<OrbitalSchema> {
    if crate::json_value::holds_def_key(json.as_bytes()) {
        return Ok(crate::json_value::program_from_json(json.as_bytes())?);
    }
    let mut de = serde_json::Deserializer::from_str(json);
    let schema: OrbitalSchema = serde_path_to_error::deserialize(&mut de)?;
    Ok(schema)
}

/// Parse an OrbitalSchema from a file path
#[cfg(feature = "std")]
pub fn parse_schema_file(path: &std::path::Path) -> Result<OrbitalSchema> {
    let content = std::fs::read_to_string(path)?;
    parse_schema(&content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_minimal_schema() {
        let json = r#"{
            "name": "Test App",
            "version": "1.0.0",
            "orbitals": []
        }"#;

        let schema = parse_schema(json).unwrap();
        assert_eq!(schema.name, "Test App");
        assert_eq!(schema.version, Some("1.0.0".to_string()));
        assert!(schema.orbitals.is_empty());
    }
}
