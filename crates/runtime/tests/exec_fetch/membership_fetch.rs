//! EXEC-FIELD-5 through a real dispatch: a policy that reads `@held.ChannelMember.channel` scopes a fetch to the channels
//! the viewer holds and gates a persist create on the same membership. A non-member and the anonymous viewer read
//! nothing and write nothing; a policy that names no `@held` is unchanged.

use crate::support::door::run;
use crate::support::{answers, hosted, identity};
use orbital_core_base::bus_event::ServerEffectCode;
use orbital_core_base::effect_types::{Effect, EffectOutcome, EffectResult, RuntimeEnvironment};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{BlockingHost, HostAnswered, IoAnswer, IoRequest};
use orbital_core_runtime::row_query::QueryCapabilities;
use serde_json::json;
use std::sync::{Arc, Mutex};

fn v(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn held() -> serde_json::Value {
    json!(["array/includes", "@held.ChannelMember.channel", ["object/get", "@entity", "channel"]])
}

fn schema() -> OrbitalSchema {
    schema_creating_under(json!(["and", ["=", ["object/get", "@entity", "sender"], "@user.id"], held()]))
}

/// Refuses a create in a channel the viewer holds: admits whenever `@held` reads as nothing.
fn outside(field: &str) -> serde_json::Value {
    json!(["not", ["array/includes", ["default", field, []], ["object/get", "@entity", "channel"]]])
}

fn schema_creating_under(create_policy: serde_json::Value) -> OrbitalSchema {
    schema_with(create_policy, |_| {})
}

fn schema_with(create_policy: serde_json::Value, edit: impl FnOnce(&mut serde_json::Value)) -> OrbitalSchema {
    let mut message = json!({
        "name": "ChatMessage", "persistence": "persistent", "collection": "chatmessages",
        "fields": [{ "name": "id", "type": "string" }, { "name": "channel", "type": "string" },
                   { "name": "sender", "type": "string" }, { "name": "body", "type": "string" }],
        "read_policy": held(),
        "create_policy": create_policy,
        "update_policy": held()
    });
    edit(&mut message);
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
                    { "from": "idle", "to": "idle", "event": "PUT", "effects": [["persist", "upsert", "ChatMessage", "@payload.data", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "READ", "effects": [["persist", "read", "ChatMessage", "a", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "READ_PAIR", "effects": [["persist", "read", "ChatMessage", "a", route.clone()], ["persist", "read", "ChatMessage", "b", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "READ_BARE", "effects": [["persist", "read", "ChatMessage", "a"], ["fetch", "Note", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "READ_PAIR_BARE", "effects": [["persist", "read", "ChatMessage", "a"], ["persist", "read", "ChatMessage", "b"], ["fetch", "Note", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "CHECK", "effects": [["access-check", { "entity": "ChatMessage", "action": "create", "row": "@payload.data", "identity": { "id": "ann" } }, route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "EDIT", "effects": [["persist", "update", "ChatMessage", "@payload.data", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "DROP", "effects": [["persist", "delete", "ChatMessage", "@payload.id", { "where": ["fn", "row", ["array/includes", "@held.ChannelMember.channel", "@row.channel"]] }]] },
                    { "from": "idle", "to": "idle", "event": "PURGE", "effects": [["persist", "delete", "ChatMessage", "@payload.id", route.clone()]] },
                    { "from": "idle", "to": "idle", "event": "ADD","effects": [["persist", "create", "ChatMessage", "@payload.data", route]] }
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
    kernel_of(schema(), source)
}

fn kernel_of(schema: OrbitalSchema, source: Arc<dyn EntitySource>) -> Arc<RuntimeKernel> {
    kernel_on(schema, source, crate::support::config())
}

fn kernel_on(schema: OrbitalSchema, source: Arc<dyn EntitySource>, config: orbital_core_runtime::config::KernelConfig) -> Arc<RuntimeKernel> {
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source, config);
    kernel.register_schema(schema).unwrap();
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
    waiting_host_over(schema(), pushed_down, memberships_fail, Some(session), event, payload)
}

fn waiting_host_over(schema: OrbitalSchema, pushed_down: bool, memberships_fail: bool, session: Option<&str>, event: &str, payload: serde_json::Value) -> (Vec<String>, Vec<EffectResult>, Arc<InMemoryEntityCache>) {
    // A host answers by store name.
    let (host, rows) = (Arc::new(InMemoryEntityCache::new()), InMemoryEntityCache::new());
    seed(&rows);
    for (entity, store) in [("ChannelMember", "channelmembers"), ("ChatMessage", "chatmessages"), ("Note", "notes")] {
        for row in rows.list(entity).unwrap() {
            host.create(store, &row).unwrap();
        }
    }
    let kernel = kernel_on(schema, Arc::new(HostAnswered), crate::support::threads_config());
    if pushed_down {
        for entity in ["ChatMessage", "ChannelMember", "Note"] {
            kernel.set_query_capabilities(entity, QueryCapabilities::full());
        }
    }
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (answering, recorded) = (host.clone(), asked.clone());
    let _sink = hosted(&kernel, answers(move |_: &_, request: &IoRequest| {
        let entity = match request {
            IoRequest::QueryRows { entity_type, .. } | IoRequest::ListRows { entity_type, .. } => entity_type.clone(),
            _ => String::new(),
        };
        let answer = match request {
            IoRequest::QueryRows { .. } if memberships_fail && entity == "ChannelMember" => IoAnswer::Page(Err("the store is down".to_string())),
            request => BlockingHost { source: &*answering, service: None, substrate: None }.answer(request),
        };
        if !entity.is_empty() {
            let mut asked = recorded.lock().unwrap();
            assert!(asked.len() < 20, "the request does not settle: {asked:?}");
            asked.push(entity);
        }
        answer
    }));
    let turn = match session {
        Some(session) => kernel.host_turn(Some(session)),
        None => kernel.program_turn(),
    };
    let outcomes = run(&turn, "Chat", None, event, v(payload)).unwrap();
    let asked = asked.lock().unwrap().clone();
    (asked, outcomes.into_iter().flat_map(|(_, r)| r.effect_results).collect(), host)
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
    // A membership read that fails is a read that cannot be judged: the fetch fails, it never answers an empty list.
    let fetch = results.iter().find(|r| matches!(r.effect, Effect::Fetch { .. })).expect("the fetch is reported");
    assert!(matches!(fetch.outcome, EffectOutcome::Failed) && fetch.unevaluated && fetch.return_value.is_none(), "{fetch:?}");
    assert_fixed_membership_failure(fetch);
}

/// The program is told which read failed, never what the store said.
fn assert_fixed_membership_failure(result: &EffectResult) {
    let error = result.error.as_deref().unwrap_or_default();
    assert!(error.contains("`ChannelMember`") && error.contains("the membership read failed") && !error.contains("the store is down"), "{result:?}");
}

fn create_outside(memberships_fail: bool, channel: &str) -> (EffectResult, bool) {
    let data = json!({ "data": { "id": "n1", "channel": channel, "sender": "ann", "body": "new" } });
    let schema = schema_creating_under(outside("@held.ChannelMember.channel"));
    let (_, results, host) = waiting_host_over(schema, true, memberships_fail, Some("ann"), "ADD", data);
    let persist = results.into_iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported");
    (persist, host.find("chatmessages", "n1").unwrap().is_some())
}

#[test]
fn a_create_under_a_negated_held_rule_is_refused_when_the_memberships_cannot_be_read() {
    let (refused, landed) = create_outside(true, "c1");
    assert!(matches!(refused.outcome, EffectOutcome::Failed) && !landed, "{refused:?}");
    assert!(refused.unevaluated && refused.code.is_none(), "a fault is not a denial: {refused:?}");
    assert_fixed_membership_failure(&refused);
}

#[test]
fn control_a_negated_held_rule_judges_when_the_memberships_read() {
    let (refused, landed) = create_outside(false, "c1");
    assert!(refused.code == Some(ServerEffectCode::Denied) && !refused.unevaluated && !landed, "{refused:?}");
    let (created, landed) = create_outside(false, "c3");
    assert!(matches!(created.outcome, EffectOutcome::Executed) && landed, "{created:?}");
}

#[test]
fn a_create_under_a_held_rule_over_an_entity_with_no_identity_relation_is_refused() {
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = kernel_of(schema_creating_under(outside("@held.Note.owner")), cache.clone() as Arc<dyn EntitySource>);
    seed(&cache);
    let refused = add(&kernel, "ann", "n1", "c1", "ann");
    assert!(matches!(refused.outcome, EffectOutcome::Failed) && refused.unevaluated, "{refused:?}");
    assert!(cache.find("ChatMessage", "n1").unwrap().is_none());
}

fn put_own(create_policy: serde_json::Value) -> (EffectResult, bool) {
    let data = json!({ "data": { "id": "n1", "channel": "c1", "sender": "ann", "body": "new" } });
    let (_, results, host) = waiting_host_over(schema_creating_under(create_policy), true, true, Some("ann"), "PUT", data);
    let persist = results.into_iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported");
    (persist, host.find("chatmessages", "n1").unwrap().is_some())
}

fn own() -> serde_json::Value {
    json!(["=", ["object/get", "@entity", "sender"], "@user.id"])
}

#[test]
fn an_upsert_that_creates_under_a_rule_that_never_reads_held_is_judged_when_the_memberships_cannot_be_read() {
    let (created, landed) = put_own(own());
    assert!(matches!(created.outcome, EffectOutcome::Executed) && landed, "{created:?}");
}

#[test]
fn a_create_under_a_rule_that_reads_held_in_any_branch_is_unjudged_when_the_memberships_cannot_be_read() {
    let (refused, landed) = put_own(json!(["or", own(), held()]));
    assert!(matches!(refused.outcome, EffectOutcome::Failed) && !landed, "{refused:?}");
    assert!(refused.unevaluated && refused.code.is_none(), "another branch never admits: {refused:?}");
}

#[test]
fn a_single_persist_read_with_a_membership_fault_fails_the_same_way_as_one_in_a_batch() {
    for event in ["READ", "READ_PAIR", "READ_BARE", "READ_PAIR_BARE"] {
        let (_, results, _) = over_a_waiting_host(true, true, "ann", event, json!({}));
        let read = results.iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the read is reported");
        assert!(matches!(read.outcome, EffectOutcome::Failed) && read.unevaluated && read.code.is_none(), "{event}: {read:?}");
        assert!(!results.iter().any(|r| matches!(r.effect, Effect::Fetch { .. })), "{event}: the step stops: {results:?}");
    }
}

fn program_or_member() -> serde_json::Value {
    json!(["or", ["=", "@user.program", true], held()])
}

/// `ChatMessage` under `@create server` and `create_policy`, both of which must hold, `Chat` a `boot` trait stating
/// `stepOwner: program`, so its step is the program's.
fn program_created_schema(create_policy: serde_json::Value) -> OrbitalSchema {
    let mut program = serde_json::to_value(schema_creating_under(create_policy)).unwrap();
    program["orbitals"][0]["entity"]["access_waivers"] = json!({ "create_server": "the program creates it" });
    program["orbitals"][0]["traits"][0]["config"] =
        json!({ "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } });
    program["orbitals"][0]["pages"] = json!([{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Chat" }] }]);
    from_json_value(&program).unwrap()
}

/// The `ADD` write and the `CHECK` probe of the same create, by `session` (`None` is the program's own step).
fn write_and_probe(schema: OrbitalSchema, memberships_fail: bool, session: Option<&str>) -> (EffectResult, EffectResult) {
    let data = json!({ "data": { "id": "n1", "channel": "c1", "sender": "ann", "body": "new" } });
    let ask = |event: &str| {
        let (_, results, _) = waiting_host_over(schema.clone(), true, memberships_fail, session, event, data.clone());
        results.into_iter().find(|r| matches!(r.effect, Effect::Persist { .. } | Effect::AccessCheck { .. })).expect("the effect is reported")
    };
    (ask("ADD"), ask("CHECK"))
}

#[test]
fn a_probe_fails_on_any_unreadable_membership_even_where_the_write_is_judged() {
    let failed_probe = |probe: &EffectResult| {
        matches!(probe.outcome, EffectOutcome::Failed) && probe.error.as_deref().is_some_and(|e| e.contains("the membership read failed"))
    };
    let (write, probe) = write_and_probe(schema_creating_under(json!(["or", own(), held()])), true, Some("ann"));
    assert!(matches!(write.outcome, EffectOutcome::Failed) && write.unevaluated, "{write:?}");
    assert!(failed_probe(&probe), "{probe:?}");
    assert_fixed_membership_failure(&probe);
    let (write, probe) = write_and_probe(program_created_schema(program_or_member()), true, None);
    assert!(matches!(write.outcome, EffectOutcome::Executed), "the program holds no membership to read: {write:?}");
    assert!(failed_probe(&probe), "{probe:?}");
}

#[test]
fn control_a_probe_answers_and_the_write_lands_when_the_memberships_read() {
    for create_policy in [json!(["or", own(), held()]), held()] {
        let (write, probe) = write_and_probe(schema_creating_under(create_policy), false, Some("ann"));
        assert!(matches!(write.outcome, EffectOutcome::Executed), "{write:?}");
        assert_eq!(probe.return_value, Some(v(json!({ "allowed": true }))), "{probe:?}");
    }
    let (write, probe) = write_and_probe(program_created_schema(program_or_member()), false, None);
    assert!(matches!(write.outcome, EffectOutcome::Executed), "{write:?}");
    assert_eq!(probe.return_value, Some(v(json!({ "allowed": false }))), "`@create server` refuses the viewer the probe asks about: {probe:?}");
    let (unnamed, _) = write_and_probe(program_created_schema(held()), false, None);
    assert_eq!(unnamed.code, Some(ServerEffectCode::Denied), "a rule that does not name the program refuses it: {unnamed:?}");
}

/// `ChatMessage` whose entity `@update` never reads `@held`, its `body` under `rule` when there is one.
fn body_ruled_schema(rule: Option<serde_json::Value>) -> OrbitalSchema {
    schema_with(own(), |message| {
        message["update_policy"] = json!(true);
        if let Some(rule) = rule {
            message["fields"][3]["update"] = json!({ "policy": rule });
        }
    })
}

fn edit_body(rule: serde_json::Value, session: &str) -> (EffectResult, bool) {
    let data = json!({ "data": { "id": "a", "body": "edited" } });
    let (_, results, host) = waiting_host_over(body_ruled_schema(Some(rule)), true, false, Some(session), "EDIT", data);
    let persist = results.into_iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported");
    let edited = host.find("chatmessages", "a").unwrap().unwrap().get_path("body").as_deref().and_then(Value::as_str) == Some("edited");
    (persist, edited)
}

#[test]
fn a_negated_field_rule_reads_the_memberships_no_entity_directive_names() {
    let (refused, edited) = edit_body(outside("@held.ChannelMember.channel"), "ann");
    assert!(refused.code == Some(ServerEffectCode::Denied) && !edited, "{refused:?}");
    let (admitted, edited) = edit_body(outside("@held.ChannelMember.channel"), "cy");
    assert!(matches!(admitted.outcome, EffectOutcome::Executed) && edited, "control: {admitted:?}");
}

#[test]
fn a_positive_field_rule_admits_a_member_and_refuses_a_non_member() {
    let (admitted, edited) = edit_body(held(), "ann");
    assert!(matches!(admitted.outcome, EffectOutcome::Executed) && edited, "{admitted:?}");
    let (refused, edited) = edit_body(held(), "cy");
    assert!(refused.code == Some(ServerEffectCode::Denied) && !edited, "{refused:?}");
}

#[test]
fn a_where_guard_reads_the_memberships_no_entity_directive_names() {
    let drop_as = |session: &str| {
        let schema = schema_with(own(), |message| message["delete_policy"] = json!(true));
        let (_, results, host) = waiting_host_over(schema, true, false, Some(session), "DROP", json!({ "id": "a" }));
        let persist = results.into_iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported");
        (persist, host.find("chatmessages", "a").unwrap().is_none())
    };
    let (dropped, gone) = drop_as("ann");
    assert!(matches!(dropped.outcome, EffectOutcome::Executed) && gone, "{dropped:?}");
    let (refused, gone) = drop_as("cy");
    assert!(matches!(refused.outcome, EffectOutcome::Failed) && !gone, "control: {refused:?}");
}

#[test]
fn a_derived_field_reads_the_memberships_no_entity_directive_names() {
    let add_as = |session: &str| {
        let schema = schema_with(json!(true), |message| {
            message["fields"].as_array_mut().unwrap().push(json!({ "name": "joined", "type": "boolean", "derived": held() }));
        });
        let data = json!({ "data": { "id": "n1", "channel": "c1", "sender": session, "body": "new" } });
        let (_, results, host) = waiting_host_over(schema, true, false, Some(session), "ADD", data);
        let persist = results.into_iter().find(|r| matches!(r.effect, Effect::Persist { .. })).expect("the persist is reported");
        assert!(matches!(persist.outcome, EffectOutcome::Executed), "{persist:?}");
        let row = host.find("chatmessages", "n1").unwrap().unwrap();
        row.get_path("joined").map(|joined| joined.into_owned())
    };
    assert_eq!(add_as("ann"), Some(Value::Bool(true)));
    assert_eq!(add_as("cy"), Some(Value::Bool(false)), "control");
}

#[test]
fn control_an_entity_with_no_field_rules_reads_its_membership_once_for_an_update() {
    let asked = |rule: Option<serde_json::Value>| {
        let data = json!({ "data": { "id": "a", "body": "edited" } });
        let (asked, ..) = waiting_host_over(body_ruled_schema(rule), true, false, Some("ann"), "EDIT", data);
        asked.iter().filter(|entity| *entity == "ChannelMember").count()
    };
    // The one read tells whether the asker's page may copy the saved row (EXEC-DIST-21); a field rule needs its own.
    assert_eq!(asked(None), 1);
    assert!(asked(Some(held())) > 1);
}

const STORE_TEXT: &str = "relation \"chatmessages_v2\" does not exist";

/// The persist result of `event` by `ann`, and the host's rows, on a host that answers every single-row read with
/// `row_answer` when there is one.
fn over_a_row_answer(schema: OrbitalSchema, row_answer: Option<Result<Value, String>>, event: &str, payload: serde_json::Value) -> (EffectResult, Arc<InMemoryEntityCache>) {
    let host = Arc::new(InMemoryEntityCache::new());
    let rows = InMemoryEntityCache::new();
    seed(&rows);
    for (entity, store) in [("ChannelMember", "channelmembers"), ("ChatMessage", "chatmessages")] {
        for row in rows.list(entity).unwrap() {
            host.create(store, &row).unwrap();
        }
    }
    let kernel = kernel_on(schema, Arc::new(HostAnswered), crate::support::threads_config());
    let answering = host.clone();
    let _sink = hosted(&kernel, answers(move |_: &_, request: &IoRequest| match (request, &row_answer) {
        (IoRequest::ReadRow { .. }, Some(row)) => IoAnswer::Row(row.clone()),
        (request, _) => BlockingHost { source: &*answering, service: None, substrate: None }.answer(request),
    }));
    let persist = results(&kernel, "ann", event, payload)
        .into_iter()
        .find(|r| matches!(r.effect, Effect::Persist { .. }))
        .expect("the persist is reported");
    (persist, host)
}

fn over_an_unreadable_row(schema: OrbitalSchema, unreadable: bool, event: &str, payload: serde_json::Value) -> EffectResult {
    let row_answer = unreadable.then(|| Err(STORE_TEXT.to_string()));
    over_a_row_answer(schema, row_answer, event, payload).0
}

#[test]
fn control_a_persist_read_of_an_absent_restricted_row_still_answers_not_found() {
    let (absent, _) = over_a_row_answer(schema(), Some(Ok(Value::Null)), "READ", json!({}));
    assert!(matches!(absent.outcome, EffectOutcome::Failed) && absent.code == Some(ServerEffectCode::NotFound) && !absent.unevaluated, "{absent:?}");
    let error = absent.error.as_deref().unwrap_or_default();
    assert!(error.contains("not found") && !error.contains("the row read failed"), "{absent:?}");
}

/// `ChatMessage` whose delete carries no guard while its `@read` is judged per row, so the row is read before it.
fn unguarded_delete_schema() -> OrbitalSchema {
    schema_with(own(), |message| message["access_waivers"] = json!({ "delete_anyone": true }))
}

#[test]
fn a_failed_read_before_an_unguarded_delete_fails_it_with_no_store_text() {
    let (failed, host) = over_a_row_answer(unguarded_delete_schema(), Some(Err(STORE_TEXT.to_string())), "PURGE", json!({ "id": "a" }));
    assert!(matches!(failed.outcome, EffectOutcome::Failed) && failed.code.is_none() && !failed.unevaluated, "{failed:?}");
    let error = failed.error.as_deref().unwrap_or_default();
    assert!(error.contains("the row read failed") && !error.contains("chatmessages_v2"), "{failed:?}");
    assert!(host.find("chatmessages", "a").unwrap().is_some(), "nothing is deleted");
}

#[test]
fn control_an_unguarded_delete_lands_when_the_row_reads() {
    let (done, host) = over_a_row_answer(unguarded_delete_schema(), None, "PURGE", json!({ "id": "a" }));
    assert!(matches!(done.outcome, EffectOutcome::Executed), "{done:?}");
    assert!(host.find("chatmessages", "a").unwrap().is_none());
}

/// The persist read, the update judged on its row, and the row `@derived` fields are computed over.
fn judged_reads() -> [(&'static str, OrbitalSchema, &'static str, serde_json::Value); 3] {
    let edit = json!({ "data": { "id": "a", "body": "edited" } });
    let derived = schema_with(own(), |message| {
        message["fields"].as_array_mut().unwrap().push(json!({ "name": "joined", "type": "boolean", "derived": held() }));
    });
    [
        ("read", schema(), "READ", json!({})),
        ("judged row", body_ruled_schema(Some(held())), "EDIT", edit.clone()),
        ("derived row", derived, "EDIT", edit),
    ]
}

#[test]
fn a_failed_read_an_access_decision_needs_tells_the_program_no_store_text() {
    for (name, schema, event, payload) in judged_reads() {
        let failed = over_an_unreadable_row(schema, true, event, payload);
        assert!(matches!(failed.outcome, EffectOutcome::Failed) && failed.code.is_none() && !failed.unevaluated, "{name}: {failed:?}");
        let error = failed.error.as_deref().unwrap_or_default();
        assert!(error.contains("`ChatMessage`") && error.contains("the row read failed") && !error.contains("chatmessages_v2"), "{name}: {failed:?}");
    }
}

#[test]
fn control_the_same_persists_land_when_the_row_reads() {
    for (name, schema, event, payload) in judged_reads() {
        let done = over_an_unreadable_row(schema, false, event, payload);
        assert!(matches!(done.outcome, EffectOutcome::Executed), "{name}: {done:?}");
    }
}
