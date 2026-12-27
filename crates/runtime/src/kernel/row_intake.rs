//! A row from outside the kernel is checked once, where it arrives, against its entity's declared fields (G-CROSS-335):
//! from then on its values are trusted.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::resumable::{IoAnswer, IoRequest};
use super::row_query::RowWriteOutcome;
use super::RuntimeKernel;
use orbital_core_base::ir::types::{declared_alias_shape, entity_row_type, DeclaredShape, OirType, ShapeError};
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::operators::arg_types::{field_misfits_of_shape, misfit_of_declared, misfit_of_shape};
use orbital_core_eval::evaluator::{parse_iso, IsoShape};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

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

/// The one row check, over one registered program: a row read from a store and a row about to be written to one are
/// checked by the same declaration (EXEC-EVAL-10). The program's row shapes are built on first check and dropped with it.
pub(crate) struct RowCheck<'a> {
    pub(crate) program: &'a super::program_snapshot::ProgramSnapshot,
}

impl RowCheck<'_> {
    /// The declared shape of a row of `entity_type`, closed over the entities and program types it names; `None` for
    /// an entity no registered program declares.
    pub(super) fn shape(&self, entity_type: &str) -> Result<Option<Arc<DeclaredShape>>, ShapeError> {
        let slot = self.program.facts.row_shapes.get(entity_type);
        if let Some(shape) = slot.and_then(|slot| slot.get()) {
            return Ok(shape.clone());
        }
        let shape = self.build(entity_type)?.map(Arc::new);
        Ok(match slot {
            Some(slot) => slot.get_or_init(|| shape).clone(),
            None => shape,
        })
    }

    /// `row` with its declared instants in the rendered form ([`canonical_instants`]), when that changes it.
    pub(super) fn canonical_row(&self, entity_type: &str, row: &Value) -> Option<Value> {
        if !self.whole_row(entity_type).is_some_and(|whole| whole.instants) || !holds_uncanonical_instant(row) {
            return None;
        }
        let shape = self.shape(entity_type).ok().flatten()?;
        canonical_instants_at(row, &shape.ty, &shape.named)
    }

    /// Why `row` (the row `id` names) does not fit `entity_type`'s declaration, when it does not.
    pub(super) fn misfit(&self, entity_type: &str, id: &str, row: &Value) -> Option<String> {
        match self.shape(entity_type) {
            Ok(Some(shape)) => row_misfit_against(entity_type, id, &shape, row),
            Ok(None) => None,
            Err(error) => Some(no_shape_misfit(entity_type, &error)),
        }
    }

    /// `(field, reason)` for every declared field of `row` that does not fit, so a whole-table check can count each.
    pub(super) fn field_misfits(&self, entity_type: &str, id: &str, row: &Value) -> Vec<(String, String)> {
        match self.shape(entity_type) {
            Ok(Some(shape)) if !row.is_null() => field_misfits_of_shape(row, &shape)
                .into_iter()
                .map(|(field, misfit)| (field, misfit_text(entity_type, id, &misfit.path, misfit.actual)))
                .collect(),
            Ok(_) => Vec::new(),
            Err(error) => vec![(String::new(), no_shape_misfit(entity_type, &error))],
        }
    }

    /// [`Self::misfit`] for a row about to be written. A declaration with no checkable shape (a field `orb validate`
    /// refuses as a generic type, reaching the kernel only in an unvalidated JSON program) is written unchecked, counted
    /// in `unchecked`; its rows are still refused where they are read.
    pub(super) fn outgoing_misfit(&self, entity_type: &str, id: &str, row: &Value, unchecked: &UncheckedWrites) -> Option<String> {
        if let Some(field) = self.empty_reference(entity_type, row) {
            return Some(format!("store row {entity_type} {id:?} does not fit its declaration: {entity_type}.{field} is an empty id, a relation holds an id or null"));
        }
        match self.shape(entity_type) {
            Ok(Some(shape)) => row_misfit_against(entity_type, id, &shape, row),
            Ok(None) => None,
            Err(error) => {
                unchecked.note(entity_type, &error);
                None
            }
        }
    }

    /// A to-one relation field of `entity_type` that `row` sets to the empty text: a reference is an id or null.
    fn empty_reference(&self, entity_type: &str, row: &Value) -> Option<String> {
        let definition = self.program.entity_definitions.get(entity_type)?;
        definition.fields.iter().find_map(|field| {
            let name = field.name.as_ref()?;
            let to_one = field.intrinsic != Some(true) && field.relation.as_ref().is_some_and(|r| !r.is_to_many());
            (to_one && matches!(row.get_path(name).as_deref(), Some(Value::String(text)) if text.is_empty())).then(|| name.clone())
        })
    }

    fn build(&self, entity_type: &str) -> Result<Option<DeclaredShape>, ShapeError> {
        let definitions = &self.program.entity_definitions;
        let Some(definition) = definitions.get(entity_type) else { return Ok(None) };
        let row = entity_row_type(definition)?;
        let schemas = &self.program.schemas;
        DeclaredShape::with_resolver(
            Some(entity_type.to_string()),
            row,
            |name| {
                if let Some(entity) = definitions.get(name) {
                    return entity_row_type(entity).map(Some);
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
    fn row_misfit(&self, entity_type: &str, row: &Value) -> Option<String> {
        RowCheck { program: &self.program() }.misfit(entity_type, row_id(row), row)
    }

    /// [`RowCheck::field_misfits`] over the registered program.
    pub(crate) fn row_field_misfits(&self, entity_type: &str, row: &Value) -> Vec<(String, String)> {
        RowCheck { program: &self.program() }.field_misfits(entity_type, row_id(row), row)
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
        RowCheck { program: &self.program() }.checked_answer(request, answer)
    }
}

impl RowCheck<'_> {
    /// `answer` to `request`, with a row that does not fit its entity's declaration turned into the store failure
    /// the asking effect answers.
    pub(crate) fn checked_answer(&self, request: &IoRequest, answer: IoAnswer) -> IoAnswer {
        if matches!(request, IoRequest::ListRows { limit: Some(_), .. }) {
            return answer;
        }
        let entity_type = match request {
            IoRequest::ReadRow { entity_type, .. }
            | IoRequest::ListRows { entity_type, .. }
            | IoRequest::QueryRows { entity_type, .. }
            | IoRequest::CreateRow { entity_type, .. }
            | IoRequest::WriteRow { entity_type, .. } => Some(entity_type.as_str()),
            _ => None,
        };
        match answer {
            IoAnswer::Row(Ok(mut row)) => match entity_type {
                Some(entity_type) => {
                    let whole = self.whole_row(entity_type);
                    IoAnswer::Row(self.intake(entity_type, whole.as_deref(), &mut row, |row| row).map(|()| row))
                }
                None => IoAnswer::Row(Ok(row)),
            },
            IoAnswer::Rows(Ok(mut rows)) => {
                if let Some(entity_type) = entity_type {
                    let whole = self.whole_row(entity_type);
                    for row in &mut rows {
                        if let Err(misfit) = self.intake(entity_type, whole.as_deref(), row, Arc::make_mut) {
                            return IoAnswer::Rows(Err(misfit));
                        }
                    }
                }
                IoAnswer::Rows(Ok(rows))
            }
            IoAnswer::Page(Ok(mut page)) => {
                if let Some(entity_type) = entity_type {
                    let whole = self.whole_row(entity_type);
                    for row in &mut page.rows {
                        if let Err(misfit) = self.intake(entity_type, whole.as_deref(), row, |row| row) {
                            return IoAnswer::Page(Err(misfit));
                        }
                    }
                }
                IoAnswer::Page(Ok(page))
            }
            IoAnswer::Wrote(Ok(outcomes)) => {
                let misfit = match request {
                    IoRequest::WriteRows { batch, .. } => {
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

fn unset(fields: &orbital_core_base::value::ValueMap, name: &str, non_null: bool) -> bool {
    match fields.get(name) {
        None => true,
        Some(Value::Null) => non_null,
        Some(_) => false,
    }
}

/// What makes a stored row of one entity whole (EXEC-EVAL-10, G-CROSS-724): the declared defaults of its stored
/// fields and the fields a create must carry ([`orbital_core_base::schema::types::EntityDefinition::required_create_field_names`]).
pub(crate) struct WholeRow {
    defaults: Vec<(String, Value, bool)>,
    required: Vec<String>,
    /// Whether the declared shape has an instant position: only such a row can be rewritten.
    instants: bool,
}

impl WholeRow {
    /// Whether `row` has an unset defaulted field; an error when it lacks a required field.
    fn fills(&self, entity_type: &str, row: &Value) -> Result<bool, String> {
        let Value::Object(fields) = row else { return Ok(false) };
        if let Some(name) = self.required.iter().find(|name| !fields.contains_key(name.as_str())) {
            return Err(format!(
                "store row {entity_type} {:?} does not fit its declaration: {entity_type}.{name} is absent and declares no default",
                row_id(row)
            ));
        }
        Ok(self.defaults.iter().any(|(name, _, non_null)| unset(fields, name, *non_null)))
    }

    /// Fill `row`'s unset defaulted fields in place.
    fn fill(&self, row: &mut Value) {
        let Some(fields) = row.as_object_mut() else { return };
        for (name, default, non_null) in &self.defaults {
            if unset(fields, name, *non_null) {
                fields.insert(name.as_str().into(), default.clone());
            }
        }
    }
}

impl RowCheck<'_> {
    /// Take one stored row in: its required fields checked, its unset defaults filled and its instants made canonical in
    /// place (`own` reaches the row to change, only when it changes), then checked against its declaration.
    fn intake<R>(&self, entity_type: &str, whole: Option<&WholeRow>, row: &mut R, own: impl Fn(&mut R) -> &mut Value) -> Result<(), String>
    where
        R: std::borrow::Borrow<Value>,
    {
        let fills = match whole {
            Some(whole) => whole.fills(entity_type, row.borrow())?,
            None => false,
        };
        if fills {
            if let Some(whole) = whole {
                whole.fill(own(row));
            }
        }
        if let Some(canonical) = self.canonical_row(entity_type, row.borrow()) {
            *own(row) = canonical;
        }
        let row = row.borrow();
        self.misfit(entity_type, row_id(row), row).map_or(Ok(()), Err)
    }

    /// Read once per entity and program: a row read on every step must not convert the declared defaults again
    /// (G-ORBITAL-CORE-376). A default the program already holds (`entity_defaults`) is that allocation.
    fn whole_row(&self, entity_type: &str) -> Option<Arc<WholeRow>> {
        let build = || self.build_whole_row(entity_type).map(Arc::new);
        match self.program.facts.whole_rows.get(entity_type) {
            Some(slot) => slot.get_or_init(build).clone(),
            None => build(),
        }
    }

    fn build_whole_row(&self, entity_type: &str) -> Option<WholeRow> {
        let definitions = &self.program.entity_definitions;
        let definition = definitions.get(entity_type)?;
        let held = self.program.entity_defaults.get(entity_type);
        let defaults: Vec<(String, Value, bool)> = definition
            .fields
            .iter()
            .filter(|f| f.intrinsic != Some(true) && f.derived.is_none())
            .filter_map(|f| {
                let name = f.name.clone()?;
                let default = match held.and_then(|held| held.get(&name)) {
                    Some(value) => value.clone(),
                    None => super::field_default(f)?,
                };
                Some((name, default, f.nullable != Some(true)))
            })
            .collect();
        let required = definition.required_create_field_names();
        let instants = self.shape(entity_type).ok().flatten().is_some_and(|shape| holds_instant_position(&shape.ty, &shape.named, &mut BTreeSet::new()));
        (instants || !defaults.is_empty() || !required.is_empty()).then_some(WholeRow { defaults, required, instants })
    }
}

/// `value` with every `datetime`/`instant` position of `ty` in the kernel's rendered UTC form, or `None` when nothing
/// changes: text compares as instants only when both sides are spelled alike. Text that is no instant is left for the
/// type check to refuse.
pub(crate) fn canonical_instants(value: &Value, ty: &OirType, named: &BTreeMap<String, OirType>) -> Option<Value> {
    if !holds_uncanonical_instant(value) {
        return None;
    }
    canonical_instants_at(value, ty, named)
}

/// Whether some text in `value` reads as an instant not already in the rendered form: only such text changes.
pub(crate) fn holds_uncanonical_instant(value: &Value) -> bool {
    match value {
        Value::String(text) => parse_iso(text).is_some_and(|(ms, shape)| shape == IsoShape::DateTime && !crate::mock_random::renders_as_iso(ms as f64, text)),
        Value::Array(items) => items.as_boxed().unwrap_or(&[]).iter().any(holds_uncanonical_instant),
        Value::Object(fields) => fields.values().any(holds_uncanonical_instant),
        _ => false,
    }
}

/// Whether [`canonical_instants_at`] can reach a `datetime`/`instant` position of `ty`.
pub(crate) fn holds_instant_position<'a>(ty: &'a OirType, named: &'a BTreeMap<String, OirType>, seen: &mut BTreeSet<&'a str>) -> bool {
    let mut at = |ty: &'a OirType| holds_instant_position(ty, named, seen);
    match ty {
        OirType::DateTime | OirType::Instant => true,
        OirType::TypeRef { name } | OirType::Reference { entity: name } => {
            seen.insert(name.as_str()) && named.get(name.as_str()).is_some_and(|target| holds_instant_position(target, named, seen))
        }
        OirType::Optional { inner } | OirType::Array { inner } | OirType::Map { value: inner, .. } => at(inner),
        OirType::Tuple { items } => items.iter().any(at),
        OirType::Struct { fields, additional } => fields.iter().any(|field| at(&field.field_type)) || additional.as_deref().is_some_and(at),
        OirType::Union { variants } => variants.iter().any(|variant| at(&variant.field_type)),
        _ => false,
    }
}

fn canonical_instants_at(value: &Value, ty: &OirType, named: &BTreeMap<String, OirType>) -> Option<Value> {
    let mut ty = ty;
    for _ in 0..=named.len() {
        match ty {
            OirType::TypeRef { name } | OirType::Reference { entity: name } => ty = named.get(name)?,
            _ => break,
        }
    }
    let at = |item: &Value, ty: &OirType| canonical_instants_at(item, ty, named);
    match (ty, value) {
        (OirType::DateTime | OirType::Instant, Value::String(text)) => {
            let (ms, shape) = parse_iso(text)?;
            let changes = shape == IsoShape::DateTime && !crate::mock_random::renders_as_iso(ms as f64, text);
            changes.then(|| Value::string(crate::mock_random::iso_from_ms(ms as f64)))
        }
        (OirType::Optional { inner }, _) => at(value, inner),
        (OirType::Array { inner }, Value::Array(items)) => {
            let items = items.as_boxed()?;
            canonical_items(items, items.iter().map(|item| at(item, inner)))
        }
        (OirType::Tuple { items: slots }, Value::Array(items)) => {
            let items = items.as_boxed()?;
            canonical_items(items, items.iter().zip(slots).map(|(item, slot)| at(item, slot)))
        }
        (OirType::Map { value: inner, .. }, Value::Object(fields)) => {
            let mut changed = None;
            for (key, item) in fields.iter() {
                if let Some(item) = at(item, inner) {
                    changed.get_or_insert_with(|| fields.clone()).insert(key.clone(), item);
                }
            }
            changed.map(Value::Object)
        }
        (OirType::Struct { fields: declared, additional }, Value::Object(fields)) => {
            let mut changed = None;
            for (key, item) in fields.iter() {
                let ty = declared
                    .iter()
                    .find(|field| field.name.as_str() == key.as_str())
                    .map(|field| &field.field_type)
                    .or(additional.as_deref());
                if let Some(item) = ty.and_then(|ty| at(item, ty)) {
                    changed.get_or_insert_with(|| fields.clone()).insert(key.clone(), item);
                }
            }
            changed.map(Value::Object)
        }
        (OirType::Union { variants }, _) => {
            let mut fitting = variants.iter().filter(|v| misfit_of_declared(value, &v.field_type, named).is_none());
            match (fitting.next(), fitting.next()) {
                (Some(only), None) => at(value, &only.field_type),
                _ => None,
            }
        }
        _ => None,
    }
}

fn canonical_items(items: &[Value], canonical: impl Iterator<Item = Option<Value>>) -> Option<Value> {
    let mut changed: Option<Vec<Value>> = None;
    for (index, item) in canonical.enumerate() {
        if let Some(item) = item {
            changed.get_or_insert_with(|| items.to_vec())[index] = item;
        }
    }
    changed.map(Value::array)
}

/// The `id` a row names, `""` when it names none.
pub(super) fn row_id(row: &Value) -> &str {
    match row.get_path("id") {
        Some(std::borrow::Cow::Borrowed(id)) => id.as_str().unwrap_or(""),
        _ => "",
    }
}

fn row_misfit_against(entity_type: &str, id: &str, shape: &DeclaredShape, row: &Value) -> Option<String> {
    if row.is_null() {
        return None;
    }
    let (path, actual) = misfit_of_shape(row, shape)?;
    Some(misfit_text(entity_type, id, &path, actual))
}

fn misfit_text(entity_type: &str, id: &str, path: &str, actual: &str) -> String {
    format!("store row {entity_type} {id:?} does not fit its declaration: {entity_type}{path} is {actual}")
}

#[cfg(test)]
mod shape_tests {
    use super::*;
    use orbital_core_base::schema::types::EntityDefinition;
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
        let error = entity_row_type(&shapeless).unwrap_err();
        assert_eq!(error.path, vec!["meta".to_string()]);
        assert!(no_shape_misfit("Note", &error).contains("Note has no declared shape at `meta`"), "{error}");
        let shaped = entity(serde_json::json!([
            { "name": "id", "type": "string" },
            { "name": "meta", "type": "object", "properties": { "tag": { "type": "string" } } }
        ]));
        assert!(entity_row_type(&shaped).is_ok(), "control: a declared record has a shape");
    }

    #[test]
    fn an_instant_in_another_spelling_is_rewritten_at_its_declared_position_only() {
        let ty = OirType::Array { inner: Box::new(OirType::DateTime) };
        let text = |s: &str| Value::string(s.to_string());
        let offset = Value::array(vec![text("2026-01-01T01:00:00+01:00")]);
        let rendered = Value::array(vec![text(&crate::mock_random::iso_from_ms(1_767_225_600_000.0))]);
        assert_eq!(canonical_instants(&offset, &ty, &Default::default()), Some(rendered.clone()));
        assert_eq!(canonical_instants(&rendered, &ty, &Default::default()), None, "control: already rendered");
        assert_eq!(canonical_instants(&offset, &OirType::Number, &Default::default()), None, "control: not declared an instant");
    }

    #[test]
    fn a_shape_with_no_instant_position_is_skipped_and_the_walk_it_skips_changes_nothing() {
        let holds = |ty: &OirType, named: &BTreeMap<String, OirType>| holds_instant_position(ty, named, &mut BTreeSet::new());
        let row = Value::array(vec![Value::string("2026-01-01T01:00:00+01:00".to_string())]);
        let text = OirType::Array { inner: Box::new(OirType::String) };
        assert!(!holds(&text, &Default::default()));
        assert_eq!(canonical_instants(&row, &text, &Default::default()), None);
        let named = BTreeMap::from([
            ("Node".to_string(), OirType::Array { inner: Box::new(OirType::TypeRef { name: "Node".into() }) }),
            ("At".to_string(), OirType::DateTime),
        ]);
        assert!(!holds(&OirType::TypeRef { name: "Node".into() }, &named), "edge: a recursive type ends");
        let through = OirType::Array { inner: Box::new(OirType::TypeRef { name: "At".into() }) };
        assert!(holds(&through, &named), "control: an instant behind a named type");
        assert!(canonical_instants(&row, &through, &named).is_some());
    }

    #[test]
    fn a_width_field_refuses_a_row_outside_its_range() {
        let pixel = entity(serde_json::json!([{ "name": "id", "type": "string" }, { "name": "r", "type": "u8" }]));
        let shape = DeclaredShape { version: None, name: None, ty: entity_row_type(&pixel).unwrap(), named: Default::default() };
        let row = |r: i64| Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::string("p".to_string())), ("r".into(), Value::Int(r))]));
        assert!(row_misfit_against("Pixel", "p", &shape, &row(200)).is_none());
        let misfit = row_misfit_against("Pixel", "p", &shape, &row(300)).expect("300 is no u8");
        assert!(misfit.contains("Pixel.r"), "{misfit}");
        assert!(row_misfit_against("Pixel", "p", &shape, &row(-1)).is_some(), "control: a negative is no u8");
    }
}

impl super::RuntimeKernel {
    /// [`crate::kernel::Turn::answer_now`] for the run whose scratch is `run`.
    pub(crate) fn answer_now_in(&self, run: Arc<super::run_scratch::RunScratch>, answer: Arc<crate::resumable::NowFn>) -> crate::resumable::AnswerNow<'_> {
        self.io.answer_now_in(run, self.row_checked(answer))
    }

    fn row_checked(&self, answer: Arc<crate::resumable::NowFn>) -> Arc<crate::resumable::NowFn> {
        let program = Arc::clone(&self.registry.program);
        Arc::new(move |request: &crate::resumable::IoRequest| {
            let snapshot = Arc::clone(&program.read());
            answer(request).map(|answer| RowCheck { program: &snapshot }.checked_answer(request, answer))
        })
    }

    /// Let the kernel answer the asks of the run whose scratch is `run` at the ask point until the guard drops, with what it
    /// answers a dispatch no host drives: its own source, service, substrate and `os` answerer. It gives what the host may
    /// give ([`crate::kernel::Turn::answer_now`]) and passes every answer through the same row check; only the asks of that run's turns
    /// are answered.
    pub(crate) fn answer_kernel_now_in(&self, run: Arc<super::run_scratch::RunScratch>) -> crate::resumable::AnswerNow<'_> {
        self.io.answer_kernel_in(run, super::resumable::KernelRowChecks { program: Arc::clone(&self.registry.program), contained: false })
    }

    /// [`Self::answer_kernel_now_in`] for the step of a guest with no host of its own, whose row reads stay its own.
    pub(crate) fn answer_contained_now_in(&self, run: Arc<super::run_scratch::RunScratch>) -> crate::resumable::AnswerNow<'_> {
        self.io.answer_kernel_in(run, super::resumable::KernelRowChecks { program: Arc::clone(&self.registry.program), contained: true })
    }

    /// The answer of a guest with no host to an ask a native dispatch into it parks: [`Self::answer_contained_now_in`]'s rule.
    pub(crate) fn answer_hostless(&self, request: &crate::resumable::IoRequest) -> crate::resumable::IoAnswer {
        self.io.answer_hostless(request, &super::resumable::KernelRowChecks { program: Arc::clone(&self.registry.program), contained: true })
    }

    /// Hold the rows of `[runtime]` entities in the kernel's own memory, never a host ask: what a host that answers this
    /// kernel's I/O through a completion sink serves, whichever order its schema was registered in.
    pub fn serve_runtime_rows(&self) {
        self.io.serve_runtime_rows(true);
    }

}

impl crate::kernel::Turn<'_> {
    /// Let the host answer the asks its steps make at the ask point until the guard drops: `answer` gives the answer to
    /// an ask, or `None` for one it cannot answer at once, which stops the step as an ask no one answers does. An
    /// answered ask is journaled and the step goes on, so it is evaluated once. Only rows, `os`, the clock, randomness,
    /// secrets and plain service calls are given to it, and never a keyed `call-service` (EXEC-QUEUE-8). Hold the guard
    /// across the start of a dispatch and its drive so the first step is answered too. Every answer passes the same row check a resumed
    /// reply passes.
    pub fn answer_now(&self, answer: Arc<crate::resumable::NowFn>) -> crate::resumable::AnswerNow<'_> {
        self.kernel().answer_now_in(self.scratch(), answer)
    }

    /// A row read through this turn's port as one resumable step: the ask is answered by the installed answerer, if any.
    #[cfg(test)]
    pub(crate) fn step_find(&self, entity_type: &str, id: &str) -> Result<Option<Arc<Value>>, String> {
        use crate::entity_source::EntitySource;
        self.step_io().run_step_as(Vec::new(), Default::default(), Default::default(), |io| io.find(entity_type, id)).0
    }
}
