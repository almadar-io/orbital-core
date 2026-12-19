//! The operator side of the payload invariant.
//!
//! **The invariant:** an event's declared payload type IS its access path. An
//! event declaring `Survey` is read as `?name`; one declaring `{ row : Survey }`
//! is read as `?row.name`. Any wrapping that is not in the type is a lie, and
//! any field in the type that is not in the payload reads `undefined`.
//!
//! Enforcing that needs both sides in one vocabulary. The declared side is
//! already `Vec<PayloadField>`. This module supplies the produced side by
//! lowering an operator's registry `effect.produces` — an `OperatorTypeRef`,
//! a type language that until now had **no** conversion into the compiler's own
//! types anywhere in the tree — into the same `Vec<PayloadField>` shape.
//!
//! Deliberately conservative: anything this module cannot decide returns `None`,
//! which means *no check*. It never guesses a shape.

use std::collections::HashMap;

use orbital_core_base::emit_contract::{
    failure_payload, message_payload, success_payload, CallVariant, ProducedPayload, ShapeField,
};
use orbital_core_base::ir::OirType;
use orbital_core_base::schema::{EntityDefinition, PayloadField, SExpression};

use orbital_core_base::language::registry::{get_operator, OperatorTypeRef, OperatorTypeRefKind, ServiceRegistryData};

use super::binding_ctx::entity_field_type_map;

/// Extract the entity name a call site names, using each operator's own
/// argument layout. `persist` mirrors `effect::persist::validate_persist`'s
/// entity-index detection (4-element `["persist", action, Entity, data]` vs the
/// legacy 3-element `["persist", Entity, data]`) rather than assuming a slot —
/// the legacy form has no action keyword, so a fixed index would read the wrong
/// argument.
fn call_site_entity(op_name: &str, args: &[SExpression]) -> Option<String> {
    let idx = match op_name {
        "persist" => match args.get(1) {
            Some(SExpression::String(op)) if op == "batch" => return None,
            Some(SExpression::String(op))
                if op == "create" || op == "upsert" || op == "update" || op == "delete" =>
            {
                2
            }
            _ => 1,
        },
        "fetch" => 1,
        _ => return None,
    };
    match args.get(idx) {
        Some(SExpression::String(name)) => Some(name.clone().into_inner()),
        _ => None,
    }
}

/// The persist action at a call site, or `None` for the legacy 3-element form
/// (which carries no action keyword and must not be guessed at).
fn persist_action(args: &[SExpression]) -> Option<&str> {
    match args.get(1) {
        Some(SExpression::String(op))
            if op == "create"
                || op == "upsert"
                || op == "update"
                || op == "delete"
                || op == "batch" =>
        {
            Some(op.as_str())
        }
        _ => None,
    }
}

