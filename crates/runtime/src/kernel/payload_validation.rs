//! API-boundary event payload validation through the kernel's declared-shape checker.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use orbital_core_base::ir::types::{payload_field_shape_with_entity, payload_view, rows_inlined, DeclaredShape, OirType, ShapeError};
use orbital_core_base::schema::types::PayloadField;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::operators::arg_types::misfit_detail_of_shape;
use std::collections::BTreeMap;

/// A payload field's declared shape, and whether a value of it can hold an instant.
#[derive(Debug)]
pub(crate) struct CheckedShape {
    pub(crate) declared: DeclaredShape,
    instants: bool,
}

/// A payload field's declared shape, or why it has none.
pub(crate) type FieldShape = Result<std::sync::Arc<CheckedShape>, String>;

/// One violation of an event's declared payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadFailure {
    pub event: String,
    pub field: String,
    pub reason: PayloadFailureReason,
    pub expected_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadFailureReason {
    Missing,
    Null,
    WrongType,
    /// The declared type has no shape to check a value against.
    NoShape,
}

impl PayloadFailureReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Null => "null",
            Self::WrongType => "wrong-type",
            Self::NoShape => "no-shape",
        }
    }
}

/// One failure per violated field of `schema`; empty when the payload is valid or the event declares none.
pub fn validate_event_payload(
    event: &str,
    payload: &Value,
    schema: &[PayloadField],
) -> Vec<PayloadFailure> {
    validate_event_payload_with_types(event, payload, schema, &BTreeMap::new())
}

pub fn validate_event_payload_with_types(
    event: &str,
    payload: &Value,
    schema: &[PayloadField],
    named: &BTreeMap<String, OirType>,
) -> Vec<PayloadFailure> {
    validate_event_payload_with_context(
        event,
        payload,
        schema,
        &|name| Ok(named.get(name).cloned()),
        &|_| None,
    )
}

/// `entity_row` answers a registered entity's row shape: a field typed by that entity is its row, checked as every row
/// is (EXEC-EVAL-10), and never through a program alias that happens to share the entity's name.
pub(crate) fn validate_event_payload_with_context(
    event: &str,
    payload: &Value,
    schema: &[PayloadField],
    resolve: &dyn Fn(&str) -> Result<Option<OirType>, ShapeError>,
    entity_row: &dyn Fn(&str) -> Option<Result<OirType, ShapeError>>,
) -> Vec<PayloadFailure> {
    validate_with_shapes(event, payload, schema, &|field| field_shape(field, resolve, entity_row))
}

/// [`validate_event_payload_with_context`] with each field's shape from `shape`.
pub(crate) fn validate_with_shapes(event: &str, payload: &Value, schema: &[PayloadField], shape: &dyn Fn(&PayloadField) -> FieldShape) -> Vec<PayloadFailure> {
    let mut failures = Vec::new();
    for field in schema {
        let fail = |reason| PayloadFailure {
            event: event.to_string(),
            field: field.name.clone(),
            reason,
            expected_type: field.field_type.clone(),
        };
        match payload
            .as_object()
            .and_then(|fields| fields.get(&field.name))
        {
            None => {
                if field.required == Some(true) {
                    failures.push(fail(PayloadFailureReason::Missing));
                }
            }
            Some(Value::Null) if field.required != Some(true) => {}
            Some(value) => {
                let declared = match shape(field) {
                    Ok(declared) => declared,
                    Err(error) => {
                        let mut failure = fail(PayloadFailureReason::NoShape);
                        failure.expected_type = error;
                        failures.push(failure);
                        continue;
                    }
                };
                if let Some(found) = misfit_detail_of_shape(value, &declared.declared) {
                    let mut failure = fail(if found.actual == "absent" {
                        PayloadFailureReason::Missing
                    } else if found.actual == "null" {
                        PayloadFailureReason::Null
                    } else {
                        PayloadFailureReason::WrongType
                    });
                    failure.field.push_str(&found.path);
                    failure.expected_type = found.expected;
                    failures.push(failure);
                }
            }
        }
    }
    failures
}

