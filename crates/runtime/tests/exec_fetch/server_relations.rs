// EXEC-FETCH-6 (P-074): `fetch … { include }` is retired and fails loudly, and a fetch without it returns ids
// (std-relation-include attaches related rows). The kernel injects no relation options: a form asks for its own (EXEC-FETCH-7).

use orbital_core_base::json_value::from_json_value;
use std::sync::Arc;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use {orbital_core_runtime::effects::response::{EventRequest, EventResponse}, orbital_core_base::schema::types::OrbitalSchema};
use serde_json::{json, Value as Json};
use std::collections::HashMap;

fn note_entity() -> Json {
    json!({
        "name": "Note", "persistence": "persistent",
        "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" },
        "fields": [
            { "name": "id", "type": "string", "primaryKey": true },
            { "name": "content", "type": "string" },
            { "name": "replies", "type": "relation", "relation": { "entity": "Note", "cardinality": "many" } }
        ]
    })
}

fn list_trait() -> Json {
    json!({
        "name": "NoteList", "linkedEntity": "Note",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "LOAD",
                "effects": [["fetch", "Note", { "include": ["replies"], "emit": { "success": "NotesLoaded" } }]] }]
        }
    })
}

fn notes_schema(note_is_primary: bool) -> OrbitalSchema {
    let task = json!({ "name": "Task", "persistence": "persistent", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" }, "fields": [{ "name": "id", "type": "string" }] });
    let mut orbital = json!({ "name": "NotesOrbital", "traits": [list_trait()] });
    if note_is_primary {
        orbital["entity"] = note_entity();
    } else {
        orbital["entity"] = task;
        orbital["auxiliaryEntities"] = json!([note_entity()]);
    }
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [orbital] })).unwrap()
}

type Store = HashMap<String, Vec<Json>>;

fn drive(
    server: &EmbeddedServer,
    orbital: &str,
    request: EventRequest,
    store: &Store,
) -> EventResponse {
    let mut progress = server.start(orbital, request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| IoReply {
                        id: pending.id,
                        answer: match pending.request {
                            IoRequest::ListRows { entity_type, .. } => IoAnswer::Rows(Ok(store
                                .get(&entity_type)
                                .into_iter()
                                .flatten()
                                .map(|r| Arc::new(from_json_value(&r).unwrap()))
                                .collect())),
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
                            other => panic!("the fixture asks for {other:?}"),
                        },
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn failed_load(note_is_primary: bool) -> Vec<String> {
    let server = EmbeddedServer::new(notes_schema(note_is_primary)).unwrap();
    let store = Store::from([("Note".to_string(), vec![note("c", "child", &[]), note("t", "top", &["c"])])]);
    let request = EventRequest { event: "LOAD".to_string(), target_trait: Some("NoteList".to_string()), ..Default::default() };
    let response = drive(&server, "NotesOrbital", request, &store);
    assert!(response.emitted_events.iter().all(|e| e.event != "NotesLoaded"), "no rows were delivered");
    response.effect_results.iter().flatten().filter(|r| !r.success).filter_map(|r| r.error.clone()).chain(response.error.clone()).collect()
}

fn note(id: &str, content: &str, replies: &[&str]) -> Json {
    json!({ "id": id, "content": content, "replies": replies })
}

#[test]
fn p_074_a_fetch_carrying_include_fails_naming_the_retired_mechanism() {
    for primary in [true, false] {
        let errors = failed_load(primary);
        assert!(errors.iter().any(|e| e.contains("P-074") && e.contains("std-relation-include")), "{errors:?}");
    }
}

#[test]
fn control_a_fetch_without_include_leaves_ids() {
    let mut schema = notes_schema(true);
    let mut value = serde_json::to_value(&mut schema).unwrap();
    value["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] =
        json!([["fetch", "Note", { "emit": { "success": "NotesLoaded" } }]]);
    let schema: OrbitalSchema = from_json_value(&value).unwrap();
    let server = EmbeddedServer::new(schema).unwrap();
    let store = Store::from([(
        "Note".to_string(),
        vec![note("c", "child", &[]), note("t", "top", &["c"])],
    )]);
    let request = EventRequest {
        event: "LOAD".to_string(),
        target_trait: Some("NoteList".to_string()),
        ..Default::default()
    };
    let response = drive(&server, "NotesOrbital", request, &store);
    let data = response.emitted_events[0].payload.clone().unwrap();
    let rows = serde_json::to_value(data.get_path("data").unwrap()).unwrap();
    let t = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["content"] == json!("top"))
        .unwrap();
    assert_eq!(t["replies"], json!(["c"]));
}


fn editor_schema(display: Option<&str>) -> OrbitalSchema {
    editor_schema_with(display, json!({ "type": "form-section", "mode": "edit", "fields": ["title", "assignee"] }))
}

fn editor_schema_with(display: Option<&str>, form: Json) -> OrbitalSchema {
    let relation = match display {
        Some(field) => json!({ "entity": "Staff", "cardinality": "one", "display": field }),
        None => json!({ "entity": "Staff", "cardinality": "one" }),
    };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "StaffOrbital",
              "entity": { "name": "Staff", "persistence": "persistent", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" }, "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
              "traits": [] },
            { "name": "TaskOrbital",
              "entity": { "name": "Task", "persistence": "persistent", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" }, "fields": [
                  { "name": "id", "type": "string" }, { "name": "title", "type": "string" },
                  { "name": "assignee", "type": "relation", "relation": relation }
              ] },
              "traits": [{
                  "name": "editor", "linkedEntity": "Task",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN",
                          "effects": [["render-ui", "modal", { "type": "stack", "children": [
                              form,
                              { "type": "detail-panel", "fields": [{ "key": "title" }, { "key": "assignee" }] },
                              { "type": "table-view", "columns": [{ "key": "title" }, { "key": "assigneeCol", "field": "assignee" }] }
                          ] }]]}]
                  }
              }] }
        ]
    }))
    .unwrap()
}