/// Narrow a union `produces` to the branch this call site actually takes.
/// Non-unions pass through. An undecidable call site yields `None` — no check.
fn narrow<'a>(
    op_name: &str,
    args: &[SExpression],
    produces: &'a OperatorTypeRef,
) -> Option<&'a OperatorTypeRef> {
    let OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) = produces else {
        return Some(produces);
    };
    // persist's union is ordered [create/update row, delete result, batch summary].
    if op_name == "persist" {
        let idx = match persist_action(args)? {
            "create" | "upsert" | "update" => 0,
            "delete" => 1,
            "batch" => 2,
            _ => return None,
        };
        return of.get(idx);
    }
    None
}

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use super::*;

    fn union_of_three() -> OperatorTypeRef {
        let table: OperatorTypeRef = from_json_str(
            r#"{"kind":"union","of":[{"kind":"object","fields":{"row":"string"},"open":false},{"kind":"object","fields":{"deleted":"boolean"},"open":false},{"kind":"object","fields":{"count":"number"},"open":false}]}"#,
        )
        .expect("a union of three shapes");
        table
    }

    fn call(action: &str) -> Vec<SExpression> {
        let json: serde_json::Value = from_json_str(&format!(r#"["persist","{action}","Row",{{}}]"#)).expect("a call");
        match from_json_value::<SExpression>(&json).expect("an s-expression") {
            SExpression::Array(items) => items.into_iter().collect(),
            other => panic!("a call is an array, got {other:?}"),
        }
    }

    fn names(narrowed: Option<&OperatorTypeRef>) -> Vec<String> {
        match narrowed {
            Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. })) => {
                fields.keys().cloned().collect()
            }
            other => panic!("expected one object branch, got {other:?}"),
        }
    }

    #[test]
    fn a_persist_action_narrows_to_the_branch_it_selects() {
        let union = union_of_three();
        assert_eq!(names(narrow("persist", &call("create"), &union)), ["row"]);
        assert_eq!(names(narrow("persist", &call("update"), &union)), ["row"]);
        assert_eq!(names(narrow("persist", &call("delete"), &union)), ["deleted"]);
        assert_eq!(names(narrow("persist", &call("batch"), &union)), ["count"]);
    }

    fn before_call(action: &str, before: bool) -> Vec<SExpression> {
        let json: serde_json::Value = from_json_str(&format!(r#"["persist","{action}","Row",{{}},{{"emit":{{"success":"SAVED"}},"before":{before}}}]"#)).expect("a call");
        match from_json_value::<SExpression>(&json).expect("an s-expression") {
            SExpression::Array(items) => items.into_iter().collect(),
            other => panic!("a call is an array, got {other:?}"),
        }
    }

    #[test]
    fn a_persist_declaring_before_produces_the_outcome_and_the_row_as_it_was() {
        let produced = |call: &[SExpression]| {
            produced_payload_for("persist", call, false, false, &HashMap::new(), &ServiceRegistryData::default(), &|_| None)
                .map(|fields| fields.into_iter().map(|f| f.name).collect::<Vec<_>>())
        };
        assert_eq!(produced(&before_call("update", true)), Some(vec!["data".to_string(), "before".to_string()]));
        assert_eq!(produced(&before_call("delete", true)), Some(vec!["data".to_string(), "before".to_string()]));
        assert_ne!(produced(&before_call("update", false)), Some(vec!["data".to_string(), "before".to_string()]), "control: `before: false` keeps the row");
    }

    #[test]
    fn control_an_unknown_action_or_another_operator_is_not_narrowed() {
        let union = union_of_three();
        assert!(narrow("persist", &call("frobnicate"), &union).is_none());
        assert!(narrow("fetch", &call("create"), &union).is_none());
    }

    fn stepping() -> orbital_core_base::language::registry::EmbeddedOperator {
        from_json_value(&serde_json::json!({
            "category": "std-program", "minArity": 2, "maxArity": 3,
            "returnType": { "kind": "array", "of": { "kind": "object", "fields": { "trait": "string" }, "open": true } },
            "params": [
                { "name": "program", "type": "sexpr" },
                { "name": "requests", "type": "array" },
                { "name": "options", "type": { "kind": "object", "fields": { "report": { "kind": "literal", "value": "raw" } }, "open": true } }
            ],
            "resultByOption": { "option": "report", "results": {
                "raw": { "kind": "object", "fields": { "success": "boolean", "steps": { "kind": "array", "of": "string" } }, "open": false }
            } }
        }))
        .expect("an operator with an option-selected result")
    }

    fn step_call(options: Option<&str>) -> Vec<SExpression> {
        let tail = options.map(|o| format!(",{o}")).unwrap_or_default();
        let json: serde_json::Value = from_json_str(&format!(r#"["program/step","@p",[]{tail}]"#)).expect("a call");
        match from_json_value::<SExpression>(&json).expect("an s-expression") {
            SExpression::Array(items) => items.into_iter().collect(),
            other => panic!("a call is an array, got {other:?}"),
        }
    }

    fn selected_is_raw(op: &orbital_core_base::language::registry::EmbeddedOperator, call: &[SExpression]) -> Option<bool> {
        match op.result_for_call(call)? {
            OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. }) => Some(fields.contains_key("success")),
            OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { .. }) => Some(false),
            other => panic!("unexpected result {other:?}"),
        }
    }

    #[test]
    fn a_literal_option_value_selects_the_result_the_table_declares_for_it() {
        let op = stepping();
        assert_eq!(selected_is_raw(&op, &step_call(Some(r#"{"report":"raw"}"#))), Some(true));
        assert_eq!(selected_is_raw(&op, &step_call(Some(r#"{"report":"raw","emit":{"success":"OK"}}"#))), Some(true));
    }

    #[test]
    fn an_absent_option_answers_the_declared_return_type() {
        let op = stepping();
        for call in [step_call(None), step_call(Some("{}")), step_call(Some(r#"{"report":null}"#)), step_call(Some(r#"{"render":true}"#))] {
            assert_eq!(selected_is_raw(&op, &call), Some(false), "{call:?}");
        }
    }

    #[test]
    fn a_computed_or_undeclared_option_value_claims_no_result() {
        let op = stepping();
        assert_eq!(selected_is_raw(&op, &step_call(Some(r#"{"report":"@payload.mode"}"#))), None, "a binding");
        assert_eq!(selected_is_raw(&op, &step_call(Some(r#"{"report":true}"#))), None, "not a word");
        assert_eq!(selected_is_raw(&op, &step_call(Some(r#"{"report":"loose"}"#))), None, "a value the table declares no result for");
    }

    #[test]
    fn the_selected_result_is_the_shape_the_event_is_judged_against() {
        let op = stepping();
        let members = |call: &[SExpression]| -> Vec<String> {
            let payload = program_result_payload(call_has_key("program/step", call).expect("table"), op.result_for_call(call).unwrap(), &|_| None);
            let result = payload.iter().find(|f| f.name == "value").expect("value");
            result.properties.iter().flatten().map(|f| f.name.clone()).collect()
        };
        assert_eq!(members(&step_call(Some(r#"{"report":"raw"}"#))), ["steps", "success"]);
        assert_eq!(members(&step_call(None)), ["trait"], "control: the played steps");
    }

    #[test]
    fn an_operator_declaring_no_selector_answers_its_return_type_whatever_the_options_say() {
        let mut op = stepping();
        op.result_by_option = None;
        assert_eq!(selected_is_raw(&op, &step_call(Some(r#"{"report":"raw"}"#))), Some(false));
    }

    #[test]
    fn a_union_of_another_operator_is_still_undecidable() {
        assert!(narrow("fetch", &call("create"), &union_of_three()).is_none());
    }

    fn parsed_call(json: &str) -> Vec<SExpression> {
        let json: serde_json::Value = from_json_str(json).expect("a call");
        match from_json_value::<SExpression>(&json).expect("an s-expression") {
            SExpression::Array(items) => items.into_iter().collect(),
            other => panic!("a call is an array, got {other:?}"),
        }
    }

    fn produced(call: &[SExpression]) -> Vec<PayloadField> {
        let SExpression::String(op) = &call[0] else { panic!("an operator") };
        produced_payload(op.as_str(), call, &HashMap::new(), &ServiceRegistryData::default(), &|_| None)
            .expect("table")
            .expect("a decidable shape")
    }

    fn value_member(payload: &[PayloadField], member: &str) -> Option<bool> {
        let value = payload.iter().find(|f| f.name == "value").expect("value");
        value.properties.iter().flatten().find(|f| f.name == member).expect("member").required
    }

    fn spawn_call(stdout: &str) -> Vec<SExpression> {
        parsed_call(&format!(
            r#"["os/spawn","git",["status"],{{"stdout":{stdout}}},{{"key":"k","emit":{{"success":"SPAWNED","failure":"UNSPAWNED"}}}}]"#
        ))
    }

    #[test]
    fn a_spawn_whose_stdout_is_piped_produces_its_stdout_handle() {
        let payload = produced(&spawn_call(r#""pipe""#));
        assert_eq!(value_member(&payload, "stdout"), Some(true));
        assert_eq!(value_member(&payload, "stdin"), Some(false), "control: a stream the call does not pipe may be left out");
    }

    #[test]
    fn a_spawn_whose_stdout_is_inherited_may_omit_it() {
        assert_eq!(value_member(&produced(&spawn_call(r#""inherit""#)), "stdout"), Some(false));
        assert_eq!(value_member(&produced(&spawn_call(r#""@payload.mode""#)), "stdout"), Some(false), "edge: a computed mode");
    }

    #[test]
    fn a_client_host_answer_reaches_its_route_as_the_tables_fields_not_under_value() {
        let payload = produced(&parsed_call(
            r#"["program/host-ask","clipboard/read",{"emit":{"success":"ASKED","failure":"UNASKED"}}]"#,
        ));
        let names: Vec<&str> = payload.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["answer"], "{payload:?}");
    }

    #[test]
    fn control_a_substrate_op_the_table_gives_no_answer_record_still_answers_its_return_type_under_value() {
        let payload = produced(&parsed_call(
            r#"["program/dispatch","App..GO",{},{"key":"d","emit":{"success":"DONE","failure":"FAILED"}}]"#,
        ));
        assert_eq!(payload.first().map(|f| f.name.as_str()), Some("value"), "{payload:?}");
    }
}

/// Lower one `OperatorTypeRef` into the `(field_type, properties)` pair a
/// `PayloadField` carries. `entity` is the call site's resolved entity, used
/// wherever the registry says `{kind:entity}`.
fn field_shape(
    type_ref: &OperatorTypeRef,
    entity: Option<&EntityDefinition>,
) -> (String, Option<Vec<PayloadField>>, bool) {
    match type_ref {
        OperatorTypeRef::Primitive(p) => (p.clone(), None, false),
        OperatorTypeRef::Tagged(kind) => match kind {
            OperatorTypeRefKind::Entity { .. } => match entity {
                Some(e) => ("object".to_string(), Some(entity_payload_fields(e)), false),
                // The operator produces a row but we could not resolve which
                // entity — permissive rather than wrong.
                None => ("any".to_string(), None, false),
            },
            OperatorTypeRefKind::Array { of } => {
                let (inner, props, open) = field_shape(of, entity);
                (format!("[{inner}]"), props, open)
            }
            OperatorTypeRefKind::Object { fields, open, optional } => (
                "object".to_string(),
                Some(object_payload_fields(fields, optional, entity)),
                open.unwrap_or(false),
            ),
            OperatorTypeRefKind::Union { .. } if literal_members(type_ref).is_some() => ("string".to_string(), None, false),
            // A union / binding / sexpr / slot in a field position is not
            // something this check can adjudicate.
            _ => ("any".to_string(), None, false),
        },
    }
}

/// The members of a union whose every part is a string literal: the closed set an enum declares.
fn literal_members(type_ref: &OperatorTypeRef) -> Option<Vec<String>> {
    let OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) = type_ref else {
        return None;
    };
    of.iter()
        .map(|part| match part {
            OperatorTypeRef::Tagged(OperatorTypeRefKind::Literal { value }) => value.as_str().map(str::to_string),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .filter(|members| !members.is_empty())
}

/// The table's object fields as payload fields: a field the table does not list as `optional` is always produced.
fn object_payload_fields(
    fields: &orbital_core_base::collections::IndexMap<String, OperatorTypeRef>,
    optional: &[String],
    entity: Option<&EntityDefinition>,
) -> Vec<PayloadField> {
    let mut out: Vec<PayloadField> = fields
        .iter()
        .map(|(name, ty)| {
            let (field_type, properties, open) = field_shape(ty, entity);
            PayloadField {
                nullable: None,
                additional_properties: open.then(|| orbital_core_base::value::Shared::new(scalar_field("", "any"))),
                values: literal_members(ty),
                name: name.clone(),
                field_type,
                required: Some(!optional.contains(name)),
                description: None,
                properties: properties.map(Into::into),
                type_when: None,
                entity: None,
                projected_from: None,
                items: None,
                relation: None,
            }
        })
        .collect();
    // `Object.fields` is a HashMap, so parse order is lost; sort for stable
    // diagnostics.
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// An entity's own fields, flat — the same conversion `orbital-lolo`'s
/// `resolve_payload_type` performs for a bare `type X = Event EntityName`
/// alias, so both sides of the comparison speak one alphabet. The produced
/// side of the payload comparison speaks the COARSE `field_type_str` tag
/// dialect (`"array"`, `"relation"`) — `EntityFieldMeta::field_type` already
/// is that flat tag, which `produced_oir` reads as the checker's type.
fn entity_payload_fields(entity: &EntityDefinition) -> Vec<PayloadField> {
    let mut out: Vec<PayloadField> = entity_field_type_map(entity)
        .into_iter()
        .map(|(name, meta)| PayloadField {
            nullable: None,
            additional_properties: None,
            values: entity
                .fields
                .iter()
                .find(|declared| declared.name.as_deref() == Some(name.as_str()))
                .and_then(|declared| declared.values.clone()),
            name,
            field_type: meta.field_type,
            required: None,
            description: None,
            properties: None,
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: None,
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The checker's type for a produced field, or `None` where the produced side says too little to judge it: an opaque
/// part (`any`, a bare `object` or `array`, a union, a relation or enum tag), an open record, or a name no declaration
/// is in hand for. An undecidable part is never a contradiction.
pub fn produced_oir(field: &PayloadField) -> Option<OirType> {
    lowered_tag(field)
}

fn lowered_tag(field: &PayloadField) -> Option<OirType> {
    if field.additional_properties.is_some() {
        return None;
    }
    let tag = field.field_type.trim();
    if matches!(tag, "string" | "enum") {
        if let Some(members) = field.values.as_deref().and_then(orbital_core_base::type_compat::literal_union_text) {
            return Some(OirType::Enum { name: members });
        }
    }
    if let Some(item) = orbital_core_base::ir::types::payload_array_item_type(tag) {
        let mut element = field.clone();
        element.field_type = item.to_string();
        return Some(OirType::array(lowered_tag(&element)?));
    }
    match tag {
        "any" | "json" | "entity" | "relation" | "enum" | "array" | "list" | "tensor" | "var" | "union"
        | "literal" | "binding" | "sexpr" | "function" | "keyOf" | "fieldOf" | "shape" | "entityRef"
        | "eventKey" | "uiSlot" | "patternType" => None,
        "object" => {
            let members = field.properties.as_deref().filter(|members| !members.is_empty())?;
            let mut fields = members
                .iter()
                .map(|member| {
                    let mut lowered = orbital_core_base::ir::OirField::new(member.name.clone(), lowered_tag(member)?);
                    lowered.required = member.required != Some(false);
                    Some(lowered)
                })
                .collect::<Option<Vec<_>>>()?;
            fields.sort_by(|a, b| a.name.cmp(&b.name));
            Some(OirType::Struct { fields: fields.into(), additional: None })
        }
        _ => {
            let ty = orbital_core_base::ir::types::payload_type_shape(tag).ok()?;
            let mut names = Vec::new();
            orbital_core_base::ir::types::names_in(&ty, &mut names);
            let open = std::cell::Cell::new(false);
            ty.clone().rewrite(&|node| {
                if matches!(node, OirType::Var { .. }) {
                    open.set(true);
                }
                None
            });
            (!open.get() && names.iter().all(|name| orbital_core_base::sealed::is_sealed_type(name))).then_some(ty)
        }
    }
}

pub fn scalar_field(name: &str, field_type: &str) -> PayloadField {
    PayloadField {
        nullable: None,
        additional_properties: None,
        values: None,
        name: name.to_string(),
        field_type: field_type.to_string(),
        required: None,
        description: None,
        properties: None,
        type_when: None,
        entity: None,
        projected_from: None,
        items: None,
        relation: None,
    }
}

/// A KEYED `call-service` success payload: the registry result record under `value`
/// with `key: string` beside it (EXEC-QUEUE-10). Unkeyed calls and results
/// that are not a known record carry no shape to check.
fn keyed_call_service_payload(
    args: &[SExpression],
    keyed: bool,
    registry: &ServiceRegistryData,
) -> Option<Vec<PayloadField>> {
    let (SExpression::String(service), SExpression::String(action)) = (args.get(1)?, args.get(2)?)
    else {
        return None;
    };
    if !keyed {
        return None;
    }
    let record: Vec<PayloadField> = registry
        .response_shape(service, action)?
        .iter()
        .map(|f| scalar_field(&f.name, &f.field_type))
        .collect();
    let mut value = scalar_field("value", "object");
    value.properties = Some(record.into());
    let mut fields = vec![value, scalar_field("key", "string")];
    fields.sort_by(|a, b| a.name.cmp(&b.name));
    Some(fields)
}

/// A core-owned typed shape as the `PayloadField`s a declared payload is compared against.
fn shape_fields(shape: &[ShapeField]) -> Vec<PayloadField> {
    let mut out: Vec<PayloadField> = shape
        .iter()
        .map(|f| {
            let mut field = scalar_field(f.name, f.field_type);
            field.required = if f.required {
                Some(true)
            } else if f.omittable {
                Some(false)
            } else {
                None
            };
            if !f.fields.is_empty() {
                field.properties = Some(shape_fields(f.fields).into());
            }
            if !f.values.is_empty() {
                field.values = Some(f.values.iter().map(|v| v.to_string()).collect());
            }
            if f.open {
                field.additional_properties = Some(orbital_core_base::value::Shared::new(scalar_field("", "any")));
            }
            field
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn produced_to_fields(produced: ProducedPayload) -> Option<Vec<PayloadField>> {
    match produced {
        ProducedPayload::Shape(shape) => Some(shape_fields(shape)),
        ProducedPayload::Fields(names) => {
            Some(names.iter().map(|n| scalar_field(n, "any")).collect())
        }
        ProducedPayload::EntityRow | ProducedPayload::Opaque => None,
    }
}

/// The `browser/page-facts` payload: `available` plus the facts the call requested; a fact left out is not
/// readable. An undecidable field list yields no shape (no check).
fn page_facts_payload(args: &[SExpression], keyed: bool) -> Option<Vec<PayloadField>> {
    let SExpression::Array(words) = args.get(1)? else {
        return None;
    };
    let requested: Vec<&str> = words
        .iter()
        .map(SExpression::as_str)
        .collect::<Option<_>>()?;
    let ProducedPayload::Shape(shape) = success_payload("browser/page-facts", CallVariant::Plain)
    else {
        return None;
    };
    let kept: Vec<ShapeField> = shape
        .iter()
        .filter(|f| f.name == "available" || requested.contains(&f.name))
        .copied()
        .collect();
    let mut fields = shape_fields(&kept);
    if keyed {
        fields.push(scalar_field("key", "string"));
        fields.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Some(fields)
}

/// The `random-bytes` payload: `value`, plus the call's `key` when it is keyed.
fn random_bytes_payload(keyed: bool) -> Option<Vec<PayloadField>> {
    let ProducedPayload::Shape(shape) = success_payload("random-bytes", CallVariant::Plain) else {
        return None;
    };
    let mut fields = shape_fields(shape);
    if keyed {
        fields.push(scalar_field("key", "string"));
        fields.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Some(fields)
}

/// The payload an operator call site actually puts on the bus, expressed as
/// `PayloadField`s so it can be compared directly against an event's declared
/// payload.
///
/// Returns `None` — meaning **do not check** — when the operator has no effect
/// metadata, declares no `produces`, produces an undecidable union at this call
/// site, or produces an opaque `any` (`call-service`, `set`).
pub fn produced_payload(
    op_name: &str,
    args: &[SExpression],
    entity_definitions: &HashMap<String, EntityDefinition>,
    registry: &ServiceRegistryData,
    named_type: &dyn Fn(&str) -> Option<OirType>,
) -> Result<Option<Vec<PayloadField>>, orbital_core_base::language_data::LanguageDataError> {
    let keyed = call_has_key(op_name, args)?;
    let message_route = op_name == "os/stdin-read" && keyed && stdin_has_message_route(args)?;
    Ok(produced_payload_for(op_name, args, keyed, message_route, entity_definitions, registry, named_type))
}

fn produced_payload_for(
    op_name: &str,
    args: &[SExpression],
    keyed: bool,
    message_route: bool,
    entity_definitions: &HashMap<String, EntityDefinition>,
    registry: &ServiceRegistryData,
    named_type: &dyn Fn(&str) -> Option<OirType>,
) -> Option<Vec<PayloadField>> {
    if let Some(op) = orbital_core_base::os::OsOp::from_name(op_name) {
        let variant = if message_route {
            CallVariant::StdinStream
        } else if op == orbital_core_base::os::OsOp::Spawn {
            let (positional, _) = orbital_core_base::os::split_envelope(op, args.get(1..).unwrap_or_default()).ok()?;
            CallVariant::Spawn(orbital_core_base::emit_contract::SpawnPiped::of_call(positional))
        } else {
            CallVariant::Plain
        };
        return with_os_key(
            op_name,
            keyed,
            produced_to_fields(success_payload(op_name, variant)),
        );
    }
    if orbital_core_base::tab::TabOp::is_tab_effect(op_name) {
        return produced_to_fields(success_payload(op_name, CallVariant::Plain));
    }
    if orbital_core_base::credential_admin::CredentialAdminOp::from_name(op_name).is_some() {
        return produced_to_fields(success_payload(op_name, CallVariant::Plain));
    }
    if matches!(
        op_name,
        "credential-status"
            | "credential-forget"
            | "credential-connect"
            | "access-check"
            | "browser/prompt"
            | "browser/embed"
    ) {
        return produced_to_fields(success_payload(op_name, CallVariant::Plain));
    }
    if op_name == "browser/page-facts" {
        return page_facts_payload(args, keyed);
    }
    if op_name == "random-bytes" {
        return random_bytes_payload(keyed);
    }
    if op_name == "call-service" {
        return keyed_call_service_payload(args, keyed, registry);
    }
    if op_name == "persist" && orbital_core_base::emit_contract::persist_declares_before(args) {
        return produced_to_fields(success_payload(op_name, CallVariant::PersistBefore(persist_action(args)?)));
    }
    let operator = get_operator(op_name)?;
    // A substrate op the table gives no answer record answers its return type under `value` (EXEC-QUEUE-10); one that
    // declares `produces` runs on the client and its host's answer reaches the route as those fields plus `key`
    // (EXEC-DIST-13, base `host_ask::return_route`).
    if operator.effect.as_ref().and_then(|e| e.produces.as_ref()).is_none()
        && orbital_core_base::ir::is_substrate_operator(op_name)
    {
        return Some(program_result_payload(keyed, operator.result_for_call(args)?, named_type));
    }
    let produces = operator.effect.as_ref()?.produces.as_ref()?;
    let narrowed = narrow(op_name, args, produces)?;

    let entity = call_site_entity(op_name, args).and_then(|n| entity_definitions.get(&n));

    match narrowed {
        // A bare entity row IS the whole payload — its fields sit at the root.
        // This is the persist create/update contract, and the reason a
        // `{ row : Entity }` declaration is a lie: `row` is not a field of it.
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Entity { .. }) => {
            entity.map(entity_payload_fields)
        }
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, optional, .. }) => {
            let mut payload = object_payload_fields(fields, optional, entity);
            if op_name == "fetch" && keyed {
                payload.push(scalar_field("key", "string"));
                payload.sort_by(|a, b| a.name.cmp(&b.name));
            }
            Some(payload)
        }
        // `any` (call-service, set) and anything else carries no shape to check.
        _ => None,
    }
}

/// A program-host or substrate op's success payload is `{ value }`, plus the call's `key` when it has one, as the
/// kernel's `CompletionPayload::shape` builds it (EXEC-QUEUE-10); `value` is the operator's declared return type. A return type naming a type the table does not spell out is judged by the shape the
/// program or the language declares for that name (`named_type`); a name neither declares is undecidable: `any`.
fn program_result_payload(
    keyed: bool,
    return_type: &OperatorTypeRef,
    named_type: &dyn Fn(&str) -> Option<OirType>,
) -> Vec<PayloadField> {
    let (field_type, properties, open) = match with_declared_names(return_type, named_type) {
        Some(spelled) if !names_unspelled_type(&spelled) => field_shape(&spelled, None),
        _ => ("any".to_string(), None, false),
    };
    let mut fields = vec![PayloadField {
        nullable: None,
        additional_properties: open.then(|| orbital_core_base::value::Shared::new(scalar_field("", "any"))),
        values: None,
        name: "value".to_string(),
        field_type,
        required: None,
        description: None,
        properties: properties.map(Into::into),
        type_when: None,
        entity: None,
        projected_from: None,
        items: None,
        relation: None,
    }];
    if keyed {
        fields.push(scalar_field("key", "string"));
    }
    fields
}

/// `type_ref` with each bare name the table does not spell out replaced by the shape `named_type` declares for it;
/// `None` when a name has no declared shape. A part of a declared shape this check cannot read is `any`.
fn with_declared_names(
    type_ref: &OperatorTypeRef,
    named_type: &dyn Fn(&str) -> Option<OirType>,
) -> Option<OperatorTypeRef> {
    match type_ref {
        OperatorTypeRef::Primitive(name) if matches!(name.as_str(), "string" | "number" | "boolean" | "any") => {
            Some(type_ref.clone())
        }
        OperatorTypeRef::Primitive(name) => declared_shape(&named_type(name)?),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => Some(OperatorTypeRef::Tagged(
            OperatorTypeRefKind::Array { of: Box::new(with_declared_names(of, named_type)?) },
        )),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, open, optional }) => {
            let fields = fields
                .iter()
                .map(|(name, ty)| Some((name.clone(), with_declared_names(ty, named_type)?)))
                .collect::<Option<orbital_core_base::collections::IndexMap<_, _>>>()?;
            Some(OperatorTypeRef::Tagged(OperatorTypeRefKind::Object {
                fields,
                open: *open,
                optional: optional.clone(),
            }))
        }
        OperatorTypeRef::Tagged(_) => Some(type_ref.clone()),
    }
}

/// A declared record, list or scalar as the table's own type language; a part that is none of them is `any`, which the
/// check never judges.
fn declared_shape(ty: &OirType) -> Option<OperatorTypeRef> {
    let any = || OperatorTypeRef::Primitive("any".to_string());
    Some(match ty {
        OirType::String => OperatorTypeRef::Primitive("string".to_string()),
        OirType::Number | OirType::Integer => OperatorTypeRef::Primitive("number".to_string()),
        OirType::Boolean => OperatorTypeRef::Primitive("boolean".to_string()),
        OirType::Optional { inner } => declared_shape(inner).unwrap_or_else(any),
        OirType::Array { inner } => OperatorTypeRef::Tagged(OperatorTypeRefKind::Array {
            of: Box::new(declared_shape(inner).unwrap_or_else(any)),
        }),
        OirType::Struct { fields, additional } => OperatorTypeRef::Tagged(OperatorTypeRefKind::Object {
            fields: fields
                .iter()
                .map(|f| (f.name.clone(), declared_shape(&f.field_type).unwrap_or_else(any)))
                .collect(),
            open: Some(additional.is_some()),
            optional: Vec::new(),
        }),
        _ => return None,
    })
}

fn names_unspelled_type(type_ref: &OperatorTypeRef) -> bool {
    match type_ref {
        OperatorTypeRef::Primitive(name) => !matches!(name.as_str(), "string" | "number" | "boolean" | "any"),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => names_unspelled_type(of),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. }) => fields.values().any(names_unspelled_type),
        OperatorTypeRef::Tagged(_) => false,
    }
}

fn call_has_key(op_name: &str, args: &[SExpression]) -> Result<bool, orbital_core_base::language_data::LanguageDataError> {
    if let Some(op) = orbital_core_base::os::OsOp::from_name(op_name) {
        let (_, envelope) =
            orbital_core_base::os::split_envelope(op, args.get(1..).unwrap_or_default())?;
        return Ok(envelope
            .is_some_and(|options| !matches!(options.get("key"), None | Some(SExpression::Null))));
    }
    Ok(call_has_key_outside_os(op_name, args))
}

fn call_has_key_outside_os(op_name: &str, args: &[SExpression]) -> bool {
    match op_name {
        "browser/page-facts" | "random-bytes" | "fetch" => matches!(
            args.get(2),
            Some(SExpression::Object(options)) if !matches!(options.get("key"), None | Some(SExpression::Null))
        ),
        // Agent-port and program ops take their emit options last at any arity (`program/dispatch`'s inbound ask
        // is two arguments, its address form four): the key is the one beside `emit`.
        op if orbital_core_base::agent_ports::is_agent_port_operator(op)
            || orbital_core_base::ir::is_substrate_operator(op) =>
        {
            args.iter()
                .skip(1)
                .rev()
                .find_map(|arg| match arg {
                    SExpression::Object(options) if options.contains_key("emit") => {
                        Some(&**options)
                    }
                    _ => None,
                })
                .is_some_and(|options| {
                    !matches!(options.get("key"), None | Some(SExpression::Null))
                })
        }
        _ => matches!(
            args.last(),
            Some(SExpression::Object(options))
                if args.len() > 4 && !matches!(options.get("key"), None | Some(SExpression::Null))
        ),
    }
}

fn stdin_has_message_route(args: &[SExpression]) -> Result<bool, orbital_core_base::language_data::LanguageDataError> {
    let (_, envelope) = orbital_core_base::os::split_envelope(
        orbital_core_base::os::OsOp::StdinRead,
        args.get(1..).unwrap_or_default(),
    )?;
    let Some(SExpression::Object(routes)) = envelope.and_then(|options| options.get("emit")) else {
        return Ok(false);
    };
    Ok(!matches!(routes.get("onMessage"), None | Some(SExpression::Null)))
}

fn with_os_key(
    op_name: &str,
    keyed: bool,
    fields: Option<Vec<PayloadField>>,
) -> Option<Vec<PayloadField>> {
    let mut fields = fields?;
    if orbital_core_base::os::OsOp::from_name(op_name).is_some() {
        fields.retain(|field| field.name != "key");
        if keyed {
            fields.push(scalar_field("key", "string"));
            fields.sort_by(|a, b| a.name.cmp(&b.name));
        }
    }
    Some(fields)
}

/// The payload an operator call site puts on `emit.failure`, or `None` (do not
/// check) when its failure shape is not decidable here.
pub fn produced_failure_payload(
    op_name: &str,
    args: &[SExpression],
) -> Result<Option<Vec<PayloadField>>, orbital_core_base::language_data::LanguageDataError> {
    let keyed = call_has_key(op_name, args)?;
    let variant = match (op_name, persist_action(args)) {
        ("persist", Some(action)) => CallVariant::PersistAction(action),
        _ => CallVariant::Plain,
    };
    Ok(with_os_key(
        op_name,
        keyed,
        produced_to_fields(failure_payload(op_name, variant, keyed)),
    ))
}

/// The payload an operator call site puts on `emit.onMessage` (an `http` `stream`).
pub fn produced_message_payload(
    op_name: &str,
    args: &[SExpression],
) -> Result<Option<Vec<PayloadField>>, orbital_core_base::language_data::LanguageDataError> {
    let keyed = call_has_key(op_name, args)?;
    Ok(with_os_key(op_name, keyed, produced_to_fields(message_payload(op_name))))
}
