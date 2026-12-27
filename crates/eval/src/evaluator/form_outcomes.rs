//! A form's conditions on the one evaluator: which rules a change runs, what is hidden, offered and cleared.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::collections::BTreeMap;

use orbital_core_base::error::{EvalError, OrbitalError};
use orbital_core_base::form::{
    FormCalculationOutcomeWire, FormOptionWire, FormOutcomesWire, FormRulesWire, FormValuesWire,
    FormViolationOutcomeWire,
};
use orbital_core_base::schema::sexpr::SExpression;
use orbital_core_base::str_utils::js_number_string;
use orbital_core_base::value::{Value, ValueMap};

use crate::evaluator::{BindingContext, BindingContextBuilder, Evaluator};

/// The outcomes of a form's rules against the values it holds. A rule that fails fails the call, named.
pub fn form_outcomes(
    rules: &FormRulesWire,
    values: &FormValuesWire,
) -> Result<FormOutcomesWire, OrbitalError> {
    let evaluator = Evaluator::new();
    let entity = entity_of(values);
    let ctx = context_of(entity.clone());
    let mut outcomes = FormOutcomesWire {
        data: submit_data(rules, values),
        emptied: emptied_fields(rules, values),
        ..FormOutcomesWire::default()
    };

    if let Some(changed) = &values.changed {
        for calculation in &rules.hidden_calculations {
            if !calculation.trigger_fields.contains(changed) {
                continue;
            }
            let value = evaluator
                .evaluate(&calculation.expression, &ctx)
                .map_err(|e| failed(format_args!("hiddenCalculations.{}", calculation.variable_name), e))?;
            outcomes.calculations.push(FormCalculationOutcomeWire {
                variable_name: calculation.variable_name.clone(),
                value,
            });
        }
        for (index, trigger) in rules.violation_triggers.iter().enumerate() {
            let met = evaluator
                .evaluate_guard(&trigger.condition, &ctx)
                .map_err(|e| failed(format_args!("violationTriggers[{index}]"), e))?;
            if met {
                outcomes.violations.push(FormViolationOutcomeWire {
                    field_id: trigger.field_id.as_ref().unwrap_or(changed).clone(),
                    violation: trigger.violation.clone(),
                });
            }
        }
    }

    for (name, condition) in &rules.conditional_fields {
        match literal_field_condition(condition) {
            Some(LiteralCondition::False) => continue,
            Some(LiteralCondition::Null) => return Err(no_verdict(name, "null")),
            Some(LiteralCondition::Zero) => return Err(no_verdict(name, "0")),
            Some(LiteralCondition::EmptyText) => return Err(no_verdict(name, "\"\"")),
            None => {}
        }
        let holds = evaluator
            .evaluate_guard(condition, &ctx)
            .map_err(|e| failed(format_args!("conditionalFields.{name}"), e))?;
        if !holds {
            outcomes.hidden_fields.push(name.clone());
        }
    }

    for (name, condition) in &rules.conditions {
        let holds = evaluator
            .evaluate_guard(condition, &ctx)
            .map_err(|e| failed(format_args!("conditions.{name}"), e))?;
        if !holds {
            outcomes.unmet.push(name.clone());
        }
    }

    // Sections sharing an id share one verdict, the last declared condition's.
    let mut sections: BTreeMap<&str, bool> = BTreeMap::new();
    for section in &rules.sections {
        let Some(condition) = section.condition.as_ref().filter(|c| section_condition_declared(c)) else {
            continue;
        };
        let holds = evaluator
            .evaluate_guard(condition, &ctx)
            .map_err(|e| failed(format_args!("sections.{}.condition", section.id), e))?;
        sections.insert(&section.id, holds);
    }
    outcomes.hidden_sections = sections
        .into_iter()
        .filter(|(_, holds)| !holds)
        .map(|(id, _)| id.to_string())
        .collect();

    if !rules.relation_options.is_empty() {
        let mut with_relations = entity;
        with_relations.insert("relationsData".into(), relations_value(values));
        let ctx = context_of(with_relations);
        for (name, expression) in &rules.relation_options {
            let offered = evaluator
                .evaluate(expression, &ctx)
                .map_err(|e| failed(format_args!("relationOptions.{name}"), e))?;
            let options = options_of(&offered);
            let loading = values.relations_loading.get(name) == Some(&true);
            if !loading && pick_withdrawn(values.form_values.get(name.as_str()), &options) {
                outcomes.cleared.push(name.clone());
            }
            outcomes.options.insert(name.clone(), options);
        }
    }

    Ok(outcomes)
}

