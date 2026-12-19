//! The binding-resolution context every expression type check reads: the declared types of the bindings in scope.

use super::declared_types::declared_struct_type;
use crate::type_infer::TypeCtx;
use orbital_core_base::schema::{EntityDefinition, FieldType, OrbitalSchema};
use std::collections::HashMap;

/// Binding-resolution context for expression-return inference (`set` + `emit`):
/// resolves a single-segment `@entity.<f>` / `@payload.<f>` binding to its
/// declared `OirType` from the validator's field-type maps. Deeper paths and
/// other roots resolve to `None` → the inferencer treats them as `Json`
/// (conservative).
pub struct ExprReturnCtx<'a> {
    pub entity: &'a HashMap<String, EntityFieldMeta>,
    pub payload: &'a HashMap<String, String>,
    /// The program, for the struct aliases its orbitals declare; `None` where a check has only the field maps.
    /// The full declared types of the bindings in scope. `None` for a consumer that only compares the primitive
    /// kinds (it never reports an undetermined value).
    pub types: Option<&'a BindingTypes>,
    pub schema: Option<&'a OrbitalSchema>,
}

impl TypeCtx for ExprReturnCtx<'_> {
    fn binding_type(
        &self,
        binding: &orbital_core_base::ir::OirBinding,
    ) -> Option<orbital_core_base::ir::OirType> {
        use orbital_core_base::ir::{OirBindingRoot, OirField, OirType};
        // The whole `@entity` / `@payload` is a record of unknown extent: besides the declared fields a row carries
        // the system fields (id, timestamps, frame fields) and a payload carries whatever its emitter sent.
        match (&binding.root, self.types) {
            (OirBindingRoot::User, Some(types)) => {
                return orbital_core_base::signature::type_at_path(&types.user, &binding.path)
            }
            (OirBindingRoot::Config, Some(types)) => {
                return orbital_core_base::signature::type_at_path(
                    &types.config_struct(),
                    &binding.path,
                )
            }
            (OirBindingRoot::Local(name), Some(types)) => {
                return types
                    .locals
                    .get(name)
                    .and_then(|ty| orbital_core_base::signature::type_at_path(ty, &binding.path))
            }
            _ => {}
        }
        let whole = match binding.root {
            OirBindingRoot::Entity => "@entity",
            OirBindingRoot::Payload => "@payload",
            _ => return None,
        };
        // A consumer with the full declared types reads the whole record as what it is: the entity's declared fields
        // and the three system fields every row carries, or the payload's declared fields. One without them only
        // knows a record of unknown extent.
        if binding.path.is_empty() && self.types.is_none() {
            return Some(OirType::Row {
                entity: whole.to_string(),
            });
        }
        let root = match binding.root {
            OirBindingRoot::Entity => {
                let mut names: Vec<&String> = self.entity.keys().collect();
                names.sort();
                let mut fields: Vec<OirField> = names
                    .into_iter()
                    .map(|n| {
                        let meta = &self.entity[n];
                        let mut field = OirField::new(n.clone(), meta.shape.clone());
                        field.required = meta.required || meta.defaulted;
                        field
                    })
                    .collect();
                if self.types.is_some() {
                    for (system, ty) in [
                        ("id", OirType::String),
                        ("createdAt", OirType::DateTime),
                        ("updatedAt", OirType::DateTime),
                    ] {
                        if !fields.iter().any(|f| f.name == system) {
                            fields.push(OirField::new(system.to_string(), ty));
                        }
                    }
                }
                OirType::Struct {
                    additional: None,
                    fields: fields.into(),
                }
            }
            _ if self.types.is_some() => {
                self.types
                    .map(BindingTypes::payload_struct)
                    .unwrap_or(OirType::Struct {
                        additional: None,
                        fields: Default::default(),
                    })
            }
            _ => {
                // Only a payload field of a primitive kind has a type here: a struct-, list- or entity-typed one is
                // carried as a bare kind string, which says nothing of its shape.
                const PRIMITIVE_KINDS: [&str; 16] = [
                    "string",
                    "number",
                    "boolean",
                    "date",
                    "datetime",
                    "timestamp",
                    "instant",
                    "email",
                    "url",
                    "phone",
                    "uuid",
                    "image",
                    "money",
                    "bytes",
                    "int",
                    "float",
                ];
                let mut names: Vec<&String> = self
                    .payload
                    .iter()
                    .filter(|(_, kind)| {
                        PRIMITIVE_KINDS.contains(&kind.as_str())
                            || orbital_core_base::num_width::NumWidth::from_name(kind).is_some()
                    })
                    .map(|(n, _)| n)
                    .collect();
                names.sort();
                OirType::Struct {
                    additional: None,
                    fields: names
                        .into_iter()
                        .map(|n| {
                            OirField::new(
                                n.clone(),
                                orbital_core_base::type_compat::compat_kind_oir(&self.payload[n]),
                            )
                        })
                        .collect(),
                }
            }
        };
        orbital_core_base::signature::type_at_path(&root, &binding.path)
    }

    fn object_literals_are_exact(&self) -> bool {
        self.types.is_some()
    }

    fn may_be_absent(&self, binding: &orbital_core_base::ir::OirBinding) -> bool {
        use orbital_core_base::ir::{OirBinding, OirBindingRoot, OirType};
        let Some((head, rest)) = binding.path.split_first() else {
            return false;
        };
        let head_absent = match binding.root {
            OirBindingRoot::Entity => self
                .entity
                .get(head)
                .is_some_and(|meta| !meta.required && !meta.defaulted),
            OirBindingRoot::Payload => self
                .types
                .is_some_and(|types| types.optional_payload.contains(head)),
            OirBindingRoot::Config => self
                .types
                .and_then(|types| types.config.get(head))
                .is_some_and(OirType::is_optional),
            _ => return false,
        };
        if head_absent || rest.is_empty() {
            return head_absent;
        }
        let Some(mut ty) = TypeCtx::binding_type(
            self,
            &OirBinding {
                root: binding.root.clone(),
                path: vec![head.clone()],
            },
        ) else {
            return false;
        };
        for segment in rest {
            let mut hops = 0;
            while let OirType::TypeRef { name } | OirType::Reference { entity: name } = &ty {
                hops += 1;
                match TypeCtx::named_type(self, name).filter(|_| hops <= 16) {
                    Some(next) => ty = next,
                    None => break,
                }
            }
            if ty.is_optional() {
                return true;
            }
            let OirType::Struct { fields, .. } = &ty else {
                return false;
            };
            let Some(field) = fields.iter().find(|field| &field.name == segment) else {
                return false;
            };
            if field.default.is_none() && (!field.required || field.field_type.is_optional()) {
                return true;
            }
            let next = field.field_type.clone();
            ty = next;
        }
        false
    }

    fn delivery_payload(&self) -> Option<orbital_core_base::ir::OirType> {
        self.types.map(BindingTypes::payload_struct)
    }

    fn prev_delivery_payload(&self) -> Option<orbital_core_base::ir::OirType> {
        self.types.and_then(|t| t.prev_payload.clone())
    }

    fn entity_type(&self, name: &str) -> Option<orbital_core_base::ir::OirType> {
        use orbital_core_base::ir::{OirField, OirType};
        use orbital_core_base::schema::EntityRef;
        let schema = self.schema?;
        let declared = schema.orbitals.iter().find_map(|o| {
            std::iter::once(&o.entity)
                .chain(o.auxiliary_entities.iter().flatten())
                .find_map(|e| match e {
                    EntityRef::Inline(def) if def.name == name => Some(def.fields.as_slice()),
                    _ => None,
                })
        });
        // An entity or identity the program expects from its host is a declared type too: its promised shape.
        let promised = || {
            schema.orbitals.iter().find_map(|o| {
                o.expects
                    .iter()
                    .flatten()
                    .find_map(|expectation| match expectation {
                        orbital_core_base::schema::ExpectDeclaration::Entity {
                            name: n,
                            shape: Some(shape),
                            ..
                        } if n == name => Some(shape.as_slice()),
                        orbital_core_base::schema::ExpectDeclaration::Identity {
                            name: Some(n),
                            shape: Some(shape),
                            ..
                        } if n == name => Some(shape.as_slice()),
                        _ => None,
                    })
            })
        };
        let source = declared.or_else(promised)?;
        let mut fields: Vec<OirField> = source
            .iter()
            .filter_map(|f| {
                let mut field = OirField::new(
                    f.name.clone()?,
                    orbital_core_base::ir::types::field_shape(f)
                        .unwrap_or_else(|_| OirType::erased()),
                );
                field.required = f.required.unwrap_or(false) || f.default.is_some();
                Some(field)
            })
            .collect();
        for (system, ty) in [
            ("id", OirType::String),
            ("createdAt", OirType::DateTime),
            ("updatedAt", OirType::DateTime),
        ] {
            if !fields.iter().any(|f| f.name == system) {
                fields.push(OirField::new(system.to_string(), ty));
            }
        }
        Some(OirType::Struct {
            additional: None,
            fields: fields.into(),
        })
    }

    fn named_type(&self, name: &str) -> Option<orbital_core_base::ir::OirType> {
        declared_struct_type(self.schema?, name)
            .ok()
            .flatten()
    }

    fn declared_type(&self, name: &str) -> Option<bool> {
        let schema = self.schema?;
        Some(
            self.types
                .is_some_and(|types| types.type_params.contains(name))
                || schema
                    .types
                    .as_ref()
                    .is_some_and(|types| types.contains_key(name))
                || schema
                    .orbitals
                    .iter()
                    .any(|o| o.types.as_ref().is_some_and(|t| t.contains_key(name)))
                || orbital_core_base::language::program_types::program_type(name).is_some(),
        )
    }
}

