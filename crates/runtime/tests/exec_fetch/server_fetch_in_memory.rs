//! A Server-env kernel over a seeded `InMemoryEntityCache`: a `fetch` returns the seeded rows,
//! ordered and unordered.

use crate::support::door;
use orbital_core_base::json_value::from_json_value;
use {orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache}, orbital_core_runtime::kernel::RuntimeKernel};
use orbital_core_base::row_set::RowQuery;
use orbital_core_runtime::entity_source::QueryAnswer;
use orbital_core_runtime::row_query::RowPage;
use orbital_core_runtime::embed::{EmbeddedServer, ServerResolve};
use orbital_core_runtime::resumable::{BlockingHost, IoReply};
use std::sync::atomic::{AtomicUsize, Ordering};
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use serde_json::json;
use std::sync::Arc;

fn run_rows(entity_extra: serde_json::Value, fetch_cfg: serde_json::Value) -> Vec<Value> {
    let mut entity = json!({ "name": "Ticket", "persistence": "persistent",
        "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
        "fields": [{ "name": "id", "type": "string" }, { "name": "score", "type": "number", "required": true }] });
    for (k, v) in entity_extra.as_object().unwrap() {
        entity[k] = v.clone();
    }
    let trait_def = json!({ "name": "T", "linkedEntity": "Ticket", "stateMachine": {
        "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "LIST",
            "effects": [["fetch", "Ticket", fetch_cfg]] }] } });
    rows_listed_by(entity, trait_def)
}

fn run_as_program_owned(read_policy: serde_json::Value) -> usize {
    let entity = json!({ "name": "Ticket", "persistence": "persistent", "read_policy": read_policy,
        "fields": [{ "name": "id", "type": "string" }, { "name": "score", "type": "number", "required": true }] });
    let trait_def = json!({ "name": "T", "linkedEntity": "Ticket",
        "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "LIST",
                "effects": [["fetch", "Ticket", { "emit": { "success": "L" } }]] }] } });
    rows_listed_by(entity, trait_def).len()
}

fn rows_listed_by(entity: serde_json::Value, trait_def: serde_json::Value) -> Vec<Value> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1,
        "orbitals": [{ "name": "Main", "entity": entity, "traits": [trait_def] }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        cache.clone() as Arc<dyn EntitySource>,
        crate::support::config(),
    );
    k.register_schema(schema).unwrap();
    // Seed AFTER registering: the cache keys its store by the entity's bound `collection`, which
    // `register_schema` binds. Rows written under the entity name earlier sit in a store the entity
    // no longer reads.
    for i in 0..3 {
        let row: Value =
            from_json_value(&json!({ "id": format!("t{i}"), "score": i })).unwrap();
        cache.write("Ticket", &format!("t{i}"), &row).unwrap();
    }
    let out = door::run(&k.program_turn(), "T", None, "LIST", Value::Null).unwrap();
    out.iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| er.return_value.as_ref()?.as_boxed_list().map(|l| l.to_vec()))
        .flatten()
        .collect()
}

fn run(entity_extra: serde_json::Value, fetch_cfg: serde_json::Value) -> usize {
    run_rows(entity_extra, fetch_cfg).len()
}

#[test]
fn r3_a_program_step_is_refused_where_the_policy_does_not_name_it() {
    let viewer_only = json!(["=", "@entity.id", "@user.id"]);
    assert_eq!(run_as_program_owned(viewer_only), 0);
}

#[test]
fn control_r3_a_policy_naming_the_program_admits_its_read_and_write() {
    let named = json!(["or", ["=", "@user.program", true], ["=", "@entity.id", "@user.id"]]);
    assert_eq!(run_as_program_owned(named.clone()), 3);
    assert_eq!(run(json!({ "read_policy": named }), json!({ "emit": { "success": "L" } })), 0, "an outside call naming no session is not the program");
}

#[test]
fn unordered_fetch_returns_the_seeded_rows() {
    assert_eq!(run(json!({}), json!({ "emit": { "success": "L" } })), 3);
}

#[test]
fn ordered_fetch_returns_the_seeded_rows() {
    assert_eq!(
        run(
            json!({}),
            json!({ "orderBy": "score:desc", "emit": { "success": "L" } })
        ),
        3
    );
}

