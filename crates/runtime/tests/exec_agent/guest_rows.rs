// EXEC-CONC-7 with EXEC-STEP-1a: a `program/dispatch` into a guest may name the keyed row (`entityId`) its delivery
// steps, so an ask whose answer a keyed listen routes back to that row finds it.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::InMemoryEntityCache;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

/// Binder starts an ask on the row it is stepped on and answers BOUND only on a row that is verifying; Verifier's
/// answer reaches Binder on the row `bind-<requestId>`, as std-identity-binding's composers route it.
fn guest() -> serde_json::Value {
    json!({
        "name": "Bind",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Bind",
            "entity": { "name": "Ask", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "stage", "type": "string", "default": "" },
                { "name": "requestId", "type": "number", "default": 0 }
            ] },
            "traits": [
                { "name": "Binder", "linkedEntity": "Ask",
                  "listens": [{ "event": "VERIFIED", "triggers": "VERIFIED", "source": { "kind": "trait", "trait": "Verifier" },
                                "key": ["str/concat", "bind-", "@payload.requestId"] }],
                  "emits": [
                      { "event": "VERIFY", "scope": "external", "payloadSchema": [{ "name": "requestId", "type": "number" }] },
                      { "event": "BOUND", "scope": "external", "payloadSchema": [{ "name": "requestId", "type": "number" }] }
                  ],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "ASK", "effects": [
                          ["set", "@entity.stage", "verifying"],
                          ["set", "@entity.requestId", "@payload.requestId"],
                          ["emit", "VERIFY", { "requestId": "@payload.requestId" }]
                      ] },
                      { "from": "idle", "to": "idle", "event": "VERIFIED", "guard": ["=", "@entity.stage", "verifying"], "effects": [
                          ["emit", "BOUND", { "requestId": "@entity.requestId" }],
                          ["set", "@entity.stage", ""],
                          ["set", "@entity.requestId", 0]
                      ] }
                  ] } },
                { "name": "Verifier", "linkedEntity": "Ask",
                  "listens": [{ "event": "VERIFY", "triggers": "VERIFY", "source": { "kind": "trait", "trait": "Binder" } }],
                  "emits": [{ "event": "VERIFIED", "scope": "external", "payloadSchema": [{ "name": "requestId", "type": "number" }] }],
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [
                      { "from": "ready", "to": "ready", "event": "VERIFY", "effects": [
                          ["emit", "VERIFIED", { "requestId": "@payload.requestId" }]
                      ] }
                  ] } }
            ],
            "pages": [{ "name": "Work", "path": "", "protocol": "boot", "traits": [{ "ref": "Binder" }, { "ref": "Verifier" }] }]
        }]
    })
}

fn opener() -> Arc<RuntimeKernel> {
    let emit = json!({ "success": "ANSWERED", "failure": "REFUSED" });
    let ask = |event: &str, address: &str, options: serde_json::Value| {
        let mut options = options;
        options["guest"] = json!("@entity.guest");
        options["emit"] = emit.clone();
        json!({ "from": "idle", "to": "idle", "event": event, "effects": [["program/dispatch", address, { "requestId": 3 }, options]] })
    };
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
                        ["program/open", "@payload.program", { "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "REFUSED" } }]
                    ] },
                    { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                    { "from": "idle", "to": "idle", "event": "ANSWERED", "effects": [["set", "@entity.got", "@payload.value"]] },
                    { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] },
                    ask("ASK_BARE", "ASK", json!({})),
                    ask("ASK_ROW", "ASK", json!({ "entityId": "bind-3" })),
                    ask("ASK_TRAIT_ROW", "Binder.ASK", json!({ "entityId": "bind-3" })),
                    ask("ASK_EMPTY_ROW", "ASK", json!({ "entityId": "" })),
                    ask("ASK_NUMBER_ROW", "ASK", json!({ "entityId": 3 }))
                ] }
            }]
        }]
    });
    let schema: OrbitalSchema = from_json_value(&program).unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Opener",None, "GO", from_json_value(&json!({ "program": guest() })).unwrap()).unwrap();
    kernel
}

fn run(event: &str) -> serde_json::Value {
    let kernel = opener();
    crate::support::door::run(&kernel.program_turn(), "Opener",None, event, Value::Null).unwrap();
    serde_json::to_value(&kernel.program_turn().snapshot_trait("Opener", None).entity).unwrap()
}

fn emitted(after: &serde_json::Value) -> Vec<(String, Option<f64>)> {
    after["got"]["emitted"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| (e["event"].as_str().unwrap_or_default().to_string(), e["payload"]["requestId"].as_f64()))
        .collect()
}

fn bound(after: &serde_json::Value) -> bool {
    emitted(after).contains(&("BOUND".to_string(), Some(3.0)))
}

#[test]
fn a_bare_guest_dispatch_that_names_a_row_steps_that_row_so_its_keyed_answer_completes_the_ask() {
    let after = run("ASK_ROW");
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(bound(&after), "the ask began on bind-3, where VERIFIED is routed: {after}");
}

#[test]
fn a_trait_addressed_guest_dispatch_that_names_a_row_steps_that_row() {
    let after = run("ASK_TRAIT_ROW");
    assert!(bound(&after), "{after}");
}

#[test]
fn control_a_guest_dispatch_naming_no_row_steps_the_default_row_so_the_keyed_answer_misses_the_ask() {
    let after = run("ASK_BARE");
    assert!(emitted(&after).contains(&("VERIFY".to_string(), Some(3.0))), "the ask began: {after}");
    assert!(!bound(&after), "VERIFIED reached bind-3, which never began verifying: {after}");
}

#[test]
fn edge_an_empty_row_counts_as_absent() {
    let after = run("ASK_EMPTY_ROW");
    assert!(after.get("refused").is_none_or(serde_json::Value::is_null), "{after}");
    assert!(!bound(&after), "{after}");
}

#[test]
fn edge_a_row_that_is_not_text_is_refused_by_name() {
    let after = run("ASK_NUMBER_ROW");
    assert_eq!(
        after["refused"]["error"], "program/dispatch: options.entityId names the guest row the delivery steps, as text",
        "{after}"
    );
}
