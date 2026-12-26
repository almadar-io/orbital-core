//! What one trait's expressions are typed against: the payload field kinds and shapes its events carry, the
//! config knobs, and the fetch `include` reading.

use orbital_core_base::schema::{EntityDefinition, ExpectDeclaration, FieldType, OrbitalSchema, SExpression, TraitDefinition};
use super::binding_ctx::{entity_field_type_map, field_type_map, BindingTypes, EntityFieldMeta};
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

/// Each event's answering fetches in source order: the fetched entity and the `include` option.
pub type FetchIndex = HashMap<String, Vec<(String, Option<SExpression>)>>;

/// One walk of the trait's effects: every `fetch` with an `emit.success` event, keyed by that event.
pub fn fetch_index(trait_def: &TraitDefinition) -> FetchIndex {
    #[cfg(test)]
    FETCH_WALKS.with(|n| n.set(n.get() + 1));
    fn fetches(expr: &SExpression, out: &mut FetchIndex) {
        match expr {
            SExpression::Array(items) => {
                if let [SExpression::String(op), SExpression::String(entity), SExpression::Object(options), ..] =
                    items.as_slice()
                {
                    if op == "fetch" {
                        if let Some(SExpression::Object(emit)) = options.get("emit") {
                            if let Some(SExpression::String(success)) = emit.get("success") {
                                out.entry(success.to_string())
                                    .or_default()
                                    .push((entity.to_string(), options.get("include").cloned()));
                            }
                        }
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
    let mut index = FetchIndex::new();
    for transition in &trait_def.state_machine.transitions {
        for effect in transition.effects.iter().flatten() {
            fetches(effect, &mut index);
        }
    }
    index
}

#[cfg(test)]
thread_local! {
    pub static FETCH_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A relation every fetch answering `event` lists in `include` reads as the related row in that transition's payload;
/// otherwise it stays the related row's id (G-CROSS-314).
fn hydrate_with(
    schema: &OrbitalSchema,
    trait_def: &TraitDefinition,
    answering: Option<&[(String, Option<SExpression>)]>,
    mut shapes: HashMap<String, orbital_core_base::ir::OirType>,
) -> HashMap<String, orbital_core_base::ir::OirType> {
    let Some(answering) = answering.filter(|a| !a.is_empty()) else {
        return shapes;
    };
    let entity = answering[0].0.as_str();
    if answering.iter().any(|(other, _)| other.as_str() != entity) {
        return shapes;
    }
    let Some(def) = schema.orbitals.iter().find_map(|o| {
        o.entity_refs()
            .find_map(|e| match e {
                orbital_core_base::schema::EntityRef::Inline(def) if def.name == entity => {
                    Some(def)
                }
                _ => None,
            })
    }) else {
        return shapes;
    };
    let included_by = |include: &Option<SExpression>| -> HashSet<String> {
        let include = match include.as_ref() {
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
    let mut included = included_by(&answering[0].1);
    for (_, include) in &answering[1..] {
        let other = included_by(include);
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
/// A trait of `orbital` sees what that orbital's own `expects` declares; another orbital's expectation is read only
/// when its own states no shape for the name.
pub fn expected_entity_shape<'a>(
    schema: &'a orbital_core_base::schema::OrbitalSchema,
    orbital: Option<&str>,
    name: &str,
) -> Option<&'a [orbital_core_base::schema::FieldDefinition]> {
    fn stated_by<'a>(
        orbital: &'a orbital_core_base::schema::Orbital,
        name: &str,
    ) -> Option<&'a [orbital_core_base::schema::FieldDefinition]> {
        orbital.expects.iter().flatten().find_map(|expectation| match expectation {
            ExpectDeclaration::Entity { name: n, shape: Some(shape), .. }
            | ExpectDeclaration::Identity { name: Some(n), shape: Some(shape), .. }
                if n == name =>
            {
                Some(shape.as_slice())
            }
            _ => None,
        })
    }
    orbital
        .and_then(|own| schema.orbitals.iter().find(|o| o.name == own))
        .and_then(|own| stated_by(own, name))
        .or_else(|| schema.orbitals.iter().find_map(|o| stated_by(o, name)))
}

/// The binding types one trait's effects are checked against: the linked entity's fields, and the payload of each
/// triggering event (a tick has none). One construction shared by the per-effect checks and the `--final` key facts.
pub struct TraitScopes<'g> {
    pub entity_field_types: HashMap<String, EntityFieldMeta>,
    pub per_event_payloads: HashMap<String, HashMap<String, String>>,
    pub payload_field_types: HashMap<String, String>,
    pub per_event_shapes: HashMap<String, HashMap<String, orbital_core_base::ir::OirType>>,
    pub tick_types: BindingTypes,
    /// The trait's types no event changes (config, user, type parameters, the earlier delivery's payload), worked out
    /// once: a transition's types are these with its event's payload.
    pub base: BindingTypes,
    pub guaranteed: &'g GuaranteedPayloads,
    fetch_index: FetchIndex,
}

impl<'g> TraitScopes<'g> {
    /// The scopes of one trait of the orbital named `orbital`, typed through the registry the caller built once for
    /// the whole program.
    pub fn with_declared(
        schema: &OrbitalSchema,
        orbital: &str,
        trait_def: &TraitDefinition,
        entity_definitions: &HashMap<String, impl std::borrow::Borrow<EntityDefinition>>,
        guaranteed: &'g GuaranteedPayloads,
        declared: &crate::type_scope::declared_types::DeclaredTypes<'_>,
    ) -> Self {
        let entity_field_types = trait_def
            .linked_entity
            .as_ref()
            .and_then(|e| match entity_definitions.get(e) {
                Some(entity) => Some(entity_field_type_map(entity.borrow())),
                None => expected_entity_shape(schema, Some(orbital), e).map(field_type_map),
            })
            .unwrap_or_default();
        let per_event_payloads = collect_per_event_payload_field_types(trait_def);
        let payload_field_types = collect_payload_field_types(trait_def);
        let per_event_shapes = collect_per_event_payload_shapes_with(trait_def, declared);
        let mut base = binding_base(trait_def, schema, &per_event_shapes, declared);
        base.orbital = Some(orbital.to_string());
        let mut tick_types = base.clone();
        tick_types.payload = collect_payload_shapes(trait_def, declared);
        tick_types.optional_payload = optional_payload_fields(trait_def, None);
        tick_types.type_optional_payload();
        Self {
            entity_field_types,
            per_event_payloads,
            payload_field_types,
            per_event_shapes,
            tick_types,
            base,
            guaranteed,
            fetch_index: fetch_index(trait_def),
        }
    }

    /// The payload field kinds `?field` resolves against for a transition on `event`.
    pub fn payload_for(&self, event: &str) -> HashMap<String, String> {
        self.per_event_payloads
            .get(event)
            .cloned()
            .unwrap_or_else(|| self.payload_field_types.clone())
    }

    /// The full binding types for a transition on `event`.
    pub fn types_for(
        &self,
        schema: &OrbitalSchema,
        trait_def: &TraitDefinition,
        event: &str,
    ) -> BindingTypes {
        match self.per_event_shapes.get(event) {
            Some(shapes) => {
                let mut types = self.base.clone();
                types.payload = hydrate_with(
                    schema,
                    trait_def,
                    self.fetch_index.get(event).map(Vec::as_slice),
                    shapes.clone(),
                );
                types.optional_payload = optional_payload_fields(trait_def, Some(event));
                if !types.optional_payload.is_empty() {
                    let guaranteed = self.guaranteed.get_or_init(|| {
                        crate::type_scope::guaranteed_payload::guaranteed_payload_fields(
                            schema,
                        )
                    });
                    if let Some(fields) = guaranteed.get(event) {
                        types.optional_payload.retain(|f| !fields.contains(f));
                    }
                }
                types.type_optional_payload();
                types
            }
            None => self.tick_types.clone(),
        }
    }
}

/// The `{ event -> { field -> OirType } }` payload shapes of a trait: the full declared type of every payload
/// field (lists, maps, structs, named types resolved), not the bare kind string. The same precedence as
/// [`collect_per_event_payload_field_types`]: an inbound event's declared payload wins over an emit's.
pub fn collect_per_event_payload_shapes(
    trait_def: &orbital_core_base::schema::TraitDefinition,
    schema: &OrbitalSchema,
) -> HashMap<String, HashMap<String, orbital_core_base::ir::OirType>> {
    collect_per_event_payload_shapes_with(trait_def, &crate::type_scope::declared_types::DeclaredTypes::new(schema))
}

/// [`collect_per_event_payload_shapes`] typing every field through `declared`.
pub fn collect_per_event_payload_shapes_with(
    trait_def: &orbital_core_base::schema::TraitDefinition,
    declared: &crate::type_scope::declared_types::DeclaredTypes<'_>,
) -> HashMap<String, HashMap<String, orbital_core_base::ir::OirType>> {
    let shapes = |fields: &[orbital_core_base::schema::PayloadField]| -> HashMap<String, orbital_core_base::ir::OirType> {
        fields
            .iter()
            .map(|f| (f.name.clone(), declared.payload_field(f).unwrap_or_else(|_| orbital_core_base::ir::OirType::erased())))
            .collect()
    };
    let mut map = HashMap::new();
    if let Some(emits) = &trait_def.emits {
        for emit in emits {
            if let Some(fields) = &emit.payload_schema {
                map.insert(emit.event.clone(), shapes(fields));
            }
        }
    }
    if let Some(events) = &trait_def.state_machine.events {
        for event in events {
            if let Some(fields) = &event.payload_schema {
                map.insert(event.key.clone(), shapes(fields));
            }
        }
    }
    map
}

/// The full declared types of the bindings one transition (or tick) of `trait_def` reads.
pub fn binding_types(
    trait_def: &orbital_core_base::schema::TraitDefinition,
    schema: &OrbitalSchema,
    payload: HashMap<String, orbital_core_base::ir::OirType>,
    per_event: &HashMap<String, HashMap<String, orbital_core_base::ir::OirType>>,
) -> BindingTypes {
    let mut types = binding_base(trait_def, schema, per_event, &crate::type_scope::declared_types::DeclaredTypes::new(schema));
    types.payload = payload;
    types
}

/// The declared types of the bindings every transition and tick of `trait_def` shares: everything but the payload.
pub fn binding_base(
    trait_def: &orbital_core_base::schema::TraitDefinition,
    schema: &OrbitalSchema,
    per_event: &HashMap<String, HashMap<String, orbital_core_base::ir::OirType>>,
    declared: &crate::type_scope::declared_types::DeclaredTypes<'_>,
) -> BindingTypes {
    // The events the trait receives: an earlier delivery in the dispatch is one of them, so its payload is the record
    // carrying every field any of them declares, a field optional when not all declare it. A field the events
    // declare with different types has no one type and is left out.
    let mut merged: HashMap<String, (orbital_core_base::ir::OirType, usize)> = HashMap::new();
    let mut conflicting: HashSet<String> = HashSet::new();
    let mut deliveries = 0usize;
    let received: std::collections::BTreeSet<&str> = trait_def
        .state_machine
        .transitions
        .iter()
        .map(|t| t.event.as_str())
        .collect();
    for event in received {
        let Some(shape) = per_event.get(event) else {
            continue;
        };
        deliveries += 1;
        for (name, ty) in shape {
            match merged.get_mut(name) {
                Some((prior, seen)) if prior == ty => *seen += 1,
                Some(_) => {
                    conflicting.insert(name.clone());
                }
                None => {
                    merged.insert(name.clone(), (ty.clone(), 1));
                }
            }
        }
    }
    let prev_payload = (deliveries > 0).then(|| {
        BindingTypes::record_of(
            &merged
                .into_iter()
                .filter(|(name, _)| !conflicting.contains(name))
                .map(|(name, (ty, seen))| {
                    (
                        name,
                        if seen == deliveries {
                            ty
                        } else {
                            orbital_core_base::ir::OirType::optional(ty)
                        },
                    )
                })
                .collect(),
        )
    });
    BindingTypes {
        orbital: None,
        payload: HashMap::new(),
        prev_payload,
        optional_payload: Default::default(),
        locals: Default::default(),
        type_params: trait_def
            .type_params
            .iter()
            .flatten()
            .map(|param| param.name.to_string())
            .collect(),
        user: crate::type_scope::identity::identity_type(schema, &trait_def.name),
        config: orbital_config_of(schema, trait_def)
            .into_iter()
            .flatten()
            .chain(trait_def.config.iter().flatten())
            .map(|(name, field)| {
                let declared = declared.config_field(field).unwrap_or_else(|_| orbital_core_base::ir::OirType::erased());
                (name.clone(), declared)
            })
            .collect(),
    }
}

/// The payload shapes of a trait with no triggering event (ticks): the first declared emit's type of each field.
pub fn collect_payload_shapes(
    trait_def: &orbital_core_base::schema::TraitDefinition,
    declared: &crate::type_scope::declared_types::DeclaredTypes<'_>,
) -> HashMap<String, orbital_core_base::ir::OirType> {
    let mut map = HashMap::new();
    if let Some(emits) = &trait_def.emits {
        for emit in emits {
            for field in emit.payload_schema.iter().flatten() {
                map.entry(field.name.clone()).or_insert_with(|| {
                    declared.payload_field(field).unwrap_or_else(|_| orbital_core_base::ir::OirType::erased())
                });
            }
        }
    }
    map
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::type_scope::declared_types::DECLARED_BUILDS;
    use orbital_core_base::json_value::from_json_value;

    fn program(transitions: usize) -> OrbitalSchema {
        let trans: Vec<_> = (0..transitions)
            .map(|i| {
                serde_json::json!({ "from": "idle", "to": "idle", "event": format!("E{i}"), "effects": [
                    ["fetch", "Row", { "emit": { "success": format!("E{i}") } }]
                ] })
            })
            .collect();
        let events: Vec<_> = (0..transitions)
            .map(|i| serde_json::json!({ "key": format!("E{i}"), "name": format!("E{i}") }))
            .collect();
        let orbitals: Vec<_> = ["A", "B"].iter().map(|n| serde_json::json!({
                "name": n,
                "entity": { "name": format!("Row{n}"), "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string", "required": true }
                ] },
                "traits": [{ "name": "T", "linkedEntity": format!("Row{n}"), "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": events, "transitions": trans } }],
                "pages": []
            })).collect();
        from_json_value(&serde_json::json!({ "name": "app", "orbitals": orbitals }))
        .expect("program")
    }

    fn entities(schema: &OrbitalSchema) -> HashMap<String, EntityDefinition> {
        schema
            .orbitals
            .iter()
            .filter_map(|o| o.entity.as_inline().map(|d| (d.name.clone(), d.clone())))
            .collect()
    }

    #[test]
    fn declared_types_are_built_once_per_program() {
        let schema = program(2);
        let defs = entities(&schema);
        let guaranteed = GuaranteedPayloads::new();
        let declared = crate::type_scope::declared_types::DeclaredTypes::new(&schema);
        DECLARED_BUILDS.with(|n| n.set(0));
        for orbital in &schema.orbitals {
            for r in &orbital.traits {
                if let orbital_core_base::schema::TraitReference::Inline(t) = r {
                    TraitScopes::with_declared(&schema, &orbital.name, t, &defs, &guaranteed, &declared);
                }
            }
        }
        assert_eq!(DECLARED_BUILDS.with(|n| n.get()), 0);
    }

    #[test]
    fn a_trait_with_many_transitions_walks_its_effects_once() {
        let schema = program(12);
        let defs = entities(&schema);
        let guaranteed = GuaranteedPayloads::new();
        let t = match &schema.orbitals[0].traits[0] {
            orbital_core_base::schema::TraitReference::Inline(t) => t,
            _ => panic!("inline trait"),
        };
        let declared = crate::type_scope::declared_types::DeclaredTypes::new(&schema);
        FETCH_WALKS.with(|n| n.set(0));
        let scopes = TraitScopes::with_declared(&schema, "A", t, &defs, &guaranteed, &declared);
        for tr in &t.state_machine.transitions {
            scopes.types_for(&schema, t, &tr.event);
        }
        assert_eq!(FETCH_WALKS.with(|n| n.get()), 1);
    }

    /// One orbital per `(name, fields)`, each expecting `Client` with those fields and linking its trait to it.
    fn borrowers(orbitals: &[(&str, &[&str])]) -> OrbitalSchema {
        let orbitals: Vec<_> = orbitals
            .iter()
            .map(|(name, fields)| {
                let shape: Vec<_> = fields.iter().map(|f| serde_json::json!({ "name": f, "type": "string" })).collect();
                serde_json::json!({
                    "name": name,
                    "entity": { "name": format!("Row{name}"), "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "expects": [{ "kind": "entity", "name": "Client", "shape": shape }],
                    "traits": [{ "name": format!("T{name}"), "linkedEntity": "Client", "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] } }],
                    "pages": []
                })
            })
            .collect();
        from_json_value(&serde_json::json!({ "name": "app", "orbitals": orbitals })).expect("program")
    }

    /// The fields the trait of the orbital at `index` reads: through its linked entity, and through a row of it.
    fn client_reads(schema: &OrbitalSchema, index: usize) -> (Vec<String>, Vec<String>) {
        use crate::type_infer::TypeCtx;
        let orbital = &schema.orbitals[index];
        let orbital_core_base::schema::TraitReference::Inline(t) = &orbital.traits[0] else {
            panic!("inline trait");
        };
        let defs = entities(schema);
        let guaranteed = GuaranteedPayloads::new();
        let declared = crate::type_scope::declared_types::DeclaredTypes::new(schema);
        let scopes = TraitScopes::with_declared(schema, &orbital.name, t, &defs, &guaranteed, &declared);
        let mut linked: Vec<String> = scopes.entity_field_types.keys().cloned().collect();
        linked.sort();
        let ctx = crate::type_scope::binding_ctx::ExprReturnCtx {
            entity: &scopes.entity_field_types,
            payload: &scopes.payload_field_types,
            types: Some(&scopes.tick_types),
            schema: Some(schema),
        };
        let Some(orbital_core_base::ir::OirType::Struct { fields, .. }) = ctx.entity_type("Client") else {
            panic!("an expected entity is a record");
        };
        let row = fields.iter().map(|f| f.name.to_string()).collect();
        (linked, row)
    }

    #[test]
    fn a_trait_reads_the_fields_its_own_orbital_expects() {
        let schema = borrowers(&[("Person", &["name"]), ("Invoice", &["name", "taxNumber"])]);
        let (linked, row) = client_reads(&schema, 1);
        assert!(linked.iter().any(|f| f == "taxNumber"), "{linked:?}");
        assert!(row.iter().any(|f| f == "taxNumber"), "{row:?}");
        let (linked, row) = client_reads(&schema, 0);
        assert!(!linked.iter().any(|f| f == "taxNumber"), "{linked:?}");
        assert!(!row.iter().any(|f| f == "taxNumber"), "{row:?}");
    }

    #[test]
    fn control_a_lone_orbital_reads_what_it_expects() {
        let schema = borrowers(&[("Invoice", &["name", "taxNumber"])]);
        let (linked, row) = client_reads(&schema, 0);
        assert_eq!(linked, vec!["name".to_string(), "taxNumber".to_string()]);
        assert!(row.iter().any(|f| f == "taxNumber"), "{row:?}");
    }
}