// H1 control (G-ORBITAL-SHELL-TYPESCRIPT-108): the kernel's fetch answer is already in the declared order, so a renderer has nothing to sort.
#[test]
fn control_g_orbital_shell_typescript_108_an_ordered_fetch_answers_rows_in_the_declared_order() {
    let ids: Vec<String> = run_rows(json!({}), json!({ "orderBy": "score:desc", "emit": { "success": "L" } }))
        .iter()
        .map(|row| row.get_path("id").as_deref().and_then(Value::as_str).unwrap_or_default().to_string())
        .collect();
    assert_eq!(ids, ["t2", "t1", "t0"]);
}

#[test]
fn collection_declared_entity_reads_the_entity_name_key() {
    assert_eq!(
        run(
            json!({ "collection": "tickets" }),
            json!({ "emit": { "success": "L" } })
        ),
        3
    );
}

/// The fetch's own result for a by-id miss: what the verifier's judge reads as handled or not (G-ORBITAL-CORE-035).
fn missed_fetch(fetch_cfg: serde_json::Value) -> orbital_core_base::effect_types::EffectResult {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "loading", "isInitial": true }, { "name": "error" }],
                "transitions": [
                    { "from": "loading", "to": "loading", "event": "OPEN", "effects": [["fetch", "Ticket", fetch_cfg]] },
                    { "from": "loading", "to": "error", "event": "LOAD_FAILED" }
                ] } }] }]
    }))
    .unwrap();
    let k = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, crate::support::config());
    k.register_schema(schema).unwrap();
    let out = door::run(&k.program_turn(), "T", None, "OPEN", Value::Null).unwrap();
    out.iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .find(|er| matches!(er.effect, orbital_core_base::effect_types::Effect::Fetch { .. }))
        .cloned()
        .expect("the fetch ran")
}

#[test]
fn a_missed_fetch_reports_the_failure_event_it_was_routed_to() {
    let result = missed_fetch(json!({ "id": "absent", "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }));
    assert!(result.is_failed(), "{result:?}");
    assert_eq!(result.routed_failure().as_deref(), Some("LOAD_FAILED"));
}

#[test]
fn control_a_missed_fetch_with_no_failure_route_reports_none() {
    let result = missed_fetch(json!({ "id": "absent", "emit": { "success": "LOADED" } }));
    assert!(result.is_failed(), "{result:?}");
    assert_eq!(result.routed_failure(), None);
}

/// The ids a `fetch` with `filter` returns over `rows`, in the fetch's order, for a LIST dispatched with `payload`.
fn fetched_ids(rows: serde_json::Value, filter: serde_json::Value, payload: serde_json::Value) -> Vec<String> {
    fetched_ids_by(rows, json!({ "filter": filter, "emit": { "success": "L" } }), payload)
}

fn fetched_ids_by(rows: serde_json::Value, fetch_cfg: serde_json::Value, payload: serde_json::Value) -> Vec<String> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [
                { "name": "id", "type": "string" }, { "name": "projectId", "type": "string" },
                { "name": "status", "type": "string" }, { "name": "score", "type": "number", "required": true }] },
            "traits": [{ "name": "T", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "LIST",
                    "effects": [["fetch", "Ticket", fetch_cfg]] }] } }] }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        cache.clone() as Arc<dyn EntitySource>,
        crate::support::config(),
    );
    k.register_schema(schema).unwrap();
    for row in rows.as_array().unwrap() {
        let id = row["id"].as_str().unwrap().to_string();
        let row: Value = from_json_value(&row).unwrap();
        cache.write("Ticket", &id, &row).unwrap();
    }
    let payload: Value = from_json_value(&payload).unwrap();
    let out = door::run(&k.program_turn(), "T", None, "LIST", payload).unwrap();
    let fetched = out
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .find(|er| matches!(er.effect, orbital_core_base::effect_types::Effect::Fetch { .. }))
        .unwrap_or_else(|| panic!("no fetch ran: {out:?}"));
    assert!(fetched.is_executed(), "{fetched:?}");
    fetched
        .return_value
        .iter()
        .filter_map(|value| value.as_boxed_list())
        .flatten()
        .map(|row| row.get_path("id").as_deref().and_then(|v| v.as_str().map(str::to_string)).unwrap())
        .collect()
}

