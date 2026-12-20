//! The struct a declared alias names.

use orbital_core_base::ir::OirType;
use orbital_core_base::schema::{EntityRef, OrbitalSchema};
use orbital_core_base::ir::types::ShapeError;
use orbital_core_base::ir::OirField;
use orbital_core_base::ir::types::ShapeGap;
use orbital_core_base::ir::{OirCardinality, OirConstraint, OirRelation};
use orbital_core_base::schema::{Cardinality, FieldDefinition, FieldType};
use crate::lower::ExprLowerer;
use core::cell::RefCell;
use std::collections::{BTreeMap, HashSet};

/// The struct a declared alias (`type X = { … }`) names, as an `OirType`, else the installed language's program type
/// of that name (`Viewer`, `BehaviorRef`, …); `None` when neither declares it.
pub fn declared_struct_type(schema: &OrbitalSchema, name: &str) -> Result<Option<OirType>, orbital_core_base::ir::types::ShapeError> {
    use orbital_core_base::ir::types::DeclaredShape;
    for aliases in schema.orbitals.iter().filter_map(|orbital| orbital.types.as_ref()).chain(schema.types.as_ref()) {
        if let Some(shape) = DeclaredShape::of_alias(name, aliases)? {
            return Ok(Some(shape.ty));
        }
    }
    Ok(orbital_core_base::language::program_types::program_type(name).cloned())
}

/// Every entity name the orbital's `expects` declarations license, a named `expects entity [identity]` included.
pub fn expected_entity_names(orbital: &orbital_core_base::schema::Orbital) -> Vec<&str> {
    use orbital_core_base::schema::ExpectDeclaration;
    orbital
        .expects
        .iter()
        .flatten()
        .filter_map(|e| match e {
            ExpectDeclaration::Entity { name, .. } => Some(name.as_str()),
            ExpectDeclaration::Identity { name: Some(name), .. } => Some(name.as_str()),
            ExpectDeclaration::Identity { name: None, .. } | ExpectDeclaration::Page { .. } => None,
            _ => None,
        })
        .collect()
}

/// Whether an orbital of the program promises an entity of this name through `expects entity`.
pub fn is_expected_entity(schema: &OrbitalSchema, name: &str) -> bool {
    schema.orbitals.iter().any(|orbital| expected_entity_names(orbital).contains(&name))
}

/// Bundles what the named-type registration path needs, so
/// `payload_field_to_oir_type` / `register_named_type_children` /
/// `lookup_named_type_shape` thread one reference instead of four.
pub struct NamedTypeCtx<'a> {
    pub schema: &'a OrbitalSchema,
    pub named_types: &'a RefCell<BTreeMap<String, OirType>>,
    /// See `Resolver::named_types_in_progress`'s doc — the mutual-recursion
    /// guard for `lookup_named_type_shape`.
    pub in_progress: &'a RefCell<HashSet<String>>,
    /// See `Resolver::entity_names`'s doc.
    pub entity_names: &'a HashSet<String>,
}

/// The `OirType` a declared payload field has, named types resolved against the schema.
pub fn payload_field_oir_type(
    field: &orbital_core_base::schema::PayloadField,
    schema: &OrbitalSchema,
) -> Result<OirType, ShapeError> {
    let named_types = RefCell::new(BTreeMap::new());
    let in_progress = RefCell::new(HashSet::new());
    let entity_names = declared_entity_names(schema);
    let ctx = NamedTypeCtx {
        schema,
        named_types: &named_types,
        in_progress: &in_progress,
        entity_names: &entity_names,
    };
    payload_field_to_oir_type(field, &ctx)
}

