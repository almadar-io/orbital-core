// G-BEHAVIORS-229: a trait a knob embeds (`idleContent: @trait.Catalog`) paints under its own resolved knobs and its
// embedder composes it by reference, on both roles (Project Friday's ProjectCatalog, `showTemplates: false`).

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use {orbital_core_runtime::effects::response::{EventRequest, EventResponse}, orbital_core_base::schema::types::OrbitalSchema};
use serde_json::{json, Value as Json};

const ENTITY: &str = r#"{ "name": "Project", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }"#;

fn idle_content() -> Json {
    json!(["render-ui", "main", { "type": "stack", "children": ["@config.idleContent"] }])
}

fn schema(flag_default: bool) -> OrbitalSchema {
    schema_of(flag_default, None)
}

fn schema_of(flag_default: bool, dispatch: Option<&str>) -> OrbitalSchema {
    let entity: Json = from_json_str(ENTITY).unwrap();
    let host = json!({ "name": "Search", "linkedEntity": "Project",
        "config": { "idleContent": { "type": "trait", "default": "@trait.Catalog" } },
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "results" }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [idle_content()] },
                { "from": "idle", "to": "results", "event": "SEARCH",
                  "effects": [["render-ui", "main", { "type": "typography", "content": "results" }]] },
                { "from": "results", "to": "idle", "event": "CLEAR", "effects": [idle_content()] }
            ] } });
    let arm = |guard: Json, text: &str| json!({ "from": "composing", "to": "composing", "event": "INIT", "guard": guard,
        "effects": [["render-ui", "main", { "type": "typography", "content": text }]] });
    let catalog = json!({ "name": "Catalog", "linkedEntity": "Project",
        "config": { "showTemplates": { "type": "boolean", "default": flag_default } },
        "stateMachine": {
            "states": [{ "name": "composing", "isInitial": true }],
            "transitions": [arm(json!("@config.showTemplates"), "templates"), arm(json!(["not", "@config.showTemplates"]), "plain")]
        } });
    let mut traits = vec![host, catalog];
    if let Some(dispatch) = dispatch {
        for t in &mut traits {
            t["dispatch"] = json!(dispatch);
        }
    }
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main", "entity": entity, "traits": traits }]
    }))
    .unwrap()
}

fn send(server: &EmbeddedServer, target: &str, event: &str) -> EventResponse {
    let request = EventRequest {
        event: event.to_string(),
        target_trait: Some(target.to_string()),
        payload: Some(from_json_value(&json!({})).unwrap()),
        ..Default::default()
    };
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests.into_iter().map(|p| IoReply { id: p.id, answer: IoAnswer::Row(Err("no row".into())) }).collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn client_send(client: &EmbeddedKernel, target: &str, event: &str) -> EventResponse {
    client.dispatch(target, None, event, from_json_value(&json!({})).unwrap()).unwrap().response
}

fn catalog_text(response: &EventResponse) -> Option<Json> {
    let frames = response.client_effects_by_trait.as_ref()?;
    let frame = frames.iter().rev().find(|f| f.trait_name == "Catalog")?;
    serde_json::to_value(&frame.effect).ok()?.get(2)?.get("content").cloned()
}

fn search_frame(response: &EventResponse) -> Option<Json> {
    let frames = response.client_effects_by_trait.as_ref()?;
    let frame = frames.iter().rev().find(|f| f.trait_name == "Search")?;
    serde_json::to_value(&frame.effect).ok()?.get(2).cloned()
}

#[test]
fn an_embedded_trait_paints_under_its_own_overridden_knob_and_its_embedder_composes_it_by_reference_on_the_server() {
    let server = EmbeddedServer::new(schema(false), crate::support::SCHEDULER).unwrap();
    assert_eq!(catalog_text(&send(&server, "Catalog", "INIT")), Some(json!("plain")));
    send(&server, "Search", "INIT");
    send(&server, "Search", "SEARCH");
    let cleared = send(&server, "Search", "CLEAR");
    assert_eq!(search_frame(&cleared), Some(json!({ "type": "stack", "children": ["@trait.Catalog"] })), "composed by reference");
    assert_eq!(catalog_text(&send(&server, "Catalog", "INIT")), Some(json!("plain")), "a remount runs it under the override again");
}

#[test]
fn an_embedded_trait_paints_under_its_own_overridden_knob_on_the_client() {
    let client = EmbeddedKernel::new(schema_of(false, Some("client")), "c1", crate::support::SCHEDULER).unwrap();
    assert_eq!(catalog_text(&client_send(&client, "Catalog", "INIT")), Some(json!("plain")));
    client_send(&client, "Search", "INIT");
    client_send(&client, "Search", "SEARCH");
    client_send(&client, "Search", "CLEAR");
    assert_eq!(catalog_text(&client_send(&client, "Catalog", "INIT")), Some(json!("plain")));
}

#[test]
fn control_a_knob_left_true_paints_the_templates_arm() {
    let server = EmbeddedServer::new(schema(true), crate::support::SCHEDULER).unwrap();
    assert_eq!(catalog_text(&send(&server, "Catalog", "INIT")), Some(json!("templates")));
}