fn tickets() -> serde_json::Value {
    json!([
        { "id": "t1", "projectId": "p1", "status": "open", "score": 1 },
        { "id": "t2", "projectId": "p1", "status": "done", "score": 2 },
        { "id": "t3", "projectId": "p2", "status": "open", "score": 3 },
        { "id": "t4", "projectId": "p2", "status": "done", "score": 4 }
    ])
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

#[test]
fn control_an_s_expression_filter_returns_only_the_matching_rows() {
    let filter = json!(["=", ["object/get", "@entity", "projectId"], "p1"]);
    assert_eq!(sorted(fetched_ids(tickets(), filter, json!({}))), ["t1", "t2"]);
}

#[test]
fn an_object_filter_returns_the_rows_the_s_expression_form_returns() {
    let object = fetched_ids(tickets(), json!({ "projectId": "p1" }), json!({}));
    let sexpr = fetched_ids(tickets(), json!(["=", ["object/get", "@entity", "projectId"], "p1"]), json!({}));
    assert_eq!(sorted(object.clone()), ["t1", "t2"]);
    assert_eq!(object, sexpr);
}

#[test]
fn an_object_filter_value_that_is_a_payload_binding_resolves_before_comparing() {
    let ids = fetched_ids(tickets(), json!({ "projectId": "@payload.id" }), json!({ "id": "p2" }));
    assert_eq!(sorted(ids), ["t3", "t4"]);
}

#[test]
fn an_object_filter_value_that_is_an_expression_is_evaluated_before_comparing() {
    let ids = fetched_ids(tickets(), json!({ "score": ["+", "@payload.n", 1] }), json!({ "n": 2 }));
    assert_eq!(ids, ["t3"]);
}

#[test]
fn an_object_filters_keys_and_together() {
    let ids = fetched_ids(tickets(), json!({ "projectId": "p2", "status": "open" }), json!({}));
    assert_eq!(ids, ["t3"]);
}

#[test]
fn an_object_filter_that_matches_nothing_returns_no_rows() {
    assert!(fetched_ids(tickets(), json!({ "projectId": "nope" }), json!({})).is_empty());
}

#[test]
fn an_object_filter_with_no_keys_is_the_empty_conjunction_and_admits_every_row() {
    assert_eq!(sorted(fetched_ids(tickets(), json!({}), json!({}))), ["t1", "t2", "t3", "t4"]);
}

/// The ids a `fetch` lists after a `persist create` of `row`, on a Server kernel that keeps `[runtime]` rows in the kernel.
fn persisted_then_fetched(persistence: &str, row: serde_json::Value) -> Vec<String> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "rt", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Card", "persistence": persistence,
                "read_policy": if persistence == "persistent" { json!(true) } else { serde_json::Value::Null }, "create_policy": if persistence == "persistent" { json!(true) } else { serde_json::Value::Null }, "update_policy": if persistence == "persistent" { json!(true) } else { serde_json::Value::Null }, "delete_policy": if persistence == "persistent" { json!(true) } else { serde_json::Value::Null },
                "fields": [
                { "name": "id", "type": "string" }, { "name": "label", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Card", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Card", row]] },
                    { "from": "idle", "to": "idle", "event": "LIST", "effects": [["fetch", "Card", { "emit": { "success": "L" } }]] }] } }] }]
    }))
    .unwrap();
    let k = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        { let mut c = crate::support::config(); c.runtime_rows_in_kernel = true; c },
    );
    k.register_schema(schema).unwrap();
    door::run(&k.program_turn(), "T", None, "SAVE", Value::Null).unwrap();
    let out = door::run(&k.program_turn(), "T", None, "LIST", Value::Null).unwrap();
    out.iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| er.return_value.as_ref()?.as_boxed_list().map(|l| l.to_vec()))
        .flatten()
        .map(|row| row.get_path("id").as_deref().and_then(|v| v.as_str().map(str::to_string)).unwrap())
        .collect()
}

#[test]
fn a_runtime_row_persisted_with_an_id_is_fetched() {
    assert_eq!(persisted_then_fetched("runtime", json!({ "id": "c1", "label": "x" })), ["c1"]);
}

