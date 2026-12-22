//! EXEC-FIELD-5 through a real dispatch: a policy that reads `@held.ChannelMember.channel` scopes a fetch to the channels
//! the viewer holds and gates a persist create on the same membership. A non-member and the anonymous viewer read
//! nothing and write nothing; a policy that names no `@held` is unchanged.

use crate::support::door::run;
use crate::support::identity;
use orbital_core_base::bus_event::ServerEffectCode;
use orbital_core_base::effect_types::{Effect, EffectOutcome, EffectResult, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

fn v(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn held() -> serde_json::Value {
    json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]])
}

fn schema() -> OrbitalSchema {
    let message = json!({
        "name": "ChatMessage", "persistence": "persistent", "collection": "chatmessages",
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                   { "name": "sender", "type": "string" }, { "name": "body", "type": "string" }],
        "read_policy": held(),
        "create_policy": ["and", ["=", ["object/get", "@entity", "sender"], "@user.id"], held()]
    });
    let member = json!({
        "name": "ChannelMember", "persistence": "persistent", "collection": "channelmembers",
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                   { "name": "member", "type": "relation", "relation": { "entity": "TestPrincipal", "cardinality": "one" } }],
        "access_waivers": { "read": "test fixture: the membership relation is not under test", "create": "test fixture", "update": "test fixture", "delete": "test fixture" }
    });
    let note = json!({
        "name": "Note", "persistence": "persistent", "collection": "notes",
        "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }],
        "read_policy": ["=", ["object/get", "@entity", "owner"], "@user.id"]
    });
    let route = json!({ "emit": { "success": "DONE", "failure": "FAILED" } });
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": message,
            "auxiliaryEntities": [member, note],
            "traits": [{ "name": "Chat", "linkedEntity": "ChatMessage",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "LIST", "effects": [["fetch", "ChatMessage", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "LIST_NOTES", "effects": [["fetch", "Note", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "LIST_NAMED", "effects": [["fetch", "ChatMessage", { "entityName": "@payload.entity", "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                    { "from": "idle", "to": "idle", "event": "ADD", "effects": [["persist", "create", "ChatMessage", "@payload.data", route]] }
                ] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Chat" }] }]
        }]
    }))
    .unwrap()
}

fn kernel() -> (Arc<RuntimeKernel>, Arc<InMemoryEntityCache>) {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, Default::default());
    kernel.register_schema(schema()).unwrap();
    identity::enable(&kernel, &[]);
    for session in ["ann", "bob", "cy"] {
        identity::sign_in_as(&kernel, session, session, json!({}));
    }
    for (id, channel, member) in [("m1", "c1", "ann"), ("m2", "c2", "ann"), ("m3", "c2", "bob")] {
        cache.write("ChannelMember", id, &v(json!({ "id": id, "channel": channel, "member": member }))).unwrap();
    }
    for (id, channel, sender) in [("a", "c1", "ann"), ("b", "c2", "bob"), ("c", "c3", "cy")] {
        cache.write("ChatMessage", id, &v(json!({ "id": id, "channel": channel, "sender": sender, "body": "hi" }))).unwrap();
    }
    for (id, owner) in [("n1", "ann"), ("n2", "bob")] {
        cache.write("Note", id, &v(json!({ "id": id, "owner": owner }))).unwrap();
    }
    (kernel, cache)
}

fn results(kernel: &RuntimeKernel, session: &str, event: &str, payload: serde_json::Value) -> Vec<EffectResult> {
    let outcomes = run(&kernel.host_turn(Some(session)), "Chat", None, event, v(payload)).unwrap();
    outcomes.into_iter().find(|(t, _)| t == "Chat").expect("the step is reported").1.effect_results
}

fn fetched(kernel: &RuntimeKernel, session: &str, event: &str) -> Vec<String> {
    let fetch = results(kernel, session, event, json!({})).into_iter().find(|r| matches!(r.effect, Effect::Fetch { .. })).expect("the fetch is reported");
    assert!(matches!(fetch.outcome, EffectOutcome::Executed), "{fetch:?}");
    let Some(Value::Array(rows)) = fetch.return_value else { panic!("the fetch returns rows: {fetch:?}") };
    let mut ids: Vec<String> = rows.as_boxed().expect("the fetch returns record rows").iter().filter_map(|row| row.get_path("id").as_deref().and_then(|id| id.as_str().map(str::to_string))).collect();
    ids.sort();
    ids
}

fn add(kernel: &RuntimeKernel, session: &str, id: &str, channel: &str, sender: &str) -> EffectResult {
    results(kernel, session, "ADD", json!({ "data": { "id": id, "channel": channel, "sender": sender, "body": "new" } }))
        .into_iter()
        .find(|r| matches!(r.effect, Effect::Persist { .. }))
        .expect("the persist is reported")
}

#[test]
fn a_member_fetches_only_the_rows_of_the_channels_they_hold() {
    let (kernel, _) = kernel();
    assert_eq!(fetched(&kernel, "ann", "LIST"), vec!["a", "b"]);
    assert_eq!(fetched(&kernel, "bob", "LIST"), vec!["b"]);
}

#[test]
fn a_non_member_fetches_no_rows() {
    let (kernel, _) = kernel();
    assert!(fetched(&kernel, "cy", "LIST").is_empty());
}

#[test]
fn the_anonymous_viewer_fetches_no_rows_even_where_a_membership_row_names_anonymous() {
    let (kernel, cache) = kernel();
    cache.write("ChannelMember", "m9", &v(json!({ "id": "m9", "channel": "c1", "member": "anonymous" }))).unwrap();
    assert!(fetched(&kernel, "nobody", "LIST").is_empty());
}

#[test]
fn a_member_creates_in_their_channel_and_the_row_lands() {
    let (kernel, cache) = kernel();
    let created = add(&kernel, "ann", "n1", "c1", "ann");
    assert!(matches!(created.outcome, EffectOutcome::Executed), "{created:?}");
    assert!(cache.find("ChatMessage", "n1").unwrap().is_some());
}

#[test]
fn a_non_member_create_is_refused_and_no_row_lands() {
    let (kernel, cache) = kernel();
    let refused = add(&kernel, "bob", "n2", "c1", "bob");
    assert!(matches!(refused.outcome, EffectOutcome::Failed), "{refused:?}");
    assert_eq!(refused.code, Some(ServerEffectCode::Denied), "{refused:?}");
    assert!(cache.find("ChatMessage", "n2").unwrap().is_none());
    let anonymous = add(&kernel, "nobody", "n3", "c1", "anonymous");
    assert!(matches!(anonymous.outcome, EffectOutcome::Failed), "{anonymous:?}");
    assert!(cache.find("ChatMessage", "n3").unwrap().is_none());
}

#[test]
fn control_a_policy_without_held_is_unchanged() {
    let (kernel, _) = kernel();
    assert_eq!(fetched(&kernel, "ann", "LIST_NOTES"), vec!["n1"]);
    assert_eq!(fetched(&kernel, "cy", "LIST_NOTES"), Vec::<String>::new());
}

fn fetched_named(kernel: &RuntimeKernel, session: &str, entity: serde_json::Value) -> EffectResult {
    results(kernel, session, "LIST_NAMED", json!({ "entity": entity }))
        .into_iter()
        .find(|r| matches!(r.effect, Effect::Fetch { .. }))
        .expect("the fetch is reported")
}

fn row_ids(fetch: &EffectResult) -> Vec<String> {
    let Some(Value::Array(rows)) = &fetch.return_value else { panic!("the fetch returns rows: {fetch:?}") };
    let mut ids: Vec<String> = rows.as_boxed().expect("the fetch returns record rows").iter().filter_map(|row| row.get_path("id").as_deref().and_then(|id| id.as_str().map(str::to_string))).collect();
    ids.sort();
    ids
}

#[test]
fn exec_fetch_7_a_fetch_reads_the_entity_its_entity_name_expression_names_at_the_step() {
    let (kernel, _) = kernel();
    let fetch = fetched_named(&kernel, "ann", json!("Note"));
    assert!(matches!(fetch.outcome, EffectOutcome::Executed), "{fetch:?}");
    assert_eq!(row_ids(&fetch), vec!["n1"]);
}

#[test]
fn exec_fetch_7_the_named_entitys_read_policy_still_applies() {
    let (kernel, _) = kernel();
    assert_eq!(row_ids(&fetched_named(&kernel, "ann", json!("ChatMessage"))), vec!["a", "b"]);
    assert_eq!(row_ids(&fetched_named(&kernel, "bob", json!("ChatMessage"))), vec!["b"]);
    assert!(row_ids(&fetched_named(&kernel, "cy", json!("ChatMessage"))).is_empty());
    assert!(row_ids(&fetched_named(&kernel, "cy", json!("Note"))).is_empty());
}

#[test]
fn exec_fetch_7_a_name_that_is_no_declared_entity_fails_the_fetch_and_reads_nothing() {
    let (kernel, _) = kernel();
    let fetch = fetched_named(&kernel, "ann", json!("Ghost"));
    assert!(matches!(fetch.outcome, EffectOutcome::Failed), "{fetch:?}");
    let error = fetch.error.as_deref().unwrap_or_default();
    assert!(error.contains("Ghost") && error.contains("not a declared entity"), "{error}");
    assert!(fetch.return_value.is_none(), "{fetch:?}");
}

#[test]
fn exec_fetch_7_a_name_that_is_not_a_string_fails_the_fetch() {
    let (kernel, _) = kernel();
    let fetch = fetched_named(&kernel, "ann", json!(7));
    assert!(matches!(fetch.outcome, EffectOutcome::Failed), "{fetch:?}");
    assert!(fetch.error.as_deref().unwrap_or_default().contains("not a string"), "{fetch:?}");
}
