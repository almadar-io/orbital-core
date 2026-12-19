// EXEC-STORE-9: `store/sample { entity, fields, limit }` (G-CROSS-850): up to `limit` raw rows of a persisted entity as cells, read through
// the app's store with no row-shape check. Only a program-session step may ask; a client session's step is refused.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

fn as_value(json: &serde_json::Value) -> Value {
    from_json_value(json).unwrap()
}

fn kernel() -> Arc<RuntimeKernel> {
    let sample = |event: &str, request: serde_json::Value| {
        json!({ "from": "idle", "to": "idle", "event": event, "effects": [
            ["store/sample", request, { "emit": { "success": "SAMPLED", "failure": "REFUSED" } }]
        ] })
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Sample",
        "typeContractVersion": 1,
        "orbitals": [
            { "name": "Notes",
              "entity": { "name": "Note", "persistence": "persistent", "read_policy": ["!=", "@user.id", ""],
                  "fields": [{ "name": "id", "type": "string" }, { "name": "due", "type": "string" }, { "name": "rank", "type": "number" }] },
              "traits": [{ "name": "NoteList", "linkedEntity": "Note",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "Probe",
              "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Sampler", "linkedEntity": "Run",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      sample("SAMPLE", json!({ "entity": "Note", "fields": ["due", "missing"], "limit": 3 })),
                      sample("SAMPLE_GHOST", json!({ "entity": "Ghost", "fields": ["due"], "limit": 2 })),
                      sample("SAMPLE_NO_LIMIT", json!({ "entity": "Note", "fields": ["due"], "limit": 0 })),
                      { "from": "idle", "to": "idle", "event": "SAMPLED", "effects": [["set", "@entity.got", "@payload.value"]] },
                      { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
                  ] } }] }
        ]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    for row in [
        json!({ "id": "n1", "due": "2026-12-01" }),
        json!({ "id": "n2", "due": 7, "rank": "first" }),
        json!({ "id": "n3", "due": "later" }),
    ] {
        cache.write("Note", row["id"].as_str().unwrap(), &as_value(&row)).unwrap();
    }
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::default());
    kernel.register_schema(schema).unwrap();
    kernel
}

fn after(session: Option<&str>, event: &str) -> serde_json::Value {
    let kernel = kernel();
    let turn = match session {
        Some(session) => kernel.host_turn(Some(session)),
        None => kernel.program_turn(),
    };
    turn.dispatch("Sampler", None, event, Value::Null).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap()
}

#[test]
fn a_program_step_reads_raw_bounded_cells_whatever_their_stored_shape() {
    let state = after(None, "SAMPLE");
    assert!(state.get("refused").is_none_or(serde_json::Value::is_null), "{state}");
    let cells = state["got"]["cells"].as_array().cloned().unwrap_or_default();
    assert_eq!(cells.len(), 6, "three rows, two fields each: {state}");
    assert!(cells.iter().all(|cell| cell["entity"] == "Note"), "{state}");
    assert!(cells.iter().any(|cell| cell["field"] == "due" && cell["value"] == 7.0), "a number in a string field is read, not refused: {state}");
    let misfits = state["got"]["misfits"].as_array().cloned().unwrap_or_default();
    assert_eq!(misfits.len(), 2, "the kernel names every field of the one row its declaration does not fit: {state}");
    assert!(misfits.iter().all(|misfit| misfit["id"] == "n2"), "{state}");
    let fields: Vec<&str> = misfits.iter().filter_map(|misfit| misfit["field"].as_str()).collect();
    assert_eq!(fields, ["due", "rank"], "{state}");
    assert!(misfits[0]["reason"].as_str().is_some_and(|reason| reason.contains("Note.due")), "{state}");
    assert!(cells.iter().any(|cell| cell["field"] == "missing" && cell["value"].is_null()), "a field a row lacks reads null: {state}");
}

#[test]
fn control_a_client_sessions_step_is_refused_and_reads_nothing() {
    let state = after(Some("tab-1"), "SAMPLE");
    let error = state["refused"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("not-program-session"), "{state}");
    assert!(state.get("got").is_none_or(serde_json::Value::is_null), "{state}");
}

#[test]
fn edge_an_entity_the_program_does_not_persist_is_refused_by_name() {
    let state = after(None, "SAMPLE_GHOST");
    let error = state["refused"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("'Ghost' is not a persisted entity"), "{state}");
}

#[test]
fn edge_a_limit_below_one_is_refused() {
    let state = after(None, "SAMPLE_NO_LIMIT");
    let error = state["refused"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("limit"), "{state}");
}

// EXEC-DIST-9 (owner 2026-12-19): a session's own direct dispatch of a boot-only trait stays a viewer step.
fn paged_sampler(boot: bool) -> Arc<RuntimeKernel> {
    let sampler = json!({ "name": "Sampler", "linkedEntity": "Run",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "SAMPLE", "effects": [
                ["store/sample", { "entity": "Note", "fields": ["due"], "limit": 3 }, { "emit": { "success": "SAMPLED", "failure": "REFUSED" } }]] },
            { "from": "idle", "to": "idle", "event": "SAMPLED", "effects": [["set", "@entity.got", "@payload.value"]] },
            { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
        ] } });
    let page = if boot {
        json!({ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Sampler" }] })
    } else {
        json!({ "name": "Home", "path": "/", "traits": [{ "ref": "Sampler" }] })
    };
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Sample", "typeContractVersion": 1,
        "orbitals": [
            { "name": "Notes",
              "entity": { "name": "Note", "persistence": "persistent", "read_policy": ["!=", "@user.id", ""],
                  "fields": [{ "name": "id", "type": "string" }, { "name": "due", "type": "string" }] },
              "traits": [{ "name": "NoteList", "linkedEntity": "Note",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "Probe", "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [sampler], "pages": [page] }
        ]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    cache.write("Note", "n1", &as_value(&json!({ "id": "n1", "due": "2026-12-01" }))).unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::default());
    kernel.register_schema(schema).unwrap();
    kernel
}

fn sampled_from_s1(kernel: &Arc<RuntimeKernel>) -> serde_json::Value {
    let turn = kernel.host_turn(Some("s1"));
    turn.dispatch("Sampler", None, "SAMPLE", Value::Null).unwrap();
    let program = kernel.program_turn();
    let mut state = serde_json::to_value(&program.snapshot_trait("Sampler", None).entity).unwrap();
    let viewer = serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap();
    for key in ["got", "refused"] {
        if state.get(key).is_none_or(serde_json::Value::is_null) {
            state[key] = viewer.get(key).cloned().unwrap_or(serde_json::Value::Null);
        }
    }
    state
}

#[test]
fn a_session_dispatch_of_a_boot_only_trait_stays_a_viewer_step() {
    let state = sampled_from_s1(&paged_sampler(true));
    assert!(state["refused"]["error"].as_str().unwrap_or_default().contains("not-program-session"), "{state}");
}

#[test]
fn control_a_session_dispatch_of_a_route_trait_stays_a_viewer_step() {
    let state = sampled_from_s1(&paged_sampler(false));
    assert!(state["refused"]["error"].as_str().unwrap_or_default().contains("not-program-session"), "{state}");
}
