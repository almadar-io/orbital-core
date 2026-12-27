// EXEC-DIST-17: the state of a trait the host owns is the host's, whatever a request says of it. The host takes a
// carried state only for a trait a route page places in the browser.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, LifecycleEvent, MountSeed, TraitFrom};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use serde_json::{json, Value as Json};

/// `Order` ships only once approved. `run` is its `dispatch`, `shared` its entity's, `placed` whether a route page
/// places it.
#[derive(Clone, Copy)]
struct Shape {
    run: Option<&'static str>,
    shared: bool,
    placed: bool,
}

const SERVER: Shape = Shape { run: None, shared: false, placed: true };
const SHARED: Shape = Shape { run: None, shared: true, placed: true };
const UNPLACED_CLIENT: Shape = Shape { run: Some("client"), shared: false, placed: false };
const BROWSER: Shape = Shape { run: Some("client"), shared: false, placed: true };

fn program(shape: Shape) -> Json {
    let mut order = json!({ "name": "Order", "linkedEntity": "Item",
        "emits": [{ "event": "SHIPPED" }, { "event": "QUOTED" }],
        "stateMachine": { "states": [{ "name": "draft", "isInitial": true }, { "name": "approved" }, { "name": "shipped" }],
            "transitions": [
                { "from": "draft", "to": "draft", "event": "INIT", "effects": [["render-ui", "main", { "type": "button", "label": "Ship", "action": "SHIP" }]] },
                { "from": "draft", "to": "draft", "event": "SHIP", "effects": [] },
                { "from": "draft", "to": "draft", "event": "QUOTE", "effects": [["emit", "QUOTED", {}]] },
                { "from": "approved", "to": "shipped", "event": "SHIP", "effects": [["emit", "SHIPPED", {}]] },
                { "from": "approved", "to": "approved", "event": "INIT", "effects": [["persist", "create", "Item", { "note": "opened" }], ["emit", "SHIPPED", {}]] }
            ] } });
    if let Some(run) = shape.run {
        order["dispatch"] = json!(run);
    }
    let pages = if shape.placed { json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Order" }] }]) } else { json!([]) };
    json!({ "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
        "entity": { "name": "Item", "persistence": "runtime", "shared": shape.shared, "read_policy": true, "create_policy": true,
                    "fields": [{ "name": "id", "type": "string" }, { "name": "note", "type": "string" }] },
        "traits": [order],
        "pages": pages }] })
}

fn schema(value: Json) -> OrbitalSchema {
    from_json_value(&value).unwrap()
}

