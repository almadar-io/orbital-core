// P-058 owner ruling 2026-12-01: `program/read { resolve, owners: true }` answers the owners fact (EXEC-CONC-10) of a
// program only registered in a kernel of its own. These pin what that read relies on: registering runs nothing of the
// program, and the fact is the one `program/inputs { owners: true }` answers on the same registration.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::effects::{SubstrateFailure, SubstrateHandler};
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use parking_lot::Mutex;
use serde_json::{json, Value as Json};
use std::sync::Arc;

#[derive(Default)]
struct Asked(Mutex<Vec<String>>);

impl SubstrateHandler for Asked {
    fn run(&self, op: &str, _args: &[Value]) -> Result<Value, SubstrateFailure> {
        self.0.lock().push(op.to_string());
        Ok(Value::Null)
    }
}

/// `View` and `Probe` are a session's, `Desk` a boot trait whose `INIT` emits and asks the host, `Line` a keyed row.
fn program() -> OrbitalSchema {
    let sm = |event: &str| json!({ "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": event }] });
    from_json_value(&json!({ "name": "owners-read", "typeContractVersion": 1, "orbitals": [{
        "name": "Shop",
        "entity": { "name": "Cart", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [
            { "name": "View", "linkedEntity": "Cart",
              "emits": [{ "event": "ASK", "scope": "external" }],
              "stateMachine": sm("GO") },
            { "name": "Probe", "linkedEntity": "Cart",
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }], "transitions": [
                  { "from": "idle", "to": "idle", "event": "GO", "effects": [["program/inputs", { "owners": true }, { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                  { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                  { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }] } },
            { "name": "Desk", "linkedEntity": "Cart",
              "emits": [{ "event": "BOOTED", "scope": "external" }, { "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
              "listens": [{ "event": "ASK", "triggers": "ASK", "source": { "kind": "trait", "trait": "View" } }],
              "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "booted" }], "transitions": [
                  { "from": "idle", "to": "booted", "event": "INIT", "effects": [["emit", "BOOTED", {}], ["program/read", "app x [ version: \"1.0.0\" ]", {}, { "emit": { "success": "ASK", "failure": "ASK" } }]] },
                  { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "WORK", { "key": "r1" }]] }] } },
            { "name": "Line", "linkedEntity": "Cart",
              "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } }],
              "stateMachine": sm("WORK") }
        ],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }, { "ref": "Probe" }] },
                  { "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
    .unwrap()
}

fn registered(asked: &Arc<Asked>) -> Arc<RuntimeKernel> {
    let config = KernelConfig { substrate_handler: Some(Arc::clone(asked) as Arc<dyn SubstrateHandler>), ..KernelConfig::default() };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, config);
    kernel.register_schema(program()).expect("the program registers");
    kernel
}

fn owner(fact: &Json, name: &str) -> Json {
    fact["traits"].as_array().unwrap().iter().find(|t| t["trait"] == name).unwrap_or_else(|| panic!("no trait {name}: {fact}"))["owner"].clone()
}

#[test]
fn a_registered_programs_owners_fact_names_a_session_trait_a_keyed_row_and_a_boot_trait() {
    let fact = value_to_json(&registered(&Arc::default()).owners_fact());
    assert_eq!(owner(&fact, "View"), "session");
    assert_eq!(owner(&fact, "Line"), "row");
    assert_eq!(owner(&fact, "Desk"), "shared");
    let edge = fact["edges"].as_array().unwrap().iter().find(|e| e["from"] == "Desk" && e["to"] == "Line").unwrap_or_else(|| panic!("no edge Desk -> Line: {fact}")).clone();
    assert_eq!((edge["event"].clone(), edge["triggers"].clone(), edge["keyed"].clone(), edge["crossing"].clone()), (json!("WORK"), json!("WORK"), json!(true), json!(true)));
}

#[test]
fn registering_a_program_runs_none_of_its_boot() {
    let asked = Arc::new(Asked::default());
    let kernel = registered(&asked);
    let _ = value_to_json(&kernel.owners_fact());
    assert_ne!(kernel.program_turn().snapshot_trait("Desk", None).state, "booted", "the boot trait's INIT did not run");
    assert!(asked.0.lock().is_empty(), "nothing asked the host: {:?}", asked.0.lock());
}

#[test]
fn control_program_inputs_owners_on_the_registered_program_gives_the_same_fact() {
    let kernel = registered(&Arc::default());
    let read = value_to_json(&kernel.owners_fact());
    kernel.program_turn().dispatch("Probe", None, "GO", Value::Null).expect("the probe runs");
    let snapshot = kernel.program_turn().snapshot_trait("Probe", None);
    let got = serde_json::to_value(&snapshot.entity).unwrap()["got"].clone();
    assert_eq!(snapshot.state, "done", "{got}");
    assert_eq!(got["value"]["owners"], read);
}
