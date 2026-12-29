// EXEC-STORE-9: `store/sample { entity, fields, limit }` (G-CROSS-850): up to `limit` raw rows of a persisted entity as cells, read through
// the app's store with no row-shape check. Only a program-session step may ask; a client session's step is refused.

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
    kernel_reading(json!(["!=", "@user.id", ""]))
}

fn kernel_reading(note_read: serde_json::Value) -> Arc<RuntimeKernel> {
    kernel_declaring(json!({ "read_policy": note_read }))
}

fn kernel_declaring(note_access: serde_json::Value) -> Arc<RuntimeKernel> {
    let sample = |event: &str, request: serde_json::Value| {
        json!({ "from": "idle", "to": "idle", "event": event, "effects": [
            ["store/sample", request, { "emit": { "success": "SAMPLED", "failure": "REFUSED" } }]
        ] })
    };
    let mut note = json!({ "name": "Note", "persistence": "persistent",
        "fields": [{ "name": "id", "type": "string" }, { "name": "due", "type": "string" }, { "name": "rank", "type": "number" }] });
    if let (Some(note), Some(access)) = (note.as_object_mut(), note_access.as_object()) {
        note.extend(access.clone());
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Sample",
        "typeContractVersion": 1,
        "orbitals": [
            { "name": "Notes",
              "entity": note,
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
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel
}

fn after(session: Option<&str>, event: &str) -> serde_json::Value {
    let kernel = kernel();
    let turn = match session {
        Some(session) => kernel.host_turn(Some(session)),
        None => kernel.program_turn(),
    };
    crate::support::door::run(&turn, "Sampler", None, event, Value::Null).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap()
}

#[test]
fn a_server_read_entity_is_sampled_by_a_program_step() {
    let kernel = kernel_declaring(json!({ "access_waivers": { "read_server": "only the server reads it" } }));
    let turn = kernel.program_turn();
    crate::support::door::run(&turn, "Sampler", None, "SAMPLE", Value::Null).unwrap();
    let state = serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap();
    assert_eq!(state["got"]["sampled"], 3.0, "{state}");
    assert_eq!(state["got"]["hidden"], 0.0, "{state}");
}

#[test]
fn control_an_entity_stating_no_read_rule_is_still_refused_by_name() {
    let kernel = kernel_declaring(json!({}));
    let turn = kernel.program_turn();
    crate::support::door::run(&turn, "Sampler", None, "SAMPLE", Value::Null).unwrap();
    let state = serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap();
    assert!(state["refused"]["error"].as_str().is_some_and(|error| error.contains("'Note'")), "{state}");
}

#[test]
fn rows_the_read_policy_hides_are_counted_beside_the_rows_read() {
    let kernel = kernel_reading(json!(["=", "@entity.due", "later"]));
    let turn = kernel.program_turn();
    crate::support::door::run(&turn, "Sampler", None, "SAMPLE", Value::Null).unwrap();
    let state = serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap();
    assert_eq!(state["got"]["sampled"], 1.0, "{state}");
    assert_eq!(state["got"]["hidden"], 2.0, "the misfitting row n2 is hidden, and the answer says so: {state}");
    let unnamed = |field: &str| json!({ "entity": "Note", "id": "", "field": field, "reason": format!("Note.{field}: a row @read hides does not fit its declaration") });
    assert_eq!(state["got"]["misfits"], json!([unnamed("due"), unnamed("rank")]), "a hidden misfit is counted per field: {state}");
    let answer = state["got"].to_string();
    for secret in ["n2", "first", "7", "2026"] {
        assert!(!answer.contains(secret), "nothing of a hidden row is answered ({secret}): {state}");
    }
}

#[test]
fn control_fitting_hidden_rows_count_no_misfit_and_a_visible_misfit_is_still_named() {
    let kernel = kernel_reading(json!(["=", "@entity.id", "n2"]));
    let turn = kernel.program_turn();
    crate::support::door::run(&turn, "Sampler", None, "SAMPLE", Value::Null).unwrap();
    let state = serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap();
    assert_eq!(state["got"]["hidden"], 2.0, "{state}");
    let misfits = state["got"]["misfits"].as_array().cloned().unwrap_or_default();
    assert_eq!(misfits.len(), 2, "{state}");
    assert!(misfits.iter().all(|misfit| misfit["id"] == "n2"), "{state}");
}

#[test]
fn control_a_policy_that_admits_every_row_hides_none() {
    let state = after(None, "SAMPLE");
    assert_eq!(state["got"]["sampled"], 3.0, "{state}");
    assert_eq!(state["got"]["hidden"], 0.0, "{state}");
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
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel
}

fn sampled_from_s1(kernel: &Arc<RuntimeKernel>) -> serde_json::Value {
    let turn = kernel.host_turn(Some("s1"));
    crate::support::door::run(&turn, "Sampler", None, "SAMPLE", Value::Null).unwrap();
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

/// The sampler's step is the viewer's when its trait says `stepOwner: viewer`.
fn sampled_by(owner: &str, read_policy: serde_json::Value) -> serde_json::Value {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Sample", "typeContractVersion": 1,
        "orbitals": [
            { "name": "Notes",
              "entity": { "name": "Note", "persistence": "persistent", "read_policy": read_policy,
                  "fields": [{ "name": "id", "type": "string" }, { "name": "due", "type": "string" }] },
              "traits": [{ "name": "NoteList", "linkedEntity": "Note",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "Probe", "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Sampler", "linkedEntity": "Run",
                  "config": { "stepOwner": { "type": "string", "default": owner, "values": ["viewer", "program", "row"] } },
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "SAMPLE", "effects": [
                          ["store/sample", { "entity": "Note", "fields": ["due"], "limit": 3 }, { "emit": { "success": "SAMPLED", "failure": "REFUSED" } }]] },
                      { "from": "idle", "to": "idle", "event": "SAMPLED", "effects": [["set", "@entity.got", "@payload.value"]] },
                      { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
                  ] } }] }
        ]
    }))
    .unwrap();
    let cache = Arc::new(InMemoryEntityCache::new());
    for (id, due) in [("n1", "2026-12-01"), ("n2", "soon"), ("n3", "later")] {
        cache.write("Note", id, &as_value(&json!({ "id": id, "due": due }))).unwrap();
    }
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, cache as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    let turn = kernel.program_turn();
    crate::support::door::run(&turn, "Sampler", None, "SAMPLE", Value::Null).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap()
}

