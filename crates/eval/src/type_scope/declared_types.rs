//! The struct a declared alias names.

use orbital_core_base::ir::OirType;
use orbital_core_base::schema::OrbitalSchema;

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