fn staff() -> Store {
    Store::from([(
        "Staff".to_string(),
        vec![
            json!({ "id": "s1", "name": "Ada" }),
            json!({ "id": "s2", "title": "Grace" }),
        ],
    )])
}

/// The record form of a std modal names its fields through a knob (`fields: @config.fields`), so the compiler's
/// resolve-time stamp never sees them; the kernel stamps the rendered form from the trait's entity instead.
fn knob_form_schema() -> OrbitalSchema {
    let mut schema = serde_json::to_value(editor_schema(Some("name"))).unwrap();
    let editor = &mut schema["orbitals"][1]["traits"][0];
    editor["config"] = json!({ "formFields": { "type": "array", "items": { "type": "string" }, "default": ["title", "assignee"] } });
    editor["stateMachine"]["transitions"][0]["effects"] =
        json!([["render-ui", "modal", { "type": "form-section", "mode": "edit", "fields": "@config.formFields" }]]);
    from_json_value(&schema).unwrap()
}

#[test]
fn a_form_whose_fields_come_from_a_knob_renders_each_field_with_its_declared_type() {
    let server = EmbeddedServer::new(knob_form_schema()).unwrap();
    let request = EventRequest { event: "OPEN".to_string(), target_trait: Some("editor".to_string()), ..Default::default() };
    let response = drive(&server, "TaskOrbital", request, &staff());
    let render = serde_json::to_value(response.client_effects()[0].clone()).unwrap();
    let fields = render[2]["fields"].as_array().unwrap_or_else(|| panic!("{render}"));
    assert_eq!(fields[0]["name"], "title", "{render}");
    assert_eq!(fields[0]["type"], "string", "{render}");
    assert_eq!(fields[1]["type"], "relation", "{render}");
    assert_eq!(fields[1]["relation"]["entity"], "Staff", "{render}");
}

#[test]
fn control_a_form_field_the_entity_does_not_declare_stays_as_written() {
    let mut schema = serde_json::to_value(knob_form_schema()).unwrap();
    schema["orbitals"][1]["traits"][0]["config"]["formFields"]["default"] = json!(["title", "notAField"]);
    let server = EmbeddedServer::new(from_json_value(&schema).unwrap()).unwrap();
    let request = EventRequest { event: "OPEN".to_string(), target_trait: Some("editor".to_string()), ..Default::default() };
    let response = drive(&server, "TaskOrbital", request, &staff());
    let render = serde_json::to_value(response.client_effects()[0].clone()).unwrap();
    assert_eq!(render[2]["fields"][1], "notAField", "{render}");
}
