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
    answered(server, tick(trait_name))
}

fn answered(server: &EmbeddedServer, request: EventRequest) -> Vec<String> {
    let response: EventResponse = match server.start("Main", request).unwrap() {
        ServerProgress::Done(response) => response,
        other => panic!("the fixture asks the host for nothing: {}", matches!(other, ServerProgress::Await { .. })),
    };
    response.emitted_events.iter().map(|e| e.event.clone()).collect()
}

fn minted(server: &EmbeddedServer) -> Vec<EventRequest> {
    server.drive_due(0);
    server.drive_due(1_000).requests.into_values().flatten().collect()
}

#[test]
fn a_boot_trait_s_tick_fires_with_no_client_mounted() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let due = minted(&server);
    let names: Vec<&str> = due.iter().filter_map(|r| r.run_tick.as_ref()).map(|t| t.trait_name.as_str()).collect();
    assert_eq!(names, ["Booted"]);
    assert_eq!(answered(&server, due[0].clone()), ["Booted_PULSE"]);
}

#[test]
fn control_a_route_trait_s_tick_waits_for_a_client_and_a_trait_on_no_page_never_ticks() {
    let mut program = serde_json::to_value(schema()).unwrap();
    program["orbitals"][0]["traits"].as_array_mut().unwrap().push(json!({
        "name": "Heard", "linkedEntity": "Clock",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
            "events": [{ "key": "PULSED", "name": "PULSED" }],
            "transitions": [{ "from": "idle", "to": "seen", "event": "PULSED" }]
        },
        "listens": [{ "event": "Routed_PULSE", "triggers": "PULSED", "source": { "kind": "trait", "trait": "Routed" } }]
    }));
    program["orbitals"][0]["pages"][1]["traits"] = json!([{ "ref": "Routed" }, { "ref": "Heard" }]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    assert!(emitted(&server, "Routed").is_empty());
    assert!(emitted(&server, "Orphan").is_empty());
    server.mount_client("tab", "Main", vec!["Routed".to_string(), "Heard".to_string()]);
    let due = minted(&server).into_iter().find(|r| r.run_tick.as_ref().is_some_and(|t| t.trait_name == "Routed")).expect("a mounted route trait's tick is minted");
    // The beat is the holding session's own process, so its emit is heard there, not answered to the program's request.
    answered(&server, due);
    assert_eq!(server.kernel().host_turn(Some("tab")).snapshot_trait("Heard", None).state, "seen");
}

/// One `http` endpoint trait creating a row whose `@create` admits only the program, stepped for the viewer `tab`.
fn endpoint_create(step_owner: Option<&str>) -> (EventResponse, bool) {
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    let mut writer = json!({
        "name": "Writer", "linkedEntity": "Note",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "ADD", "name": "ADD" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "ADD", "effects": [
                ["persist", "create", "Note", { "id": "n1" }, { "emit": { "success": "SAVED", "failure": "SAVE_FAILED" } }]
            ] }]
        }
    });
    if let Some(owner) = step_owner {
        writer["config"] = json!({ "stepOwner": { "type": "string", "default": owner, "values": ["viewer", "program", "row"] } });
    }
    let program = from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "persistent", "collection": "notes",
                "create_policy": ["=", "@user.program", true], "fields": [{ "name": "id", "type": "string" }] },
            "traits": [writer],
            "pages": [{ "name": "Api", "path": "", "protocol": "http", "traits": [{ "ref": "Writer" }] }]
        }]
    }))
    .unwrap();
    let cache = std::sync::Arc::new(InMemoryEntityCache::new());
    let server = EmbeddedServer::with_source(program, cache.clone() as std::sync::Arc<dyn EntitySource>, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    crate::support::mount_session(&server, "Main", "tab");
    let request = EventRequest {
        event: "ADD".to_string(),
        target_trait: Some("Writer".to_string()),
        client_id: Some("tab".to_string()),
        ..Default::default()
    };
    let response = match server.start("Main", request).unwrap() {
        ServerProgress::Done(response) => response,
        other => panic!("the fixture asks the host for nothing: {}", matches!(other, ServerProgress::Await { .. })),
    };
    let written = cache.find("Note", "n1").unwrap().is_some();
    (response, written)
}

