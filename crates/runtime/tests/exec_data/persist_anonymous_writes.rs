//! EXEC-FIELD-4: in a program that declares an `[identity]` entity, a signed-out viewer's own step writes only what
//! `@<op> anyone` opens; a predicate it happens to satisfy (`sender = @user.id` with sender "anonymous"), `none` or no
//! directive refuses it (G-CROSS-925). Program-session steps and programs with no identity entity are unchanged.

use crate::support::{door, identity};
use orbital_core_base::bus_event::ServerEffectCode;
use orbital_core_base::effect_types::{Effect, EffectOutcome, EffectResult, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{BlockingHost, IoReply, IoRequest};
use serde_json::json;
use std::sync::Arc;

fn v(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn owner_rule() -> serde_json::Value {
    json!(["=", "@entity.sender", "@user.id"])
}

fn program_or_owner() -> serde_json::Value {
    json!(["or", ["=", "@user.program", true], owner_rule()])
}

fn program_step(kernel: &RuntimeKernel, event: &str, payload: serde_json::Value) -> EffectResult {
    let ran = door::run(&kernel.program_turn(), "Writer", None, event, v(payload)).unwrap();
    persist_of(&ran.iter().find(|(t, _)| t == "Writer").expect("Writer stepped").1.effect_results)
}

fn entity(name: &str, collection: &str, rules: serde_json::Value) -> serde_json::Value {
    let mut e = json!({ "name": name, "persistence": "persistent", "collection": collection,
        "fields": [{ "name": "id", "type": "string" }, { "name": "sender", "type": "string" }, { "name": "body", "type": "string" }] });
    if let (Some(e), serde_json::Value::Object(rules)) = (e.as_object_mut(), rules) {
        e.extend(rules);
    }
    e
}

fn writes(name: &str) -> Vec<serde_json::Value> {
    let route = json!({ "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } });
    vec![
        json!({ "from": "idle", "to": "idle", "event": format!("ADD_{name}"), "effects": [["persist", "create", name, "@payload.data", route]] }),
        json!({ "from": "idle", "to": "idle", "event": format!("EDIT_{name}"), "effects": [["persist", "update", name, "@payload.data", route]] }),
        json!({ "from": "idle", "to": "idle", "event": format!("DROP_{name}"), "effects": [["persist", "delete", name, "@payload.id", route]] }),
        json!({ "from": "idle", "to": "idle", "event": format!("READ_{name}"), "effects": [["persist", "read", name, "@payload.id", route]] }),
    ]
}

/// `Message` is owner-scoped by a predicate, `Inquiry` is open to anyone, `Note` states nothing and `Open` states
/// `true` for every write. `Composer` is a page trait (a viewer's step); `Writer` is a `boot` trait stating `stepOwner: program` (the program's step).
fn schema() -> OrbitalSchema {
    let entities = [
        entity("Message", "messages", json!({ "read_policy": owner_rule(), "create_policy": owner_rule(), "update_policy": owner_rule(), "delete_policy": owner_rule() })),
        entity("Inquiry", "inquiries", json!({ "access_waivers": { "create_anyone": true, "update_anyone": true, "delete_anyone": true } })),
        entity("Note", "notes", json!({})),
        entity("Open", "open", json!({ "create_policy": true, "update_policy": true, "delete_policy": true })),
        entity("Ledger", "ledger", json!({ "read_policy": program_or_owner(), "create_policy": program_or_owner(), "update_policy": program_or_owner(), "delete_policy": program_or_owner() })),
    ];
    let writer: Vec<serde_json::Value> = ["Message", "Note", "Ledger"].iter().flat_map(|name| writes(name)).collect();
    let transitions: Vec<serde_json::Value> =
        ["Message", "Inquiry", "Note", "Open"].iter().flat_map(|name| writes(name)).collect();
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": entities[0].clone(),
            "auxiliaryEntities": [entities[1].clone(), entities[2].clone(), entities[3].clone(), entities[4].clone()],
            "traits": [{ "name": "Composer", "linkedEntity": "Message",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": transitions } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Composer" }] }]
        }, {
            "name": "Jobs",
            "entity": entities[0].clone(),
            "traits": [{ "name": "Writer", "linkedEntity": "Message",
                "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": writer } }],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }]
        }]
    }))
    .unwrap()
}

fn kernel(cache: &Arc<InMemoryEntityCache>, with_identity: bool) -> std::sync::Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, crate::support::config());
    kernel.register_schema(schema()).unwrap();
    if with_identity {
        identity::enable(&kernel, &[]);
    }
    kernel
}

fn row(id: &str, sender: &str) -> serde_json::Value {
    json!({ "id": id, "sender": sender, "body": "hi" })
}

fn persist_of(results: &[EffectResult]) -> EffectResult {
    results.iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported").clone()
}

fn step(kernel: &RuntimeKernel, session: Option<&str>, event: &str, payload: serde_json::Value) -> EffectResult {
    let outcomes = door::run(&kernel.host_turn(session), "Composer", None, event, v(payload)).unwrap();
    persist_of(&outcomes.iter().find(|(t, _)| t == "Composer").expect("Composer stepped").1.effect_results)
}