#[test]
fn control_a_persistent_row_persisted_with_an_id_is_fetched() {
    assert_eq!(persisted_then_fetched("persistent", json!({ "id": "c1", "label": "x" })), ["c1"]);
}

#[test]
fn control_a_runtime_row_persisted_without_an_id_is_fetched() {
    assert_eq!(persisted_then_fetched("runtime", json!({ "label": "x" })).len(), 1);
}

/// The completion events a fetch dispatch fired, as `(event, payload)`, with the fetch declared by `fetch_cfg`
/// and OPEN dispatched with `payload` over one seeded row `t0`.
fn fetch_completions(fetch_cfg: serde_json::Value, payload: serde_json::Value) -> Vec<(String, serde_json::Value)> {
    fetch_completions_over(Arc::new(InMemoryEntityCache::new()), fetch_cfg, payload, || {})
}

/// `fetch_completions` over `store`, calling `before_dispatch` once the program is loaded and seeded.
fn fetch_completions_over(store: Arc<dyn EntitySource>, fetch_cfg: serde_json::Value, payload: serde_json::Value, before_dispatch: impl FnOnce()) -> Vec<(String, serde_json::Value)> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["fetch", "Ticket", fetch_cfg]] }] } }] }]
    }))
    .unwrap();
    let k = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), crate::support::config());
    k.register_schema(schema).unwrap();
    store.write("Ticket", "t0", &from_json_value(&json!({ "id": "t0" })).unwrap()).unwrap();
    before_dispatch();
    let out = door::run(&k.program_turn(), "T", None, "OPEN", from_json_value(&payload).unwrap()).unwrap();
    out.iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| match &er.effect {
            orbital_core_base::effect_types::Effect::Emit { event, payload } => {
                Some((event.clone(), serde_json::to_value(payload).unwrap()))
            }
            _ => None,
        })
        .collect()
}

