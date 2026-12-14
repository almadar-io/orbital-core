//! A field typed `@user` names the composed program's `[identity]` entity; with none, it holds the viewer's id as text.

use orbital_core_base::policy::bind_user_relations;
use orbital_core_base::schema::{parse_schema, EntityRef, FieldType};
use serde_json::json;

fn program(with_identity: bool) -> orbital_core_base::schema::OrbitalSchema {
    let mut entities = vec![json!({ "name": "Note", "fields": [
        { "name": "id", "type": "string" },
        { "name": "owner", "type": "relation", "relation": { "entity": "@user" } },
        { "name": "topic", "type": "relation", "relation": { "entity": "Topic" } }
    ] })];
    if with_identity {
        entities.push(json!({ "name": "Person", "id": "e-person", "identity": true, "fields": [{ "name": "id", "type": "string" }] }));
    }
    let primary = entities.remove(0);
    parse_schema(&json!({ "name": "Owned", "orbitals": [{ "name": "Notes", "entity": primary, "auxiliaryEntities": entities, "traits": [] }] }).to_string()).unwrap()
}

fn field(schema: &orbital_core_base::schema::OrbitalSchema, name: &str) -> (FieldType, Option<(String, Option<String>)>) {
    let EntityRef::Inline(def) = &schema.orbitals[0].entity else { panic!("inline") };
    let f = def.fields.iter().find(|f| f.name.as_deref() == Some(name)).unwrap();
    (f.field_type.clone(), f.relation.as_ref().map(|r| (r.entity.clone(), r.entity_id.clone())))
}

#[test]
fn a_user_field_becomes_a_relation_to_the_identity_entity() {
    let mut schema = program(true);
    bind_user_relations(&mut schema);
    assert_eq!(field(&schema, "owner"), (FieldType::Relation, Some(("Person".to_string(), Some("e-person".to_string())))));
    assert_eq!(field(&schema, "topic").1, Some(("Topic".to_string(), None)), "control: another relation is untouched");
}

#[test]
fn with_no_identity_entity_a_user_field_holds_the_viewer_id_as_text() {
    let mut schema = program(false);
    bind_user_relations(&mut schema);
    assert_eq!(field(&schema, "owner"), (FieldType::String, None));
}

#[test]
fn an_atom_that_only_expects_a_named_identity_binds_to_that_name() {
    let schema_json = json!({ "name": "Owned", "orbitals": [{ "name": "Notes",
        "entity": { "name": "Note", "fields": [
            { "name": "id", "type": "string" },
            { "name": "owner", "type": "relation", "relation": { "entity": "@user" } }
        ] },
        "expects": [{ "kind": "identity", "name": "User" }],
        "traits": [] }] });
    let mut schema = parse_schema(&schema_json.to_string()).unwrap();
    bind_user_relations(&mut schema);
    assert_eq!(field(&schema, "owner"), (FieldType::Relation, Some(("User".to_string(), None))));
}
