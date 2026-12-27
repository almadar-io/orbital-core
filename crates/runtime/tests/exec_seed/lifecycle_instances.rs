//! EXEC-SEED-8 and EXEC-SEED-2: an instance is entered and held per instance (trait + row), never per trait.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use crate::support::TestKernel;

fn keyed_kernel() -> std::sync::Arc<RuntimeKernel> {
    TestKernel::server().build(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [
            { "name": "SrcOrbital",
              "entity": { "name": "Call", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Source", "linkedEntity": "Call",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "PING", "effects": [["emit", "SEED", { "key": "@payload.key" }]] }] } }] },
            { "name": "RowOrbital",
              "entity": { "name": "Slot", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
              "traits": [{ "name": "Row", "linkedEntity": "Slot",
                  "listens": [{ "event": "SEED", "triggers": "SET", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "SrcOrbital", "trait": "Source" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }, { "name": "seeded" }],
                      "transitions": [
                          { "from": "idle", "to": "ready", "event": "INIT" },
                          { "from": "ready", "to": "seeded", "event": "SET" }
                      ] } }] }
        ]
    }))
}

fn row_state(kernel: &RuntimeKernel, row: &str) -> String {
    kernel.program_turn().get_state("Row", Some(row)).map_or_else(|| "none".to_string(), |s| s.current_state)
}

/// EXEC-SEED-2: what is held for a trait's mount step leaves with that step, not with a keyed row's own `INIT`.
#[test]
fn exec_seed_2_a_keyed_rows_init_does_not_release_the_deliveries_held_for_the_traits_mount_step() {
    let kernel = keyed_kernel();
    kernel.program_turn().mount_traits(["Source", "Row"]);
    crate::support::door::run(&kernel.program_turn(), "Source", None, "PING", from_json_value(&json!({ "key": "a" })).unwrap()).unwrap();
    crate::support::door::run(&kernel.program_turn(), "Row", Some("a"), "INIT", Value::Null).unwrap();
    assert_eq!(row_state(&kernel, "a"), "ready", "row a's own INIT does not release the SEED held for Row's mount step");
    crate::support::door::run(&kernel.program_turn(), "Row", None, "INIT", Value::Null).unwrap();
    assert_eq!(row_state(&kernel, "a"), "seeded", "control: the trait's own INIT releases the held SEED to row a");
}

fn timer_kernel(clock: Arc<AtomicU64>) -> std::sync::Arc<RuntimeKernel> {
    let schema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "dueAt", "type": "string" }] },
            "traits": [{
                "name": "Timer", "linkedEntity": "Item",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }],
                    "transitions": [{ "from": "idle", "to": "armed", "event": "ARM", "effects": [["set", "@entity.dueAt", ["time/add", "@now", 500, "ms"]]] }]
                },
                "ticks": [{ "name": "fire", "at": "@entity.dueAt", "runsInBackground": true, "appliesTo": ["armed"], "effects": [["log", "tick"]] }]
            }]
        }]
    }))
    .unwrap();
    TestKernel::server()
        .config({ let mut c = KernelConfig::new(crate::support::SCHEDULER); c.clock = Some(Arc::new(move || clock.load(Ordering::SeqCst) as f64)); c })
        .register(schema)
}

/// EXEC-SEED-8 and EXEC-TICK-9: a trait entering a mount starts from its initial state, and the deadlines its old state armed go with it.
#[test]
fn exec_seed_8_remounting_a_trait_forgets_the_deadlines_its_old_state_armed() {
    let clock = Arc::new(AtomicU64::new(1_800_000_000_000));
    let kernel = timer_kernel(Arc::clone(&clock));
    crate::support::door::run(&kernel.program_turn(), "Timer", None, "ARM", Value::Null).unwrap();
    assert_eq!(kernel.next_deadline_ms(), Some(1_800_000_000_500.0), "control: the armed row is due 500 ms on");
    kernel.program_turn().remount_traits(["Timer"]);
    clock.store(1_800_000_009_000, Ordering::SeqCst);
    assert!(kernel.due_deadline_ticks().is_empty(), "the reset row has no deadline to fire");
    assert_eq!(kernel.next_deadline_ms(), None);
}

fn two_entity_seed_program() -> serde_json::Value {
    json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Screen", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }],
                "instances": [{ "id": "s1" }] },
            "auxiliaryEntities": [{ "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }],
                "instances": [{ "id": "n1" }, { "id": "n2" }] }],
            "traits": [{ "name": "Show", "linkedEntity": "Screen",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }]
        }]
    })
}

/// P-074: the kernel seeds no declared `instances`; std-seed-instances does, when the app composes it.
#[test]
fn p_074_declared_instances_of_every_inline_entity_boot_with_no_rows() {
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let source: Arc<InMemoryEntityCache> = Arc::new(InMemoryEntityCache::new());
    let _kernel = TestKernel::server().source(source.clone() as Arc<dyn EntitySource>).build(two_entity_seed_program());
    for (entity, id) in [("Note", "n1"), ("Note", "n2"), ("Screen", "s1")] {
        assert!(source.find(entity, id).unwrap().is_none(), "{entity} {id} is not seeded by the kernel");
    }
}

#[test]
fn p_074_control_a_row_the_source_already_holds_survives_the_boot() {
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let source: Arc<InMemoryEntityCache> = Arc::new(InMemoryEntityCache::new());
    let row: Value = from_json_value(&json!({ "id": "n1" })).unwrap();
    source.write("Note", "n1", &row).unwrap();
    let _kernel = TestKernel::server().source(source.clone() as Arc<dyn EntitySource>).build(two_entity_seed_program());
    assert!(source.find("Note", "n1").unwrap().is_some());
    assert!(source.find("Note", "n2").unwrap().is_none());
}
