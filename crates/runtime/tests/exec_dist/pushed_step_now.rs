// EXEC-QUEUE-4: a step a pushed event starts reads the host clock in `@now`, as a step started on the page does.

use crate::support::client::Client;
use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::client::bridge::{HostTopology, ServerBridge};
use orbital_core_runtime::client::http::BridgeError;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::EmbeddedKernel;
use serde_json::json;
use std::sync::Arc;

fn program() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Mark", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "clicked", "type": "string" }, { "name": "pushed", "type": "string" }] },
            "traits": [
                { "name": "Source", "linkedEntity": "Mark", "dispatch": "server",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                  "emits": [{ "event": "PING", "scope": "external" }] },
                { "name": "Stamp", "linkedEntity": "Mark", "dispatch": "client",
                  "listens": [{ "event": "PING", "triggers": "PINGED", "source": { "kind": "trait", "trait": "Source" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "CLICK", "effects": [["set", "@entity.clicked", "@now"]] },
                          { "from": "idle", "to": "idle", "event": "PINGED", "effects": [["set", "@entity.pushed", "@now"]] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Stamp" }] }]
        }]
    }))
    .unwrap()
}

struct Bridge;

impl ServerBridge for Bridge {
    fn register(&self, _: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
        Ok(HostTopology::HoldsCircuitState)
    }

    fn send_event_with_options(&self, _: &str, event: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
        panic!("the Rust client posts whole requests; it sent {event} without one")
    }

    fn send_request(&self, _: &str, _: &EventRequest) -> Result<EventResponse, BridgeError> {
        Ok(EventResponse { success: true, ..Default::default() })
    }
}

fn browser() -> Client {
    let client = Client::new(program(), Some(Arc::new(Bridge) as Arc<dyn ServerBridge>)).unwrap();
    client.embedded().mount(vec!["Stamp".to_string()]).unwrap();
    let seeds = [MountSeed { r#trait: "Stamp".to_string(), event: LifecycleEvent::Init }];
    client.mount(None, &seeds, Value::Null).expect("the browser mounts");
    client
}

fn ping() -> EmittedEvent {
    EmittedEvent {
        external: None,
        event: "PING".to_string(),
        payload: None,
        source: Some(BusEventSource { orbital: Some("Main".to_string()), r#trait: Some("Source".to_string()), ..Default::default() }),
    }
}

fn read(entity: Value, field: &str) -> String {
    entity
        .get_path(field)
        .as_deref()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("{field} must hold an instant, got {entity:?}"))
}

fn clicked(client: &Client) -> String {
    client.dispatch("Stamp", "CLICK", Value::Null).expect("the page's step runs");
    read(client.snapshot_trait("Stamp", None).entity, "clicked")
}

/// The pushed step's instant lies between two the page's own steps read around it.
fn assert_pushed_reads_the_clock(frame: serde_json::Value) {
    let client = browser();
    let before = clicked(&client);
    client.frame(&frame).expect("the pushed frame folds");
    let pushed = read(client.snapshot_trait("Stamp", None).entity, "pushed");
    let after = clicked(&client);
    assert!(before <= pushed && pushed <= after, "pushed step read {pushed}, the clock ran {before} to {after}");
}

#[test]
fn a_step_a_peers_pushed_event_starts_reads_the_host_clock() {
    let event = ping();
    assert_pushed_reads_the_clock(json!({
        "type": "bus",
        "event": event.event,
        "source": serde_json::to_value(&event.source).unwrap(),
    }));
}

#[test]
fn a_step_a_pushed_dispatch_starts_reads_the_host_clock() {
    let request = EventRequest { event: "GO".to_string(), target_trait: Some("Source".to_string()), ..Default::default() };
    let response = EventResponse { success: true, emitted_events: vec![ping()], ..Default::default() };
    assert_pushed_reads_the_clock(json!({
        "type": "dispatch",
        "orbitalName": "Main",
        "request": serde_json::to_value(&request).unwrap(),
        "response": serde_json::to_value(&response).unwrap(),
    }));
}

#[test]
fn control_a_step_started_on_the_page_reads_a_later_clock_each_time() {
    let client = browser();
    let first = clicked(&client);
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert!(clicked(&client) > first);
}

/// Native twin: the native client folds a peer's emit through `apply_peer_emit`.
#[test]
fn a_step_a_peer_emit_starts_on_the_native_client_reads_the_host_clock() {
    let kernel = EmbeddedKernel::new(program(), "c1", crate::support::SCHEDULER).unwrap();
    let instant = |field: &str| read(kernel.kernel().program_turn().snapshot_trait("Stamp", None).entity, field);
    kernel.dispatch("Stamp", None, "CLICK", Value::Null).unwrap();
    let before = instant("clicked");
    kernel.apply_peer_emit(ping()).unwrap();
    let pushed = instant("pushed");
    kernel.dispatch("Stamp", None, "CLICK", Value::Null).unwrap();
    let after = instant("clicked");
    assert!(before <= pushed && pushed <= after, "pushed step read {pushed}, the clock ran {before} to {after}");
}