fn sampled_dues(state: &serde_json::Value) -> Vec<&str> {
    let mut dues: Vec<&str> = state["got"]["cells"].as_array().into_iter().flatten().filter_map(|cell| cell["value"].as_str()).collect();
    dues.sort_unstable();
    dues
}

fn later_only() -> serde_json::Value {
    json!(["=", "@entity.due", "later"])
}

fn later_or_the_program() -> serde_json::Value {
    json!(["or", ["=", "@user.program", true], later_only()])
}

#[test]
fn q6_a_sample_of_a_read_scoped_entity_returns_only_rows_the_step_may_read() {
    for policy in [later_only(), later_or_the_program()] {
        let state = sampled_by("viewer", policy);
        assert_eq!(sampled_dues(&state), ["later"], "{state}");
    }
}

#[test]
fn control_q6_a_program_owned_step_samples_every_row() {
    let state = sampled_by("program", later_or_the_program());
    assert_eq!(sampled_dues(&state), ["2026-12-01", "later", "soon"], "{state}");
}

#[test]
fn r3_a_program_owned_sample_is_scoped_where_the_policy_does_not_name_the_program() {
    let state = sampled_by("program", later_only());
    assert_eq!(sampled_dues(&state), ["later"], "{state}");
}

/// A guest whose `Note` only the program reads, sampled through `store/sample { guest }` by a step `owner` owns.
fn sampled_from_a_guest_by(owner: &str) -> serde_json::Value {
    let program_only = json!(["=", "@user.program", true]);
    let guest = json!({
        "name": "Register", "typeContractVersion": 1,
        "orbitals": [{ "name": "Notes",
            "entity": { "name": "Note", "persistence": "persistent", "read_policy": program_only, "create_policy": program_only,
                "fields": [{ "name": "id", "type": "string" }, { "name": "due", "type": "string" }] },
            "traits": [{ "name": "NoteList", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }]
    });
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Host", "typeContractVersion": 1,
        "orbitals": [{ "name": "Probe", "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Sampler", "linkedEntity": "Run",
                "config": { "stepOwner": { "type": "string", "default": owner, "values": ["viewer", "program", "row"] } },
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [
                        ["program/open", "@payload.program", { "rows": "@payload.rows", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "SAMPLE", "effects": [
                        ["store/sample", { "entity": "Note", "fields": ["due"], "limit": 3, "guest": "@entity.guest" }, { "emit": { "success": "SAMPLED", "failure": "REFUSED" } }]] },
                    { "from": "idle", "to": "idle", "event": "SAMPLED", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
                ] } }] }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    let rows = json!([{ "entity": "Note", "rows": [{ "id": "n1", "due": "later" }] }]);
    let turn = kernel.program_turn();
    crate::support::door::run(&turn, "Sampler", None, "GO", as_value(&json!({ "program": guest, "rows": rows }))).unwrap();
    crate::support::door::run(&turn, "Sampler", None, "SAMPLE", Value::Null).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Sampler", None).entity).unwrap()
}

#[test]
fn r3_a_program_steps_guest_sample_reads_as_the_program() {
    let state = sampled_from_a_guest_by("program");
    assert!(state.get("refused").is_none_or(serde_json::Value::is_null), "{state}");
    assert_eq!(sampled_dues(&state), ["later"], "{state}");
}

#[test]
fn control_r3_a_viewer_steps_guest_sample_is_not_the_program() {
    let state = sampled_from_a_guest_by("viewer");
    assert!(state.get("refused").is_none_or(serde_json::Value::is_null), "{state}");
    assert!(state["got"]["cells"].as_array().is_some_and(Vec::is_empty), "{state}");
}