/// Every entity name `resolve()` will push into `OirModule.entities`: each
/// orbital's own primary entity plus its auxiliary entities (Gap #22). One
/// owner, shared by `Resolver::new` (the real run) and the `payload_field_to_oir_type`
/// tests below (a fresh `HashSet` built the same way from a fixture schema) —
/// re-deriving this list a second way would let the two silently drift.
pub fn declared_entity_names(schema: &OrbitalSchema) -> HashSet<String> {
    let mut names = HashSet::new();
    for orbital in &schema.orbitals {
        if let EntityRef::Inline(entity) = &orbital.entity {
            names.insert(entity.name.clone());
        }
        if let Some(aux_list) = &orbital.auxiliary_entities {
            for aux_ref in aux_list {
                if let EntityRef::Inline(entity) = aux_ref {
                    names.insert(entity.name.clone());
                }
            }
        }
    }
    names
}

pub fn payload_field_to_oir_type(
    field: &orbital_core_base::schema::PayloadField,
    ctx: &NamedTypeCtx,
) -> Result<OirType, ShapeError> {
    let shape = orbital_core_base::ir::types::payload_field_shape_named(
        field,
        &|entity| ctx.entity_names.contains(entity) || is_expected_entity(ctx.schema, entity),
        &|name| declared_alias(name, ctx.schema).is_some(),
    )?;
    if let OirType::Struct { fields, .. } = &shape {
        register_named_type_children(fields, ctx)?;
    }
    let declared = orbital_core_base::ir::types::DeclaredShape::with_resolver(
        None,
        shape,
        |name| lookup_named_type_shape(name, ctx),
    )?;
    for (name, shape) in declared.named {
        ctx.named_types.borrow_mut().entry(name).or_insert(shape);
    }
    Ok(declared.ty)
}

/// The alias name a resolved `OirType` self-references, if it is (or wraps,
/// one Array/Optional layer deep, since a recursive field is almost always
/// `[Name]`/`Name?`) a `TypeRef`.
fn typeref_name(ty: &OirType) -> Option<&str> {
    match ty {
        OirType::TypeRef { name } => Some(name),
        OirType::Array { inner } | OirType::Optional { inner } => typeref_name(inner),
        _ => None,
    }
}

/// For every name a `TypeRef` among `fields` (this struct's OWN, possibly
/// Array/Optional-wrapped, direct children) self-references, register that
/// name's definition — looked up by NAME in `schema.orbitals[].types` (Gap
/// A's alias table, the authoritative name→shape carrier every struct alias
/// is keyed under regardless of where a `TypeRef` to it happens to occur).
/// `fields` itself (the CONTAINING struct) is only a fallback for a name Gap
/// A doesn't carry (a pre-Gap-A `.orb` authored/emitted before that table
/// existed) — using it as the primary source was the bug: for DIRECT
/// self-reference the containing struct genuinely IS the definition, but
/// under MUTUAL recursion (`type A = { b : B }`, `type B = { a : A }`) the
/// struct that CONTAINS the back-reference to "A" is B's, not A's.
///
/// Shared by `resolve_field_shape`'s Object branch (entity/config fields)
/// and `payload_field_to_oir_type` (emit/listen payload fields) — one rule,
/// both wire shapes. First registration for a name wins; a name is stable
/// across the module once it's been looked up once.
pub fn register_named_type_children(fields: &[OirField], ctx: &NamedTypeCtx) -> Result<(), ShapeError> {
    for f in fields {
        let Some(name) = typeref_name(&f.field_type) else {
            continue;
        };
        if ctx.named_types.borrow().contains_key(name) {
            continue;
        }
        if !ctx.in_progress.borrow_mut().insert(name.to_string()) {
            // Already being computed higher up this same call stack (a
            // mutual-recursion cycle) — that frame owns the eventual
            // registration; recursing again here would never terminate.
            continue;
        }
        let shape = match lookup_named_type_shape(name, ctx) {
            Ok(Some(shape)) => shape,
            Ok(None) => OirType::Struct {
                additional: None,
                fields: fields.to_vec().into(),
            },
            Err(error) => {
                ctx.in_progress.borrow_mut().remove(name);
                return Err(error);
            }
        };
        ctx.named_types
            .borrow_mut()
            .entry(name.to_string())
            .or_insert(shape);
        ctx.in_progress.borrow_mut().remove(name);
    }
    Ok(())
}

