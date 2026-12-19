//! What one trait's expressions are typed against: the payload field kinds and shapes its events carry, the
//! config knobs, and the fetch `include` reading.

use orbital_core_base::schema::{EntityDefinition, ExpectDeclaration, FieldType, OrbitalSchema, SExpression, TraitDefinition};
use std::collections::{HashMap, HashSet};

/// The program's guaranteed payload fields, computed at most once per pass and shared by every trait's scopes.
pub type GuaranteedPayloads = std::sync::OnceLock<HashMap<String, HashSet<String>>>;

/// Collect the `{ payloadFieldName -> declaredType }` map for a trait,
/// sourced from every `emits[].payload_schema` field. This is the typed
/// payload surface the SET-EMITS-PAYLOAD backstop compares against. Listens
/// carry payload field NAMES (via `payload_mapping`) but no declared types,
/// so they cannot contribute a type entry; the backstop only fires where a
/// declared type exists on both the entity and the payload side.
///
/// Per-event payload field types: `{ event_name -> { field_name -> type } }`.
/// Each event gets its own scope so that `?result` resolves against the
/// triggering event's payload, not a flat merge of all emits.
pub fn collect_per_event_payload_field_types(
    trait_def: &orbital_core_base::schema::TraitDefinition,
) -> HashMap<String, HashMap<String, String>> {
    let mut map: HashMap<String, HashMap<String, String>> = HashMap::new();
    if let Some(emits) = &trait_def.emits {
        for emit in emits {
            if let Some(schema) = &emit.payload_schema {
                let mut fields: HashMap<String, String> = HashMap::new();
                for field in schema {
                    fields.insert(field.name.clone(), field.field_type.clone());
                }
                map.insert(emit.event.clone(), fields);
            }
        }
    }
    // An INBOUND event's declared payload — authored as
    // `listens { EVENT { field : type } }` and lowered onto
    // `stateMachine.events[].payloadSchema` — is the only declared type for an
    // event this trait receives but never emits. It wins over a same-named
    // emits entry, matching L1's `@payload.X` precedence (`checks.rs` resolves
    // listen payloads first, then emits). Without it a `?field` read falls back
    // to the flat trait-wide map and resolves against ANOTHER event's
    // same-named field — the false ORB_X_SET_VALUE_TYPE_MISMATCH class.
    if let Some(events) = &trait_def.state_machine.events {
        for event in events {
            if let Some(schema) = &event.payload_schema {
                let mut fields: HashMap<String, String> = HashMap::new();
                for field in schema {
                    fields.insert(field.name.clone(), field.field_type.clone());
                }
                map.insert(event.key.clone(), fields);
            }
        }
    }
    map
}