// EXEC-FETCH-3: a keyed fetch echoes its key in both completions.
#[test]
fn a_keyed_fetch_echoes_its_key_in_the_success_payload() {
    let emitted = fetch_completions(
        json!({ "key": "http", "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }),
        json!({}),
    );
    assert_eq!(emitted.len(), 1, "{emitted:?}");
    assert_eq!(emitted[0].0, "LOADED");
    assert_eq!(emitted[0].1["key"], json!("http"));
    assert_eq!(emitted[0].1["data"], json!([{ "id": "t0" }]));
    assert_eq!(emitted[0].1["totalCount"], json!(1.0));
}

#[test]
fn a_keyed_fetch_echoes_its_key_in_the_failure_payload() {
    let emitted = fetch_completions(
        json!({ "id": "absent", "key": "picker", "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }),
        json!({}),
    );
    assert_eq!(emitted.len(), 1, "{emitted:?}");
    assert_eq!(emitted[0].0, "LOAD_FAILED");
    assert_eq!(emitted[0].1["key"], json!("picker"));
    assert_eq!(emitted[0].1["code"], json!("not-found"));
    assert!(emitted[0].1["error"].is_string());
}

#[test]
fn a_fetch_key_is_an_expression_evaluated_against_the_step() {
    let emitted = fetch_completions(
        json!({ "key": "@payload.kind", "emit": { "success": "LOADED" } }),
        json!({ "kind": "hook" }),
    );
    assert_eq!(emitted[0].1["key"], json!("hook"));
}

#[test]
fn control_an_unkeyed_fetch_payloads_are_unchanged() {
    let success = fetch_completions(json!({ "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }), json!({}));
    assert_eq!(success[0].1, json!({ "data": [{ "id": "t0" }], "totalCount": 1.0 }));
    let failure = fetch_completions(
        json!({ "id": "absent", "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }),
        json!({}),
    );
    let fields: Vec<&str> = failure[0].1.as_object().unwrap().keys().map(String::as_str).collect();
    assert!(!fields.contains(&"key"), "{fields:?}");
}

/// An in-memory store counting the collection reads it is asked: the reads a fetch of a collection makes. A step's
/// own frame reads its one row with `read`, so that is not counted.
#[derive(Default)]
struct CountingReads {
    rows: InMemoryEntityCache,
    reads: AtomicUsize,
}

impl EntitySource for CountingReads {
    fn read(&self, t: &str, id: &str) -> Result<Arc<Value>, String> {
        self.rows.read(t, id)
    }
    fn write(&self, t: &str, id: &str, d: &Value) -> Result<Value, String> {
        self.rows.write(t, id, d)
    }
    fn create(&self, t: &str, d: &Value) -> Result<Value, String> {
        self.rows.create(t, d)
    }
    fn delete(&self, t: &str, id: &str) -> Result<(), String> {
        self.rows.delete(t, id)
    }
    fn clear(&self) -> Result<(), String> {
        self.rows.clear()
    }
    fn count(&self) -> Result<usize, String> {
        self.rows.count()
    }
    fn list(&self, t: &str) -> Result<Vec<Arc<Value>>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.rows.list(t)
    }
    fn query_page(&self, t: &str, query: &RowQuery) -> QueryAnswer<RowPage> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.rows.query_page(t, query)
    }
}

fn counted_fetch(fetch_cfg: serde_json::Value) -> (Vec<(String, serde_json::Value)>, usize) {
    let store = Arc::new(CountingReads::default());
    let emitted = fetch_completions_over(store.clone(), fetch_cfg, json!({}), || store.reads.store(0, Ordering::SeqCst));
    (emitted, store.reads.load(Ordering::SeqCst))
}

#[test]
fn edge_a_key_that_is_not_a_non_empty_string_fires_the_failure_route_and_reads_no_rows() {
    for key in [json!(""), json!(7)] {
        let (emitted, reads) = counted_fetch(json!({ "key": key, "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }));
        assert_eq!(emitted.len(), 1, "{emitted:?}");
        assert_eq!(emitted[0].0, "LOAD_FAILED");
        assert!(emitted[0].1["error"].as_str().is_some_and(|e| e.contains("call key must evaluate to a non-empty string")), "{emitted:?}");
        assert!(emitted[0].1.get("key").is_none(), "{emitted:?}");
        assert_eq!(reads, 0, "a fetch refused for its key read the store");
    }
}

#[test]
fn control_a_fetch_with_a_text_key_reads_the_store() {
    let (emitted, reads) = counted_fetch(json!({ "key": "k", "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }));
    assert_eq!(emitted[0].0, "LOADED", "{emitted:?}");
    assert!(reads > 0, "the counter never saw the read");
}

/// The fetch's own result over rows `t1` (score 1) and `t2` (no score), under `read_policy`.
fn fetch_result(read_policy: serde_json::Value, fetch_cfg: serde_json::Value) -> orbital_core_base::effect_types::EffectResult {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": read_policy, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }, { "name": "score", "type": "number" }] },
            "traits": [{ "name": "T", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["fetch", "Ticket", fetch_cfg]] }] } }] }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, crate::support::config());
    k.register_schema(schema).unwrap();
    for row in [json!({ "id": "t1", "score": 1 }), json!({ "id": "t2" })] {
        let id = row["id"].as_str().unwrap().to_string();
        cache.write("Ticket", &id, &from_json_value::<Value>(&row).unwrap()).unwrap();
    }
    let out = door::run(&k.program_turn(), "T", None, "OPEN", Value::Null).unwrap();
    out.iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .find(|er| matches!(er.effect, orbital_core_base::effect_types::Effect::Fetch { .. }))
        .cloned()
        .expect("the fetch ran")
}

fn faulting() -> serde_json::Value {
    json!(["/", "a", 1])
}

fn row_count(result: &orbital_core_base::effect_types::EffectResult) -> usize {
    assert!(result.is_executed(), "{result:?}");
    result.return_value.as_ref().and_then(|v| v.as_boxed_list().map(|l| l.len())).unwrap_or(0)
}

#[test]
fn a_fetch_argument_that_gives_nothing_to_use_is_unevaluated_routed_or_not() {
    let by_score = json!(["=", "@entity.score", faulting()]);
    let cases = [
        json!({ "id": faulting() }),
        json!({ "limit": faulting() }),
        json!({ "limit": 0 }),
        json!({ "limit": -1 }),
        json!({ "offset": faulting() }),
        json!({ "offset": -1 }),
        json!({ "orderBy": faulting() }),
        json!({ "orderBy": 7 }),
        json!({ "nearest": { "field": "score", "vector": faulting(), "k": 1 } }),
        json!({ "nearest": { "field": "score", "vector": [1], "k": 0 } }),
        json!({ "filter": by_score.clone() }),
        json!({ "id": "t1", "filter": ["=", 1, faulting()] }),
        json!({ "deliver": "ids", "filter": by_score }),
    ];
    for case in cases {
        let mut unrouted = case.clone();
        unrouted["emit"] = json!({ "success": "LOADED" });
        let result = fetch_result(json!(true), unrouted);
        assert!(result.is_failed() && result.unevaluated, "{case}: {result:?}");
        assert_eq!(result.routed_failure(), None, "{case}");
        let mut routed = case.clone();
        routed["emit"] = json!({ "success": "LOADED", "failure": "LOAD_FAILED" });
        let result = fetch_result(json!(true), routed);
        assert!(result.unevaluated, "{case}: {result:?}");
        assert_eq!(result.routed_failure().as_deref(), Some("LOAD_FAILED"), "{case}");
    }
}

#[test]
fn control_a_fetch_argument_that_evaluates_to_a_usable_value_fetches() {
    for (case, rows) in [
        (json!({ "id": "t1" }), 1),
        (json!({ "limit": 2 }), 2),
        (json!({ "offset": 1 }), 1),
        (json!({ "orderBy": "score:desc" }), 2),
        (json!({ "orderBy": "" }), 2),
        (json!({ "filter": ["=", ["object/get", "@entity", "score"], ["/", 2, 2]] }), 1),
    ] {
        let mut cfg = case.clone();
        cfg["emit"] = json!({ "success": "LOADED" });
        assert_eq!(row_count(&fetch_result(json!(true), cfg)), rows, "{case}");
    }
}

#[test]
fn a_faulting_filter_with_a_dotted_order_fails_the_fetch() {
    let filter = json!(["=", ["object/get", "@entity", "score"], faulting()]);
    let result = fetch_result(json!(true), json!({ "orderBy": "a.b", "filter": filter, "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }));
    assert!(result.is_failed() && result.unevaluated, "{result:?}");
    assert_eq!(result.routed_failure().as_deref(), Some("LOAD_FAILED"));
}

#[test]
fn control_a_dotted_order_with_a_good_filter_fetches_in_that_order() {
    let rows = json!([
        { "id": "t1", "projectId": "p1", "status": "open", "score": 1, "meta": { "rank": 1 } },
        { "id": "t2", "projectId": "p1", "status": "done", "score": 2, "meta": { "rank": 2 } },
        { "id": "t3", "projectId": "p2", "status": "open", "score": 3, "meta": { "rank": 3 } }
    ]);
    let cfg = json!({ "orderBy": "meta.rank:desc", "filter": { "status": "open" }, "emit": { "success": "L" } });
    assert_eq!(fetched_ids_by(rows, cfg, json!({})), ["t3", "t1"]);
}

#[test]
fn a_read_policy_that_faults_fails_the_fetch() {
    let policy = json!(["=", "@entity.id", faulting()]);
    let result = fetch_result(policy, json!({ "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }));
    assert!(result.is_failed() && result.unevaluated, "{result:?}");
}

/// EXEC-SEED-5 and G-CROSS-365: a session that bound no identity reads as the anonymous viewer, so a policy naming
/// `@user.id` resolves in a dispatch fetch and in a row-set resolve; an `or` policy over a field some rows lack
/// admits what its other branch admits. The `anonymous` row is readable only when `@user.id` is `"anonymous"`.
#[test]
fn an_unsigned_session_fetches_and_resolves_as_the_anonymous_viewer() {
    let f = |name: &str| json!(["object/get", "@entity", name]);
    let policy = json!(["or", ["!=", f("kind"), "memory"], ["=", f("ownerId"), "@user.id"]]);
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "g365", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Chunk", "persistence": "persistent", "read_policy": policy, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string" }, { "name": "ownerId", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Chunk", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "LIST",
                    "effects": [["fetch", "Chunk", { "emit": { "success": "L" } }]] }] } }] }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, crate::support::config());
    k.register_schema(schema).unwrap();
    for row in [
        json!({ "id": "lesson", "kind": "lesson" }),
        json!({ "id": "anon", "kind": "memory", "ownerId": "anonymous" }),
        json!({ "id": "theirs", "kind": "memory", "ownerId": "u2" }),
        json!({ "id": "orphan", "kind": "memory" }),
    ] {
        let id = row["id"].as_str().unwrap().to_string();
        cache.write("Chunk", &id, &from_json_value::<Value>(&row).unwrap()).unwrap();
    }
    let out = door::run(&k.program_turn(), "T", None, "LIST", Value::Null).unwrap();
    let ids =|out: &[(String, orbital_core_runtime::process_result::ProcessEventResult)]| {
        let mut ids: Vec<String> = out
            .iter()
            .flat_map(|(_, r)| r.effect_results.iter())
            .filter_map(|er| er.return_value.as_ref()?.as_boxed_list().map(|l| l.to_vec()))
            .flatten()
            .map(|row| row.get_path("id").as_deref().and_then(|v| v.as_str().map(str::to_string)).unwrap())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&out), vec!["anon", "lesson"], "dispatch fetch");
    let reference: orbital_core_base::row_set::RowSetRef = from_json_value(&json!({ "entityType": "Chunk", "ids": ["lesson", "anon", "theirs", "orphan"], "total": 4, "query": {} }))
    .unwrap();
    let page = k.program_turn().resolve_rows(&reference).unwrap();
    let mut resolved: Vec<String> = page.rows.iter().map(orbital_core_runtime::row_query::row_id).collect();
    resolved.sort();
    assert_eq!(resolved, vec!["anon", "lesson"], "row-set resolve");
}

/// The service read over a persistent `Ticket` carrying `access`, as viewer `u1`, every request answered from a seeded store.
fn read_rows_door(access: serde_json::Value) -> Result<Vec<String>, String> {
    let mut entity = json!({ "name": "Ticket", "persistence": "persistent", "collection": "tickets", "fields": [{ "name": "id", "type": "string" }] });
    entity.as_object_mut().unwrap().extend(access.as_object().unwrap().clone());
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1,
        "orbitals": [{ "name": "Main", "entity": entity, "traits": [], "pages": [] }]
    }))
    .unwrap();
    let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
    let store = InMemoryEntityCache::new();
    store.write("tickets", "n1", &from_json_value(&json!({ "id": "n1" })).unwrap()).unwrap();
    let mut progress = server.read_entity_rows("Ticket", Some(&json!({ "id": "u1" }))).map_err(|e| format!("{e:?}"))?;
    loop {
        match progress {
            ServerResolve::Done(page) => return Ok(page.rows.iter().map(orbital_core_runtime::row_query::row_id).collect()),
            ServerResolve::Await { flight, requests } => {
                let replies = requests
                    .iter()
                    .map(|p| IoReply { id: p.id, answer: BlockingHost { source: &store as &dyn EntitySource, service: None, substrate: None }.answer(&p.request) })
                    .collect();
                progress = server.resume_resolve(flight, replies).map_err(|e| format!("{e:?}"))?;
            }
        }
    }
}

/// EXEC-FETCH-4a: the service-read door.
#[test]
fn read_rows_gives_a_viewer_no_row_of_a_persistent_entity_with_no_read_rule() {
    let refused = read_rows_door(json!({}));
    assert!(refused.as_ref().is_err_and(|e| e.contains("states no @read rule")), "{refused:?}");
}

#[test]
fn control_read_rows_answers_a_persistent_entity_read_by_anyone() {
    assert_eq!(read_rows_door(json!({ "read_policy": true })).unwrap(), ["n1"]);
}

#[test]
fn c61_an_unknown_order_direction_is_refused() {
    let result = fetch_result(json!(true), json!({ "orderBy": "score:down", "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } }));
    assert!(result.is_failed() && result.unevaluated, "{result:?}");
    assert_eq!(result.routed_failure().as_deref(), Some("LOAD_FAILED"));
}

#[test]
fn control_c61_desc_orders_descending() {
    let ids = fetched_ids_by(tickets(), json!({ "orderBy": "score:desc", "emit": { "success": "L" } }), json!({}));
    assert_eq!(ids, ["t4", "t3", "t2", "t1"]);
}

/// The persist read and the by-id fetch of the ticket `t0`, under `read_policy`.
fn read_and_fetch(read_policy: serde_json::Value, id: &str) -> Vec<orbital_core_base::effect_types::EffectResult> {
    let emit = json!({ "emit": { "success": "LOADED", "failure": "LOAD_FAILED" } });
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Ticket", "persistence": "persistent", "read_policy": read_policy, "create_policy": true, "update_policy": true, "delete_policy": true, "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Ticket", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [
                    ["persist", "read", "Ticket", id, emit.clone()],
                    ["fetch", "Ticket", { "id": id, "emit": emit["emit"].clone() }]] }] } }] }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let k = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, crate::support::config());
    k.register_schema(schema).unwrap();
    cache.write("Ticket", "t0", &from_json_value::<Value>(&json!({ "id": "t0" })).unwrap()).unwrap();
    let out = door::run(&k.host_turn(Some("s1")), "T", None, "OPEN", Value::Null).unwrap();
    out.iter().flat_map(|(_, r)| r.effect_results.iter()).filter(|result| !result.completion).cloned().collect()
}

