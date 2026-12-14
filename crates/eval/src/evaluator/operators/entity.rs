//! `entity/relations`: the relation fields an entity declares, read from the program's schema.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::macros::*;
use super::*;
use orbital_core_base::schema::types::FieldType;
use orbital_core_base::value::ValueMap;

pub struct EntityRelationsOp;
impl StrictOperator for EntityRelationsOp {
    fn apply(&self, args: &[&Value], ctx: &BindingContext) -> EvalResult {
        require_arity!(args, "entity/relations", == 1);
        let name = args[0].text()?;
        let Some(definition) = ctx.entity_definition(name) else {
            return Err(OrbitalError::Eval(EvalError::InvalidArgument(format!(
                "entity/relations: `{name}` is not a declared entity"
            ))));
        };
        let text = |value: &str| Value::String(value.to_string().into());
        let relations = definition
            .fields
            .iter()
            .filter(|field| matches!(field.field_type, FieldType::Relation))
            .filter_map(|field| {
                let field_name = field.name.as_deref().filter(|n| !n.is_empty())?;
                let relation = field.relation.as_ref()?;
                let cardinality = match &relation.cardinality {
                    Some(c) => serde_json::to_value(c).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
                    None => "one".to_string(),
                };
                Some(Value::object(ValueMap::from_iter([
                    ("field".into(), text(field_name)),
                    ("entity".into(), text(&relation.entity)),
                    ("cardinality".into(), text(&cardinality)),
                    ("display".into(), text(relation.display.as_deref().unwrap_or_default())),
                ])))
            })
            .collect::<Vec<_>>();
        Ok(Value::Array(relations.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::types::EntityDefinition;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn task() -> EntityDefinition {
        from_json_value(&serde_json::json!({
            "name": "Task", "persistence": "runtime",
            "fields": [
                { "name": "id", "type": "string" },
                { "name": "title", "type": "string" },
                { "name": "assignee", "type": "relation", "relation": { "entity": "Staff", "cardinality": "one", "display": "name" } },
                { "name": "watchers", "type": "relation", "relation": { "entity": "Staff", "cardinality": "many" } },
                { "name": "parent", "type": "relation", "relation": { "entity": "Task" } }
            ]
        }))
        .unwrap()
    }

    fn ctx() -> BindingContext {
        let mut ctx = BindingContext::new();
        ctx.set_entity_definitions(Arc::new(HashMap::from([("Task".to_string(), Arc::new(task()))])));
        ctx
    }

    fn run(expr: serde_json::Value, ctx: &BindingContext) -> EvalResult {
        eval_expr(&from_json_value(&expr).unwrap(), ctx)
    }

    #[test]
    fn the_declared_relation_fields_come_back_typed_in_declaration_order() {
        let out = serde_json::to_value(run(serde_json::json!(["entity/relations", "Task"]), &ctx()).unwrap()).unwrap();
        assert_eq!(
            out,
            serde_json::json!([
                { "field": "assignee", "entity": "Staff", "cardinality": "one", "display": "name" },
                { "field": "watchers", "entity": "Staff", "cardinality": "many", "display": "" },
                { "field": "parent", "entity": "Task", "cardinality": "one", "display": "" }
            ])
        );
    }

    #[test]
    fn an_entity_with_no_relation_fields_has_an_empty_list() {
        let mut ctx = BindingContext::new();
        let plain: EntityDefinition = from_json_value(&serde_json::json!({ "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] })).unwrap();
        ctx.set_entity_definitions(Arc::new(HashMap::from([("Note".to_string(), Arc::new(plain))])));
        let out = serde_json::to_value(run(serde_json::json!(["entity/relations", "Note"]), &ctx).unwrap()).unwrap();
        assert_eq!(out, serde_json::json!([]));
    }

    #[test]
    fn a_name_that_is_no_declared_entity_is_an_error_never_an_empty_list() {
        let err = run(serde_json::json!(["entity/relations", "Ghost"]), &ctx()).unwrap_err().to_string();
        assert!(err.contains("Ghost") && err.contains("not a declared entity"), "{err}");
    }

    #[test]
    fn a_wrong_arity_is_refused() {
        assert!(run(serde_json::json!(["entity/relations"]), &ctx()).is_err());
    }
}
