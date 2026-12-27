// G-STD-451 with EXEC-AGENT-1: `persist/read-named entity { guest }` reads the guest's persisted entity through the
// guest's own `@read`, as the guest's own viewer, or as the one in the session `session` names (EXEC-BOUND-7).

use crate::support::door;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::InMemoryEntityCache;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

/// `Claim` admits every viewer; `Secret` admits only a signed-in one.
fn guest() -> serde_json::Value {
    let entity = |name: &str, policy: serde_json::Value| json!({ "name": name, "read_policy": policy, "fields": [
        { "name": "id", "type": "string" },
        { "name": "title", "type": "string", "default": "" }
    ] });
    json!({
        "name": "Register",
        "typeContractVersion": 1,
        "orbitals": [
            { "name": "Claims", "entity": entity("Claim", json!(["!=", "@user.id", ""])),
              "traits": [{ "name": "ClaimList", "linkedEntity": "Claim",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }],
              "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "ClaimList" }] }] },
            { "name": "Secrets", "entity": entity("Secret", json!(["!=", "@user.role", "anonymous"])),
              "traits": [{ "name": "SecretList", "linkedEntity": "Secret",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }
        ]
    })
}

fn opener() -> Arc<RuntimeKernel> {
    let read = |event: &str, guest: &str| json!({ "from": "idle", "to": "idle", "event": event, "effects": [
        ["persist/read-named", "@payload.entity", { "guest": guest, "emit": { "success": "READ", "failure": "REFUSED" } }]
    ] });
    let program = json!({
        "name": "Host",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Opener",
                "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [
                        ["program/open", "@payload.program", { "rows": "@payload.rows", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "READ", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    read("READ_GUEST", "@entity.guest"),
                    read("READ_STRANGER", "guest-never-opened")
                ] }
            }]
        }]
    });
    let schema: OrbitalSchema = from_json_value(&program).unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    let rows = json!([
        { "entity": "Claim", "rows": [{ "id": "c1", "title": "Flood" }, { "id": "c2", "title": "Fire" }] },
        { "entity": "Secret", "rows": [{ "id": "s1", "title": "Hidden" }] }
    ]);
    door::run(&kernel.program_turn(), "Opener", None, "GO", from_json_value(&json!({ "program": guest(), "rows": rows })).unwrap())
        .unwrap();
    kernel
}

fn read(event: &str, entity: &str) -> serde_json::Value {
    let kernel = opener();
    door::run(&kernel.program_turn(), "Opener", None, event, from_json_value(&json!({ "entity": entity })).unwrap()).unwrap();
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap()
}

fn titles(after: &serde_json::Value) -> Vec<String> {
    after["got"]["rows"].as_array().into_iter().flatten().filter_map(|row| row["title"].as_str().map(str::to_string)).collect()
}

#[test]
fn a_guests_entity_is_read_by_name_through_the_guests_own_read_policy() {
    let after = read("READ_GUEST", "Claim");
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert_eq!(after["got"]["entity"], "Claim", "{after}");
    assert_eq!(after["got"]["count"], 2.0, "{after}");
    let mut got = titles(&after);
    got.sort();
    assert_eq!(got, vec!["Fire".to_string(), "Flood".to_string()], "{after}");
}

#[test]
fn control_a_guest_entity_its_policy_keeps_from_the_signed_out_viewer_reads_no_rows() {
    let after = read("READ_GUEST", "Secret");
    assert!(titles(&after).is_empty(), "the guest's program session read a row its @read refuses the signed-out viewer: {after}");
}

#[test]
fn edge_an_entity_the_guest_does_not_declare_is_refused_by_name() {
    let after = read("READ_GUEST", "Run");
    let error = after["refused"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("'Run' is not a persisted entity"), "{after}");
}

#[test]
fn edge_a_guest_never_opened_is_refused_by_name() {
    let after = read("READ_STRANGER", "Claim");
    let error = after["refused"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("persist/read-named") && error.contains("guest-never-opened"), "{after}");
}

