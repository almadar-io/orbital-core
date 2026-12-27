// A client kernel whose seed delegated a `fetch` to the server must leave `loading` once the server's response (carrying the fetch's success emit) is applied.
use crate::support::door;
use orbital_core_base::json_value::from_json_value;
use {orbital_core_base::bus_event::{BusEventSource, EmittedEvent}, orbital_core_runtime::effects::{EffectDelegate, EventResponse}};
use {orbital_core_runtime::kernel::{already_delivered_from, RuntimeKernel}, orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache}, orbital_core_runtime::config::KernelConfig};
use orbital_core_runtime::ServerLegCollector;
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::effect_types::RuntimeEnvironment, orbital_core_base::value::Value};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

fn schema(fetching: bool, browse_dispatch: &str) -> OrbitalSchema {
    let init_effects = if fetching {
        json!([["fetch", "Item", { "emit": { "success": "Loaded", "failure": "LoadFailed" } }]])
    } else {
        json!([])
    };
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Browse",
                    "linkedEntity": "Item",
                    "dispatch": browse_dispatch,
                    "stateMachine": {
                        "states": [
                            { "name": "loading", "isInitial": true },
                            { "name": "browsing" }
                        ],
                        "transitions": [
                            { "from": "loading", "to": "loading", "event": "INIT", "effects": init_effects },
                            { "from": "loading", "to": "browsing", "event": "Loaded" },
                            { "from": "browsing", "to": "browsing", "event": "Loaded" }
                        ]
                    }
                },
                {
                    "name": "Relay",
                    "linkedEntity": "Item",
                    "listens": [{
                        "event": "Loaded", "triggers": "RelayLoaded",
                        "source": { "kind": "trait", "trait": "Browse" },
                        "payloadMapping": { "rows": "@payload.data" }
                    }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }],
                        "transitions": [
                            { "from": "idle", "to": "shown", "event": "RelayLoaded" },
                            { "from": "shown", "to": "shown", "event": "RelayLoaded" }
                        ]
                    }
                }
            ]
        }]
    }))
    .unwrap()
}

fn row(id: &str) -> Value {
    from_json_value(&json!({ "id": id })).unwrap()
}

fn server(schema: OrbitalSchema) -> std::sync::Arc<RuntimeKernel> {
    let cache = Arc::new(InMemoryEntityCache::new());
    cache.write("Item", "i-1", &row("i-1")).unwrap();
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        cache as Arc<dyn EntitySource>,
        KernelConfig::new(crate::support::SCHEDULER),
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn client(schema: OrbitalSchema) -> std::sync::Arc<RuntimeKernel> {
    let collector = Arc::new(ServerLegCollector::new());
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig {
            environment: RuntimeEnvironment::Client,
            delegate: Some(collector as Arc<dyn EffectDelegate>),
            ..KernelConfig::new(crate::support::SCHEDULER)
        },
    );
    kernel.register_schema(schema).unwrap();
    kernel
}

fn held(kernel: &RuntimeKernel, t: &str) -> Option<String> {
    kernel.program_turn().get_state(t, None).map(|s| s.current_state)
}

fn state(kernel: &RuntimeKernel, t: &str) -> String {
    held(kernel, t).unwrap()
}

fn server_answer(fetching: bool) -> EventResponse {
    let s = server(schema(fetching, "server"));
    let outcomes = door::run(&s.program_turn(), "Browse", None, "INIT", Value::Null).unwrap();
    let mut response = EventResponse::from_process_results(&outcomes, "Browse", "INIT");
    // A host names the steps it ran, so a browser adopts the state it ran a `[client]` trait to (EXEC-DIST-4).
    s.stamp_hops(&mut response, &outcomes);
    response
}

fn generated_server_answer(dispatched: bool) -> EventResponse {
    let source = BusEventSource {
        r#trait: Some("Browse".to_string()),
        orbital: Some("Main".to_string()),
        dispatched: dispatched.then_some(true),
        ..Default::default()
    };
    EventResponse {
        success: true,
        // A host that ran the emit's listeners answers their states too.
        states: if dispatched {
            HashMap::from([("Browse".to_string(), "loading".to_string()), ("Relay".to_string(), "shown".to_string())])
        } else {
            HashMap::from([("Browse".to_string(), "loading".to_string())])
        },
        emitted_events: vec![EmittedEvent { external: None,
            event: "Loaded".to_string(),
            payload: Some(
                from_json_value(&json!({ "data": [{ "id": "i-1" }], "totalCount": 1 }))
                    .unwrap(),
            ),
            source: Some(source),
        }],
        ..Default::default()
    }
}

fn apply(fetching: bool, response: &EventResponse) -> std::sync::Arc<RuntimeKernel> {
    let c = client(schema(fetching, "client"));
    c.program_turn().remount_traits(["Browse"]);
    let dispatch = c
        .program_turn().dispatch_with_server_leg("App", "Browse", None, "INIT", Value::Null, None)
        .unwrap();
    assert_eq!(state(&c, "Browse"), "loading");
    let already = already_delivered_from(&dispatch);
    c.program_turn().apply_server_response(response, &already).unwrap();
    c
}

