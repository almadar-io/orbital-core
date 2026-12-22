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
use orbital_core_runtime::resumable::{BlockingHost, HostAnswered, IoAnswer, IoReply, IoRequest, Progress};
use orbital_core_runtime::row_query::QueryCapabilities;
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
                    { "from": "idle", "to": "idle", "event": "LIST_BOTH", "effects": [["fetch", "Note", route.clone()], ["fetch", "ChatMessage", route.clone()]] },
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
    let kernel = kernel_over(cache.clone() as Arc<dyn EntitySource>);
    seed(&cache);
    (kernel, cache)
}

fn kernel_over(source: Arc<dyn EntitySource>) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source, Default::default());
    kernel.register_schema(schema()).unwrap();
    identity::enable(&kernel, &[]);
    for session in ["ann", "bob", "cy"] {
        identity::sign_in_as(&kernel, session, session, json!({}));
    }
    kernel
}

fn seed(cache: &InMemoryEntityCache) {
    for (id, channel, member) in [("m1", "c1", "ann"), ("m2", "c2", "ann"), ("m3", "c2", "bob")] {
        cache.write("ChannelMember", id, &v(json!({ "id": id, "channel": channel, "member": member }))).unwrap();
    }
    for (id, channel, sender) in [("a", "c1", "ann"), ("b", "c2", "bob"), ("c", "c3", "cy")] {
        cache.write("ChatMessage", id, &v(json!({ "id": id, "channel": channel, "sender": sender, "body": "hi" }))).unwrap();
    }
    for (id, owner) in [("n1", "ann"), ("n2", "bob")] {
        cache.write("Note", id, &v(json!({ "id": id, "owner": owner }))).unwrap();
    }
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

/// One request of `session` on a kernel whose rows a host holds, every row ask waiting for the host's answer: the entity
/// each round asked for, and the effects' results. `ChannelMember` reads fail when `memberships_fail`.
fn over_a_waiting_host(pushed_down: bool, memberships_fail: bool, session: &str, event: &str, payload: serde_json::Value) -> (Vec<String>, Vec<EffectResult>, Arc<InMemoryEntityCache>) {
    // A host answers by store name.
    let (host, rows) = (Arc::new(InMemoryEntityCache::new()), InMemoryEntityCache::new());
    seed(&rows);
    for (entity, store) in [("ChannelMember", "channelmembers"), ("ChatMessage", "chatmessages"), ("Note", "notes")] {
        for row in rows.list(entity).unwrap() {
            host.create(store, &row).unwrap();
        }
    }
    let kernel = kernel_over(Arc::new(HostAnswered));
    if pushed_down {
        for entity in ["ChatMessage", "ChannelMember", "Note"] {
            kernel.set_query_capabilities(entity, QueryCapabilities::full());
        }
    }
    let mut asked = Vec::new();
    let mut progress = kernel.host_turn(Some(session)).start_dispatch("Chat", None, event, v(payload), None, None).unwrap();
    loop {
        match progress {
            Progress::Done(out) => return (asked, out.into_iter().flat_map(|(_, r)| r.effect_results).collect(), host),
            Progress::Await { continuation, requests } => {
                assert!(asked.len() < 20, "the request does not settle: {asked:?}");
                let replies = requests
                    .iter()
                    .map(|p| {
                        let entity = match &p.request {
                            IoRequest::QueryRows { entity_type, .. } | IoRequest::ListRows { entity_type, .. } => entity_type.clone(),
                            _ => String::new(),
                        };
                        let answer = match &p.request {
                            IoRequest::QueryRows { .. } if memberships_fail && entity == "ChannelMember" => IoAnswer::Page(Err("the store is down".to_string())),
                            request => BlockingHost { source: &*host, service: None, substrate: None }.answer(request),
                        };
                        if !entity.is_empty() {
                            asked.push(entity);
                        }
                        IoReply { id: p.id, answer }
                    })
                    .collect();
                progress = kernel.resume(continuation, replies).expect("the answers resume the request");
            }
        }
    }
}

fn fetch_of(results: &[EffectResult], entity: &str) -> Vec<String> {
    let fetch = results.iter().find(|r| matches!(&r.effect, Effect::Fetch { entity_type, .. } if entity_type == entity)).expect("the fetch is reported");
    assert!(matches!(fetch.outcome, EffectOutcome::Executed), "{fetch:?}");
    row_ids(fetch)
}

#[test]
fn g_cross_1300_a_fetch_waits_for_the_memberships_its_policy_reads() {
    for pushed_down in [true, false] {
        let (asked, results, _) = over_a_waiting_host(pushed_down, false, "ann", "LIST", json!({}));
        assert_eq!(asked, vec!["ChannelMember", "ChatMessage"], "pushed down {pushed_down}");
        assert_eq!(fetch_of(&results, "ChatMessage"), vec!["a", "b"], "pushed down {pushed_down}");
        let (_, results, _) = over_a_waiting_host(pushed_down, false, "cy", "LIST", json!({}));
        assert!(fetch_of(&results, "ChatMessage").is_empty(), "pushed down {pushed_down}");
    }
}

#[test]
fn g_cross_1300_a_fetch_beside_it_in_one_step_still_answers() {
    let (_, results, _) = over_a_waiting_host(true, false, "bob", "LIST_BOTH", json!({}));
    assert_eq!(fetch_of(&results, "ChatMessage"), vec!["b"]);
    assert_eq!(fetch_of(&results, "Note"), vec!["n2"]);
}

#[test]
fn g_cross_1300_a_create_waits_for_the_memberships_its_policy_reads() {
    let add = |session: &str, channel: &str| {
        let data = json!({ "data": { "id": "n1", "channel": channel, "sender": session, "body": "new" } });
        let (_, results, host) = over_a_waiting_host(true, false, session, "ADD", data);
        let persist = results.into_iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported");
        (persist, host.find("chatmessages", "n1").unwrap().is_some())
    };
    let (created, landed) = add("ann", "c1");
    assert!(matches!(created.outcome, EffectOutcome::Executed) && landed, "{created:?}");
    let (refused, landed) = add("bob", "c1");
    assert!(refused.code == Some(ServerEffectCode::Denied) && !landed, "{refused:?}");
}

#[test]
fn control_g_cross_1300_a_membership_read_that_fails_still_refuses() {
    let (_, results, _) = over_a_waiting_host(true, true, "ann", "LIST", json!({}));
    assert!(fetch_of(&results, "ChatMessage").is_empty(), "{results:?}");
}
