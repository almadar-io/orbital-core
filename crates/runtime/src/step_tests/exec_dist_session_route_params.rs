// G-ORB-668 (EXEC-DIST-15, EXEC-SEED-7): a session keeps the route and the route's params it opened its page with, and
// a lifecycle run of that page in the session that names no route (a remount after a persona switch, a lifecycle event)
// carries them as the route mount did. A request's payload is checked once its route's params are merged in.

use orbital_core_runtime::resumable::DispatchOutcomes;
use orbital_core_base::json_value::{from_json_value, value_to_json};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use serde_json::{json, Value as Json};

fn schema() -> OrbitalSchema {
    schema_as("server")
}

fn schema_as(item_view: &str) -> OrbitalSchema {
    let entity = |name: &str| json!({ "name": name, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] });
    let arms = json!([
        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.seen", "@payload.id"]] },
        { "from": "idle", "to": "idle", "event": "CLEAR", "effects": [["set", "@entity.seen", "none"]] }
    ]);
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": entity("Item"),
            "auxiliaryEntities": [entity("Form"), entity("Other")],
            "traits": [
                { "name": "ItemView", "linkedEntity": "Item", "dispatch": item_view,
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": arms } },
                { "name": "ItemForm", "linkedEntity": "Form",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init", "payloadSchema": [{ "name": "id", "type": "string", "required": true }] }, { "key": "CLEAR", "name": "Clear" }],
                        "transitions": arms } },
                { "name": "OtherView", "linkedEntity": "Other",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": arms } }
            ],
            "pages": [
                { "name": "Item", "path": "/items/:id", "traits": [{ "ref": "ItemView" }] },
                { "name": "Form", "path": "/forms/:id", "traits": [{ "ref": "ItemForm" }] },
                { "name": "Other", "path": "/other", "traits": [{ "ref": "OtherView" }] }
            ]
        }]
    }))
    .unwrap()
}

fn mount(trait_name: &str, route: Option<&str>, payload: Option<Json>) -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        mount: Some(vec![MountSeed { r#trait: trait_name.to_string(), event: LifecycleEvent::Init }]),
        route: route.map(str::to_string),
        client_id: Some("tab-a".to_string()),
        payload: payload.map(|payload| from_json_value(&payload).unwrap()),
        ..Default::default()
    }
}

fn event(trait_name: &str, name: &str) -> EventRequest {
    EventRequest {
        event: name.to_string(),
        target_trait: Some(trait_name.to_string()),
        client_id: Some("tab-a".to_string()),
        ..Default::default()
    }
}

fn start(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| IoReply { id: p.id, answer: IoAnswer::Row(Err("no row".into())) })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn seen(response: &EventResponse, trait_name: &str) -> Json {
    let mut frames = std::collections::BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()[trait_name]["seen"].clone()
}

fn pages_held(server: &EmbeddedServer) -> u64 {
    let tables = value_to_json(&server.kernel().tables_fact());
    tables
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["table"] == "pages")
        .unwrap_or_else(|| panic!("no pages table: {tables}"))["entries"]
        .as_f64()
        .unwrap() as u64
}

fn opened(server: &EmbeddedServer) -> EventResponse {
    let opened = start(server, mount("ItemView", Some("/items/7"), None));
    assert!(opened.success, "{:?}", opened.error);
    assert_eq!(seen(&opened, "ItemView"), json!("7"));
    let cleared = start(server, event("ItemView", "CLEAR"));
    assert_eq!(seen(&cleared, "ItemView"), json!("none"));
    opened
}

#[test]
fn control_g_orb_668_a_route_mount_runs_init_with_its_route_params_and_the_session_keeps_the_route() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    opened(&server);
    let turn = server.kernel().host_turn(Some("tab-a"));
    assert_eq!(turn.session_page().as_deref(), Some("Item"));
    assert_eq!(turn.session_route().as_deref(), Some("/items/7"));
}

#[test]
fn g_orb_668_a_remount_naming_no_route_runs_init_with_the_params_the_session_opened_the_page_with() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    opened(&server);
    let remounted = start(&server, mount("ItemView", None, None));
    assert!(remounted.success, "{:?}", remounted.error);
    assert_eq!(seen(&remounted, "ItemView"), json!("7"));
}

#[test]
fn g_orb_668_a_lifecycle_event_naming_no_route_runs_with_the_params_the_session_opened_the_page_with() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    opened(&server);
    let rerun = start(&server, event("ItemView", "INIT"));
    assert!(rerun.success, "{:?}", rerun.error);
    assert_eq!(seen(&rerun, "ItemView"), json!("7"));
}

#[test]
fn control_g_orb_668_a_payload_key_wins_over_the_sessions_route_param() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    opened(&server);
    let remounted = start(&server, mount("ItemView", None, Some(json!({ "id": "9" }))));
    assert_eq!(seen(&remounted, "ItemView"), json!("9"));
}