/// An opener whose orbital holds `grants`; `READ_AS` reads the guest's entity as the payload's `session`, `READ_OWN` with none.
fn granted_opener(grants: serde_json::Value) -> Arc<RuntimeKernel> {
    let program = json!({
        "name": "Host",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "osGrants": grants,
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Opener",
                "linkedEntity": "Run",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [
                        ["program/open", "@payload.program", { "rows": "@payload.rows", "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "READ", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    { "from": "idle", "to": "idle", "event": "READ_AS", "effects": [
                        ["persist/read-named", "@payload.entity", { "guest": "@entity.guest", "session": "@payload.session", "emit": { "success": "READ", "failure": "REFUSED" } }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "READ_OWN", "effects": [
                        ["persist/read-named", "@payload.entity", { "guest": "@entity.guest", "emit": { "success": "READ", "failure": "REFUSED" } }]
                    ] }
                ] }
            }]
        }]
    });
    let schema: OrbitalSchema = from_json_value(&program).unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    kernel
}

fn opened_and_read(kernel: &Arc<RuntimeKernel>, session: Option<&str>, guest: serde_json::Value, event: &str, payload: serde_json::Value) -> serde_json::Value {
    let turn = kernel.host_turn(session);
    let rows = json!([{ "entity": "Claim", "rows": [{ "id": "c1", "title": "Flood" }] }]);
    door::run(&turn, "Opener", None, "GO", from_json_value(&json!({ "program": guest, "rows": rows })).unwrap()).unwrap();
    door::run(&turn, "Opener", None, event, from_json_value(&payload).unwrap()).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Opener", None).entity).unwrap()
}

fn introspect() -> serde_json::Value {
    json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] })
}

#[test]
fn q4_read_named_with_another_session_needs_the_grant() {
    let after = opened_and_read(&granted_opener(json!({})), None, guest(), "READ_AS", json!({ "entity": "Claim", "session": "tab-2" }));
    assert!(after["refused"]["error"].as_str().unwrap_or_default().contains("introspect"), "{after}");
    assert!(titles(&after).is_empty(), "{after}");
}

#[test]
fn control_q4_the_granted_orbital_names_the_session() {
    let after = opened_and_read(&granted_opener(introspect()), None, guest(), "READ_AS", json!({ "entity": "Claim", "session": "tab-2" }));
    assert_eq!(titles(&after), vec!["Flood".to_string()], "{after}");
}

#[test]
fn control_q4_naming_the_asking_session_needs_no_grant() {
    let after = opened_and_read(&granted_opener(json!({})), Some("tab-1"), guest(), "READ_AS", json!({ "entity": "Claim", "session": "tab-1" }));
    assert_eq!(titles(&after), vec!["Flood".to_string()], "{after}");
}

/// A guest whose `Claim` is read only by a viewer of the red team.
fn team_guest() -> serde_json::Value {
    let mut program = guest();
    program["orbitals"][0]["entity"]["read_policy"] = json!(["=", "@user.team", "red"]);
    program
}

#[test]
fn c40_read_named_without_session_is_not_judged_with_the_openers_row() {
    let kernel = granted_opener(json!({}));
    crate::support::identity::enable(&kernel, &["team"]);
    crate::support::identity::sign_in_as(&kernel, "tab-1", "u1", json!({ "team": "red" }));
    let after = opened_and_read(&kernel, Some("tab-1"), team_guest(), "READ_OWN", json!({ "entity": "Claim" }));
    assert!(titles(&after).is_empty(), "{after}");
}

#[test]
fn control_c40_named_session_reads_that_sessions_rows() {
    let after = opened_and_read(&granted_opener(introspect()), Some("tab-1"), guest(), "READ_AS", json!({ "entity": "Claim", "session": "tab-2" }));
    assert_eq!(titles(&after), vec!["Flood".to_string()], "{after}");
}
