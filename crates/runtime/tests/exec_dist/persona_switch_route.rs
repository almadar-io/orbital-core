// G-ORB-668 (EXEC-DIST-15, EXEC-IDENTITY-1): a persona switch on a parameterised page. A session opens `/forms/:id`, then
// signs in (what a guest's PERSONA_ACT_AS asks the binder to do), and the page's INIT runs again naming no route, as the
// client re-enters its open page after an identity change: the INIT still carries the route's `id`, so the declared
// payload passes and the persona switch does not end in a 400.

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use serde_json::{json, Value as Json};

const FIXTURE: &str = include_str!("../../../../tests/fixtures/security/jws-verify.json");

fn schema() -> OrbitalSchema {
    let form = json!({ "name": "Form", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "seen", "type": "string" }] });
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Person", "identity": true, "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "email", "type": "string" }, { "name": "role", "type": "string", "default": "member" }] },
            "auxiliaryEntities": [form],
            "traits": [
                { "name": "Gate", "linkedEntity": "Person",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN_IN", "effects": [
                            ["let", [["v", ["jws/verify", "@payload.token", "@payload.keys", { "issuer": "https://issuer.test", "audience": "app-1" }]]],
                                ["identity/sign-in", "@v", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]]] }] } },
                { "name": "ItemForm", "linkedEntity": "Form",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "INIT", "name": "Init", "payloadSchema": [{ "name": "id", "type": "string", "required": true }] }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                            "effects": [["set", "@entity.seen", ["str/concat", "@payload.id", "/", "@user.id"]]] }] } }
            ],
            "pages": [{ "name": "Form", "path": "/forms/:id", "traits": [{ "ref": "ItemForm" }] }]
        }]
    }))
    .unwrap()
}

fn mount(client: &str, route: Option<&str>) -> EventRequest {
    EventRequest {
        event: "INIT".to_string(),
        mount: Some(vec![MountSeed { r#trait: "ItemForm".to_string(), event: LifecycleEvent::Init }]),
        route: route.map(str::to_string),
        client_id: Some(client.to_string()),
        ..Default::default()
    }
}

fn sign_in(client: &str) -> EventRequest {
    let fixture: Json = from_json_str(FIXTURE).unwrap();
    EventRequest {
        event: "SIGN_IN".to_string(),
        target_trait: Some("Gate".to_string()),
        client_id: Some(client.to_string()),
        payload: Some(from_json_value(&json!({ "token": fixture["tokens"]["rs256_valid"], "keys": fixture["keys"] })).unwrap()),
        ..Default::default()
    }
}

fn start(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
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

fn seen(response: &EventResponse) -> Json {
    let mut frames = std::collections::BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()["ItemForm"]["seen"].clone()
}

#[test]
fn g_orb_668_a_persona_switch_on_a_parameterised_page_re_runs_init_with_the_route_params_as_the_new_viewer() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let opened = start(&server, mount("tab-a", Some("/forms/7")));
    assert!(opened.success, "{:?}", opened.error);
    assert_eq!(seen(&opened), json!("7/anonymous"));
    let signed = start(&server, sign_in("tab-a"));
    assert!(signed.success, "{:?}", signed.error);
    assert!(server.kernel().host_turn(Some("tab-a")).session_identity().is_some(), "the persona signed the session in");
    let reentered = start(&server, mount("tab-a", None));
    assert!(reentered.success, "the re-INIT after the switch is not refused: {:?}", reentered.error);
    assert_eq!(seen(&reentered), json!("7/user-1"), "the route's id, as the new viewer");
}

#[test]
fn control_a_session_that_never_opened_the_page_is_refused_the_same_re_init() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    start(&server, mount("tab-a", Some("/forms/7")));
    crate::support::mount_session(&server, "Main", "tab-b");
    start(&server, sign_in("tab-b"));
    let reentered = start(&server, mount("tab-b", None));
    assert!(!reentered.success, "no route and no params: the declared id is missing");
}
