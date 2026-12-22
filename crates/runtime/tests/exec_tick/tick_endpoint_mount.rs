// EXEC-TICK-6 with EXEC-ENDPOINT-3: a trait on a protocol endpoint (`boot`, `http`, `stdio`) is mounted by the kernel for
// the program's life, so its mount-scoped tick fires with no client; a route trait's waits for a client (G-CROSS-538).

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::bus_event::tick_event_key;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::RunTick;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use serde_json::json;

fn ticker(name: &str) -> serde_json::Value {
    json!({
        "name": name, "linkedEntity": "Clock",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "INIT", "name": "INIT" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
        },
        "ticks": [{ "name": "beat", "interval": 10, "effects": [["emit", format!("{name}_PULSE"), {}]] }],
        "emits": [{ "event": format!("{name}_PULSE") }]
    })
}

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Clock", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [ticker("Booted"), ticker("Routed"), ticker("Orphan")],
            "pages": [
                { "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Booted" }] },
                { "name": "Home", "path": "/", "traits": [{ "ref": "Routed" }] }
            ]
        }]
    }))
    .unwrap()
}

fn tick(trait_name: &str) -> EventRequest {
    EventRequest {
        event: tick_event_key("beat"),
        run_tick: Some(RunTick { trait_name: trait_name.to_string(), tick: "beat".to_string() }),
        target_trait: Some(trait_name.to_string()),
        ..Default::default()
    }
}

fn emitted(server: &EmbeddedServer, trait_name: &str) -> Vec<String> {
    let response: EventResponse = match server.start("Main", tick(trait_name)).unwrap() {
        ServerProgress::Done(response) => response,
        other => panic!("the fixture asks the host for nothing: {}", matches!(other, ServerProgress::Await { .. })),
    };
    response.emitted_events.iter().map(|e| e.event.clone()).collect()
}

fn fired(server: &EmbeddedServer) -> Vec<String> {
    server.tick_pass(0);
    let mut names: Vec<String> = server.tick_pass(1_000).into_values().flatten().map(|t| t.trait_name).collect();
    names.sort();
    names
}

#[test]
fn a_boot_trait_s_tick_fires_with_no_client_mounted() {
    let server = EmbeddedServer::new(schema()).unwrap();
    assert_eq!(emitted(&server, "Booted"), ["Booted_PULSE"]);
    assert_eq!(fired(&server), ["Booted"]);
}

#[test]
fn control_a_route_trait_s_tick_waits_for_a_client_and_a_trait_on_no_page_never_ticks() {
    let server = EmbeddedServer::new(schema()).unwrap();
    assert!(emitted(&server, "Routed").is_empty());
    assert!(emitted(&server, "Orphan").is_empty());
    server.mount_client("tab", "Main", vec!["Routed".to_string()]);
    assert_eq!(emitted(&server, "Routed"), ["Routed_PULSE"]);
}

// P-058 step 11 W7, one clock: the server names how long its host may sleep; a pass at that instant fires the tick, and a
// pass before it fires nothing.
#[test]
fn the_server_names_the_instant_its_next_tick_pass_fires() {
    let server = EmbeddedServer::new(schema()).unwrap();
    assert_eq!(server.next_wake_in_ms(0), Some(0), "an uncaptured tick asks for a pass now");
    server.tick_pass(0);
    assert_eq!(server.next_wake_in_ms(4), Some(6));
    assert!(server.tick_pass(9).is_empty(), "a pass before the named instant fired a tick");
    let woke: Vec<String> = server.tick_pass(10).into_values().flatten().map(|t| t.trait_name).collect();
    assert_eq!(woke, ["Booted"]);
}

// P-058 step 11 W8: a host on the port only wakes the kernel at the instant it named; the kernel fires the due tick
// itself and the host takes its reply and the next instant.
#[test]
fn a_wake_on_the_port_fires_the_due_tick_and_names_the_next_instant() {
    use orbital_core_runtime::embed::host_port::{HostPort, Origin, PortIn, PortOut};
    let mut port = HostPort::new(EmbeddedServer::new(schema()).unwrap());
    port.post(PortIn::Wake, 0);
    std::iter::from_fn(|| port.take()).for_each(drop);
    port.post(PortIn::Wake, 10);
    let out: Vec<PortOut> = std::iter::from_fn(|| port.take()).collect();
    let [PortOut::Reply { origin: Origin::Tick { orbital, trait_name, tick }, result: Ok(response), .. }, PortOut::NextWake { in_ms: Some(10) }] = out.as_slice() else {
        panic!("one tick reply, then the next instant: {out:?}");
    };
    assert_eq!((orbital.as_str(), trait_name.as_str(), tick.as_str()), ("Main", "Booted", "beat"));
    assert_eq!(response.emitted_events.iter().map(|e| e.event.as_str()).collect::<Vec<_>>(), ["Booted_PULSE"]);
}

// Control: a wake before the named instant fires nothing.
#[test]
fn control_a_wake_before_the_named_instant_fires_nothing() {
    use orbital_core_runtime::embed::host_port::{HostPort, PortIn, PortOut};
    let mut port = HostPort::new(EmbeddedServer::new(schema()).unwrap());
    port.post(PortIn::Wake, 0);
    std::iter::from_fn(|| port.take()).for_each(drop);
    port.post(PortIn::Wake, 4);
    let out: Vec<PortOut> = std::iter::from_fn(|| port.take()).collect();
    assert!(matches!(out.as_slice(), [PortOut::NextWake { in_ms: Some(6) }]), "{out:?}");
}

// Control: a paused clock with no deadline armed names no instant: the host sleeps until told otherwise.
#[test]
fn control_a_paused_server_names_no_wake() {
    let server = EmbeddedServer::new(schema()).unwrap();
    server.tick_pause();
    assert_eq!(server.next_wake_in_ms(0), None);
}

// G-CROSS-1294: a tick this kernel would not run names no wake (one rule for the pass and the wake), so an every-frame tick
// of a page nobody opened never spins the host; the mount that makes it run rings the host's bell.
#[test]
fn a_route_traits_tick_names_no_wake_until_a_client_mounts_it_and_the_mount_rings_the_host() {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["pages"] = json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Routed" }] }]);
    for ticker in program["orbitals"][0]["traits"].as_array_mut().unwrap() {
        ticker["ticks"][0]["interval"] = json!("frame");
    }
    let server = EmbeddedServer::new(from_json_value(&program).unwrap()).unwrap();
    assert_eq!(server.next_wake_in_ms(0), None, "no client holds a ticking trait");
    assert!(server.kernel().zero_wake_sources(0).is_empty());
    let bell = server.kernel().host_wake();
    let seen = bell.generation();
    server.mount_client("tab", "Main", vec!["Routed".to_string()]);
    assert_ne!(bell.generation(), seen, "the mount moved the next wake");
    assert_eq!(server.next_wake_in_ms(0), Some(0), "control: a mounted every-frame tick is due on the next pass");
}
