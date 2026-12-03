//! A row from outside the kernel is checked once, where it arrives, against its entity's declared fields (G-CROSS-335):
//! from then on its values are trusted.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::resumable::{IoAnswer, IoRequest};
use super::row_query::RowWriteOutcome;
use super::RuntimeKernel;
use orbital_core_base::ir::types::{
    declared_alias_shape, field_shape, DeclaredShape, OirField, OirType, ShapeError,
};
use orbital_core_base::schema::types::{EntityDefinition, OrbitalSchema};
use orbital_core_base::sync::RwLock;
use orbital_core_base::value::Value;
use std::collections::HashMap;
use orbital_core_eval::evaluator::operators::arg_types::misfit_of_shape;
use std::sync::Arc;

/// An entity's row as a record of its declared fields, as the intake checks it (EXEC-EVAL-10): a present value must fit
/// its field's kind, an absent field passes and null passes only at a nullable one (a trait's working row is unsaved, so `required` is not enforced).
pub(super) fn entity_struct(entity: &EntityDefinition) -> Result<OirType, ShapeError> {
    let mut fields = Vec::new();
    for field in &entity.fields {
        let Some(name) = field.name.as_ref() else { continue };
        let mut declared = OirField::new(name.clone(), field_shape(field).map_err(|e| e.within(name.clone()))?);
        declared.required = false;
        fields.push(declared);
    }
    Ok(OirType::Struct {
        fields: fields.into(),
        additional: None,
    })
}

fn no_shape_misfit(entity_type: &str, error: &ShapeError) -> String {
    format!("store row {entity_type} cannot be checked: {entity_type} has {error}")
}

/// The writes made unchecked because their entity's declaration has no checkable shape: counted (the kernel's
/// `rowChecksSkippedNoShape` table) and warned of once per entity, naming the field.
#[derive(Default)]
pub(super) struct UncheckedWrites {
    count: core::sync::atomic::AtomicUsize,
    warned: orbital_core_base::sync::Mutex<std::collections::HashSet<String>>,
}

impl UncheckedWrites {
    fn note(&self, entity_type: &str, error: &ShapeError) {
        self.count.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if self.warned.lock().insert(entity_type.to_string()) {
            tracing::warn!(
                entity_type,
                field = %error.path.join("."),
                error = %error,
                "persist: the declaration has no checkable shape, so its writes are not checked and its rows cannot be read"
            );
        }
    }

    pub(super) fn count(&self) -> usize {
        self.count.load(core::sync::atomic::Ordering::Relaxed)
    }
}

/// Each entity's declared row shape, built on its first row check and dropped on every registration.
pub(crate) type RowShapes = RwLock<HashMap<String, Option<Arc<DeclaredShape>>>>;
pub(crate) type EntityDefinitions = RwLock<Arc<HashMap<String, Arc<EntityDefinition>>>>;
pub(crate) type Schemas = RwLock<Arc<HashMap<String, Arc<OrbitalSchema>>>>;

/// The one row check, over the registry's tables: a row read from a store and a row about to be written to one are
/// checked by the same declaration (EXEC-EVAL-10).
pub(crate) struct RowCheck<'a> {
    pub(crate) shapes: &'a RowShapes,
    pub(crate) definitions: &'a EntityDefinitions,
    pub(crate) schemas: &'a Schemas,
}

impl RowCheck<'_> {
    /// The declared shape of a row of `entity_type`, closed over the entities and program types it names; `None` for
    /// an entity no registered program declares.
    pub(super) fn shape(&self, entity_type: &str) -> Result<Option<Arc<DeclaredShape>>, ShapeError> {
        if let Some(shape) = self.shapes.read().get(entity_type) {
            return Ok(shape.clone());
        }
        let shape = self.build(entity_type)?.map(Arc::new);
        self.shapes.write().insert(entity_type.to_string(), shape.clone());
        Ok(shape)
    }

    /// Why `row` (the row `id` names) does not fit `entity_type`'s declaration, when it does not.
    pub(super) fn misfit(&self, entity_type: &str, id: &str, row: &Value) -> Option<String> {
        match self.shape(entity_type) {
            Ok(Some(shape)) => row_misfit_against(entity_type, id, &shape, row),
            Ok(None) => None,
            Err(error) => Some(no_shape_misfit(entity_type, &error)),
        }
    }

    /// [`Self::misfit`] for a row about to be written. A declaration with no checkable shape (a field `orb validate`
    /// refuses as a generic type, reaching the kernel only in an unvalidated JSON program) is written unchecked, counted
    /// in `unchecked`; its rows are still refused where they are read.
    pub(super) fn outgoing_misfit(&self, entity_type: &str, id: &str, row: &Value, unchecked: &UncheckedWrites) -> Option<String> {
        match self.shape(entity_type) {
            Ok(Some(shape)) => row_misfit_against(entity_type, id, &shape, row),
            Ok(None) => None,
            Err(error) => {
                unchecked.note(entity_type, &error);
                None
            }
        }
    }

    fn build(&self, entity_type: &str) -> Result<Option<DeclaredShape>, ShapeError> {
        let definitions = self.definitions.read();
        let Some(definition) = definitions.get(entity_type) else { return Ok(None) };
        let row = entity_struct(definition)?;
        let schemas = self.schemas.read();
        DeclaredShape::with_resolver(
            Some(entity_type.to_string()),
            row,
            |name| {
                if let Some(entity) = definitions.get(name) {
                    return entity_struct(entity).map(Some);
                }
                schemas
                    .values()
                    .find_map(|program| {
                        program
                            .types
                            .iter()
                            .chain(
                                program
                                    .orbitals
                                    .iter()
                                    .filter_map(|orbital| orbital.types.as_ref()),
                            )
                            .find_map(|aliases| aliases.get(name))
                            .map(|members| declared_alias_shape(members))
                    })
                    .transpose()
            },
        )
        .map(Some)
    }
}

