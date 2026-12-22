//! Renaming the type names a trait's payloads carry: the one walker behind a binding's `type_renames`
//! (body type name to use-site type name) and the compiler's retyping of a pulled type alias.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use std::collections::BTreeSet;

use crate::collections::IndexMap;
use crate::schema::non_empty::NonEmptyText;
use crate::schema::types::{PayloadField, TraitDefinition};

/// Retype every entity name `renames` maps in a payload shape: the field type token (`E`, `[E]`, `E?`), its
/// `entity` marker, its projection, and the nested items and properties. Answers the targets it wrote, sorted.
pub fn rename_types_in_payload_fields(fields: &mut [PayloadField], renames: &IndexMap<String, String>) -> Vec<String> {
    let mut used = BTreeSet::new();
    rename_tokens(fields, renames, &mut used);
    used.into_iter().collect()
}

/// True when `renames` would change a payload schema of the trait's events or emits.
pub fn trait_types_change(td: &TraitDefinition, renames: &IndexMap<String, String>) -> bool {
    td.state_machine.events.iter().flatten().any(|event| event.payload_schema.as_ref().is_some_and(|fields| tokens_change(fields, renames)))
        || td.emits.iter().flat_map(|emits| emits.iter()).any(|emit| emit.payload_schema.as_ref().is_some_and(|fields| tokens_change(fields, renames)))
}

fn tokens_change(fields: &[PayloadField], subs: &IndexMap<String, String>) -> bool {
    fields.iter().any(|f| {
        rename_type_token(&f.field_type, subs).is_some_and(|(renamed, _)| renamed != f.field_type)
            || f.entity.as_deref().and_then(|e| subs.get(e).map(|to| to != e)).unwrap_or(false)
            || f.projected_from.as_ref().is_some_and(|p| subs.get(&p.type_name).is_some_and(|to| *to != p.type_name))
            || f.items.as_ref().is_some_and(|item| tokens_change(std::slice::from_ref(&**item), subs))
            || f.properties.as_ref().is_some_and(|nested| tokens_change(nested, subs))
            || f.additional_properties.as_ref().is_some_and(|item| tokens_change(std::slice::from_ref(&**item), subs))
    })
}

/// Retype the payload schemas of a trait's events and emits by `renames`; a trait they do not change is left untouched.
pub fn rename_types_in_trait(td: &mut TraitDefinition, renames: &IndexMap<String, String>) {
    if !trait_types_change(td, renames) {
        return;
    }
    td.state_machine.edit(|machine| {
        for event in machine.events.iter_mut().flatten() {
            if let Some(payload) = event.payload_schema.as_mut() {
                payload.edit(|fields| {
                    rename_types_in_payload_fields(fields, renames);
                });
            }
        }
    });
    if let Some(emits) = td.emits.as_mut() {
        emits.edit(|emits| {
            for emit in emits.iter_mut() {
                if let Some(payload) = emit.payload_schema.as_mut() {
                    payload.edit(|fields| {
                        rename_types_in_payload_fields(fields, renames);
                    });
                }
            }
        });
    }
}

fn rename_tokens(fields: &mut [PayloadField], subs: &IndexMap<String, String>, used: &mut BTreeSet<String>) {
    for f in fields.iter_mut() {
        if let Some((renamed, to)) = rename_type_token(&f.field_type, subs) {
            f.field_type = renamed;
            used.insert(to);
        }
        if let Some(to) = f.entity.as_deref().and_then(|e| subs.get(e)) {
            used.insert(to.clone());
            if let Ok(entity) = NonEmptyText::new(to.clone()) {
                f.entity = Some(entity);
            }
        }
        if let Some(projection) = f.projected_from.as_mut() {
            if let Some(to) = subs.get(&projection.type_name) {
                used.insert(to.clone());
                projection.type_name = to.clone();
            }
        }
        if let Some(items) = f.items.as_mut() {
            items.edit(|item| rename_tokens(std::slice::from_mut(item), subs, used));
        }
        if let Some(props) = f.properties.as_mut() {
            props.edit(|nested| rename_tokens(nested, subs, used));
        }
        if let Some(extra) = f.additional_properties.as_mut() {
            extra.edit(|item| rename_tokens(std::slice::from_mut(item), subs, used));
        }
    }
}

/// `E`, `[E]`, `E?` or `[E?]` with `E` renamed through `subs`, and the name it was renamed to.
fn rename_type_token(token: &str, subs: &IndexMap<String, String>) -> Option<(String, String)> {
    let (list, inner) = match token.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        Some(inner) => (true, inner),
        None => (false, token),
    };
    let (name, optional) = match inner.strip_suffix('?') {
        Some(name) => (name, "?"),
        None => (inner, ""),
    };
    let to = subs.get(name)?;
    let renamed = if list { format!("[{to}{optional}]") } else { format!("{to}{optional}") };
    Some((renamed, to.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renames() -> IndexMap<String, String> {
        let mut map = IndexMap::default();
        map.insert("Task".to_string(), "Job".to_string());
        map
    }

    #[test]
    fn a_type_token_keeps_its_list_and_optional_marks() {
        let subs = renames();
        assert_eq!(rename_type_token("Task", &subs), Some(("Job".into(), "Job".into())));
        assert_eq!(rename_type_token("[Task?]", &subs), Some(("[Job?]".into(), "Job".into())));
        assert_eq!(rename_type_token("Task?", &subs), Some(("Job?".into(), "Job".into())));
        assert_eq!(rename_type_token("Other", &subs), None);
    }

    fn trait_with(payload_type: &str) -> TraitDefinition {
        crate::json_value::from_json_value(&serde_json::json!({
            "name": "T", "linkedEntity": "Row",
            "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}],
                "events": [{"key": "GO", "payloadSchema": [{"name": "v", "type": "object", "properties": [{"name": "w", "type": payload_type}]}]}],
                "transitions": [{"from": "idle", "to": "idle", "event": "GO"}]
            }
        }))
        .expect("trait")
    }

    #[test]
    fn a_trait_naming_a_renamed_type_changes() {
        let mut td = trait_with("[Task]");
        assert!(trait_types_change(&td, &renames()));
        rename_types_in_trait(&mut td, &renames());
        assert!(!trait_types_change(&td, &renames()));
        assert!(serde_json::to_string(&td).expect("serializes").contains("[Job]"));
    }

    #[test]
    fn control_a_trait_naming_no_renamed_type_does_not_change() {
        assert!(!trait_types_change(&trait_with("string"), &renames()));
    }

    #[test]
    fn nested_payload_fields_are_retyped_and_the_targets_answered() {
        let mut fields: Vec<PayloadField> = crate::json_value::from_json_value(&serde_json::json!([
            {"name": "a", "type": "[Task]", "properties": [{"name": "b", "type": "Task?"}]},
            {"name": "c", "type": "string"}
        ]))
        .expect("payload fields");
        let used = rename_types_in_payload_fields(&mut fields, &renames());
        assert_eq!(used, vec!["Job".to_string()]);
        assert_eq!(fields[0].field_type, "[Job]");
        assert_eq!(fields[0].properties.as_ref().expect("properties")[0].field_type, "Job?");
        assert_eq!(fields[1].field_type, "string");
    }
}