/// Declared defaults, under the bound row, under the values held now. A held `null` is an emptied field.
fn submit_data(rules: &FormRulesWire, values: &FormValuesWire) -> ValueMap {
    let mut data = ValueMap::default();
    for field in &rules.fields {
        if let Some(value) = &field.default_value {
            data.insert(field.name.clone().into(), value.clone());
        }
    }
    for (key, value) in values.initial_values.iter().chain(values.form_values.iter()) {
        data.insert(key.clone(), value.clone());
    }
    data
}

/// A held `null` the bound row did not already hold, in a field whose type cannot be empty.
fn emptied_fields(rules: &FormRulesWire, values: &FormValuesWire) -> Vec<String> {
    rules
        .fields
        .iter()
        .filter(|field| {
            field.nullable == Some(false)
                && matches!(values.form_values.get(field.name.as_str()), Some(Value::Null))
                && !matches!(values.initial_values.get(field.name.as_str()), Some(Value::Null))
        })
        .map(|field| field.name.clone())
        .collect()
}

/// `@entity`: the form's bags, with the host's entity fields spread over them.
fn entity_of(values: &FormValuesWire) -> ValueMap {
    let mut entity = ValueMap::default();
    entity.insert("formValues".into(), Value::object(values.form_values.clone()));
    entity.insert("globalVariables".into(), Value::object(values.global_variables.clone()));
    entity.insert("localVariables".into(), Value::object(values.local_variables.clone()));
    for (key, value) in values.entity.iter() {
        entity.insert(key.clone(), value.clone());
    }
    entity
}

fn context_of(entity: ValueMap) -> BindingContext {
    BindingContextBuilder::new()
        .entity(Value::object(entity))
        // G-CROSS-1267: `@state = "active"` is a value no program declares.
        .state(Value::string("active"))
        .build()
}

fn failed(rule: core::fmt::Arguments<'_>, error: OrbitalError) -> OrbitalError {
    OrbitalError::Eval(EvalError::InvalidArgument(format!("form rule {rule}: {error}")))
}

/// The falsy literals a field condition can be: `false` shows the field, the others are no verdict.
enum LiteralCondition {
    False,
    Null,
    Zero,
    EmptyText,
}

fn literal_field_condition(condition: &SExpression) -> Option<LiteralCondition> {
    match condition {
        SExpression::Bool(false) => Some(LiteralCondition::False),
        SExpression::Null => Some(LiteralCondition::Null),
        SExpression::Number(number) if *number == 0.0 => Some(LiteralCondition::Zero),
        SExpression::String(text) if text.is_empty() => Some(LiteralCondition::EmptyText),
        _ => None,
    }
}

fn no_verdict(field: &str, literal: &str) -> OrbitalError {
    OrbitalError::Eval(EvalError::InvalidArgument(format!(
        "form rule conditionalFields.{field}: {literal} is no verdict"
    )))
}

/// A section whose condition is `null`, `false`, `0` or `""` declares none, and is shown.
fn section_condition_declared(condition: &SExpression) -> bool {
    match condition {
        SExpression::Null => false,
        SExpression::Bool(flag) => *flag,
        SExpression::Number(number) => *number != 0.0 && !number.is_nan(),
        SExpression::String(text) => !text.is_empty(),
        SExpression::Array(_) | SExpression::Object(_) => true,
    }
}