#[test]
fn r3_an_endpoint_trait_stepped_for_a_viewer_is_not_the_program() {
    let (response, written) = endpoint_create(None);
    let results = response.effect_results.expect("the refused create is reported");
    assert!(results.iter().any(|r| !r.success && r.denied == Some(true)), "{results:?}");
    assert!(!written, "no row");
}

#[test]
fn control_r3_a_step_owner_program_trait_is_the_program() {
    let (_, written) = endpoint_create(Some("program"));
    assert!(written);
}

// P-058 step 11 W7, one clock: the server names how long its host may sleep; a pass at that instant fires the tick, and a
// pass before it fires nothing.
#[test]
fn the_server_names_the_instant_its_next_tick_pass_fires() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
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
    let mut port = HostPort::new(EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap());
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
    let mut port = HostPort::new(EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap());
    port.post(PortIn::Wake, 0);
    std::iter::from_fn(|| port.take()).for_each(drop);
    port.post(PortIn::Wake, 4);
    let out: Vec<PortOut> = std::iter::from_fn(|| port.take()).collect();
    assert!(matches!(out.as_slice(), [PortOut::NextWake { in_ms: Some(6) }]), "{out:?}");
}

// Control: a paused clock with no deadline armed names no instant: the host sleeps until told otherwise.
#[test]
fn control_a_paused_server_names_no_wake() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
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
    let server = EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap();
    assert_eq!(server.next_wake_in_ms(0), None, "no client holds a ticking trait");
    assert!(server.kernel().zero_wake_sources(0).is_empty());
    let bell = server.kernel().host_wake();
    let seen = bell.generation();
    server.mount_client("tab", "Main", vec!["Routed".to_string()]);
    assert_ne!(bell.generation(), seen, "the mount moved the next wake");
    assert_eq!(server.next_wake_in_ms(0), Some(0), "control: a mounted every-frame tick is due on the next pass");
}

/// `schema()` with `Booted` and `Routed` each going `idle` to `busy` on `GO`, and every-frame ticks that run in `busy` only.
fn busy_server() -> EmbeddedServer {
    let mut program = serde_json::to_value(schema()).unwrap();
    for ticker in program["orbitals"][0]["traits"].as_array_mut().unwrap() {
        ticker["stateMachine"] = json!({
            "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
            "events": [{ "key": "GO", "name": "GO" }],
            "transitions": [{ "from": "idle", "to": "busy", "event": "GO" }]
        });
        ticker["ticks"][0]["interval"] = json!("frame");
        ticker["ticks"][0]["appliesTo"] = json!(["busy"]);
    }
    EmbeddedServer::new(from_json_value(&program).unwrap(), crate::support::SCHEDULER).unwrap()
}

fn go(server: &EmbeddedServer, trait_name: &str, client: Option<&str>) {
    let request = EventRequest { event: "GO".into(), target_trait: Some(trait_name.into()), client_id: client.map(str::to_string), ..Default::default() };
    answered(server, request);
}

// EXEC-TICK-1, EXEC-TICK-6: a tick of a state its process is not in names no wake; once a step entered it, it does.
#[test]
fn a_program_tick_names_a_wake_only_in_its_state() {
    let server = busy_server();
    assert_eq!(server.next_wake_in_ms(0), None);
    assert!(server.tick_pass(0).is_empty());
    go(&server, "Booted", None);
    assert_eq!(server.next_wake_in_ms(1), Some(0));
    let due: Vec<String> = server.tick_pass(1).into_values().flatten().map(|t| t.trait_name).collect();
    assert_eq!(due, ["Booted"]);
}

// A session trait's tick is due while a session holding it has its own instance in the state; another's does not count.
#[test]
fn a_session_traits_tick_is_due_by_the_state_of_the_sessions_that_hold_it() {
    let server = busy_server();
    for client in ["ana", "ben"] {
        crate::support::mount_session(&server, "Main", client);
        server.mount_client(client, "Main", vec!["Routed".to_string()]);
    }
    assert_eq!(server.next_wake_in_ms(0), None, "both instances are idle");
    go(&server, "Routed", Some("ben"));
    assert_eq!(server.next_wake_in_ms(1), Some(0));
    server.unmount_client("ben", "Main", vec!["Routed".to_string()]);
    assert_eq!(server.next_wake_in_ms(1), None, "control: only ana holds it, and hers is idle");
    go(&server, "Routed", Some("ana"));
    assert_eq!(server.next_wake_in_ms(2), Some(0));
}