/// The full declared types of the bindings a transition reads: its event's payload fields, the viewer, the trait's
/// config knobs.
#[derive(Debug, Clone)]
pub struct BindingTypes {
    pub payload: HashMap<String, orbital_core_base::ir::OirType>,
    pub user: orbital_core_base::ir::OirType,
    pub config: HashMap<String, orbital_core_base::ir::OirType>,
    /// The payload shared by every event the trait listens to, when they agree.
    pub prev_payload: Option<orbital_core_base::ir::OirType>,
    /// The payload fields of the delivery the declaration does not require: an emitter may omit them.
    pub optional_payload: std::collections::HashSet<String>,
    /// The locals an enclosing effect-level `let` binds, by name: an effect nested in its body reads them.
    pub locals: HashMap<String, orbital_core_base::ir::OirType>,
    /// The trait's type parameters (`(p : Entity)`): each names the type a call site binds, so it is a declared type.
    pub type_params: std::collections::HashSet<String>,
}

impl BindingTypes {
    /// Types every payload field the event does not require as `T?`, so each reader sees one declared type.
    pub fn type_optional_payload(&mut self) {
        for name in &self.optional_payload {
            if let Some(shape) = self.payload.get_mut(name) {
                if !matches!(shape, orbital_core_base::ir::OirType::Optional { .. }) {
                    *shape = orbital_core_base::ir::OirType::optional(shape.clone());
                }
            }
        }
    }