impl RuntimeKernel {
    fn row_check(&self) -> RowCheck<'_> {
        RowCheck {
            shapes: &self.registry.row_shapes,
            definitions: &self.registry.entity_definitions,
            schemas: &self.registry.schemas,
        }
    }

    fn row_misfit(&self, entity_type: &str, row: &Value) -> Option<String> {
        self.row_check().misfit(entity_type, row_id(row), row)
    }

    /// Why one of `rows` does not fit `entity_type`'s declaration, when one does not.
    pub(crate) fn rows_misfit<'a>(
        &self,
        entity_type: &str,
        rows: impl IntoIterator<Item = &'a Value>,
    ) -> Option<String> {
        rows.into_iter().find_map(|row| self.row_misfit(entity_type, row))
    }

    /// [`Self::rows_misfit`] for rows a store creates: one without an `id` gets the id the store assigns, so its
    /// absence is not a misfit.
    pub(crate) fn created_rows_misfit(&self, entity_type: &str, rows: &[Value]) -> Option<String> {
        let created: Vec<std::borrow::Cow<'_, Value>> = rows
            .iter()
            .map(|row| match row {
                Value::Object(fields) if !fields.contains_key("id") => {
                    let mut fields = fields.clone();
                    fields.insert("id".into(), Value::string(String::new()));
                    std::borrow::Cow::Owned(Value::Object(fields))
                }
                _ => std::borrow::Cow::Borrowed(row),
            })
            .collect();
        self.rows_misfit(entity_type, created.iter().map(|row| row.as_ref()))
    }

    /// `answer` to `request`, with a row that does not fit its entity's declaration turned into the store failure
    /// the asking effect answers.
    pub(crate) fn checked_answer(&self, request: &IoRequest, answer: IoAnswer) -> IoAnswer {
        self.row_check().checked_answer(request, answer)
    }
}

impl RowCheck<'_> {
    /// `answer` to `request`, with a row that does not fit its entity's declaration turned into the store failure
    /// the asking effect answers.
    pub(crate) fn checked_answer(&self, request: &IoRequest, answer: IoAnswer) -> IoAnswer {
        let entity_type = match request {
            IoRequest::ReadRow { entity_type, .. }
            | IoRequest::ListRows { entity_type, .. }
            | IoRequest::QueryRows { entity_type, .. }
            | IoRequest::CreateRow { entity_type, .. }
            | IoRequest::WriteRow { entity_type, .. } => Some(entity_type.as_str()),
            _ => None,
        };
        match answer {
            IoAnswer::Row(Ok(row)) => {
                let misfit = entity_type.and_then(|entity_type| self.misfit(entity_type, row_id(&row), &row));
                IoAnswer::Row(misfit.map_or(Ok(row), Err))
            }
            IoAnswer::Rows(Ok(rows)) => {
                let misfit = entity_type
                    .and_then(|entity_type| rows.iter().find_map(|row| self.misfit(entity_type, row_id(row), row)));
                IoAnswer::Rows(misfit.map_or(Ok(rows), Err))
            }
            IoAnswer::Page(Ok(page)) => {
                let misfit = entity_type
                    .and_then(|entity_type| page.rows.iter().find_map(|row| self.misfit(entity_type, row_id(row), row)));
                IoAnswer::Page(misfit.map_or(Ok(page), Err))
            }
            IoAnswer::Wrote(Ok(outcomes)) => {
                let misfit = match request {
                    IoRequest::WriteRows { batch } => {
                        batch.ops.iter().zip(&outcomes).find_map(|(op, outcome)| {
                            let entity_type = op.entity_type();
                            let row = match outcome {
                                RowWriteOutcome::Created { row }
                                | RowWriteOutcome::Updated { row, .. } => row,
                                _ => return None,
                            };
                            self.misfit(entity_type, row_id(row), row)
                        })
                    }
                    _ => None,
                };
                IoAnswer::Wrote(misfit.map_or(Ok(outcomes), Err))
            }
            other => other,
        }
    }
}