#[test]
fn the_wire_carries_the_success_emit_from_the_emitting_trait() {
    let r = server_answer(true);
    assert!(
        r.emitted_events.iter().any(|e| e.event == "Loaded"
            && e.source.as_ref().and_then(|s| s.r#trait.as_deref()) == Some("Browse")),
        "{r:?}"
    );
}

#[test]
fn applying_the_servers_fetch_response_advances_the_emitting_trait() {
    let c = apply(true, &server_answer(true));
    assert_eq!(state(&c, "Browse"), "browsing");
}

#[test]
fn the_relay_listener_still_receives_the_emit() {
    let c = apply(true, &server_answer(true));
    assert_eq!(state(&c, "Relay"), "shown");
}

#[test]
fn control_a_trait_with_no_fetch_is_unaffected() {
    let c = apply(false, &server_answer(false));
    assert_eq!(state(&c, "Browse"), "loading");
}

#[test]
fn edge_the_echo_of_the_delivered_init_is_skipped_but_the_emit_is_not() {
    let c = client(schema(true, "client"));
    let dispatch = c
        .program_turn().dispatch_with_server_leg("App", "Browse", None, "INIT", Value::Null, None)
        .unwrap();
    let mut r = generated_server_answer(false);
    r.emitted_events.insert(
        0,
        EmittedEvent { external: None,
            event: "INIT".to_string(),
            payload: None,
            source: Some(BusEventSource::from_trait("Browse")),
        },
    );
    let outcomes = c
        .program_turn().apply_server_response(&r, &already_delivered_from(&dispatch))
        .unwrap();
    assert_eq!(state(&c, "Browse"), "browsing");
    assert!(!outcomes
        .iter()
        .any(|(_, o)| o.event.as_deref() == Some("INIT")));
}

#[test]
fn a_generated_servers_unconsumed_emit_advances_the_emitting_trait() {
    let c = apply(true, &generated_server_answer(false));
    assert_eq!(state(&c, "Browse"), "browsing");
    assert_eq!(held(&c, "Relay"), None, "the browser never steps the server listener; the host's frames carry it");
}

#[test]
fn control_an_emit_the_host_already_ran_is_not_delivered_again() {
    let c = apply(true, &generated_server_answer(true));
    assert_eq!(state(&c, "Browse"), "loading");
    assert_eq!(state(&c, "Relay"), "shown");
}

#[test]
fn reconciled_states_land_on_the_instance_a_dispatch_addresses() {
    let c = client(schema(false, "client"));
    let response = EventResponse {
        success: true,
        states: HashMap::from([("Relay".to_string(), "shown".to_string())]),
        ..Default::default()
    };
    c.program_turn().apply_server_response(&response, &Default::default())
        .unwrap();
    assert_eq!(state(&c, "Relay"), "shown");
}

#[test]
fn a_relayed_outcome_carries_the_mapped_payload() {
    let outcomes = door::run(&server(schema(true, "server")).program_turn(), "Browse", None, "INIT", Value::Null)
        .unwrap();
    let relay = outcomes
        .iter()
        .find(|(t, o)| t == "Relay" && o.executed)
        .map(|(_, o)| o)
        .expect("Relay ran");
    let expected: Value = from_json_value(&json!({ "rows": [{ "id": "i-1" }] })).unwrap();
    assert_eq!(*relay.payload, expected);
}

#[test]
fn control_a_payloadless_seed_outcome_carries_null() {
    let outcomes = door::run(&server(schema(true, "server")).program_turn(), "Browse", None, "INIT", Value::Null)
        .unwrap();
    let seed = outcomes
        .iter()
        .find(|(t, o)| t == "Browse" && o.event.as_deref() == Some("INIT"))
        .map(|(_, o)| o)
        .expect("INIT ran");
    assert_eq!(*seed.payload, Value::Null);
}

fn guarded_seed_schema(with_listener: bool, browse_dispatch: &str) -> OrbitalSchema {
    let listener = if with_listener {
        json!([{
            "name": "Saver",
            "linkedEntity": "Item",
            "listens": [{ "event": "VIEW", "triggers": "SAVE", "source": { "kind": "trait", "trait": "Browse" } }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE",
                    "effects": [["persist", "create", "Item", {}]] }]
            }
        }])
    } else {
        json!([])
    };
    let mut traits = vec![json!({
        "name": "Browse",
        "linkedEntity": "Item",
        "dispatch": browse_dispatch,
        "stateMachine": {
            "states": [{ "name": "browsing", "isInitial": true }],
            "transitions": [{ "from": "browsing", "to": "browsing", "event": "VIEW",
                "guard": ["=", "@payload.mode", "detail"] }]
        }
    })];
    traits.extend(listener.as_array().unwrap().iter().cloned());
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": traits
        }]
    }))
    .unwrap()
}