/// Look up a named struct alias's own shape by NAME in `schema.orbitals[].
/// types` (Gap A) — every struct alias in an orbital's file, and (via the
/// inline pre-pass) imported ones, keyed under its OWN declared name.
/// Searches every orbital's map; first hit wins. `None` when no orbital
/// carries the name (the pre-Gap-A fallback case).
///
/// The looked-up `Vec<PayloadField>` may carry one extra expansion level
/// before hitting the by-name back-reference marker, versus the shape a
/// `TypeRef` OCCURRENCE site produces — the map is built by lowering from
/// the alias's own BODY (not from a call site re-entering it), so the cycle
/// guard triggers one level deeper. Structurally equivalent; not normalized.
pub fn lookup_named_type_shape(name: &str, ctx: &NamedTypeCtx) -> Result<Option<OirType>, ShapeError> {
    let declared = declared_alias(name, ctx.schema)
        .map(|members| {
            orbital_core_base::ir::types::declared_alias_shape_named(members, &|next| declared_alias(next, ctx.schema).is_some())
        })
        .transpose()?;
    Ok(declared.or_else(|| orbital_core_base::sealed::sealed_record(name)))
}

/// The members of the type `name` this program declares (an orbital's `types` or the program's); one shape per name,
/// which [`refuse_conflicting_aliases`] holds before resolving.
pub fn declared_alias<'s>(name: &str, schema: &'s OrbitalSchema) -> Option<&'s Vec<orbital_core_base::schema::PayloadField>> {
    schema.orbitals.iter().filter_map(|orbital| orbital.types.as_ref()).chain(schema.types.iter()).find_map(|types| types.get(name))
}

pub fn parse_payload_field_type(field_type: &str) -> Result<OirType, ShapeError> {
    orbital_core_base::ir::types::payload_type_shape(field_type)
}

/// Convert a string type name to OirType (for payload fields and
/// declared config schema). Handles array form `T[]` by recursing on
/// the inner base type, and `[T]` form (lolo array notation).
pub fn type_string_to_oir(type_str: &str) -> Result<OirType, ShapeError> {
    let trimmed = type_str.trim();
    if let Some(slots) = orbital_core_base::type_compat::tuple_type_slots(trimmed) {
        return Ok(OirType::Tuple {
            items: slots
                .into_iter()
                .map(|t| type_string_to_oir(t))
                .collect::<Result<_, _>>()?,
        });
    }
    if let Some(base) = trimmed.strip_suffix("[]") {
        return Ok(OirType::array(type_string_to_oir(base)?));
    }
    if let Some(stripped) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Ok(OirType::array(type_string_to_oir(stripped)?));
    }
    // `Map<K,V>` config-knob type. Delegate to the free
    // `parse_payload_field_type`, which (unlike this method's `_ => String`
    // default) resolves a Named value type to `Reference` — so the value
    // emits as `Record<string, SimParam>`, not `Record<string, string>`.
    if trimmed.starts_with("Map<") {
        return parse_payload_field_type(trimmed);
    }
    Ok(match trimmed {
        "string" => OirType::String,
        // Keep the numeric/collection arms converged with
        // `parse_payload_field_type` — a `float` config knob emitted
        // `string` when this arm lacked the aliases (TS2352 on the
        // DEFAULT_CONFIG cast).
        "number" | "float" | "double" => OirType::Number,
        "integer" | "int" => OirType::Integer,
        "boolean" | "bool" => OirType::Boolean,
        "date" => OirType::Date,
        "datetime" | "timestamp" => OirType::DateTime,
        "instant" => OirType::Instant,
        width if orbital_core_base::num_width::NumWidth::from_name(width).is_some() => {
            orbital_core_base::num_width::NumWidth::from_name(width).map_or(OirType::Number, |w| w.oir_type())
        }
        "array" | "list" => return Err(ShapeError::at(orbital_core_base::ir::types::ShapeGap::BareArrayText)),
        "object" => OirType::Struct { fields: orbital_core_base::ir::types::no_fields(), additional: None },
        "json" | "tensor" => return Err(ShapeError::at(orbital_core_base::ir::types::ShapeGap::GenericText(trimmed.to_string()))),
        // Renderable content — keeps its tag so codegen emits the
        // canonical pattern-tree type (type-integrity campaign).
        "node" => OirType::Node,
        // Layer 3 — render-ui SExpr tree carried as a config knob value.
        "render-ui" => OirType::SExpr,
        // `SExpr` brand config knob — emits the recursive `SExpr` TS type.
        "SExpr" => OirType::SExpr,
        "MessageKey" => OirType::MessageKey,
        "CallKey" => OirType::CallKey,
        _ => OirType::String, // Default to string for unknown types
    })
}