fn relations_value(values: &FormValuesWire) -> Value {
    let mut relations = ValueMap::default();
    for (name, rows) in &values.relations_data {
        let rows: Vec<Value> = rows.iter().map(|row| Value::object(row.clone())).collect();
        relations.insert(name.clone().into(), Value::array(rows));
    }
    Value::object(relations)
}

/// The options an expression answered: a result that is no list offers none.
fn options_of(offered: &Value) -> Vec<FormOptionWire> {
    let Value::Array(items) = offered else {
        return Vec::new();
    };
    items.view().iter().filter_map(|item| option_of(&item)).collect()
}

/// An item without a text `value` and `label` is not an option, and is left out.
fn option_of(item: &Value) -> Option<FormOptionWire> {
    let Value::Object(row) = item else {
        return None;
    };
    let (Some(Value::String(value)), Some(Value::String(label))) = (row.get("value"), row.get("label")) else {
        return None;
    };
    let scope = match row.get("scope") {
        Some(Value::String(scope)) => Some(scope.clone().into_inner()),
        _ => None,
    };
    Some(FormOptionWire {
        value: value.clone().into_inner(),
        label: label.clone().into_inner(),
        scope,
    })
}

/// Whether the field holds a pick that no option carries. Empty, list and record values are no pick.
fn pick_withdrawn(current: Option<&Value>, options: &[FormOptionWire]) -> bool {
    let picked = match current {
        None | Some(Value::Null) => return false,
        Some(Value::String(text)) if text.is_empty() => return false,
        Some(Value::String(text)) => text.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => js_number_string(*number),
        Some(Value::Int(int)) => int.to_string(),
        Some(
            Value::Array(_)
            | Value::Object(_)
            | Value::Bytes(_)
            | Value::Blob(_)
            | Value::Lambda(_)
            | Value::Sealed(_),
        ) => return false,
    };
    !options.iter().any(|option| option.value == picked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::{json, Value as Json};

    fn run(rules: Json, values: Json) -> Result<FormOutcomesWire, OrbitalError> {
        let rules: FormRulesWire = from_json_value(&rules).unwrap();
        let values: FormValuesWire = from_json_value(&values).unwrap();
        form_outcomes(&rules, &values)
    }

    fn outcomes(rules: Json, values: Json) -> Json {
        serde_json::to_value(run(rules, values).unwrap()).unwrap()
    }

    #[test]
    fn a_submit_carries_defaults_under_the_bound_row_under_the_held_values() {
        let rules = json!({ "fields": [
            { "name": "status", "defaultValue": "todo" },
            { "name": "owner", "defaultValue": null },
            { "name": "title", "defaultValue": "untitled" },
            { "name": "note" },
        ] });
        let answered = outcomes(
            rules,
            json!({ "initialValues": { "id": "7", "title": "Old", "kept": "k" }, "formValues": { "title": "New" } }),
        );
        assert_eq!(answered["data"], json!({ "status": "todo", "owner": null, "id": "7", "title": "New", "kept": "k" }));
    }

    #[test]
    fn an_emptied_field_is_submitted_empty_over_the_row_and_the_default() {
        let answered = outcomes(
            json!({ "fields": [{ "name": "qty", "defaultValue": 3 }] }),
            json!({ "initialValues": { "qty": 5 }, "formValues": { "qty": null } }),
        );
        assert_eq!(answered["data"], json!({ "qty": null }));
    }

    fn emptied(field: Json, values: Json) -> Json {
        outcomes(json!({ "fields": [field] }), values)["emptied"].clone()
    }

    #[test]
    fn an_emptied_number_that_cannot_be_empty_is_named() {
        let values = json!({ "initialValues": { "qty": 5 }, "formValues": { "qty": null } });
        assert_eq!(emptied(json!({ "name": "qty", "nullable": false }), values), json!(["qty"]));
    }

    #[test]
    fn an_emptied_relation_that_cannot_be_empty_is_named() {
        let values = json!({ "initialValues": { "ownerId": "u1" }, "formValues": { "ownerId": null } });
        assert_eq!(emptied(json!({ "name": "ownerId", "nullable": false }), values), json!(["ownerId"]));
    }

    #[test]
    fn control_an_optional_or_undeclared_number_may_be_emptied_and_is_submitted_null() {
        let values = json!({ "initialValues": { "qty": 5 }, "formValues": { "qty": null } });
        for field in [json!({ "name": "qty", "nullable": true }), json!({ "name": "qty" })] {
            let answered = outcomes(json!({ "fields": [field] }), values.clone());
            assert_eq!(answered["emptied"], json!([]));
            assert_eq!(answered["data"], json!({ "qty": null }));
        }
    }

    #[test]
    fn control_empty_text_false_an_empty_list_an_untouched_default_and_a_row_null_are_not_emptied() {
        let field = json!({ "name": "v", "nullable": false, "defaultValue": 0 });
        for values in [
            json!({ "formValues": { "v": "" } }),
            json!({ "formValues": { "v": false } }),
            json!({ "formValues": { "v": [] } }),
            json!({}),
            json!({ "initialValues": { "v": null }, "formValues": { "v": null } }),
        ] {
            assert_eq!(emptied(field.clone(), values), json!([]));
        }
    }

    #[test]
    fn control_a_form_with_no_fields_or_values_submits_nothing() {
        assert_eq!(outcomes(json!({}), json!({}))["data"], json!({}));
    }

    fn kind_is_car() -> Json {
        json!(["=", "@entity.formValues.kind", "car"])
    }

    #[test]
    fn a_conditional_field_is_hidden_exactly_while_its_condition_is_false() {
        let rules = json!({ "conditionalFields": { "plate": kind_is_car(), "kept": false } });
        let hidden = outcomes(rules.clone(), json!({ "formValues": { "kind": "bike" } }));
        assert_eq!(hidden["hiddenFields"], json!(["plate"]));
        let shown = outcomes(rules, json!({ "formValues": { "kind": "car" } }));
        assert_eq!(shown["hiddenFields"], json!([]));
    }

    fn field_of(condition: Json) -> Result<FormOutcomesWire, OrbitalError> {
        run(json!({ "conditionalFields": { "plate": condition } }), json!({}))
    }

    fn assert_no_verdict(condition: Json) {
        let said = field_of(condition).unwrap_err().to_string();
        assert!(said.contains("conditionalFields.plate"), "{said}");
    }

    #[test]
    fn a_literal_false_field_condition_shows_the_field() {
        assert!(field_of(json!(false)).unwrap().hidden_fields.is_empty());
    }

    #[test]
    fn a_literal_zero_field_condition_fails() {
        assert_no_verdict(json!(0));
    }

    #[test]
    fn a_literal_empty_text_field_condition_fails() {
        assert_no_verdict(json!(""));
    }

    #[test]
    fn a_literal_null_field_condition_fails() {
        assert_no_verdict(Json::Null);
    }

    #[test]
    fn a_field_with_no_condition_is_shown() {
        assert!(outcomes(json!({ "conditionalFields": {} }), json!({}))["hiddenFields"] == json!([]));
    }

    fn section_of(section: Json) -> Vec<String> {
        run(json!({ "sections": [section] }), json!({})).unwrap().hidden_sections
    }

    #[test]
    fn a_literal_false_section_condition_shows_the_section() {
        assert!(section_of(json!({ "id": "s", "condition": false })).is_empty());
    }

    #[test]
    fn a_literal_zero_section_condition_shows_the_section() {
        assert!(section_of(json!({ "id": "s", "condition": 0 })).is_empty());
    }

    #[test]
    fn a_literal_empty_text_section_condition_shows_the_section() {
        assert!(section_of(json!({ "id": "s", "condition": "" })).is_empty());
    }

    #[test]
    fn a_literal_null_section_condition_shows_the_section() {
        assert!(section_of(json!({ "id": "s", "condition": null })).is_empty());
    }

    #[test]
    fn a_section_with_no_condition_is_shown() {
        assert!(section_of(json!({ "id": "s" })).is_empty());
    }

    #[test]
    fn a_malformed_relation_row_is_left_out_and_fails_nothing() {
        let rules = json!({ "relationOptions": { "model": "@entity.relationsData.model" } });
        let answered = outcomes(
            rules,
            json!({ "relationsData": { "model": [{ "value": "1" }, { "value": 2, "label": "Two" }, { "value": "3", "label": "C" }] } }),
        );
        assert_eq!(answered["options"], json!({ "model": [{ "value": "3", "label": "C" }] }));
    }

    #[test]
    fn a_plain_condition_is_unmet_exactly_while_it_is_false_a_literal_false_included() {
        let rules = json!({ "conditions": { "never": false, "car": kind_is_car() } });
        let bike = outcomes(rules.clone(), json!({ "formValues": { "kind": "bike" } }));
        assert_eq!(bike["unmet"], json!(["car", "never"]));
        let car = outcomes(rules, json!({ "formValues": { "kind": "car" } }));
        assert_eq!(car["unmet"], json!(["never"]));
    }

    #[test]
    fn a_section_is_hidden_exactly_while_its_condition_is_false() {
        let rules = json!({ "sections": [
            { "id": "car", "condition": kind_is_car(), "title": "Car" },
            { "id": "always" },
            { "id": "blank", "condition": "" },
        ] });
        let hidden = outcomes(rules.clone(), json!({ "formValues": { "kind": "bike" } }));
        assert_eq!(hidden["hiddenSections"], json!(["car"]));
        let shown = outcomes(rules, json!({ "formValues": { "kind": "car" } }));
        assert_eq!(shown["hiddenSections"], json!([]));
    }

    #[test]
    fn a_calculation_runs_only_for_a_change_to_a_trigger_field() {
        let rules = json!({ "hiddenCalculations": [{
            "variableName": "HG_TOTAL",
            "expression": ["+", "@entity.formValues.a", "@entity.globalVariables.b"],
            "triggerFields": ["a"],
        }] });
        let values = |changed: Json| {
            json!({ "formValues": { "a": 2 }, "globalVariables": { "b": 3 }, "changed": changed })
        };
        let ran = run(rules.clone(), values(json!("a"))).unwrap();
        assert_eq!(ran.calculations.len(), 1);
        assert_eq!(ran.calculations[0].variable_name, "HG_TOTAL");
        assert_eq!(ran.calculations[0].value.as_number(), Some(5.0));
        assert!(run(rules.clone(), values(json!("other"))).unwrap().calculations.is_empty());
        assert!(run(rules, values(Json::Null)).unwrap().calculations.is_empty());
    }

    #[test]
    fn a_met_violation_names_its_field_and_only_a_change_raises_it() {
        let rules = json!({ "violationTriggers": [
            { "condition": kind_is_car(), "violation": { "law": "L1" } },
            { "condition": kind_is_car(), "violation": { "law": "L2" }, "fieldId": "plate" },
        ] });
        let raised = outcomes(rules.clone(), json!({ "formValues": { "kind": "car" }, "changed": "kind" }));
        assert_eq!(
            raised["violations"],
            json!([
                { "fieldId": "kind", "violation": { "law": "L1" } },
                { "fieldId": "plate", "violation": { "law": "L2" } },
            ])
        );
        let unmet = outcomes(rules.clone(), json!({ "formValues": { "kind": "bike" }, "changed": "kind" }));
        assert_eq!(unmet["violations"], json!([]));
        let painted = outcomes(rules, json!({ "formValues": { "kind": "car" } }));
        assert_eq!(painted["violations"], json!([]));
    }

    fn model_rules() -> Json {
        json!({ "relationOptions": { "model": [
            "array/filter",
            "@entity.relationsData.model",
            ["fn", "o", ["=", "@o.scope", "@entity.formValues.make"]],
        ] } })
    }

    fn model_values(form: Json, loading: bool) -> Json {
        json!({
            "formValues": form,
            "relationsData": { "model": [
                { "value": "2", "label": "Two", "scope": "a" },
                { "value": "true", "label": "Yes", "scope": "a" },
                { "value": "9", "label": "Nine", "scope": "b" },
            ] },
            "relationsLoading": { "model": loading },
        })
    }

    #[test]
    fn relation_options_are_filtered_by_the_form_and_only_declared_fields_have_them() {
        let answered = outcomes(model_rules(), model_values(json!({ "make": "b" }), false));
        assert_eq!(
            answered["options"],
            json!({ "model": [{ "value": "9", "label": "Nine", "scope": "b" }] })
        );
        let none = outcomes(json!({}), model_values(json!({ "make": "b" }), false));
        assert_eq!(none["options"], json!({}));
    }

    #[test]
    fn a_result_that_is_no_list_or_an_item_without_a_label_offers_nothing() {
        let rules = json!({ "relationOptions": {
            "a": "@entity.formValues.a",
            "b": "@entity.formValues.rows",
        } });
        let answered = outcomes(
            rules,
            json!({ "formValues": { "a": "text", "rows": [{ "value": "1" }, { "value": "2", "label": "B" }] } }),
        );
        assert_eq!(answered["options"], json!({ "a": [], "b": [{ "value": "2", "label": "B" }] }));
        assert_eq!(answered["cleared"], json!(["a"]));
    }

    #[test]
    fn a_pick_no_longer_offered_is_cleared() {
        let cleared = |model: Json, loading: bool| {
            outcomes(model_rules(), model_values(json!({ "make": "a", "model": model }), loading))["cleared"].clone()
        };
        assert_eq!(cleared(json!("9"), false), json!(["model"]));
        assert_eq!(cleared(json!(9), false), json!(["model"]));
        assert_eq!(cleared(json!(false), false), json!(["model"]));
        assert_eq!(cleared(json!("2"), false), json!([]));
        assert_eq!(cleared(json!(2), false), json!([]));
        assert_eq!(cleared(json!(2.0), false), json!([]));
        assert_eq!(cleared(json!(true), false), json!([]));
        assert_eq!(cleared(json!("9"), true), json!([]));
        assert_eq!(cleared(json!(""), false), json!([]));
        assert_eq!(cleared(Json::Null, false), json!([]));
        assert_eq!(cleared(json!({ "id": "9" }), false), json!([]));
        assert_eq!(cleared(json!(["9"]), false), json!([]));
    }

    #[test]
    fn a_rule_that_fails_fails_the_call_and_names_itself() {
        let message = |rules: Json| {
            run(rules, json!({ "formValues": { "kind": "car" }, "changed": "kind" }))
                .unwrap_err()
                .to_string()
        };
        let broken = json!(["array/filter", [1], true]);
        let not_a_verdict = json!("@entity.formValues.kind");
        for (rules, named) in [
            (json!({ "conditionalFields": { "plate": not_a_verdict } }), "conditionalFields.plate"),
            (json!({ "conditions": { "it": not_a_verdict } }), "conditions.it"),
            (json!({ "sections": [{ "id": "s", "condition": not_a_verdict }] }), "sections.s.condition"),
            (
                json!({ "violationTriggers": [{ "condition": not_a_verdict, "violation": {} }] }),
                "violationTriggers[0]",
            ),
            (
                json!({ "hiddenCalculations": [{ "variableName": "V", "expression": broken, "triggerFields": ["kind"] }] }),
                "hiddenCalculations.V",
            ),
            (json!({ "relationOptions": { "model": broken } }), "relationOptions.model"),
        ] {
            let said = message(rules);
            assert!(said.contains(named), "{named}: {said}");
        }
    }

    #[test]
    fn relations_data_is_bound_for_relation_options_only() {
        let values = model_values(json!({ "make": "a" }), false);
        let condition = json!({ "conditionalFields": { "f": ["=", "@entity.relationsData", null] } });
        assert_eq!(outcomes(condition, values.clone())["hiddenFields"], json!([]));
        assert_eq!(outcomes(model_rules(), values)["options"]["model"].as_array().map(Vec::len), Some(2));
    }
}
