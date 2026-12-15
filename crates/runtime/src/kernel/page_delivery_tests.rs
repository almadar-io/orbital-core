//! EXEC-QUEUE-14: a listen the browser kernel delivers reaches a trait a route page places only while that page is the session's page.

use super::*;
use crate::entity_source::InMemoryEntityCache;
use orbital_core_base::bus_event::EmittedEvent;
use orbital_core_base::json_value::from_json_value;

fn listener(name: &str, dispatch: &str, listens_mount: bool) -> serde_json::Value {
    let mut listens = vec![
        serde_json::json!({ "event": "PING", "triggers": "PING", "source": { "kind": "trait", "trait": "Hub" } }),
    ];
    if listens_mount {
        listens.push(serde_json::json!({ "event": "$MOUNT", "triggers": "MOUNTED" }));
    }
    serde_json::json!({
        "name": name,
        "dispatch": dispatch,
        "listens": listens,
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT" },
                { "from": "idle", "to": "idle", "event": "PING" },
                { "from": "idle", "to": "idle", "event": "MOUNTED" }
            ]
        }
    })
}

fn program() -> OrbitalSchema {
    let mut home = listener("HomeT", "client", false);
    home["stateMachine"]["transitions"][0]["effects"] =
        serde_json::json!([["render-ui", "main", "@trait.HomeChild"]]);
    from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                {
                    "name": "Hub",
                    "emits": [{ "event": "PING", "scope": "external" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] }
                },
                home,
                listener("HomeChild", "client", false),
                listener("AwayT", "client", true),
                listener("Loose", "client", false),
                listener("HomeServer", "server", false),
                listener("AwayServer", "server", false)
            ],
            "pages": [
                { "name": "Home", "path": "/", "traits": [{ "ref": "HomeT" }, { "ref": "HomeServer" }] },
                { "name": "Away", "path": "/away", "traits": [{ "ref": "AwayT" }, { "ref": "AwayServer" }] }
            ]
        }]
    }))
    .unwrap()
}

fn browser_kernel() -> RuntimeKernel {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Client,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig {
            environment: RuntimeEnvironment::Client,
            ..KernelConfig::default()
        },
    );
    kernel.register_schema(program()).unwrap();
    kernel
}

fn ping() -> EmittedEvent {
    EmittedEvent {
        event: "PING".to_string(),
        payload: Some(Value::Null),
        source: Some(BusEventSource {
            orbital: Some("Main".to_string()),
            ..BusEventSource::from_trait("Hub")
        }),
    }
}

fn heard(outcomes: &[(String, ProcessEventResult)], event: &str) -> Vec<String> {
    let mut names: Vec<String> = outcomes
        .iter()
        .filter(|(_, r)| r.executed && r.event.as_deref() == Some(event))
        .map(|(t, _)| t.clone())
        .collect();
    names.sort();
    names
}

#[test]
fn a_listen_the_browser_delivers_reaches_the_traits_of_the_open_page_and_not_those_of_another_page()
{
    let k = browser_kernel();
    k.dispatch_route_mount(Some("/"), &k.route_mounts("/"), None, Value::Null)
        .unwrap();
    let outcomes = k.deliver_emit_to_listeners(&ping()).unwrap();
    assert_eq!(
        heard(&outcomes, "PING"),
        ["AwayServer", "HomeChild", "HomeServer", "HomeT", "Loose"],
        "AwayT's page is not open; AwayServer runs on the server, which serves every page"
    );
}

#[test]
fn control_after_the_session_opens_the_other_page_its_trait_hears_and_the_first_pages_does_not() {
    let k = browser_kernel();
    k.dispatch_route_mount(Some("/"), &k.route_mounts("/"), None, Value::Null)
        .unwrap();
    k.dispatch_route_mount(Some("/away"), &k.route_mounts("/away"), None, Value::Null)
        .unwrap();
    let outcomes = k.deliver_emit_to_listeners(&ping()).unwrap();
    assert_eq!(
        heard(&outcomes, "PING"),
        ["AwayServer", "AwayT", "HomeServer", "Loose"]
    );
}

#[test]
fn a_server_trait_a_page_places_hears_a_listen_the_browser_delivers_from_another_page() {
    let k = browser_kernel();
    k.dispatch_route_mount(Some("/"), &k.route_mounts("/"), None, Value::Null)
        .unwrap();
    let outcomes = k.deliver_emit_to_listeners(&ping()).unwrap();
    assert!(
        heard(&outcomes, "PING").contains(&"AwayServer".to_string()),
        "the browser relays server work; holding it to the page dropped a companion's send"
    );
    assert!(
        !heard(&outcomes, "PING").contains(&"AwayT".to_string()),
        "control: the browser-run trait of the page not open stays held"
    );
}

#[test]
fn control_before_the_session_opens_any_page_every_listener_hears() {
    let k = browser_kernel();
    let outcomes = k.deliver_emit_to_listeners(&ping()).unwrap();
    assert_eq!(
        heard(&outcomes, "PING"),
        [
            "AwayServer",
            "AwayT",
            "HomeChild",
            "HomeServer",
            "HomeT",
            "Loose"
        ]
    );
}

#[test]
fn edge_a_route_mount_still_announces_itself_to_a_listener_on_another_page() {
    let k = browser_kernel();
    k.dispatch_route_mount(Some("/away"), &k.route_mounts("/away"), None, Value::Null)
        .unwrap();
    let outcomes = k
        .dispatch_route_mount(Some("/"), &k.route_mounts("/"), None, Value::Null)
        .unwrap();
    assert_eq!(
        heard(&outcomes, "MOUNTED"),
        ["AwayT"],
        "EXEC-SEED-7: $MOUNT reaches every trait that listens for it"
    );
}

fn server_kernel() -> RuntimeKernel {
    let kernel = RuntimeKernel::new(
        RuntimeEnvironment::Server,
        Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
        KernelConfig::default(),
    );
    kernel.register_schema(program()).unwrap();
    kernel
}

#[test]
fn control_a_server_kernel_still_delivers_to_the_server_traits_of_a_page_the_session_left() {
    let k = server_kernel();
    k.dispatch_route_mount(Some("/"), &k.route_mounts("/"), None, Value::Null)
        .unwrap();
    let outcomes = k.deliver_emit_to_listeners(&ping()).unwrap();
    assert!(
        heard(&outcomes, "PING").contains(&"AwayServer".to_string()),
        "a server's record of the open page is not kept on every navigation"
    );
}