fn refused(persist: &EffectResult, line: &str) {
    assert!(matches!(persist.outcome, EffectOutcome::Failed), "{persist:?}");
    assert_eq!(persist.code, Some(ServerEffectCode::Denied), "{persist:?}");
    let error = persist.error.as_deref().unwrap_or("");
    assert!(error.contains("the anonymous viewer may not write") && error.contains(line), "{error}");
}

fn executed(persist: &EffectResult) {
    assert!(matches!(persist.outcome, EffectOutcome::Executed), "{persist:?}");
}

#[test]
fn the_anonymous_viewers_create_is_refused_although_it_satisfies_the_owner_predicate() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    refused(&step(&kernel, Some("s1"), "ADD_Message", json!({ "data": row("m1", "anonymous") })), "`@create anyone` on `Message`");
    assert!(cache.find("Message", "m1").unwrap().is_none(), "no row");
}

#[test]
fn control_anyone_opens_the_create_update_and_delete_to_the_anonymous_viewer() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    executed(&step(&kernel, Some("s1"), "ADD_Inquiry", json!({ "data": row("q1", "anonymous") })));
    executed(&step(&kernel, Some("s1"), "EDIT_Inquiry", json!({ "data": { "id": "q1", "body": "more" } })));
    executed(&step(&kernel, Some("s1"), "DROP_Inquiry", json!({ "id": "q1" })));
    assert!(cache.find("Inquiry", "q1").unwrap().is_none());
}

#[test]
fn the_anonymous_viewers_update_and_delete_are_refused_and_the_row_is_kept() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    cache.write("Message", "m1", &v(row("m1", "anonymous"))).unwrap();
    refused(&step(&kernel, Some("s1"), "EDIT_Message", json!({ "data": { "id": "m1", "body": "changed" } })), "`@update anyone`");
    refused(&step(&kernel, Some("s1"), "DROP_Message", json!({ "id": "m1" })), "`@delete anyone`");
    let kept = cache.find("Message", "m1").unwrap().expect("the row is kept");
    assert_eq!(kept.get_path("body").as_deref(), Some(&Value::string("hi")));
}

#[test]
fn an_entity_with_no_write_rule_or_an_open_predicate_refuses_the_anonymous_viewer() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    refused(&step(&kernel, Some("s1"), "ADD_Note", json!({ "data": row("n1", "x") })), "`@create anyone` on `Note`");
    refused(&step(&kernel, Some("s1"), "ADD_Open", json!({ "data": row("w1", "x") })), "`@create anyone` on `Open`");
    assert!(cache.find("Note", "n1").unwrap().is_none() && cache.find("Open", "w1").unwrap().is_none());
}

#[test]
fn control_a_signed_in_viewer_is_unchanged() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    let turn = kernel.host_turn(Some("s1"));
    identity::sign_in(&turn, "u1", json!({}));
    executed(&step(&kernel, Some("s1"), "ADD_Message", json!({ "data": row("m1", "u1") })));
    let other = step(&kernel, Some("s1"), "ADD_Message", json!({ "data": row("m2", "u2") }));
    assert!(matches!(other.outcome, EffectOutcome::Failed), "the owner predicate still decides: {other:?}");
    assert!(!other.error.as_deref().unwrap_or("").contains("anonymous viewer"), "{other:?}");
    let note = step(&kernel, Some("s1"), "ADD_Note", json!({ "data": row("n1", "u1") }));
    assert!(matches!(note.outcome, EffectOutcome::Failed) && note.error.as_deref().unwrap_or("").contains("deny by default"), "an entity stating no @create refuses a viewer's write: {note:?}");
    executed(&step(&kernel, Some("s1"), "ADD_Open", json!({ "data": row("w1", "u1") })));
}

#[test]
fn control_a_program_session_step_is_not_the_anonymous_viewer() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    let ran = door::run(&kernel.program_turn(), "Writer", None, "ADD_Message", v(json!({ "data": row("m1", "anonymous") }))).unwrap();
    let persist = ran.iter().flat_map(|(_, r)| r.effect_results.iter()).find(|r| matches!(r.effect, Effect::Persist { .. })).cloned();
    executed(&persist.expect("the program step persisted"));
    assert!(cache.find("Message", "m1").unwrap().is_some());
}

#[test]
fn r3_a_program_step_is_refused_where_the_policy_does_not_name_it() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    let denied = |persist: EffectResult, rule: &str| {
        assert_eq!(persist.code, Some(ServerEffectCode::Denied), "{persist:?}");
        assert!(persist.error.as_deref().unwrap_or("").contains(rule), "{persist:?}");
    };
    denied(program_step(&kernel, "ADD_Note", json!({ "data": row("n1", "x") })), "states no @Create rule");
    assert!(cache.find("Note", "n1").unwrap().is_none());
    cache.write("Note", "n1", &v(row("n1", "x"))).unwrap();
    denied(program_step(&kernel, "EDIT_Note", json!({ "data": { "id": "n1", "body": "changed" } })), "states no @Update rule");
    denied(program_step(&kernel, "DROP_Note", json!({ "id": "n1" })), "states no @Delete rule");
    let kept = cache.find("Note", "n1").unwrap().expect("the row is kept");
    assert_eq!(kept.get_path("body").as_deref(), Some(&Value::string("hi")));
}

