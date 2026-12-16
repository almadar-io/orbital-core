// A `[client]` step whose emit a server trait listens to posts one leg addressed to that listener: the browser never
// steps a server trait, so no state is carried (EXEC-DIST-2).

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::kernel::RuntimeKernel;
use serde_json::json;

fn kernel() -> std::sync::Arc<RuntimeKernel> {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "board",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Fleet",
            "entity": { "name": "Run", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "stage", "type": "string", "default": "" }] },
            "traits": [
                { "name": "View", "linkedEntity": "Run", "dispatch": "client",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "CLICK", "effects": [["emit", "GO", {}]] }] } },
                { "name": "Board", "linkedEntity": "Run",
                  "listens": [{ "event": "GO", "triggers": "GO", "source": { "kind": "trait", "trait": "View" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "RUN", {}]] }] } },
                { "name": "Runner", "linkedEntity": "Run",
                  "listens": [{ "event": "RUN", "triggers": "START", "source": { "kind": "trait", "trait": "Board" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "running" }],
                    "transitions": [
                        { "from": "idle", "to": "running", "event": "START", "effects": [["set", "@entity.stage", "stop"], ["emit", "NEXT", {}]] },
                        { "from": "running", "to": "running", "event": "NEXT", "effects": [["persist", "create", "Run", { "stage": "@entity.stage" }]] }] } }
            ]
        }]
    }))
    .unwrap();
    crate::support::TestKernel::client().register(schema)
}

fn click() -> orbital_core_runtime::kernel::ClientDispatch {
    kernel()
        .program_turn().dispatch_with_server_leg("Fleet", "View", None, "CLICK", Value::Null, Some("c1"))
        .unwrap()
}

#[test]
fn a_server_trait_the_browser_does_not_step_is_posted_to_the_host_to_run_from_its_own_state() {
    let d = click();
    assert!(!d.server_legs.is_empty(), "the server listener of the client step is posted");
    for leg in &d.server_legs {
        assert!(leg.traits.is_none(), "no carried states: {:?}", leg.traits);
    }
    let boards: Vec<_> = d.server_legs.iter().filter(|leg| leg.target_trait.as_deref() == Some("Board")).collect();
    assert_eq!(boards.len(), 1, "the listener Board is posted once: {:?}", d.server_legs);
    assert_eq!(boards[0].source_trait.as_deref(), Some("View"));
}

#[test]
fn control_the_client_step_itself_runs_in_the_browser_and_is_not_a_server_trait_leg() {
    let d = click();
    assert!(
        d.server_legs.iter().all(|leg| leg.target_trait.as_deref() != Some("Runner") && leg.target_trait.as_deref() != Some("View")),
        "only the listener is posted: {:?}",
        d.server_legs
    );
}