/// A declared field's type could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum FieldTypeError {
    #[error("Failed to resolve type: {0}")]
    InvalidType(String),
    #[error("Relation field '{field}' declares `@display {display}`, but entity '{target}' has no field '{display}'")]
    RelationDisplayUnknown { field: String, target: String, display: String },
    #[error("Failed to resolve type: {0}")]
    NoShape(#[from] ShapeError),
}

/// Types declared fields (entity fields and config knobs) against one program's named-type registry.
pub struct FieldTyper<'a>(pub &'a NamedTypeCtx<'a>);

impl<'a> FieldTyper<'a> {
    pub fn check_relation_display(
        &self,
        field_name: &str,
        relation: &orbital_core_base::schema::RelationDefinition,
    ) -> Result<(), FieldTypeError> {
        let Some(display) = &relation.display else {
            return Ok(());
        };
        let target = self.0.schema.orbitals.iter().find_map(|orbital| {
            std::iter::once(&orbital.entity)
                .chain(orbital.auxiliary_entities.iter().flatten())
                .filter_map(|entity| match entity {
                    EntityRef::Inline(entity) => Some(entity),
                    _ => None,
                })
                .find(|entity| entity.name == relation.entity)
        });
        match target {
            Some(entity)
                if !entity
                    .fields
                    .iter()
                    .any(|f| f.name.as_deref() == Some(display.as_str())) =>
            {
                Err(FieldTypeError::RelationDisplayUnknown {
                    field: field_name.to_string(),
                    target: relation.entity.clone(),
                    display: display.clone(),
                })
            }
            _ => Ok(()),
        }
    }

