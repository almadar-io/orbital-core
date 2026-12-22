// EXEC-STEP-1 / EXEC-QUEUE-5 (G-CROSS-993): a listen's `when` guard reads the listener's own frame as `@entity`, so a
// delivery the guard admits on what the listener holds steps it, and one it rules out does not.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;

fn kernel() -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "mode", "type": "string" }] },
            "traits": [
                { "name": "Sender", "linkedEntity": "Note", "emits": [{ "event": "PING" }], "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", { "want": "open" }]] }]
                } },
                { "name": "Receiver", "linkedEntity": "Note",
                  "listens": [{ "event": "PING", "triggers": "RECEIVE", "guard": ["=", "@entity.mode", "@payload.want"], "source": { "kind": "trait", "trait": "Sender" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ARM", "effects": [["set", "@entity.mode", "open"]] },
                        { "from": "idle", "to": "heard", "event": "RECEIVE" }
                    ]
                  } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

#[test]
fn a_listen_guard_reading_the_listeners_entity_admits_a_delivery_that_matches_what_it_holds() {
    let k = kernel();
    crate::support::door::run(&k.program_turn(), "Receiver", None, "ARM", Value::Null).unwrap();
    crate::support::door::run(&k.program_turn(), "Sender", None, "GO", Value::Null).unwrap();
    assert_eq!(k.program_turn().snapshot_trait("Receiver", None).state, "heard");
}

#[test]
fn control_a_listen_guard_reading_the_listeners_entity_rules_out_a_delivery_that_does_not_match() {
    let k = kernel();
    crate::support::door::run(&k.program_turn(), "Sender", None, "GO", Value::Null).unwrap();
    assert_ne!(k.program_turn().snapshot_trait("Receiver", None).state, "heard", "a ruled-out delivery never steps the listener");
}
