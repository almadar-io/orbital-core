// `@payload` is the payload of the event being processed, and only that (owner ruling 2026-10-12,
// drift D-2): nothing a trait received earlier carries over, an empty payload reads `{}`, and a
// tick has no payload. Twin of `@almadar/runtime` `test/payload-is-the-events-own.test.ts`.

use orbital_core_runtime::kernel::viewer_dispatch::isolated_step_start;
use crate::support::door::{run, run_start};
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::kernel::RuntimeKernel;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::json;

fn kernel() -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Picker",
                "linkedEntity": "Item",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "PICK",
                          "effects": [["set", "@entity.picked", "@payload.row"]] },
                        { "from": "idle", "to": "idle", "event": "SHOW",
                          "effects": [["set", "@entity.shown", "@payload.row"], ["set", "@entity.whole", "@payload"]] }
                    ]
                },
                "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.ticked", "@payload.row"]] }]
            }]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::server().register(schema)
}

fn payload(value: serde_json::Value) -> Value {
    from_json_value(&value).unwrap()
}

fn entity_after(kernel: &RuntimeKernel, event: &str, body: serde_json::Value) -> serde_json::Value {
    let outcomes = run(&kernel.program_turn(), "Picker", None, event, payload(body)).unwrap();
    let (_, result) = outcomes
        .iter()
        .find(|(t, r)| t == "Picker" && r.executed)
        .expect("Picker runs");
    serde_json::to_value(&result.entity_data).unwrap()
}

#[test]
fn an_event_reads_its_own_payload() {
    let kernel = kernel();
    let row = entity_after(&kernel, "PICK", json!({ "row": "r1" }));
    assert_eq!(row["picked"], json!("r1"));
}

#[test]
fn an_earlier_events_payload_does_not_carry_over() {
    let kernel = kernel();
    entity_after(&kernel, "PICK", json!({ "row": "r1" }));
    let row = entity_after(&kernel, "SHOW", json!({}));
    assert_ne!(
        row["shown"],
        json!("r1"),
        "the earlier PICK payload must not carry over: {row}"
    );
    assert_eq!(
        row["whole"],
        json!({}),
        "an empty payload reads {{}}: {row}"
    );
}

#[test]
fn a_tick_has_no_payload() {
    let kernel = kernel();
    entity_after(&kernel, "PICK", json!({ "row": "r1" }));
    let start = isolated_step_start("Picker".to_string(), None, "beat".to_string(), Value::Null, Some("beat".to_string()), None);
    let outcomes = run_start(&kernel.program_turn(), None, start).unwrap();
    let (_, tick) = outcomes.iter().find(|(t, _)| t == "Picker").expect("Picker ticks");
    let row = serde_json::to_value(&tick.entity_data).unwrap();
    assert_ne!(
        row["ticked"],
        json!("r1"),
        "a tick must not read an earlier payload: {row}"
    );
}