    pub fn resolve_field(&self, field: &FieldDefinition) -> Result<OirField, FieldTypeError> {
        let field_type = self.resolve_field_shape(field)?;
        let field_name = field.name.clone().unwrap_or_default();

        // `None` means the `.lolo` field carried no `!` — lowering
        // (`orbital-lolo/src/lower/entity.rs`) already documents the
        // contract for the object-type-field sibling of this same lowering:
        // "`name : T!` lowers to `required: Some(true)`, unmarked stays
        // `Some(false)` so codegen emits optional-by-default TS fields
        // matching lolo authoring semantics." The entity-field lowering
        // (same file, entity body) instead leaves unmarked fields `None`,
        // and this `unwrap_or` was defaulting that `None` to REQUIRED —
        // the opposite of the documented contract, and inconsistent with
        // this crate's own `resolve_emit` (payload fields: `unwrap_or(false)`).
        // Net effect measured on the corpus: an unmarked (non-`!`) entity
        // field NEVER emitted as TS-optional (`field?:`) — 0 of 203 fields
        // across std-iot-dashboard's 20 entities, verified before this fix —
        // so an honest `(set @entity.X @config.Y)` with no resolvable value
        // (ORB_X_SET_REQUIRED_FIELD_FROM_OPTIONAL_KNOB's target class) hit a
        // bogus TS2352 on every field the author never marked required.
        let required = field.required.unwrap_or(false);
        let mut oir_field = if required {
            OirField::new(&field_name, field_type)
        } else {
            OirField::optional(&field_name, field_type)
        };

        oir_field.intrinsic = field.intrinsic.unwrap_or(false);
        oir_field.merged_from = field.merged_from.clone();
        oir_field.declared = serde_json::to_value(field).ok();

        // A type union carries its arm names in `values` beside their types; they are not literal values.
        if !matches!(oir_field.effective_type().0, OirType::Union { .. }) {
            oir_field.enum_values = field.values.clone();
        }

        // Carry the field's @description into the OIR — codegen turns it
        // into the form input's help text (`hint`), the compiled twin of
        // the runtime path's enrichFormFields injection.
        oir_field.description = field.description.clone();

        // Attach the constraint the declared domain implies. `OirConstraint::{Email,
        // Url,Uuid}` and the zod `.email()`/`.url()`/`.uuid()` emitter were both
        // already built and never fed — nothing ever populated `constraints`, and a
        // dead `let _ = OirConstraint::Email` keepalive existed to prove it. This is
        // the line that lights the pipeline up.
        match field.field_type {
            FieldType::Email => oir_field.constraints.push(OirConstraint::Email),
            FieldType::Url | FieldType::Image => oir_field.constraints.push(OirConstraint::Url),
            FieldType::Uuid => oir_field.constraints.push(OirConstraint::Uuid),
            FieldType::Phone => oir_field.constraints.push(OirConstraint::Phone),
            _ => {}
        }

        // Add relation
        if let Some(relation) = &field.relation {
            self.check_relation_display(&field_name, relation)?;
            oir_field.relation = Some(OirRelation {
                target_entity: relation.entity.clone(),
                target_entity_id: relation.entity_id.clone(),
                cardinality: relation
                    .cardinality
                    .as_ref()
                    .map(|c| match c {
                        Cardinality::One => OirCardinality::ManyToOne,
                        Cardinality::Many => OirCardinality::OneToMany,
                        Cardinality::OneToMany => OirCardinality::OneToMany,
                        Cardinality::ManyToOne => OirCardinality::ManyToOne,
                        Cardinality::ManyToMany => OirCardinality::ManyToMany,
                    })
                    .unwrap_or(OirCardinality::ManyToOne),
                foreign_key: None,
                display: relation.display.clone(),
            });
        }

        // Resolve default value
        if let Some(default) = &field.default {
            oir_field.default = Some(ExprLowerer.sexpr_to_value(default));
        }

        Ok(oir_field)
    }

    /// Reads `field.items`/`field.properties` so arrays-of-structs and inline
    /// objects keep their shape in OIR (`OirType::Struct { fields }`).
    pub fn resolve_field_shape(&self, field: &FieldDefinition) -> Result<OirType, FieldTypeError> {
        let shape = self.resolve_field_shape_inner(field)?;
        Ok(if field.nullable == Some(true) {
            OirType::optional(shape)
        } else {
            shape
        })
    }