fn view_leg(with_listener: bool, browse_dispatch: &str) -> Option<orbital_core_runtime::effects::response::EventRequest> {
    let c = client(guarded_seed_schema(with_listener, browse_dispatch));
    let payload: Value = from_json_value(&json!({ "mode": "table" })).unwrap();
    c.program_turn().dispatch_with_server_leg("App", "Browse", None, "VIEW", payload, None)
        .unwrap()
        .server_legs
        .into_iter()
        .next()
}

#[test]
fn a_server_seed_posts_its_leg_whatever_its_guard_says_because_the_host_decides() {
    let leg = view_leg(true, "server").expect("the browser never evaluates a server trait's guard");
    assert_eq!(leg.target_trait.as_deref(), Some("Browse"));
    assert_eq!(leg.event, "VIEW");
    assert!(leg.traits.is_none(), "{:?}", leg.traits);
}

#[test]
fn control_a_client_seed_whose_guard_rejected_locally_posts_no_leg() {
    assert!(view_leg(false, "client").is_none());
    assert!(view_leg(true, "client").is_none());
}

/// std-browse's shape: the host trait `Browse` emits SCENE `opening` in INIT and SCENE `loaded` from its fetch's success step;
/// the client `View` waits on `opening` and shows on `loaded`.
fn scene_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Browse", "linkedEntity": "Item",
                  "emits": [{ "event": "SCENE", "scope": "external" }],
                  "stateMachine": {
                      "states": [{ "name": "loading", "isInitial": true }, { "name": "browsing" }],
                      "transitions": [
                          { "from": "loading", "to": "loading", "event": "INIT", "effects": [
                              ["emit", "SCENE", { "phase": "opening" }],
                              ["fetch", "Item", { "emit": { "success": "Loaded", "failure": "LoadFailed" } }]
                          ] },
                          { "from": "loading", "to": "browsing", "event": "Loaded", "effects": [["emit", "SCENE", { "phase": "loaded" }]] }
                      ] } },
                { "name": "View", "linkedEntity": "Item", "dispatch": "client",
                  "listens": [{ "event": "SCENE", "triggers": "SCENE", "source": { "kind": "trait", "trait": "Browse" } }],
                  "stateMachine": {
                      "states": [{ "name": "waiting", "isInitial": true }, { "name": "shown" }],
                      "transitions": [
                          { "from": "waiting", "to": "waiting", "event": "SCENE", "guard": ["=", "@payload.phase", "opening"] },
                          { "from": "waiting", "to": "shown", "event": "SCENE", "guard": ["=", "@payload.phase", "loaded"] }
                      ] } }
            ]
        }]
    }))
    .unwrap()
}

fn scene_client_after_host_answer() -> std::sync::Arc<RuntimeKernel> {
    scene_client_and_steps(&std::collections::HashSet::new()).0
}

fn scene_client_and_steps(delivered: &std::collections::HashSet<(String, String)>) -> (std::sync::Arc<RuntimeKernel>, Vec<(String, orbital_core_runtime::ProcessEventResult)>) {
    let s = server(scene_schema());
    let outcomes = s.program_turn().dispatch("Browse", None, "INIT", Value::Null).unwrap();
    let answer = EventResponse::from_process_results(&outcomes, "Browse", "INIT");
    let scenes = answer.emitted_events.iter().filter(|e| e.event == "SCENE").count();
    assert_eq!(scenes, 2, "the host answers both scenes: {answer:?}");
    let c = client(scene_schema());
    c.program_turn().remount_traits(["Browse", "View"]);
    let dispatch = c.program_turn().dispatch_with_server_leg("App", "Browse", None, "INIT", Value::Null, None).unwrap();
    assert_eq!(held(&c, "View"), None, "the browser runs no step of a host trait");
    let mut already = already_delivered_from(&dispatch);
    already.extend(delivered.iter().cloned());
    let steps = c.program_turn().apply_server_response(&answer, &already).unwrap();
    (c, steps)
}

#[test]
fn control_a_delivered_scene_skips_only_the_hosts_first_copy() {
    let delivered = std::collections::HashSet::from([("Browse".to_string(), "SCENE".to_string())]);
    let (_, steps) = scene_client_and_steps(&delivered);
    let view_steps: Vec<_> = steps.iter().filter(|(t, _)| t == "View").collect();
    assert_eq!(view_steps.len(), 1, "View runs only the loaded scene, not the opening echo: {steps:?}");
}

#[test]
fn twin_the_hosts_loaded_scene_reaches_the_client_view_after_its_opening_scene() {
    let c = scene_client_after_host_answer();
    assert_eq!(state(&c, "View"), "shown", "the loaded scene, a step the browser never ran, is delivered");
}