/// `field`'s declared shape, closed over the types `resolve` and `entity_row` answer.
pub(crate) fn field_shape(
    field: &PayloadField,
    resolve: &dyn Fn(&str) -> Result<Option<OirType>, ShapeError>,
    entity_row: &dyn Fn(&str) -> Option<Result<OirType, ShapeError>>,
) -> FieldShape {
    payload_field_shape_with_entity(field, &|name| entity_row(name).is_some())
        .map(payload_view)
        .and_then(|shape| rows_inlined(shape, entity_row))
        .and_then(|shape| DeclaredShape::with_resolver(None, shape, |name: &str| Ok(resolve(name)?.map(payload_view))))
        .map(|declared| {
            let instants = crate::kernel::row_intake::holds_instant_position(&declared.ty, &declared.named, &mut Default::default());
            std::sync::Arc::new(CheckedShape { declared, instants })
        })
        .map_err(|error| error.to_string())
}

/// `payload` with the instants its `schema` declares in the rendered form, or `None` when nothing changes. A field with
/// no shape was already refused by the check. A list or record is walked only when its declared type can hold an instant:
/// a payload may carry a whole program.
pub(crate) fn canonical_with_shapes(payload: &Value, schema: &[PayloadField], shape: &dyn Fn(&PayloadField) -> FieldShape) -> Option<Value> {
    let fields = payload.as_object()?;
    let mut changed = None;
    for field in schema {
        let Some(value) = fields.get(&field.name) else { continue };
        let nested = matches!(value, Value::Array(_) | Value::Object(_));
        if !nested && !crate::kernel::row_intake::holds_uncanonical_instant(value) {
            continue;
        }
        let Ok(checked) = shape(field) else { continue };
        if !checked.instants {
            continue;
        }
        let declared = &checked.declared;
        if let Some(canonical) = crate::kernel::row_intake::canonical_instants(value, &declared.ty, &declared.named) {
            changed.get_or_insert_with(|| fields.clone()).insert(field.name.as_str().into(), canonical);
        }
    }
    changed.map(Value::object)
}

