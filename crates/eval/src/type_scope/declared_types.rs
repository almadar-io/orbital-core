//! The struct a declared alias names.

use orbital_core_base::ir::OirType;
use orbital_core_base::schema::{EntityRef, OrbitalSchema};
use orbital_core_base::ir::types::ShapeError;
use orbital_core_base::ir::OirField;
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