#[test]
fn c61_hidden_and_absent_rows_answer_alike() {
    let not_found = Some(orbital_core_base::bus_event::ServerEffectCode::NotFound);
    for (policy, id) in [(json!(false), "t0"), (json!(true), "absent"), (json!(false), "absent")] {
        let results = read_and_fetch(policy.clone(), id);
        let codes: Vec<_> = results.iter().map(|result| result.code).collect();
        assert_eq!(codes, [not_found, not_found], "{policy} {id}: {results:?}");
    }
}

#[test]
fn control_c61_a_readable_row_is_returned() {
    let results = read_and_fetch(json!(true), "t0");
    assert!(results.len() == 2 && results.iter().all(|result| result.is_executed()), "{results:?}");
}

// interpolate_filter_trait_refs (no gap id): a stored text shaped like a binding is data, not a binding.
/// The titles a search for the stored text `q` returns to the viewer `ann`.
fn searched(q: &str) -> Vec<String> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "sf", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
            "entity": { "name": "Item", "persistence": "persistent",
                "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true,
                "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "q", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Item", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SEARCH", "effects": [
                    ["set", "@entity.q", "@payload.q"],
                    ["fetch", "Item", { "filter": ["=", ["object/get", "@entity", "title"], "@entity.q"], "emit": { "success": "L" } }]] }] } }] }]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache.clone() as Arc<dyn EntitySource>, crate::support::config());
    kernel.register_schema(schema).unwrap();
    crate::support::identity::enable(&kernel, &[]);
    crate::support::identity::sign_in_as(&kernel, "ann", "ann", json!({}));
    for (id, title) in [("1", "ann"), ("2", "@user.id"), ("3", "plain"), ("4", "123"), ("5", "@entity.id")] {
        cache.write("Item", id, &from_json_value(&json!({ "id": id, "title": title })).unwrap()).unwrap();
    }
    let payload = from_json_value(&json!({ "q": q })).unwrap();
    let out = door::run(&kernel.host_turn(Some("ann")), "T", None, "SEARCH", payload).unwrap();
    out.iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter_map(|er| er.return_value.as_ref()?.as_boxed_list().map(|l| l.to_vec()))
        .flatten()
        .map(|row| row.get_path("title").as_deref().and_then(Value::as_str).unwrap_or_default().to_string())
        .collect()
}

#[test]
fn a_stored_text_shaped_like_a_binding_is_searched_as_text() {
    assert_eq!(searched("@user.id"), ["@user.id"]);
}

#[test]
fn a_stored_text_naming_the_row_is_searched_as_text() {
    assert_eq!(searched("@entity.id"), ["@entity.id"]);
}

#[test]
fn control_a_stored_plain_text_is_searched_as_text() {
    assert_eq!(searched("plain"), ["plain"]);
}

#[test]
fn control_a_stored_text_of_digits_is_searched_as_text() {
    assert_eq!(searched("123"), ["123"]);
}