/// The `id` a row names, `""` when it names none.
pub(super) fn row_id(row: &Value) -> &str {
    row.get_path("id").and_then(Value::as_str).unwrap_or("")
}

fn row_misfit_against(entity_type: &str, id: &str, shape: &DeclaredShape, row: &Value) -> Option<String> {
    if row.is_null() {
        return None;
    }
    let (path, actual) = misfit_of_shape(row, shape)?;
    Some(format!(
        "store row {entity_type} {id:?} does not fit its declaration: {entity_type}{path} is {actual}"
    ))
}

#[cfg(test)]
mod shape_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;

    fn entity(fields: serde_json::Value) -> EntityDefinition {
        from_json_value(&(serde_json::json!({ "name": "Note", "fields": fields }))).unwrap()
    }

    #[test]
    fn an_entity_field_with_no_shape_is_a_typed_error_naming_it() {
        let shapeless = entity(serde_json::json!([
            { "name": "id", "type": "string" },
            { "name": "meta", "type": "object" }
        ]));
        let error = entity_struct(&shapeless).unwrap_err();
        assert_eq!(error.path, vec!["meta".to_string()]);
        assert!(no_shape_misfit("Note", &error).contains("Note has no declared shape at `meta`"), "{error}");
        let shaped = entity(serde_json::json!([
            { "name": "id", "type": "string" },
            { "name": "meta", "type": "object", "properties": { "tag": { "type": "string" } } }
        ]));
        assert!(entity_struct(&shaped).is_ok(), "control: a declared record has a shape");
    }

    #[test]
    fn a_width_field_refuses_a_row_outside_its_range() {
        let pixel = entity(serde_json::json!([{ "name": "id", "type": "string" }, { "name": "r", "type": "u8" }]));
        let shape = DeclaredShape { version: None, name: None, ty: entity_struct(&pixel).unwrap(), named: Default::default() };
        let row = |r: i64| Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::string("p".to_string())), ("r".into(), Value::Int(r))]));
        assert!(row_misfit_against("Pixel", "p", &shape, &row(200)).is_none());
        let misfit = row_misfit_against("Pixel", "p", &shape, &row(300)).expect("300 is no u8");
        assert!(misfit.contains("Pixel.r"), "{misfit}");
        assert!(row_misfit_against("Pixel", "p", &shape, &row(-1)).is_some(), "control: a negative is no u8");
    }
}

impl super::RuntimeKernel {
    /// Let the host answer the asks its steps make at the ask point until the guard drops: `answer` gives the answer to
    /// an ask, or `None` for one it cannot answer at once, which stops the step as an ask no one answers does. An
    /// answered ask is journaled and the step goes on, so it is evaluated once. Only rows, `os`, the clock, randomness,
    /// secrets and plain service calls are given to it, and never a keyed `call-service` (EXEC-QUEUE-8). Hold the guard
    /// across the start of a dispatch and its drive so the first step is answered too. Every answer passes the same row check a resumed
    /// reply passes.
    pub fn answer_now(&self, answer: Arc<crate::resumable::NowFn>) -> crate::resumable::AnswerNow<'_> {
        let shapes = Arc::clone(&self.registry.row_shapes);
        let definitions = Arc::clone(&self.registry.entity_definitions);
        let schemas = Arc::clone(&self.registry.schemas);
        let checked: Arc<crate::resumable::NowFn> = Arc::new(move |request: &crate::resumable::IoRequest| {
            let check = RowCheck { shapes: &shapes, definitions: &definitions, schemas: &schemas };
            answer(request).map(|answer| check.checked_answer(request, answer))
        });
        self.io.answer_now(checked)
    }

    /// Let the kernel answer the asks its steps make at the ask point until the guard drops, with what it answers a
    /// dispatch no host drives: its own source, service, substrate and `os` answerer. It gives what the host may give
    /// ([`Self::answer_now`]) and passes every answer through the same row check.
    pub(crate) fn answer_kernel_now(&self) -> crate::resumable::AnswerNow<'_> {
        self.io.answer_kernel(super::resumable::KernelRowChecks {
            shapes: Arc::clone(&self.registry.row_shapes),
            definitions: Arc::clone(&self.registry.entity_definitions),
            schemas: Arc::clone(&self.registry.schemas),
        })
    }

    /// Hold the rows of `[runtime]` entities in the kernel's own memory, never a host ask: what a host that answers this
    /// kernel's I/O through a completion sink serves, whichever order its schema was registered in.
    pub fn serve_runtime_rows(&self) {
        self.io.serve_runtime_rows(true);
    }

    /// A row read through the port as one resumable step: the ask is answered by the installed answerer, if any.
    #[cfg(test)]
    pub(crate) fn step_find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
        use crate::entity_source::EntitySource;
        self.io.run_step(Vec::new(), |io| io.find(entity_type, id)).0
    }
}