    pub fn resolve_field_shape_inner(&self, field: &FieldDefinition) -> Result<OirType, FieldTypeError> {
        if field.field_type == FieldType::Tuple {
            let items = field
                .tuple_slots()
                .into_iter()
                .map(|slot| self.resolve_field_shape(slot))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(OirType::Tuple { items });
        }
        match &field.field_type {
            // Tagged union: `values` holds the variant names in DECLARATION
            // order, `properties` their shapes. Iterating `values` (not the
            // HashMap) is what keeps variant order stable across runs, which
            // codegen output depends on. A by-name reference
            // (`FieldDefinition::by_name_reference`: the recursive
            // back-reference `lower/entity.rs`'s RESOLVING cycle guard leaves
            // where a self-referential alias would expand forever) resolves
            // to a `TypeRef` naming the type, so a backend with a named-type
            // facility (the TS shell) emits a real recursive reference.
            FieldType::Union => {
                if let Some(name) = field.by_name_reference() {
                    return Ok(OirType::TypeRef {
                        name: name.to_string(),
                    });
                }
                let (Some(names), Some(props)) = (&field.values, &field.properties) else {
                    return Err(FieldTypeError::InvalidType(
                        "a union type declares its variants (values + properties) or names one type".to_string(),
                    ));
                };
                let mut variants: Vec<OirField> = Vec::new();
                for name in names {
                    let Some(def) = props.get(name) else { continue };
                    let mut v = self.resolve_field(def)?;
                    if v.name.is_empty() {
                        v.name = name.clone();
                    }
                    // A member is never optional: the value IS one member or another.
                    if def.nullable != Some(true) || !v.required {
                        if let OirType::Optional { inner } = &v.field_type {
                            v.field_type = (**inner).clone();
                        }
                    }
                    v.required = true;
                    variants.push(v);
                }
                if variants.is_empty() {
                    return Err(FieldTypeError::InvalidType(
                        "a union type names no variant that has a shape".to_string(),
                    ));
                }
                Ok(OirType::Union { variants: variants.into() })
            }
            // Recurses via `self` (not the free `field_shape`): an item that
            // is Object-with-`properties` or a Union back-reference needs
            // `&self` to fully expand.
            FieldType::Array => {
                let Some(items) = &field.items else {
                    return Err(ShapeError::at(ShapeGap::ArrayWithoutItems).into());
                };
                Ok(OirType::array(self.resolve_field_shape(items)?))
            }
            FieldType::Object => {
                if field.properties.is_some() || field.additional_properties.is_some() {
                    let mut struct_fields: Vec<OirField> = Vec::new();
                    for (name, def) in field.properties.iter().flatten() {
                        let mut nested = self.resolve_field(def)?;
                        if nested.name.is_empty() {
                            nested.name = name.clone();
                        }
                        struct_fields.push(nested);
                    }
                    struct_fields.sort_by(|a, b| a.name.cmp(&b.name));
                    // Named-type registration — see `register_named_type_children`'s doc.
                    register_named_type_children(&struct_fields, &self.0)?;
                    Ok(OirType::Struct {
                        fields: struct_fields.into(),
                        additional: field.additional_properties.as_deref()
                            .map(|value| self.resolve_field_shape(value).map(Box::new))
                            .transpose()?,
                    })
                } else if let Some(items) = &field.items {
                    // A `Map K V` field nested inside a struct/alias lowers to
                    // `FieldType::Object` with the VALUE shape carried in `items`
                    // (no `properties`) — the same carrier the entity lowerer
                    // uses for maps. Emit `Record<string, V>`.
                    // (Top-level config-field maps are handled string-side in
                    // `resolve_config_field_shape`; this covers maps reached via
                    // a struct property / array element / map value.)
                    Ok(OirType::map(
                        OirType::String,
                        self.resolve_field_shape(items)?,
                    ))
                } else {
                    Err(ShapeError::at(ShapeGap::ObjectWithoutShape).into())
                }
            }
            FieldType::Relation => match &field.relation {
                Some(_) => Ok(orbital_core_base::ir::types::field_shape(field)?),
                None => Err(FieldTypeError::InvalidType(
                    "Relation type requires relation definition".to_string(),
                )),
            },
            _ => Ok(orbital_core_base::ir::types::field_shape(field)?),
        }
    }

    /// A knob declared without `!` and without a default is `T?` (G-ORBITAL-CORE-210, the entity and payload field
    /// convention): a composition may omit it and the atom guards its absence.
    ///
    /// Resolve a `ConfigField` (trait config slot) into a structurally-rich
    /// `OirType`. Prefers the new `items` / `properties` carriers populated
    /// by the lolo lowerer for named-type slots (e.g. `metrics : [MetricSpec]`
    /// — `items` carries the MetricSpec field-by-field shape). Falls back to
    /// the string-based `type_string_to_oir` only when neither carrier is
    /// present (legacy primitives like `"string"`, `"number"`, `"boolean"`,
    /// closed-string enums where `values` already encodes the union).
    ///
    /// Mirrors `resolve_field_shape` on `FieldDefinition` — same recursion
    /// rules so a typed config slot's TS shape parallels what entity fields
    /// emit.
    pub fn resolve_config_field_shape(
        &self,
        field: &orbital_core_base::schema::ConfigField,
    ) -> Result<OirType, FieldTypeError> {
        let shape = self.resolve_config_field_shape_inner(field)?;
        let unset_allowed = field.default.is_none() && field.required != Some(true);
        Ok(if field.nullable == Some(true) || unset_allowed {
            OirType::optional(shape)
        } else {
            shape
        })
    }

