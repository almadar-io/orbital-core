// G-ORBITAL-CORE-388 end to end: a guest `program/open` opens from a keyed row's step is owned by that row and ends
// when the row drops (EXEC-STEP-1b); one opened from the program's own step outlives every row.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::Arc;

fn tiny_guest() -> serde_json::Value {
    json!({
        "name": "Tiny",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Tiny",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Idle",
                "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "PING" }
                ] }
            }],
            "pages": [{ "name": "Home", "path": "", "protocol": "boot", "traits": [{ "ref": "Idle" }] }]
        }]
    })
}

fn open_effect() -> serde_json::Value {
    json!(["program/open", "@payload.program", { "integrations": "live" }, { "emit": { "success": "OPENED", "failure": "OPEN_FAILED" } }])
}

fn host() -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "guest-row-owner",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Cart", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "guest", "type": "string", "default": "" }
            ] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Cart",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "BOOT", "effects": [open_effect()] },
                      { "from": "idle", "to": "idle", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                      { "from": "idle", "to": "idle", "event": "OPEN_FAILED", "effects": [["set", "@entity.refused", "@payload"]] }
                  ] } },
                { "name": "Line", "linkedEntity": "Cart",
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }], "transitions": [
                      { "from": "idle", "to": "busy", "event": "WORK", "effects": [open_effect()] },
                      { "from": "busy", "to": "busy", "event": "OPENED", "effects": [["set", "@entity.guest", "@payload.value.guest"]] },
                      { "from": "busy", "to": "busy", "event": "OPEN_FAILED", "effects": [["set", "@entity.refused", "@payload"]] },
                      { "from": "busy", "to": "idle", "event": "END", "effects": [["set", "@entity.guest", ""]] },
                      { "from": "idle", "to": "busy", "event": "ENTER" },
                      { "from": "busy", "to": "idle", "event": "LEAVE" }
                  ] } }
            ],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER));
    kernel.register_schema(schema).expect("the program registers");
    kernel.serve_here();
    kernel
}

fn program_payload() -> Value {
    from_json_value(&json!({ "program": tiny_guest() })).unwrap()
}

fn open_guests(kernel: &RuntimeKernel) -> bool {
    kernel.guest_kernel("guest-1").is_some()
}

#[test]
fn a_guest_program_open_ran_in_a_keyed_row_ends_when_the_row_drops() {
    let kernel = host();
    crate::support::door::run(&kernel.program_turn(), "Line",Some("r1"), "WORK", program_payload()).expect("the row opens the guest");
    assert!(open_guests(&kernel), "control: the row's open made the guest");
    crate::support::door::run(&kernel.program_turn(), "Line",Some("r1"), "END", Value::Null).expect("the row ends");
    assert!(!open_guests(&kernel), "the guest the dropped row opened is still open");
}

#[test]
fn a_guest_program_open_ran_at_boot_outlives_a_row_drop() {
    let kernel = host();
    crate::support::door::run(&kernel.program_turn(), "Desk",None, "BOOT", program_payload()).expect("the program opens the guest");
    assert!(open_guests(&kernel), "control: the program's open made the guest");
    crate::support::door::run(&kernel.program_turn(), "Line",Some("r1"), "ENTER", Value::Null).expect("an unrelated row enters");
    crate::support::door::run(&kernel.program_turn(), "Line",Some("r1"), "LEAVE", Value::Null).expect("and leaves, so it drops");
    assert!(open_guests(&kernel), "a row's drop closed a guest the program opened");
}
