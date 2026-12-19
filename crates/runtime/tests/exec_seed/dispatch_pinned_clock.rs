// A configured dispatch clock stamps exactly its time, on both the straight and the resumable entry; no clock is the wall clock.

use orbital_core_runtime::kernel::TurnSteps;
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::resumable::{drive_blocking, BlockingHost, IoRequest};
use {orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache}, orbital_core_runtime::config::KernelConfig, orbital_core_runtime::kernel::RuntimeKernel};
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use std::sync::Arc;

fn schema() -> OrbitalSchema {
    schema_with(None)
}

fn schema_with(guard: Option<serde_json::Value>) -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Source",
                    "linkedEntity": "Item",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{
                            "from": "idle", "to": "idle", "event": "GO",
                            "guard": ["<=", ["time/now"], "@now"],
                            "effects": [
                                ["set", "@entity.viaOperator", ["time/now"]],
                                ["set", "@entity.viaBinding", "@now"],
                                ["emit", "PING"]
                            ]
                        }]
                    },
                    "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.tickedAt", "@now"]] }]
                },
                {
                    "name": "Listener",
                    "linkedEntity": "Item",
                    "listens": [{ "event": "PING", "triggers": "PONG", "guard": guard, "source": { "kind": "trait", "trait": "Source" } }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{
                            "from": "idle", "to": "idle", "event": "PONG",
                            "effects": [["set", "@entity.heardAt", "@now"]]
                        }]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

fn kernel(clock: Option<f64>) -> std::sync::Arc<RuntimeKernel> {
    kernel_over(clock, schema())
}

fn kernel_over(clock: Option<f64>, schema: OrbitalSchema) -> std::sync::Arc<RuntimeKernel> {
    let config = KernelConfig {
        clock: clock.map(|t| Arc::new(move || t) as orbital_core_runtime::config::DispatchClock),
        ..KernelConfig::default()
    };
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        config,
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn field(
    outcomes: &[(String, orbital_core_runtime::process_result::ProcessEventResult)],
    trait_name: &str,
    key: &str,
) -> String {
    let (_, result) = outcomes
        .iter()
        .find(|(t, r)| t == trait_name && r.executed)
        .unwrap_or_else(|| panic!("{trait_name} must execute"));
    result
        .entity_data
        .to_value()
        .get_path(key).as_deref()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| {
            panic!(
                "{trait_name}.{key} must be an ISO instant, got {:?}",
                result.entity_data
            )
        })
}

fn go(kernel: &RuntimeKernel) -> Vec<(String, orbital_core_runtime::process_result::ProcessEventResult)> {
    kernel.program_turn()
        .dispatch("Source", None, "GO", Value::Object(Default::default()))
        .unwrap()
}

const PINNED: f64 = 1_700_000_000_000.0;
const PINNED_ISO: &str = "2023-11-14T22:13:20.000Z";

#[test]
fn a_pinned_clock_stamps_every_dispatch_with_exactly_that_time() {
    let kernel = kernel(Some(PINNED));
    let first = go(&kernel);
    assert_eq!(field(&first, "Source", "viaOperator"), PINNED_ISO);
    assert_eq!(field(&first, "Source", "viaBinding"), PINNED_ISO);
    assert_eq!(field(&first, "Listener", "heardAt"), PINNED_ISO);
    assert_eq!(field(&go(&kernel), "Source", "viaBinding"), PINNED_ISO);
}

#[test]
fn a_pinned_clock_stamps_the_resumable_dispatch_too() {
    let store: Arc<dyn EntitySource> = Arc::new(InMemoryEntityCache::new());
    let config = KernelConfig {
        clock: Some(Arc::new(|| PINNED) as orbital_core_runtime::config::DispatchClock),
        ..KernelConfig::default()
    };
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
    kernel.register_schema(schema()).unwrap();
    let progress = kernel.program_turn()
        .start_dispatch("Source", None, "GO", Value::Object(Default::default()), None, None)
        .unwrap();
    let answer = |request: &IoRequest| {
        BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(request)
    };
    let outcomes = drive_blocking(&kernel, progress, &answer).unwrap();
    assert_eq!(field(&outcomes, "Source", "viaBinding"), PINNED_ISO);
    assert_eq!(field(&outcomes, "Listener", "heardAt"), PINNED_ISO);
}

#[test]
fn control_without_a_clock_the_wall_clock_stamps() {
    let kernel = kernel(None);
    let stamped = field(&go(&kernel), "Source", "viaBinding");
    assert_ne!(stamped, PINNED_ISO);
    assert!(stamped.as_str() > PINNED_ISO, "an ISO instant orders by its text");
}

fn heard(outcomes: &[(String, orbital_core_runtime::process_result::ProcessEventResult)]) -> bool {
    outcomes.iter().any(|(trait_name, result)| trait_name == "Listener" && result.executed)
}

#[test]
fn a_listener_guard_reads_now_from_the_dispatch_stamp() {
    let guard = serde_json::json!(["=", "@now", PINNED_ISO]);
    let kernel = kernel_over(Some(PINNED), schema_with(Some(guard)));
    assert!(heard(&go(&kernel)), "@now in the guard is the configured clock's instant");
}

#[test]
fn control_a_listener_guard_naming_another_instant_blocks_the_delivery() {
    let guard = serde_json::json!(["=", "@now", "2020-01-01T00:00:00.000Z"]);
    let kernel = kernel_over(Some(PINNED), schema_with(Some(guard)));
    assert!(!heard(&go(&kernel)));
}

#[test]
fn a_listener_guard_reads_the_signed_in_viewer() {
    let guard = serde_json::json!(["=", "@user.role", "admin"]);
    let kernel = kernel_over(Some(PINNED), schema_with(Some(guard)));
    crate::support::identity::enable(&kernel, &["role"]);
    crate::support::identity::sign_in(&kernel.program_turn(), "u1", serde_json::json!({ "role": "admin" }));
    assert!(heard(&go(&kernel)), "@user.role in the guard is the signed-in viewer's");
}

#[test]
fn control_a_listener_guard_blocks_a_viewer_of_another_role() {
    let guard = serde_json::json!(["=", "@user.role", "admin"]);
    let kernel = kernel_over(Some(PINNED), schema_with(Some(guard)));
    crate::support::identity::enable(&kernel, &["role"]);
    crate::support::identity::sign_in(&kernel.program_turn(), "u2", serde_json::json!({ "role": "member" }));
    assert!(!heard(&go(&kernel)));
}