/// A `SHIP` leg that says `Order` stands in `approved`.
fn from_approved() -> EventRequest {
    EventRequest {
        event: "SHIP".into(),
        target_trait: Some("Order".into()),
        traits: Some(vec![TraitFrom { r#trait: "Order".into(), from: "approved".into(), event: Some("SHIP".into()) }]),
        ..Default::default()
    }
}

/// Whether a host that holds the circuit state shipped the order for [`from_approved`].
fn shipped(shape: Shape) -> bool {
    let server = EmbeddedServer::new(schema(program(shape)), crate::support::SCHEDULER).unwrap();
    server.set_stateful(true);
    crate::support::mount_session(&server, "Main", "c1");
    let request = EventRequest { client_id: Some("c1".into()), ..from_approved() };
    // A trait no route page places is reached by the program alone; every other request comes through the client door.
    let answered = if shape.placed { server.start_client("Main", request) } else { server.start("Main", request) };
    match answered {
        Ok(ServerProgress::Done(answer)) => {
            assert!(answer.rejections.as_ref().is_none_or(Vec::is_empty) && answer.error.is_none(), "the request is taken: {answer:?}");
            answer.emitted_events.iter().any(|emitted| emitted.event == "SHIPPED")
        }
        Ok(other) => panic!("no host ask: {other:?}"),
        Err(refused) => panic!("the request is taken: {refused}"),
    }
}

#[test]
fn a_request_cannot_state_where_a_server_run_trait_stands() {
    assert!(!shipped(SERVER), "the request moved the server's own state");
}

#[test]
fn a_request_cannot_state_where_a_shared_entitys_trait_stands() {
    assert!(!shipped(SHARED), "the request moved the server's own state");
}

#[test]
fn a_request_cannot_state_where_a_client_trait_no_route_page_places_stands() {
    assert!(!shipped(UNPLACED_CLIENT), "the request moved the server's own state");
}

#[test]
fn control_a_browser_placed_traits_step_is_replayed_from_the_state_the_browser_names() {
    assert!(shipped(BROWSER));
}

/// Whether a mount of `Order` that says it stands in `approved` ran its `INIT` from there.
fn mounted_from_approved(shape: Shape) -> bool {
    let server = EmbeddedServer::new(schema(program(shape)), crate::support::SCHEDULER).unwrap();
    server.set_stateful(true);
    let request = EventRequest {
        event: "INIT".into(),
        client_id: Some("c1".into()),
        route: Some("/".into()),
        mount: Some(vec![MountSeed { r#trait: "Order".into(), event: LifecycleEvent::Init }]),
        traits: Some(vec![TraitFrom { r#trait: "Order".into(), from: "approved".into(), event: None }]),
        ..Default::default()
    };
    match server.start("Main", request) {
        Ok(ServerProgress::Done(answer)) => {
            assert!(answer.error.is_none(), "the mount is taken: {answer:?}");
            answer.emitted_events.iter().any(|emitted| emitted.event == "SHIPPED")
        }
        Ok(other) => panic!("no host ask: {other:?}"),
        Err(refused) => panic!("the mount is taken: {refused}"),
    }
}

#[test]
fn a_mount_seeds_no_carried_state_for_a_client_trait_no_route_page_places() {
    assert!(!mounted_from_approved(UNPLACED_CLIENT), "the mount moved the server's own state");
}

#[test]
fn control_a_mount_seeds_a_browser_placed_traits_carried_state() {
    assert!(mounted_from_approved(BROWSER));
}

/// Whether a `SHIP` ships the order after a mount that revives an ended session and says `Order` stands in `approved`.
fn shipped_after_a_revival(holds_state: bool) -> bool {
    let server = EmbeddedServer::new(schema(program(SERVER)), crate::support::SCHEDULER).unwrap();
    server.set_stateful(holds_state);
    let done = |request: EventRequest| match server.start("Main", request) {
        Ok(ServerProgress::Done(answer)) => answer,
        _ => panic!("the request is taken and asks no host"),
    };
    let mount = |traits: Option<Vec<TraitFrom>>| EventRequest {
        event: "INIT".into(),
        client_id: Some("c1".into()),
        route: Some("/".into()),
        mount: Some(vec![MountSeed { r#trait: "Order".into(), event: LifecycleEvent::Init }]),
        traits,
        ..Default::default()
    };
    let stream = server.open_session_stream("c1");
    // The session must hold `Order`'s state when it ends, or the revival has nothing to restore.
    done(mount(None));
    assert!(server.close_session_stream(stream));
    done(mount(Some(vec![TraitFrom { r#trait: "Order".into(), from: "approved".into(), event: None }])));
    let ship = EventRequest { event: "SHIP".into(), target_trait: Some("Order".into()), client_id: Some("c1".into()), ..Default::default() };
    done(ship).emitted_events.iter().any(|emitted| emitted.event == "SHIPPED")
}

#[test]
fn a_mount_reviving_an_ended_session_restores_no_server_run_state() {
    assert!(!shipped_after_a_revival(true), "the client chose the server's state by ending its session");
}

#[test]
fn control_a_stateless_hosts_revival_takes_the_clients_state() {
    assert!(shipped_after_a_revival(false));
}
