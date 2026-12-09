// `fetch … { include }` hydrates relations (a self-relation as a whole tree that stops at a repeated
// ancestor) and a server `render-ui` ships `relationsData` for the relation fields its form / detail /
// column-bearing nodes list. JS twins: `populate-self-relation-depth`, `populate-relations-auxiliary-entity`,
// `relation-options-injection` in `almadar-runtime/test`.

use orbital_core_base::json_value::from_json_value;
use std::sync::Arc;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use {orbital_core_runtime::effects::response::{EventRequest, EventResponse}, orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::{json, Value as Json};
use std::collections::HashMap;

fn note_entity() -> Json {
    json!({
        "name": "Note", "persistence": "persistent",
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
    let task = json!({ "name": "Task", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }] });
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
                            IoRequest::ListRows { entity_type } => IoAnswer::Rows(Ok(store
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

fn load(note_is_primary: bool, notes: Vec<Json>) -> Json {
    let server = EmbeddedServer::new(notes_schema(note_is_primary)).unwrap();
    let store = Store::from([("Note".to_string(), notes)]);
    let request = EventRequest {
        event: "LOAD".to_string(),
        target_trait: Some("NoteList".to_string()),
        ..Default::default()
    };
    let response = drive(&server, "NotesOrbital", request, &store);
    let loaded = response
        .emitted_events
        .iter()
        .find(|e| e.event == "NotesLoaded")
        .and_then(|e| e.payload.clone())
        .expect("NotesLoaded");
    serde_json::to_value(loaded.get_path("data").unwrap()).unwrap()
}

/// `row` as `{ content, replies: [tree…] }`.
fn tree(row: &Json) -> Json {
    let replies: Vec<Json> = row["replies"]
        .as_array()
        .map(|rs| rs.iter().filter(|r| r.is_object()).map(tree).collect())
        .unwrap_or_default();
    json!({ "content": row["content"], "replies": replies })
}

fn top(rows: &Json, content: &str) -> Json {
    tree(
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["content"] == json!(content))
            .unwrap(),
    )
}

fn note(id: &str, content: &str, replies: &[&str]) -> Json {
    json!({ "id": id, "content": content, "replies": replies })
}

#[test]
fn a_reply_to_a_reply_is_loaded_under_its_parent() {
    let rows = load(
        true,
        vec![
            note("g", "grandchild", &[]),
            note("c", "child", &["g"]),
            note("t", "top", &["c"]),
        ],
    );
    assert_eq!(
        top(&rows, "top"),
        json!({ "content": "top", "replies": [{ "content": "child", "replies": [{ "content": "grandchild", "replies": [] }] }] })
    );
}

#[test]
fn control_a_one_level_reply_is_loaded_as_before() {
    let rows = load(
        true,
        vec![note("c", "child", &[]), note("t", "top", &["c"])],
    );
    assert_eq!(
        top(&rows, "top"),
        json!({ "content": "top", "replies": [{ "content": "child", "replies": [] }] })
    );
}

#[test]
fn a_cycle_stops_at_the_repeated_ancestor_and_stays_serializable() {
    let rows = load(true, vec![note("a", "a", &["b"]), note("b", "b", &["a"])]);
    assert!(serde_json::to_string(&rows).is_ok());
    assert_eq!(
        top(&rows, "a"),
        json!({ "content": "a", "replies": [{ "content": "b", "replies": [] }] })
    );
}

#[test]
fn a_post_listing_itself_as_a_reply_hydrates_no_replies() {
    let rows = load(true, vec![note("a", "a", &["a"])]);
    assert_eq!(top(&rows, "a"), json!({ "content": "a", "replies": [] }));
}

#[test]
fn an_auxiliary_entitys_self_relation_is_hydrated_to_rows() {
    let rows = load(
        false,
        vec![note("c", "a reply", &[]), note("t", "top", &["c"])],
    );
    assert_eq!(
        top(&rows, "top"),
        json!({ "content": "top", "replies": [{ "content": "a reply", "replies": [] }] })
    );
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

fn owned_task_schema() -> OrbitalSchema {
    let task = json!({ "name": "Task", "persistence": "persistent", "fields": [
        { "name": "id", "type": "string", "primaryKey": true },
        { "name": "ownerId", "type": "relation", "relation": { "entity": "Person", "cardinality": "one" } }
    ]});
    let person = json!({ "name": "Person", "persistence": "persistent", "fields": [
        { "name": "id", "type": "string", "primaryKey": true },
        { "name": "name", "type": "string" }
    ]});
    let list = json!({
        "name": "TaskList", "linkedEntity": "Task",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "LOAD",
                "effects": [["fetch", "Task", { "include": ["owner"], "emit": { "success": "TasksLoaded" } }]] }]
        }
    });
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
        { "name": "TasksOrbital", "entity": task, "auxiliaryEntities": [person], "traits": [list] }
    ]}))
    .unwrap()
}

