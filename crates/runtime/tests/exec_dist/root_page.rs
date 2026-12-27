// EXEC-ENDPOINT-3 (owner 2026-12-26): in a program that declares no page at "/", the route "/" opens the opening page
// (`[initial]`, else the first route page), under that page's own `access`.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::client::{ClientIn, ClientOut, ClientPort, LegAnswer};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer};
use orbital_core_runtime::kernel::page_circuit::PageCircuit;
use serde_json::{json, Value};

fn view(name: &str) -> Value {
    json!({ "name": name, "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
            "effects": [["render-ui", "main", { "type": "typography", "content": name }]] }] } })
}

fn schema(pages: Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Roots", "typeContractVersion": 1,
        "orbitals": [{ "name": "Notes",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [view("A"), view("B")],
            "pages": pages }]
    }))
    .expect("the fixture parses")
}

fn marked() -> Value {
    json!([
        { "name": "First", "path": "/first", "traits": [{ "ref": "A" }] },
        { "name": "Home", "path": "/home", "isInitial": true, "traits": [{ "ref": "B" }] }
    ])
}

fn open(pages: Value, route: &str) -> PageCircuit {
    EmbeddedKernel::new(schema(pages), "c1", crate::support::SCHEDULER).unwrap().page_circuit(None, Some(route)).unwrap()
}

fn mounted(circuit: &PageCircuit) -> Vec<String> {
    circuit.mounts.iter().map(|s| s.r#trait.clone()).collect()
}

#[test]
fn the_root_with_no_page_there_opens_the_initial_page() {
    for route in ["/", "/?a=1"] {
        let c = open(marked(), route);
        assert_eq!(c.page.as_deref(), Some("Home"), "{route}");
        assert!(!c.not_found, "{route}");
        assert_eq!(mounted(&c), ["B"], "{route}");
    }
    assert_eq!(open(marked(), "/").route.as_deref(), Some("/home"));
}

#[test]
fn the_root_with_no_page_marked_opens_the_first_route_page() {
    let c = open(
        json!([
            { "name": "First", "path": "/first", "traits": [{ "ref": "A" }] },
            { "name": "Second", "path": "/second", "traits": [{ "ref": "B" }] }
        ]),
        "/",
    );
    assert_eq!(c.page.as_deref(), Some("First"));
    assert_eq!(mounted(&c), ["A"]);
}

#[test]
fn the_root_opens_the_opening_page_and_not_the_not_found_page() {
    let c = open(
        json!([
            { "name": "Gone", "path": "/not-found", "isNotFound": true, "traits": [{ "ref": "A" }] },
            { "name": "Home", "path": "/home", "isInitial": true, "traits": [{ "ref": "B" }] }
        ]),
        "/",
    );
    assert_eq!(c.page.as_deref(), Some("Home"));
    assert!(!c.not_found);
}

#[test]
fn a_visitor_refused_by_the_opening_page_is_answered_as_on_that_page() {
    let server = EmbeddedServer::new(schema(json!([
        { "name": "Home", "path": "/home", "isInitial": true, "access": "authenticated", "traits": [{ "ref": "B" }] }
    ])), crate::support::SCHEDULER)
    .unwrap();
    let root = server.page_circuit(None, Some("/")).unwrap();
    let direct = server.page_circuit(None, Some("/home")).unwrap();
    assert_eq!(root.access, direct.access);
    assert_eq!(root.page, direct.page);
    assert!(root.mounts.is_empty());
}

#[test]
fn a_parameterised_opening_page_keeps_the_root_address() {
    let c = open(json!([{ "name": "One", "path": "/x/:id", "traits": [{ "ref": "A" }] }]), "/");
    assert_eq!(c.page.as_deref(), Some("One"));
    assert_eq!(c.route.as_deref(), Some("/"), "a parameter name is never a value");
}

#[test]
fn an_address_bar_at_the_root_is_replaced_by_the_opened_pages_path() {
    let port = ClientPort::new(schema(marked()), "tab-a", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Location { path: "/".into() });
    port.run(0);
    let opened: Vec<(String, Option<String>, String)> = std::iter::from_fn(|| port.take())
        .filter_map(|out| match out {
            ClientOut::Page { path, page, history, .. } => Some((path, page, format!("{history:?}"))),
            _ => None,
        })
        .collect();
    assert_eq!(opened, [("/home".to_string(), Some("Home".to_string()), "Replace".to_string())]);
}

#[test]
fn control_a_declared_root_page_wins_over_the_initial_one() {
    let c = open(
        json!([
            { "name": "Root", "path": "/", "traits": [{ "ref": "A" }] },
            { "name": "Home", "path": "/home", "isInitial": true, "traits": [{ "ref": "B" }] }
        ]),
        "/",
    );
    assert_eq!(c.page.as_deref(), Some("Root"));
    assert_eq!(c.route.as_deref(), Some("/"));
}

#[test]
fn control_an_unknown_path_is_still_unmatched() {
    let c = open(marked(), "/nope");
    assert!(c.not_found);
    assert_eq!(c.page, None);
}

#[test]
fn control_a_program_with_no_route_page_answers_no_page_at_the_root() {
    let c = open(json!([]), "/");
    assert_eq!(c.page, None);
}

fn pages_answered(port: &ClientPort) -> Vec<(String, String, bool)> {
    std::iter::from_fn(|| port.take())
        .filter_map(|out| match out {
            ClientOut::Page { path, history, rewritten, .. } => Some((path, format!("{history:?}"), rewritten)),
            _ => None,
        })
        .collect()
}

#[test]
fn the_root_while_the_opening_page_is_open_replaces_the_address() {
    let port = ClientPort::new(schema(marked()), "tab-a", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Location { path: "/home".into() });
    port.run(0);
    pages_answered(&port);
    port.post(ClientIn::Location { path: "/".into() });
    port.run(0);
    assert_eq!(pages_answered(&port), [("/home".to_string(), "Replace".to_string(), true)]);
}

#[test]
fn the_root_lists_the_opening_pages_mounts() {
    let kernel = EmbeddedKernel::new(schema(marked()), "c1", crate::support::SCHEDULER).unwrap();
    let traits: Vec<String> = kernel.route_mounts("/").into_iter().map(|seed| seed.r#trait).collect();
    assert_eq!(traits, ["B"]);
    assert!(kernel.route_mounts("/nope").is_empty());
}