    pub fn record_of(
        fields: &HashMap<String, orbital_core_base::ir::OirType>,
    ) -> orbital_core_base::ir::OirType {
        let mut fields: Vec<orbital_core_base::ir::OirField> = fields
            .iter()
            .map(|(n, t)| orbital_core_base::ir::OirField::new(n.clone(), t.clone()))
            .collect();
        fields.sort_by(|a, b| a.name.cmp(&b.name));
        orbital_core_base::ir::OirType::Struct {
            additional: None,
            fields: fields.into(),
        }
    }

    pub fn payload_struct(&self) -> orbital_core_base::ir::OirType {
        Self::record_of(&self.payload)
    }

    pub fn config_struct(&self) -> orbital_core_base::ir::OirType {
        Self::record_of(&self.config)
    }
}


/// Per-field metadata the set-effect checks need: the field's declared type
/// (lowercase primitive string, for message text and the produced-shape
/// dialect) and its declared enum members (`values: [...]`, empty when the
/// field is not an enum — for the membership check). Both ride in one map so
/// the entity is walked once and the `validate_effect` signature stays a
/// single entity-field argument.
///
/// `field_type` is the FLAT `field_type_str` tag (`"array"`, `"relation"`,
/// …) — message text and the `== "relation"` / `== "union"` branches read
/// it. `shape` is the structural `OirType` (`orbital_core::field_shape`,
/// recursing into `items`) — every actual type-compat comparison reads it,
/// so an array element type compares structurally instead of by the erased
/// `"array"` tag.
pub struct EntityFieldMeta {
    pub field_type: String,
    pub shape: orbital_core_base::ir::OirType,
    pub required: bool,
    /// Whether the field declares a default, so a row never lacks it.
    pub defaulted: bool,
}

