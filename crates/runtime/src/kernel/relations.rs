//! The entities a relation field points at.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::schema::types::{EntityDefinition, FieldType};
use std::collections::HashMap;
use std::sync::Arc;

/// Every entity the kernel knows, by name.
pub type EntityDefinitions = HashMap<String, Arc<EntityDefinition>>;

/// The entities the declared relation fields of `entity_type` point at.
pub fn relation_target_entities(defs: &EntityDefinitions, entity_type: &str) -> Vec<String> {
    let Some(def) = defs.get(entity_type) else {
        return Vec::new();
    };
    def.fields
        .iter()
        .filter(|field| matches!(field.field_type, FieldType::Relation))
        .filter_map(|field| field.relation.as_ref().map(|relation| relation.entity.clone()))
        .collect()
}