/// The API response's error text for `failures` (empty for none).
pub fn format_payload_failures(failures: &[PayloadFailure]) -> String {
    let Some(first) = failures.first() else {
        return String::new();
    };
    let parts: Vec<String> = failures
        .iter()
        .map(|f| {
            let expected = if f.expected_type.is_empty() {
                String::new()
            } else {
                format!(", expected {}", f.expected_type)
            };
            format!("{} ({}{})", f.field, f.reason.as_str(), expected)
        })
        .collect();
    format!(
        "Payload validation failed for event '{}': {}",
        first.event,
        parts.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn field(name: &str, ty: &str, required: bool) -> PayloadField {
        from_json_value(&json!({ "name": name, "type": ty, "required": required })).unwrap()
    }

    fn payload(value: serde_json::Value) -> Value {
        from_json_value(&value).unwrap()
    }

    #[test]
    fn a_missing_required_field_is_reported_and_an_optional_one_is_not() {
        let schema = [field("a", "string", true), field("b", "string", false)];
        let failures = validate_event_payload("E", &payload(json!({})), &schema);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].field, "a");
        assert_eq!(failures[0].reason, PayloadFailureReason::Missing);
    }

    #[test]
    fn the_object_type_is_a_container_and_a_bare_array_has_no_shape() {
        let schema = [field("data", "object", false)];
        assert!(validate_event_payload("E", &payload(json!({ "data": {} })), &schema).is_empty());
        assert_eq!(validate_event_payload("E", &payload(json!({ "data": [1] })), &schema).len(), 1);
        let bare = [field("list", "array", false), field("typed", "[number]", false)];
        let failures = validate_event_payload("E", &payload(json!({ "list": [1], "typed": [1] })), &bare);
        assert_eq!(failures.len(), 1, "only the bare array is refused: {failures:?}");
        assert_eq!(failures[0].field, "list");
        assert_eq!(failures[0].reason, PayloadFailureReason::NoShape);
        assert_eq!(failures[0].expected_type, "no declared shape: an array type with no element type");
        assert!(
            format_payload_failures(&failures).contains("list (no-shape"),
            "the refusal names the position"
        );
        let objects = [field("rows", "[object]", false)];
        assert_eq!(
            validate_event_payload("E", &payload(json!({"rows": [1]})), &objects)[0].field,
            "rows[0]"
        );
    }

    #[test]
    fn scalar_types_are_checked_and_unresolved_entity_references_accept_ids() {
        let schema = [field("n", "number", false), field("row", "Note", false)];
        assert!(validate_event_payload(
            "E",
            &payload(json!({ "n": 1, "row": "note-id" })),
            &schema
        )
        .is_empty());
    }

    #[test]
    fn scalar_maps_and_closed_literals_use_the_declared_shape_checker() {
        let schema: Vec<PayloadField> = from_json_value(&json!([
            {"name": "count", "type": "number"},
            {"name": "mode", "type": "string", "values": ["on", "off"]},
            {"name": "counts", "type": "object", "items": {"name": "", "type": "number"}}
        ]))
        .unwrap();
        let failures = validate_event_payload(
            "E",
            &payload(json!({"count": "bad", "mode": "other", "counts": {"one": "bad"}})),
            &schema,
        );
        assert_eq!(
            failures
                .iter()
                .map(|failure| failure.field.as_str())
                .collect::<Vec<_>>(),
            ["count", "mode", "counts.one"]
        );
        assert!(validate_event_payload(
            "E",
            &payload(json!({"count": 1, "mode": "on", "counts": {"one": 1}})),
            &schema
        )
        .is_empty());
    }

    #[test]
    fn nested_array_records_reject_a_misfit_at_its_declared_path() {
        let schema: Vec<PayloadField> = from_json_value(&json!([{
            "name": "rows", "type": "[object]", "properties": [
                {"name": "count", "type": "number", "required": true}
            ]
        }]))
        .unwrap();
        let failures = validate_event_payload(
            "E",
            &payload(json!({"rows": [{"count": "wrong"}]})),
            &schema,
        );
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].field, "rows[0].count");
        assert!(
            validate_event_payload("E", &payload(json!({"rows": [{"count": 2}]})), &schema)
                .is_empty()
        );
        assert_eq!(
            validate_event_payload("E", &payload(json!({"rows": [{}]})), &schema)[0].reason,
            PayloadFailureReason::Missing
        );
    }

    #[test]
    fn a_member_without_bang_may_be_absent_or_null_and_a_member_with_bang_may_be_neither() {
        let schema: Vec<PayloadField> = from_json_value(&json!([{
            "name": "viewer", "type": "object", "required": true, "properties": [
                {"name": "id", "type": "string", "required": true},
                {"name": "role", "type": "string", "required": false},
                {"name": "permissions", "type": "[string]", "required": false, "nullable": true}
            ]
        }, {"name": "note", "type": "string", "required": false},
           {"name": "tag", "type": "string", "required": false, "nullable": true}]))
        .unwrap();
        let versioned = |value| {
            validate_event_payload_with_context("E", &payload(value), &schema, &|_| Ok(None), &|_| None)
        };
        for ok in [
            json!({"viewer": {"id": "u"}}),
            json!({"viewer": {"id": "u", "permissions": null}, "tag": null}),
            json!({"viewer": {"id": "u", "role": null}}),
            json!({"viewer": {"id": "u"}, "note": null}),
        ] {
            assert!(versioned(ok).is_empty());
        }
        for (bad, field) in [
            (json!({"viewer": {"id": null}}), "viewer.id"),
            (json!({"viewer": null}), "viewer"),
            (json!({"viewer": {"id": "u", "role": 3}}), "viewer.role"),
            (json!({"viewer": {"id": "u"}, "note": 3}), "note"),
        ] {
            let failures = versioned(bad);
            assert_eq!(failures.len(), 1, "{field}");
            assert_eq!(failures[0].field, field);
        }
    }

    #[test]
    fn a_misfit_names_the_type_declared_at_its_own_path() {
        let schema: Vec<PayloadField> = from_json_value(&json!([
            {"name": "units", "type": "[object]", "properties": [
                {"name": "content", "type": "string", "required": true}
            ]},
            {"name": "counts", "type": "object", "items": {"name": "", "type": "number"}},
            {"name": "total", "type": "number"}
        ]))
        .unwrap();
        let failures = validate_event_payload(
            "E",
            &payload(json!({
                "units": [{"content": 4}],
                "counts": {"one": "bad"},
                "total": "x"
            })),
            &schema,
        );
        let named: Vec<(&str, &str)> = failures
            .iter()
            .map(|f| (f.field.as_str(), f.expected_type.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("units[0].content", "string"),
                ("counts.one", "number"),
                ("total", "number")
            ]
        );
        let absent = validate_event_payload("E", &payload(json!({"units": [{}]})), &schema);
        assert_eq!(
            (absent[0].field.as_str(), absent[0].expected_type.as_str()),
            ("units[0].content", "string")
        );
        assert!(validate_event_payload(
            "E",
            &payload(json!({"units": [{"content": "ok"}], "counts": {"one": 1}, "total": 2})),
            &schema
        )
        .is_empty());
    }

    #[test]
    fn an_instant_member_takes_zoned_iso_text_and_refuses_a_number() {
        let schema = [field("n", "instant", true)];
        let check = |value: serde_json::Value| validate_event_payload("GO", &payload(json!({ "n": value })), &schema);
        assert!(check(json!("2026-10-29T02:30:00.000Z")).is_empty());
        assert!(check(json!("2026-10-29T02:30:00+02:00")).is_empty());
        assert_eq!(check(json!(1_700_000_000_000_i64)).len(), 1);
        assert_eq!(check(json!("2026-10-29")).len(), 1);
        assert_eq!(check(json!("2026-10-29T02:30:00")).len(), 1);
        assert_eq!(format_payload_failures(&check(json!(0))), "Payload validation failed for event 'GO': n (wrong-type, expected instant)");
    }

    #[test]
    fn declared_instants_are_rendered_at_any_depth_and_text_that_only_looks_like_one_is_left() {
        let shape = |field: &PayloadField| field_shape(field, &|_| Ok(None), &|_| None);
        let offset = "2026-10-29T02:30:00+02:00";
        let schema = [field("at", "instant", false), field("times", "[instant]", false), field("notes", "[string]", false)];
        let sent = payload(json!({ "at": offset, "times": [offset], "notes": [offset] }));
        let rendered = canonical_with_shapes(&sent, &schema, &shape).expect("the declared instants change");
        assert_eq!(
            rendered,
            payload(json!({ "at": "2026-10-29T00:30:00.000Z", "times": ["2026-10-29T00:30:00.000Z"], "notes": [offset] }))
        );
        assert_eq!(canonical_with_shapes(&rendered, &schema, &shape), None, "control: already rendered");
        assert!(!shape(&schema[2]).expect("a shape").instants, "a list of text is never walked for instants");
    }

    #[test]
    fn the_error_text_lists_every_failure_under_the_first_event() {
        let schema = [field("a", "string", true), field("b", "[x]", false)];
        let failures = validate_event_payload("E", &payload(json!({ "b": 1 })), &schema);
        assert_eq!(
            format_payload_failures(&failures),
            "Payload validation failed for event 'E': a (missing, expected string); b (wrong-type, expected [x])"
        );
        assert_eq!(format_payload_failures(&[]), "");
    }
}