/// Build the `{ fieldName -> EntityFieldMeta }` map for an entity definition.
/// The type is the lowercase primitive string (matching `PayloadField.field_type`'s
/// vocabulary) so the two sides compare on the same alphabet. Fields without a
/// name (nested item/property carriers) are skipped.
pub fn entity_field_type_map(entity: &EntityDefinition) -> HashMap<String, EntityFieldMeta> {
    field_type_map(&entity.fields)
}

/// The same map over the fields an `expects entity` promises: the shape of a trait's linked entity no orbital declares.
pub fn field_type_map(
    fields: &[orbital_core_base::schema::FieldDefinition],
) -> HashMap<String, EntityFieldMeta> {
    fields
        .iter()
        .filter_map(|f| {
            let name = f.name.clone()?;
            let shape = orbital_core_base::ir::types::field_shape(f)
                .unwrap_or_else(|_| orbital_core_base::ir::OirType::erased());
            Some((
                name,
                EntityFieldMeta {
                    field_type: field_type_str(&f.field_type).to_string(),
                    shape,
                    required: f.required.unwrap_or(false),
                    defaulted: f.default.is_some(),
                },
            ))
        })
        .collect()
}

/// Map a `FieldType` to the lowercase primitive string used by
/// `PayloadField.field_type`. Mirrors the `#[serde(rename_all = "lowercase")]`
/// representation on `FieldType` — exhaustive, no fallthrough.
pub fn field_type_str(ft: &FieldType) -> std::borrow::Cow<'static, str> {
    match ft {
        FieldType::String => "string".into(),
        FieldType::Number => "number".into(),
        FieldType::Int => "int".into(),
        FieldType::Sized(width) => width.name().into(),
        FieldType::Boolean => "boolean".into(),
        FieldType::Date => "date".into(),
        FieldType::Datetime => "datetime".into(),
        FieldType::Timestamp => "timestamp".into(),
        FieldType::Instant => "instant".into(),
        FieldType::Email => "email".into(),
        FieldType::Url => "url".into(),
        FieldType::Phone => "phone".into(),
        FieldType::Uuid => "uuid".into(),
        FieldType::Image => "image".into(),
        FieldType::Money => "money".into(),
        FieldType::File => "file".into(),
        FieldType::Bytes => "bytes".into(),
        FieldType::CallKey => "callkey".into(),
        FieldType::MessageKey => "messagekey".into(),
        FieldType::Array | FieldType::Tuple => "array".into(),
        FieldType::Object => "object".into(),
        FieldType::Enum => "enum".into(),
        FieldType::Relation => "relation".into(),
        FieldType::Trait => "trait".into(),
        FieldType::Orbital => "orbital".into(),
        FieldType::Behavior => "behavior".into(),
        FieldType::Slot => "slot".into(),
        FieldType::Pattern => "pattern".into(),
        FieldType::Node => "node".into(),
        FieldType::Event => "event".into(),
        FieldType::EventAddress => "EventAddress".into(),
        FieldType::Field => "field".into(),
        FieldType::SExpr => "SExpr".into(),
        FieldType::Union => "union".into(),
        FieldType::TypeVar(v) => format!("${}", v.0).into(),
    }
}