/// Loads the tasks with their owners, answering every ask from `store`; the asks are logged.
fn load_owned_tasks(person_queries: bool, tasks: Vec<Json>) -> (Json, Vec<IoRequest>) {
    let server = EmbeddedServer::new(owned_task_schema()).unwrap();
    let full = serde_json::to_string(&orbital_core_runtime::row_query::QueryCapabilities::full()).unwrap();
    server.set_capabilities_json("Task", &full, "null").unwrap();
    if person_queries {
        server.set_capabilities_json("Person", &full, "null").unwrap();
    }
    let store = Store::from([
        ("Task".to_string(), tasks),
        ("Person".to_string(), vec![
            json!({ "id": "p1", "name": "Ana" }),
            json!({ "id": "p2", "name": "Luka" }),
            json!({ "id": "p3", "name": "Maja" }),
        ]),
    ]);
    let rows_of = |entity: &str| -> Vec<Arc<Value>> {
        store.get(entity).into_iter().flatten().map(|r| Arc::new(from_json_value(r).unwrap())).collect()
    };
    let request = EventRequest { event: "LOAD".to_string(), target_trait: Some("TaskList".to_string()), ..Default::default() };
    let mut log = Vec::new();
    let mut progress = server.start("TasksOrbital", request).unwrap();
    let response = loop {
        match progress {
            ServerProgress::Done(response) => break response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| {
                        log.push(pending.request.clone());
                        IoReply {
                            id: pending.id,
                            answer: match pending.request {
                                IoRequest::ListRows { entity_type } => IoAnswer::Rows(Ok(rows_of(&entity_type))),
                                IoRequest::QueryRows { entity_type, query, .. } => IoAnswer::Page(
                                    orbital_core_runtime::row_query::run_query(&rows_of(&entity_type), &query),
                                ),
                                IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
                                other => panic!("the fixture asks for {other:?}"),
                            },
                        }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    };
    let loaded = response.emitted_events.iter().find(|e| e.event == "TasksLoaded").and_then(|e| e.payload.clone()).expect("TasksLoaded");
    (serde_json::to_value(loaded.get_path("data").unwrap()).unwrap(), log)
}

fn owner_names(rows: &Json) -> Vec<(String, Json)> {
    let mut names: Vec<(String, Json)> = rows.as_array().unwrap().iter()
        .map(|r| (r["id"].as_str().unwrap().to_string(), r["owner"]["name"].clone()))
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    names
}

#[test]
fn an_include_asks_a_querying_store_for_the_related_ids_only_never_the_whole_table() {
    let (rows, log) = load_owned_tasks(true, vec![
        json!({ "id": "t1", "ownerId": "p1" }),
        json!({ "id": "t2", "ownerId": "p2" }),
        json!({ "id": "t3", "ownerId": "p1" }),
    ]);
    assert_eq!(owner_names(&rows), vec![
        ("t1".to_string(), json!("Ana")), ("t2".to_string(), json!("Luka")), ("t3".to_string(), json!("Ana")),
    ]);
    assert!(!log.iter().any(|r| matches!(r, IoRequest::ListRows { entity_type } if entity_type == "Person")), "{log:?}");
    let person_filters: Vec<Json> = log.iter().filter_map(|r| match r {
        IoRequest::QueryRows { entity_type, query, .. } if entity_type == "Person" => Some(serde_json::to_value(&query.filter).unwrap()),
        _ => None,
    }).collect();
    assert_eq!(person_filters, vec![json!({ "kind": "member", "field": "id", "values": ["p1", "p2"] })]);
}

#[test]
fn control_an_include_from_a_store_that_declares_no_query_lists_the_table_as_before() {
    let (rows, log) = load_owned_tasks(false, vec![json!({ "id": "t1", "ownerId": "p3" })]);
    assert_eq!(owner_names(&rows), vec![("t1".to_string(), json!("Maja"))]);
    assert!(log.iter().any(|r| matches!(r, IoRequest::ListRows { entity_type } if entity_type == "Person")), "{log:?}");
}

#[test]
fn edge_an_include_whose_rows_point_nowhere_asks_nothing_of_the_related_store() {
    let (rows, log) = load_owned_tasks(true, vec![json!({ "id": "t1" }), json!({ "id": "t2", "ownerId": "" })]);
    assert_eq!(owner_names(&rows), vec![("t1".to_string(), Json::Null), ("t2".to_string(), Json::Null)]);
    assert!(!log.iter().any(|r| matches!(r, IoRequest::ListRows { entity_type } | IoRequest::QueryRows { entity_type, .. } if entity_type == "Person")), "{log:?}");
}

fn editor_schema(display: Option<&str>) -> OrbitalSchema {
    let relation = match display {
        Some(field) => json!({ "entity": "Staff", "cardinality": "one", "display": field }),
        None => json!({ "entity": "Staff", "cardinality": "one" }),
    };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "StaffOrbital",
              "entity": { "name": "Staff", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
              "traits": [] },
            { "name": "TaskOrbital",
              "entity": { "name": "Task", "persistence": "persistent", "fields": [
                  { "name": "id", "type": "string" }, { "name": "title", "type": "string" },
                  { "name": "assignee", "type": "relation", "relation": relation }
              ] },
              "traits": [{
                  "name": "editor", "linkedEntity": "Task",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN",
                          "effects": [["render-ui", "modal", { "type": "stack", "children": [
                              { "type": "form-section", "mode": "edit", "fields": ["title", "assignee"] },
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

fn open(display: Option<&str>) -> Json {
    let server = EmbeddedServer::new(editor_schema(display)).unwrap();
    let request = EventRequest {
        event: "OPEN".to_string(),
        target_trait: Some("editor".to_string()),
        ..Default::default()
    };
    let response = drive(&server, "TaskOrbital", request, &staff());
    serde_json::to_value(response.client_effects()[0].clone()).unwrap()
}

#[test]
fn form_detail_and_column_nodes_carry_the_relation_options_labelled_by_the_declared_display_field() {
    let render = open(Some("name"));
    let children = render[2]["children"].as_array().unwrap();
    for node in children {
        assert_eq!(
            node["relationsData"]["assignee"],
            json!([{ "value": "s1", "label": "Ada" }, { "value": "s2", "label": "s2" }]),
            "{node}"
        );
    }
    assert!(children[2]["relationsData"].get("assigneeCol").is_none());
}

#[test]
fn control_a_relation_without_a_declared_display_field_is_labelled_by_the_record_id_never_a_guessed_field() {
    let render = open(None);
    for node in render[2]["children"].as_array().unwrap() {
        assert_eq!(
            node["relationsData"]["assignee"],
            json!([{ "value": "s1", "label": "s1" }, { "value": "s2", "label": "s2" }]),
            "{node}"
        );
    }
}

#[test]
fn edge_the_display_field_is_read_from_the_target_row_whatever_its_name() {
    let render = open(Some("title"));
    let labels: Vec<_> = render[2]["children"][0]["relationsData"]["assignee"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["label"].clone())
        .collect();
    assert_eq!(labels, [json!("s1"), json!("Grace")]);
}

#[test]
fn control_a_node_without_relation_fields_and_the_wrapper_stay_untouched() {
    let render = open(Some("name"));
    assert!(render[2].get("relationsData").is_none());
    let _: Value = from_json_value(&render).unwrap();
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

fn scoped_open(form: Json) -> Json {
    let schema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "StaffOrbital",
              "entity": { "name": "Staff", "persistence": "persistent", "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }, { "name": "team", "type": "string" }] },
              "traits": [] },
            { "name": "TaskOrbital",
              "entity": { "name": "Task", "persistence": "persistent", "fields": [
                  { "name": "id", "type": "string" }, { "name": "team", "type": "string" },
                  { "name": "assignee", "type": "relation", "relation": { "entity": "Staff", "cardinality": "one", "display": "name" } }
              ] },
              "traits": [{
                  "name": "editor", "linkedEntity": "Task",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN",
                          "effects": [["render-ui", "modal", form]]}]
                  }
              }] }
        ]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema).unwrap();
    let store = Store::from([(
        "Staff".to_string(),
        vec![
            json!({ "id": "s1", "name": "Ada", "team": "red" }),
            json!({ "id": "s2", "name": "Grace" }),
        ],
    )]);
    let request = EventRequest { event: "OPEN".to_string(), target_trait: Some("editor".to_string()), ..Default::default() };
    let response = drive(&server, "TaskOrbital", request, &store);
    serde_json::to_value(response.client_effects()[0].clone()).unwrap()
}

#[test]
fn a_form_naming_a_relation_scope_gets_each_option_stamped_with_that_field_of_its_row() {
    let render = scoped_open(json!({ "type": "form-section", "mode": "create", "fields": ["team", "assignee"], "relationScopes": { "assignee": "team" } }));
    assert_eq!(render[2]["relationsData"]["assignee"][0], json!({ "value": "s1", "label": "Ada", "scope": "red" }));
}

#[test]
fn control_a_form_without_relation_scopes_gets_plain_value_and_label_options() {
    let render = scoped_open(json!({ "type": "form-section", "mode": "create", "fields": ["team", "assignee"] }));
    assert_eq!(render[2]["relationsData"]["assignee"][0], json!({ "value": "s1", "label": "Ada" }));
}

#[test]
fn edge_a_row_without_the_scoped_field_gets_no_scope_never_an_empty_one() {
    let render = scoped_open(json!({ "type": "form-section", "mode": "create", "fields": ["team", "assignee"], "relationScopes": { "assignee": "team" } }));
    assert_eq!(render[2]["relationsData"]["assignee"][1], json!({ "value": "s2", "label": "Grace" }));
}