#[test]
fn control_r3_a_policy_naming_the_program_admits_its_read_and_write() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    executed(&program_step(&kernel, "ADD_Ledger", json!({ "data": row("l1", "u1") })));
    executed(&program_step(&kernel, "EDIT_Ledger", json!({ "data": { "id": "l1", "body": "more" } })));
    executed(&program_step(&kernel, "READ_Ledger", json!({ "id": "l1" })));
    executed(&program_step(&kernel, "DROP_Ledger", json!({ "id": "l1" })));
    assert!(cache.find("Ledger", "l1").unwrap().is_none());
}

/// EXEC-FIELD-3: `persist read` is a door of the read gate; the entity's `@read` hides another viewer's row from it.
#[test]
fn a_persist_read_of_another_viewers_row_is_refused_and_returns_no_row() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    cache.write("Message", "m1", &v(row("m1", "u1"))).unwrap();
    let other = {
        let turn = kernel.host_turn(Some("s2"));
        identity::sign_in(&turn, "u2", json!({}));
        step(&kernel, Some("s2"), "READ_Message", json!({ "id": "m1" }))
    };
    assert!(matches!(other.outcome, EffectOutcome::Failed), "{other:?}");
    assert_eq!(other.code, Some(ServerEffectCode::NotFound), "{other:?}");
    assert!(other.return_value.is_none(), "no row: {other:?}");
    let owner = {
        let turn = kernel.host_turn(Some("s1"));
        identity::sign_in(&turn, "u1", json!({}));
        step(&kernel, Some("s1"), "READ_Message", json!({ "id": "m1" }))
    };
    executed(&owner);
    assert_eq!(owner.return_value.as_ref().and_then(|row| row.get_path("sender")).as_deref(), Some(&Value::string("u1")), "control: the owner reads its own row");
}

#[test]
fn control_a_program_with_no_identity_entity_keeps_todays_writes() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, false);
    executed(&step(&kernel, Some("s1"), "ADD_Message", json!({ "data": row("m1", "anonymous") })));
    executed(&step(&kernel, Some("s1"), "ADD_Open", json!({ "data": row("w1", "x") })));
    executed(&step(&kernel, Some("s1"), "DROP_Open", json!({ "id": "w1" })));
}

fn served(event: &str, data: serde_json::Value) -> (InMemoryEntityCache, Vec<IoRequest>) {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    identity::enable(server.kernel(), &[]);
    let store = InMemoryEntityCache::new();
    let request = EventRequest {
        event: event.to_string(),
        target_trait: Some("Composer".to_string()),
        payload: Some(v(json!({ "data": data }))),
        ..Default::default()
    };
    let mut asked = Vec::new();
    let mut progress = server.start("Main", request).unwrap();
    for _ in 0..16 {
        match progress {
            ServerProgress::Done(_) => return (store, asked),
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .iter()
                    .map(|p| {
                        asked.push(p.request.clone());
                        IoReply {
                            id: p.id,
                            answer: BlockingHost { source: &store as &dyn EntitySource, service: None, substrate: None }.answer(&p.request),
                        }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
    panic!("the flight does not settle");
}

fn write_asks(asked: &[IoRequest]) -> usize {
    asked.iter().filter(|r| matches!(r, IoRequest::CreateRow { .. } | IoRequest::WriteRow { .. } | IoRequest::WriteRows { .. })).count()
}

#[test]
fn twin_the_embedded_server_asks_no_write_for_a_request_with_no_bearer() {
    let (store, asked) = served("ADD_Message", row("m1", "anonymous"));
    assert_eq!(write_asks(&asked), 0, "{asked:?}");
    assert!(store.list("messages").unwrap().is_empty());
}

#[test]
fn control_the_embedded_server_writes_what_anyone_opens() {
    let (store, asked) = served("ADD_Inquiry", row("q1", "anonymous"));
    assert!(write_asks(&asked) > 0, "{asked:?}");
    assert!(store.find("inquiries", "q1").unwrap().is_some(), "the host keys the row by the store the ask names");
}

/// Who is the anonymous viewer is the kernel's binding, never a reading of `@user.id`.
#[test]
fn control_a_signed_in_subject_whose_id_is_anonymous_is_not_the_anonymous_viewer() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel(&cache, true);
    let turn = kernel.host_turn(Some("s1"));
    identity::sign_in(&turn, "anonymous", json!({}));
    executed(&step(&kernel, Some("s1"), "ADD_Message", json!({ "data": row("m1", "anonymous") })));
    executed(&step(&kernel, Some("s1"), "ADD_Open", json!({ "data": row("w1", "anonymous") })));
}