#[test]
fn control_g_orb_668_a_trait_of_no_page_the_session_opened_gets_none_of_its_route_params() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    opened(&server);
    let other = start(&server, mount("OtherView", None, Some(json!({ "id": "own" }))));
    assert_eq!(seen(&other, "OtherView"), json!("own"));
    let bare = start(&server, event("OtherView", "INIT"));
    assert_ne!(seen(&bare, "OtherView"), json!("7"));
}

#[test]
fn g_orb_668_a_route_mount_whose_payload_lacks_a_declared_route_param_passes_validation() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let mounted = start(&server, mount("ItemForm", Some("/forms/7"), Some(json!({}))));
    assert!(mounted.success, "{:?}", mounted.error);
    assert_eq!(seen(&mounted, "ItemForm"), json!("7"));
}

#[test]
fn control_g_orb_668_a_payload_wrong_with_the_route_params_merged_is_refused_with_the_same_error() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let payload = json!({ "id": 5 });
    let expected = server
        .kernel()
        .payload_rejection([("ItemForm", "INIT")], &from_json_value::<Value>(&payload).unwrap())
        .expect("a number id breaks the declared string");
    let refused = start(&server, mount("ItemForm", Some("/forms/7"), Some(payload)));
    assert!(!refused.success);
    assert_eq!(refused.error.as_deref(), Some(expected.as_str()));
    let unrouted = start(&server, mount("ItemForm", Some("/other"), Some(json!({}))));
    assert!(!unrouted.success, "control: a route with no params leaves the field missing");
}

#[test]
fn g_orb_668_an_ended_session_keeps_no_route_and_its_revival_mount_runs_with_the_route_it_names() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let stream = server.open_session_stream("tab-a");
    let mounted = start(&server, mount("ItemForm", Some("/forms/7"), Some(json!({}))));
    assert!(mounted.success, "{:?}", mounted.error);
    assert_eq!(pages_held(&server), 1);
    assert!(server.close_session_stream(stream));
    assert!(!server.kernel().frame_sessions().contains(&"tab-a".to_string()), "the quiet session was freed");
    assert_eq!(pages_held(&server), 0, "an ended session keeps no page, route or params");
    let revived = start(&server, mount("ItemForm", Some("/forms/7"), Some(json!({}))));
    assert!(revived.success, "{:?}", revived.error);
    assert_eq!(seen(&revived, "ItemForm"), json!("7"));
    assert_eq!(pages_held(&server), 1);
}

fn seed(trait_name: &str) -> MountSeed {
    MountSeed { r#trait: trait_name.to_string(), event: LifecycleEvent::Init }
}

/// A mount of `trait_name` for the session `tab-a` that names no route.
fn remount(server: &EmbeddedServer, trait_name: &str) -> DispatchOutcomes {
    server.kernel().host_turn(Some("tab-a")).dispatch_route_mount(None, &[seed(trait_name)], None, Value::Null).unwrap()
}

/// G-ORB-668 (EXEC-DIST-18): a kernel-API caller that names no route re-runs the page's trait with the params the session
/// opened it with, as a request naming none does.
#[test]
fn g_orb_668_a_kernel_caller_naming_no_route_runs_init_with_the_params_the_session_opened_the_page_with() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    opened(&server);
    let outcomes = remount(&server, "ItemView");
    let init = outcomes.iter().find(|(t, r)| t == "ItemView" && r.event.as_deref() == Some("INIT")).expect("ItemView ran INIT");
    assert_eq!(serde_json::to_value(init.1.payload.as_ref()).unwrap()["id"], json!("7"));
}

#[test]
fn control_g_orb_668_a_kernel_caller_naming_no_route_gives_a_trait_of_another_page_none_of_the_params() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    opened(&server);
    let outcomes = remount(&server, "OtherView");
    let init = outcomes.iter().find(|(t, r)| t == "OtherView" && r.event.as_deref() == Some("INIT")).expect("OtherView ran INIT");
    assert_ne!(serde_json::to_value(init.1.payload.as_ref()).unwrap()["id"], json!("7"));
}

fn browser_seen(route: &str, payload: Value) -> String {
    let client = EmbeddedKernel::new(schema_as("client"), "tab-a", crate::support::SCHEDULER).unwrap();
    let wire = client.dispatch_route_mount(Some(route), &[seed("ItemView")], None, payload).unwrap();
    serde_json::to_string(&wire.seeds).unwrap()
}

/// G-ORB-668 (EXEC-SEED-7): the browser kernel's route mount gives its seeds the route's params, as the host's does.
#[test]
fn g_orb_668_a_browser_kernel_route_mount_gives_its_seeds_the_route_params() {
    assert!(browser_seen("/items/7", Value::Null).contains(r#""seen":"7""#));
}

#[test]
fn control_g_orb_668_a_browser_kernel_route_mount_keeps_a_param_the_payload_carries_and_a_route_without_params_adds_none() {
    let own: Value = from_json_value(&json!({ "id": "9" })).unwrap();
    assert!(browser_seen("/items/7", own).contains(r#""seen":"9""#));
    assert!(!browser_seen("/other", Value::Null).contains(r#""seen":"7""#));
}