    pub fn resolve_config_field_shape_inner(
        &self,
        field: &orbital_core_base::schema::ConfigField,
    ) -> Result<OirType, FieldTypeError> {
        // Tuple slot: `[T1, T2, …]` with each slot's shape riding `properties` by index.
        if orbital_core_base::type_compat::tuple_type_slots(&field.field_type).is_some() {
            let slots = orbital_core_base::schema::tuple_slots_of(field.properties.as_deref());
            if !slots.is_empty() {
                return Ok(OirType::Tuple {
                    items: slots
                        .into_iter()
                        .map(|slot| self.resolve_field_shape(slot))
                        .collect::<Result<_, _>>()?,
                });
            }
            return Ok(type_string_to_oir(&field.field_type)?);
        }
        // Map slot: `params : Map string SimParam` lowers to
        // `field_type: "Map<string,SimParam>"` plus `items: FieldDefinition`
        // carrying the VALUE's resolved shape (reusing the array `items`
        // carrier; the `Map<…>` field-type string disambiguates from arrays).
        // Inline the value struct so the emitted `Record<string, …>` is
        // self-contained (no undefined alias name). Key is always `string`.
        if let Some(inner) = field
            .field_type
            .trim_start()
            .strip_prefix("Map<")
            .and_then(|s| s.strip_suffix('>'))
        {
            // The `items` FieldDefinition carrier holds the fully-resolved,
            // inlined value shape (named structs inlined, arrays preserved) and
            // is authoritative for every value type EXCEPT the `SExpr` brand:
            // entity.rs lowers `SExpr` lossily to `FieldType::Object`, so the
            // carrier would degrade it. For a bare `SExpr` value, the
            // field-type string is authoritative — emit the real `SExpr` brand.
            let value_str = inner.splitn(2, ',').nth(1).map(str::trim).unwrap_or("");
            let value = if value_str.eq_ignore_ascii_case("SExpr") {
                OirType::SExpr
            } else {
                let Some(items) = field.items.as_ref() else {
                    return Err(ShapeError::at(ShapeGap::ObjectWithoutShape).within("[]").into());
                };
                self.resolve_field_shape(items)?
            };
            return Ok(OirType::map(OirType::String, value));
        }
        // A field reference: `record` is the record `R` and `items` the type of the field it names, not a list element.
        if field.field_type == "field" {
            return Ok(OirType::FieldRef {
                record: Box::new(orbital_core_base::ir::types::record_shape(
                    field.record.as_deref(),
                    field.properties.as_deref(),
                )?),
                value: field
                    .items
                    .as_ref()
                    .map(|it| self.resolve_field_shape(it).map(Box::new))
                    .transpose()?,
            });
        }
        // Array slot with a typed element shape: `metrics : [MetricSpec]`
        // lowers to `field_type: "[MetricSpec]"` plus `items: FieldDefinition`
        // carrying MetricSpec's fields. Walk items via the existing
        // FieldDefinition-shaped resolver.
        if let Some(items) = &field.items {
            return Ok(OirType::array(self.resolve_field_shape(items)?));
        }
        // Union slot: lowering tags `host : string | Env` `union`, with `values` (the variant names, in
        // declaration order) beside `properties` (their shapes).
        if field.union == Some(true) {
            let (Some(names), Some(props)) = (&field.values, &field.properties) else {
                return Err(FieldTypeError::InvalidType("a union knob carries no variant names or shapes".to_string()));
            };
            let mut variants: Vec<OirField> = Vec::new();
            for name in names {
                let Some(def) = props.get(name) else { continue };
                let mut v = self.resolve_field(def)?;
                if v.name.is_empty() {
                    v.name = name.clone();
                }
                if let OirType::Optional { inner } = &v.field_type {
                    v.field_type = (**inner).clone();
                }
                v.required = true;
                variants.push(v);
            }
            if variants.is_empty() {
                return Err(FieldTypeError::InvalidType("a union type names no variant that has a shape".to_string()));
            }
            return Ok(OirType::Union { variants: variants.into() });
        }
        // Object slot with inline / named struct: `prefs : { theme: string }`
        // lowers to `field_type: "object"` plus `properties: {...}`. Walk each
        // property via the existing resolver.
        if field.properties.is_some() || field.additional_properties.is_some() {
            let mut struct_fields: Vec<OirField> = Vec::new();
            for (name, def) in field.properties.iter().flatten() {
                let mut nested = self.resolve_field(def)?;
                if nested.name.is_empty() {
                    nested.name = name.clone();
                }
                struct_fields.push(nested);
            }
            struct_fields.sort_by(|a, b| a.name.cmp(&b.name));
            return Ok(OirType::Struct {
                fields: struct_fields.into(),
                additional: field.additional_properties.as_deref()
                    .map(|extra| orbital_core_base::ir::types::field_shape(extra).map(Box::new))
                    .transpose()?,
            });
        }
        // No structural carrier — primitives / closed-string enums.
        Ok(type_string_to_oir(&field.field_type)?)
    }
}