/// A relation every fetch answering `event` lists in `include` reads as the related row in that transition's payload;
/// otherwise it stays the related row's id (G-CROSS-314).
pub fn hydrate_included_relations(
    schema: &OrbitalSchema,
    trait_def: &TraitDefinition,
    event: &str,
    mut shapes: HashMap<String, orbital_core_base::ir::OirType>,
) -> HashMap<String, orbital_core_base::ir::OirType> {
    use orbital_core_base::schema::SExpression;
    fn fetches<'a>(
        expr: &'a SExpression,
        out: &mut Vec<(&'a str, &'a orbital_core_base::schema::SObject)>,
    ) {
        match expr {
            SExpression::Array(items) => {
                if let [SExpression::String(op), SExpression::String(entity), SExpression::Object(options), ..] =
                    items.as_slice()
                {
                    if op == "fetch" {
                        out.push((entity.as_str(), options));
                    }
                }
                for item in items {
                    fetches(item, out);
                }
            }
            SExpression::Object(map) => {
                for value in map.values() {
                    fetches(value, out);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    for transition in &trait_def.state_machine.transitions {
        for effect in transition.effects.iter().flatten() {
            fetches(effect, &mut found);
        }
    }
    let answering: Vec<_> = found
        .into_iter()
        .filter(|(_, options)| {
            matches!(options.get("emit"), Some(SExpression::Object(emit))
                if matches!(emit.get("success"), Some(SExpression::String(success)) if success == event))
        })
        .collect();
    let Some((entity, _)) = answering.first().copied() else {
        return shapes;
    };
    if answering.iter().any(|(other, _)| *other != entity) {
        return shapes;
    }
    let Some(def) = schema.orbitals.iter().find_map(|o| {
        std::iter::once(&o.entity)
            .chain(o.auxiliary_entities.iter().flatten())
            .find_map(|e| match e {
                orbital_core_base::schema::EntityRef::Inline(def) if def.name == entity => {
                    Some(def)
                }
                _ => None,
            })
    }) else {
        return shapes;
    };
    let included_by = |options: &orbital_core_base::schema::SObject| -> HashSet<String> {
        let include = match options.get("include") {
            Some(SExpression::String(knob)) => knob
                .strip_prefix("@config.")
                .and_then(|knob| trait_def.config.as_ref()?.get(knob)?.default.as_ref()),
            other => other,
        };
        include
            .and_then(parse_fetch_include_literals)
            .into_iter()
            .flatten()
            .filter_map(|name| resolve_fetch_include_field(def, &name))
            .collect()
    };
    let mut included = included_by(answering[0].1);
    for (_, options) in &answering[1..] {
        let other = included_by(options);
        included.retain(|field| other.contains(field));
    }
    if included.is_empty() {
        return shapes;
    }
    fn as_row(ty: orbital_core_base::ir::OirType) -> orbital_core_base::ir::OirType {
        use orbital_core_base::ir::OirType;
        match ty {
            OirType::Reference { entity } => OirType::Row { entity },
            OirType::Optional { inner } => OirType::optional(as_row(*inner)),
            OirType::Array { inner } => OirType::array(as_row(*inner)),
            other => other,
        }
    }
    let mut fields: Vec<orbital_core_base::ir::OirField> = def
        .fields
        .iter()
        .filter_map(|f| {
            let name = f.name.clone()?;
            let shape = orbital_core_base::ir::types::field_shape(f)
                .unwrap_or_else(|_| orbital_core_base::ir::OirType::erased());
            let shape = if included.contains(&name) {
                as_row(shape)
            } else {
                shape
            };
            Some(orbital_core_base::ir::OirField::new(name, shape))
        })
        .collect();
    for (system, ty) in [
        ("id", orbital_core_base::ir::OirType::String),
        ("createdAt", orbital_core_base::ir::OirType::DateTime),
        ("updatedAt", orbital_core_base::ir::OirType::DateTime),
    ] {
        if !fields.iter().any(|f| f.name == system) {
            fields.push(orbital_core_base::ir::OirField::new(system.to_string(), ty));
        }
    }
    let hydrated = orbital_core_base::ir::OirType::Struct {
        additional: None,
        fields: fields.into(),
    };
    fn replace(
        ty: &mut orbital_core_base::ir::OirType,
        entity: &str,
        hydrated: &orbital_core_base::ir::OirType,
    ) {
        use orbital_core_base::ir::OirType;
        match ty {
            OirType::Row { entity: row } | OirType::Reference { entity: row }
                if row.as_str() == entity =>
            {
                *ty = hydrated.clone()
            }
            OirType::Optional { inner } | OirType::Array { inner } => {
                replace(inner, entity, hydrated)
            }
            _ => {}
        }
    }
    for ty in shapes.values_mut() {
        replace(ty, entity, &hydrated);
    }
    shapes
}


/// The config knobs of the orbital that holds `trait_def` inline: a composed trait reads them as `@config.<knob>`
/// once its forwarded defaults are substituted, and a knob's declared type is its type whether or not it has a default.
pub fn orbital_config_of<'a>(
    schema: &'a OrbitalSchema,
    trait_def: &TraitDefinition,
) -> Option<
    &'a orbital_core_base::collections::IndexMap<String, orbital_core_base::schema::ConfigField>,
> {
    use orbital_core_base::schema::TraitReference;
    schema
        .orbitals
        .iter()
        .find(|orbital| {
            orbital
                .traits
                .iter()
                .any(|r| matches!(r, TraitReference::Inline(inline) if std::ptr::eq(&**inline, trait_def)))
        })
        .and_then(|orbital| orbital.config.as_ref())
}

/// The payload fields the declaration of `event` (or, for a tick, the first emit declaring each field) does not
/// require. The same precedence as [`collect_per_event_payload_shapes`]: an inbound event's declared payload
/// wins over an emit's.
pub fn optional_payload_fields(
    trait_def: &orbital_core_base::schema::TraitDefinition,
    event: Option<&str>,
) -> HashSet<String> {
    let optional_of = |fields: &[orbital_core_base::schema::PayloadField]| -> HashSet<String> {
        fields
            .iter()
            .filter(|f| f.required != Some(true))
            .map(|f| f.name.clone())
            .collect()
    };
    let Some(event) = event else {
        let mut first: HashMap<&str, bool> = HashMap::new();
        for emit in trait_def.emits.iter().flatten() {
            for f in emit.payload_schema.iter().flatten() {
                first
                    .entry(f.name.as_str())
                    .or_insert(f.required != Some(true));
            }
        }
        return first
            .into_iter()
            .filter(|(_, optional)| *optional)
            .map(|(n, _)| n.to_string())
            .collect();
    };
    let inbound = trait_def
        .state_machine
        .events
        .iter()
        .flatten()
        .find(|e| e.key == event)
        .and_then(|e| e.payload_schema.as_deref().map(Vec::as_slice));
    let emitted = || {
        trait_def
            .emits
            .iter()
            .flatten()
            .find(|e| e.event == event)
            .and_then(|e| e.payload_schema.as_deref().map(Vec::as_slice))
    };
    inbound
        .or_else(emitted)
        .map(optional_of)
        .unwrap_or_default()
}


/// Flat (legacy) payload field types — kept for ticks and contexts that
/// lack a triggering event. On duplicate field names across multiple
/// emits, the first declared type wins.
pub fn collect_payload_field_types(
    trait_def: &orbital_core_base::schema::TraitDefinition,
) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    if let Some(emits) = &trait_def.emits {
        for emit in emits {
            if let Some(schema) = &emit.payload_schema {
                for field in schema {
                    map.entry(field.name.clone())
                        .or_insert_with(|| field.field_type.clone());
                }
            }
        }
    }
    map
}


/// Parse a fetch `include` option's `SExpression` into the literal field
/// names it names. `None` when `include_expr` isn't an array of strings (the
/// caller, `validate_fetch_include`, reports that shape error itself). The
/// single reader of this shape — shared with the compiler's field-usage
/// collector (`phases/inline/entity.rs`) so a fetch-include reference counts
/// toward "this trait references the field" the same way validation reads it.
pub fn parse_fetch_include_literals(include_expr: &SExpression) -> Option<Vec<String>> {
    match include_expr {
        SExpression::Array(arr) => Some(
            crate::lower::strip_literal_list_marker(arr)
                .iter()
                .filter_map(|item| {
                    if let SExpression::String(s) = item {
                        Some(s.to_string())
                    } else {
                        None
                    }
                })
                .collect(),
        ),
        _ => None,
    }
}

/// Resolve a fetch `include` field literal to the entity FIELD name it
/// designates: either a relation field's own name, or that field's base name
/// with the `Id` suffix stripped (`"company"` -> `"companyId"`). `None` when
/// it matches no relation field on `entity_def` — `validate_fetch_include`
/// reports that as an error; the field-usage collector simply doesn't count
/// it as a reference. The single matcher for this rule (no second copy).
pub fn resolve_fetch_include_field(
    entity_def: &EntityDefinition,
    include_field: &str,
) -> Option<String> {
    entity_def
        .fields
        .iter()
        .find(|f| f.field_type == FieldType::Relation && f.name.as_deref() == Some(include_field))
        .and_then(|f| f.name.clone())
        .or_else(|| {
            entity_def
                .fields
                .iter()
                .filter(|f| f.field_type == FieldType::Relation)
                .find_map(|f| {
                    let field_name = f.name.as_ref()?;
                    let base_name = field_name.strip_suffix("Id").unwrap_or(field_name);
                    (base_name == include_field).then(|| field_name.clone())
                })
        })
}


/// The field shape an `expects entity` promises for `name`: a borrowed entity's fields type the reads through it.
pub fn expected_entity_shape<'a>(
    schema: &'a orbital_core_base::schema::OrbitalSchema,
    name: &str,
) -> Option<&'a [orbital_core_base::schema::FieldDefinition]> {
    schema.orbitals.iter().flat_map(|orbital| orbital.expects.iter().flatten()).find_map(|expectation| match expectation {
        ExpectDeclaration::Entity { name: n, shape: Some(shape), .. }
        | ExpectDeclaration::Identity { name: Some(n), shape: Some(shape), .. }
            if n == name =>
        {
            Some(shape.as_slice())
        }
        _ => None,
    })
}

