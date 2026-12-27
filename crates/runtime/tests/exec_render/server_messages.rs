// The server role evaluates `i18n/t` against the messages the program carries, in its declared locales, as the
// viewer's locale (`EventRequest.locale`). JS twin: `almadar-runtime/test/i18n-viewer-locale.test.ts`.

use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress, ServerRefusal};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use {orbital_core_runtime::effects::response::{EventRequest, EventResponse}, orbital_core_base::schema::types::OrbitalSchema};
use serde_json::json;

fn schema() -> OrbitalSchema {
    schema_of(None)
}

fn schema_of(dispatch: Option<&str>) -> OrbitalSchema {
    let mut program = json!({
        "name": "site",
        "locales": ["en", "ar"],
        "typeContractVersion": 1, "orbitals": [{
            "name": "Home",
            "entity": { "name": "HomeView", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "HomePage", "linkedEntity": "HomeView",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", "main", { "type": "stack", "children": [
                            { "type": "typography", "content": ["i18n/t", "site:hero.title"] },
                            { "type": "typography", "content": ["i18n/t", "site:posts.count", { "n": 3 }] },
                            { "type": "typography", "content": "@locale" }
                        ] }]] }]
                }
            }]
        }]
    });
    if let Some(dispatch) = dispatch {
        program["orbitals"][0]["traits"][0]["dispatch"] = json!(dispatch);
    }
    from_json_value(&program).unwrap()
}

fn with_messages() -> OrbitalSchema {
    with_messages_of(None)
}

fn with_messages_of(dispatch: Option<&str>) -> OrbitalSchema {
    let mut program = schema_of(dispatch);
    program.messages = Some(from_json_value(&json!({
        "en": { "site:hero.title": "Hello", "site:posts.count": "{{n}} posts" },
        "ar": { "site:hero.title": "مرحبا", "site:posts.count": "{{n}} منشورات" }
    }))
    .unwrap());
    program
}

fn server() -> EmbeddedServer {
    EmbeddedServer::new(with_messages(), crate::support::SCHEDULER).unwrap()
}

fn init(server: &EmbeddedServer, locale: Option<&str>) -> Result<EventResponse, ServerRefusal> {
    let request = EventRequest {
        event: "INIT".to_string(),
        target_trait: Some("HomePage".to_string()),
        locale: locale.map(str::to_string),
        ..Default::default()
    };
    let mut progress = server.start("Home", request)?;
    loop {
        match progress {
            ServerProgress::Done(response) => return Ok(response),
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| IoReply {
                        id: pending.id,
                        answer: match pending.request {
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".to_string())),
                            other => panic!("the fixture asks for {other:?}"),
                        },
                    })
                    .collect();
                progress = server.resume(flight, replies)?;
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn rendered(response: &EventResponse) -> String {
    serde_json::to_string(&response.client_effects()[0]).unwrap()
}

#[test]
fn the_viewers_locale_picks_the_catalog_including_a_computation() {
    let page = rendered(&init(&server(), Some("ar")).unwrap());
    assert!(page.contains("مرحبا"), "{page}");
    assert!(page.contains("3 منشورات"), "{page}");
    assert!(page.contains("\"content\":\"ar\""), "{page}");
}

#[test]
fn control_a_request_without_a_locale_renders_the_first_declared() {
    let page = rendered(&init(&server(), None).unwrap());
    assert!(page.contains("\"Hello\""), "{page}");
    assert!(page.contains("\"content\":\"en\""), "{page}");
}

// EXEC-DIST-12: a locale the program does not declare is a typed refusal at admission (LOCALE_NOT_DECLARED, 400).
#[test]
fn edge_a_locale_the_program_does_not_declare_is_refused() {
    let refused = init(&server(), Some("fr")).unwrap_err();
    assert_eq!((refused.code, refused.status), ("LOCALE_NOT_DECLARED", 400));
    assert!(refused.message.contains("\"fr\""), "{}", refused.message);
}

#[test]
fn control_a_program_declaring_no_locales_admits_any_locale() {
    let mut program = with_messages();
    program.locales = None;
    let bare = EmbeddedServer::new(program, crate::support::SCHEDULER).unwrap();
    assert!(init(&bare, Some("fr")).unwrap().success);
}

// A message the viewer's catalog lacks answers null (`i18n/t` is a failable operator, owner ruling 2026-10-25), never a key
// painted as text (G-ORBITAL-CORE-033): the slot paints null where the message would be, and the step does not fail.
fn painted_children(response: &EventResponse) -> Vec<serde_json::Value> {
    let effect = serde_json::to_value(&response.client_effects()[0]).unwrap();
    effect[2]["children"].as_array().unwrap().clone()
}

#[test]
fn control_a_program_without_messages_paints_null_not_the_key() {
    let bare = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let response = init(&bare, Some("ar")).unwrap();
    let children = painted_children(&response);
    assert_eq!(children[0]["content"], serde_json::Value::Null, "{children:?}");
    assert_eq!(children[1]["content"], serde_json::Value::Null, "{children:?}");
    assert_eq!(children[2]["content"], "ar", "{children:?}");
    let page = serde_json::to_string(&children).unwrap();
    assert!(!page.contains("site:hero.title") && !page.contains("site:posts.count"), "{page}");
    assert!(response.rejections.as_ref().is_none_or(|r| r.is_empty()), "{:?}", response.rejections);
}

// The client role paints the same `i18n/t` locally from the same program, in the page's locale.
fn client_init(kernel: &orbital_core_runtime::embed::EmbeddedKernel) -> EventResponse {
    kernel.dispatch("HomePage", None, "INIT", orbital_core_base::value::Value::Null).unwrap().response
}

#[test]
fn the_client_role_paints_the_programs_messages_in_the_page_locale() {
    let kernel = orbital_core_runtime::embed::EmbeddedKernel::new(with_messages_of(Some("client")), "c1", crate::support::SCHEDULER).unwrap();
    kernel.set_viewer_locale(Some("ar".into())).unwrap();
    let page = serde_json::to_string(&client_init(&kernel).client_effects()).unwrap();
    assert!(page.contains("مرحبا"), "{page}");
    assert!(page.contains("\"content\":\"ar\""), "{page}");
}

#[test]
fn control_a_client_role_on_a_program_without_messages_paints_null_not_the_key() {
    let kernel = orbital_core_runtime::embed::EmbeddedKernel::new(schema_of(Some("client")), "c1", crate::support::SCHEDULER).unwrap();
    let response = client_init(&kernel);
    let children = painted_children(&response);
    assert_eq!(children[0]["content"], serde_json::Value::Null, "{children:?}");
    assert_eq!(children[1]["content"], serde_json::Value::Null, "{children:?}");
    assert!(response.rejections.as_ref().is_none_or(|r| r.is_empty()), "{:?}", response.rejections);
}

#[test]
fn a_later_request_renders_in_its_own_locale() {
    let server = server();
    let first = rendered(&init(&server, Some("en")).unwrap());
    assert!(first.contains("\"Hello\""), "{first}");
    let second = rendered(&init(&server, Some("ar")).unwrap());
    assert!(second.contains("مرحبا"), "{second}");
    assert!(second.contains("\"content\":\"ar\""), "{second}");
}
