//! `store/sample` (G-CROSS-850) asks a host for at most `limit` rows, reads what it answers raw, and applies the limit itself
//! when a host answers more.

use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::resumable::{IoAnswer, IoRequest};
use serde_json::json;
use std::sync::{Arc, Mutex};

fn kernel() -> Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "Sample", "typeContractVersion": 1,
        "orbitals": [
            { "name": "Notes",
              "entity": { "name": "Note", "persistence": "persistent", "read_policy": ["!=", "@user.id", ""],
                  "fields": [{ "name": "id", "type": "string" }, { "name": "due", "type": "string" }] },
              "traits": [{ "name": "NoteList", "linkedEntity": "Note",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
            { "name": "Probe",
              "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Sampler", "linkedEntity": "Run",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "SAMPLE", "effects": [
                          ["store/sample", { "entity": "Note", "fields": ["due"], "limit": 2 }, { "emit": { "success": "SAMPLED", "failure": "REFUSED" } }]] },
                      { "from": "idle", "to": "idle", "event": "SAMPLED", "effects": [["set", "@entity.got", "@payload.value"]] },
                      { "from": "idle", "to": "idle", "event": "REFUSED", "effects": [["set", "@entity.refused", "@payload"]] }
                  ] } }] }
        ]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

/// The limits the host was asked with, and the state the sampling step left, when the host answers every stored row (one a number in
/// a string field) whatever it was asked for.
fn sampled() -> (Vec<Option<usize>>, serde_json::Value) {
    let kernel = kernel();
    let rows: Vec<Value> = from_json_value(&json!([
        { "id": "n1", "due": "2026-12-01" },
        { "id": "n2", "due": 7 },
        { "id": "n3", "due": "later" }
    ]))
    .unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    let _sink = crate::support::hosted(&kernel, Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| match request {
        IoRequest::ListRows { limit, .. } => {
            seen.lock().unwrap().push(*limit);
            IoAnswer::Rows(Ok(rows.iter().cloned().map(Arc::new).collect()))
        }
        IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
        other => panic!("unexpected ask {other:?}"),
    })));
    crate::support::door::run(&kernel.program_turn(), "Sampler", None, "SAMPLE", Value::Null).unwrap();
    let state = serde_json::to_value(&kernel.program_turn().snapshot_trait("Sampler", None).entity).unwrap();
    let asked = asked.lock().unwrap().clone();
    (asked, state)
}

#[test]
fn a_sample_asks_the_host_for_at_most_its_limit_and_keeps_to_it_when_the_host_sends_more() {
    let (asked, state) = sampled();
    assert_eq!(asked, vec![Some(2)], "{state}");
    let cells = state["got"]["cells"].as_array().cloned().unwrap_or_default();
    assert_eq!(cells.len(), 2, "the kernel keeps the first two of the three rows the host sent: {state}");
}

#[test]
fn control_a_sample_reads_a_misfit_row_the_host_answers_instead_of_failing_the_ask() {
    let (_, state) = sampled();
    assert!(state.get("refused").is_none_or(serde_json::Value::is_null), "{state}");
    let misfits = state["got"]["misfits"].as_array().cloned().unwrap_or_default();
    assert_eq!(misfits.len(), 1, "the number in the string field is named as a misfit, not refused on arrival: {state}");
    assert_eq!(misfits[0]["id"], "n2", "{state}");
}