/// The `OirType` a declared trait config knob has.
pub fn config_field_oir_type(
    field: &orbital_core_base::schema::ConfigField,
    schema: &OrbitalSchema,
) -> Result<OirType, FieldTypeError> {
    DeclaredTypes::new(schema).config_field(field)
}

/// The declared types of one program's config knobs and payload fields, read through one registry: the program's
/// entity names and named types are worked out once for every field typed through it, not once per field.
pub struct DeclaredTypes<'a> {
    schema: &'a OrbitalSchema,
    named_types: RefCell<BTreeMap<String, OirType>>,
    in_progress: RefCell<HashSet<String>>,
    entity_names: HashSet<String>,
}

impl<'a> DeclaredTypes<'a> {
    pub fn new(schema: &'a OrbitalSchema) -> Self {
        #[cfg(test)]
        DECLARED_BUILDS.with(|n| n.set(n.get() + 1));
        Self {
            schema,
            named_types: RefCell::new(BTreeMap::new()),
            in_progress: RefCell::new(HashSet::new()),
            entity_names: declared_entity_names(schema),
        }
    }

    fn ctx(&self) -> NamedTypeCtx<'_> {
        NamedTypeCtx {
            schema: self.schema,
            named_types: &self.named_types,
            in_progress: &self.in_progress,
            entity_names: &self.entity_names,
        }
    }

    /// [`config_field_oir_type`] through this program's registry.
    pub fn config_field(&self, field: &orbital_core_base::schema::ConfigField) -> Result<OirType, FieldTypeError> {
        FieldTyper(&self.ctx()).resolve_config_field_shape(field)
    }

    /// [`payload_field_oir_type`] through this program's registry.
    pub fn payload_field(&self, field: &orbital_core_base::schema::PayloadField) -> Result<OirType, ShapeError> {
        payload_field_to_oir_type(field, &self.ctx())
    }
}

/// The `OirType` of a config knob whose shape its own `items` / `properties` carriers spell out, read where no program
/// is in hand (the inline pass): every named type in a carrier is already inlined.
pub fn config_field_carried_type(field: &orbital_core_base::schema::ConfigField) -> Result<OirType, FieldTypeError> {
    thread_local! {
        static NO_PROGRAM: OrbitalSchema = orbital_core_base::json_value::from_json_value(
            &serde_json::json!({ "name": "", "orbitals": [] }),
        )
        .expect("the empty program");
    }
    NO_PROGRAM.with(|schema| config_field_oir_type(field, schema))
}

#[cfg(test)]
thread_local! {
    pub static DECLARED_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
