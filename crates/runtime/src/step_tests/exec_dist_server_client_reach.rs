// G-CROSS-959: a client may send a server trait only the events the client side can produce (EXEC-DIST-8's
// browser-runnable steps: lifecycle events, events a pattern prop names, every event of a client-run trait and what
// their emits reach through `listens`) or a declared external input. Any other event, an internal server step such as
// a signer's, is refused before admission by `RuntimeKernel::refusal` on every server-role host. The native host's
// twin is `orbital-shell-rust` runtime `a_native_host_refuses_an_event_no_client_can_send`.
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::kernel::request::RequestCaller;
use serde_json::json;
use std::collections::BTreeMap;

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "Reach", "typeContractVersion": 1,
        "inbound": ["pusher"],
        "orbitals": [{
            "name": "Bucket",
            "entity": { "name": "Obj", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "signed", "type": "string" },
                { "name": "refreshed", "type": "string" }, { "name": "uploaded", "type": "string" },
                { "name": "went", "type": "string" }, { "name": "pushed", "type": "string" }] },
            "traits": [
                { "name": "Form", "linkedEntity": "Obj", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SUBMIT", "effects": [["emit", "PICKED", {}]] }] } },
                { "name": "Uploader", "linkedEntity": "Obj",
                  "config": { "openEvent": { "type": "string", "default": "OPEN" } },
                  "listens": [{ "event": "PICKED", "triggers": "UPLOAD", "source": { "kind": "trait", "trait": "Form" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                              ["render-ui", "main", { "type": "button", "label": "Refresh", "action": "REFRESH" }]] },
                          { "from": "idle", "to": "idle", "event": "SHOW", "effects": [
                              ["render-ui", "main", { "type": "button", "label": "Open", "action": "@config.openEvent" }]] },
                          { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["set", "@entity.went", "opened"]] },
                          { "from": "idle", "to": "idle", "event": "REFRESH", "effects": [["set", "@entity.refreshed", "yes"]] },
                          { "from": "idle", "to": "idle", "event": "UPLOAD", "effects": [["set", "@entity.uploaded", "yes"], ["emit", "SIGN_ASK", {}]] }] } },
                { "name": "Board", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", "@config.bodyContent"]] },
                          { "from": "idle", "to": "idle", "event": "VIEW_TASK", "effects": [["set", "@entity.went", "viewed"]] }] } },
                { "name": "Cards", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                          ["render-ui", "main", { "type": "button", "label": "Open", "action": "VIEW_CARD" }]] }] } },
                { "name": "Drawer", "linkedEntity": "Obj",
                  "listens": [{ "event": "VIEW_CARD", "triggers": "VIEW", "source": { "kind": "trait", "trait": "Cards" } },
                              { "event": "WIPE_ALL", "triggers": "WIPE", "source": { "kind": "trait", "trait": "Cards" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "VIEW", "effects": [["set", "@entity.went", "drawer"]] },
                          { "from": "idle", "to": "idle", "event": "WIPE", "effects": [["set", "@entity.went", "wiped"]] }] } },
                { "name": "Catalog", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                          ["render-ui", "main", { "type": "stack", "children": ["@trait.CatalogHeader"] }]] }] } },
                { "name": "CatalogHeader", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                          ["render-ui", "main", { "type": "button", "label": "New", "action": "NEW_ITEM" }]] }] } },
                { "name": "Creator", "linkedEntity": "Obj",
                  "listens": [{ "event": "NEW_ITEM", "triggers": "CREATE", "source": { "kind": "trait", "trait": "Catalog" } },
                              { "event": "DROP_ALL", "triggers": "DROP", "source": { "kind": "trait", "trait": "Catalog" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "CREATE", "effects": [["set", "@entity.went", "created"]] },
                          { "from": "idle", "to": "idle", "event": "DROP", "effects": [["set", "@entity.went", "dropped"]] }] } },
                { "name": "Ledger", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                              ["render-ui", "main", { "type": "stack", "children": ["@trait.LedgerHeader"] }]] },
                          { "from": "idle", "to": "idle", "event": "SHOW_TEMPLATES", "effects": [["set", "@entity.went", "templates"]] }] } },
                { "name": "LedgerHeader", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                          ["render-ui", "main", { "type": "page-header", "title": "Ledger",
                              "actions": ["array/filter", [{ "event": "SHOW_TEMPLATES", "label": "From template" }], ["fn", "a", true]] }]] }] } },
                { "name": "Calendar", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                              ["render-ui", "main", { "type": "date-range-selector", "onSelect": "PICK_DAY", "selected": "week" }]] },
                          { "from": "idle", "to": "idle", "event": "PICK_DAY", "effects": [["set", "@entity.went", "picked"]] },
                          { "from": "idle", "to": "idle", "event": "PURGE", "effects": [["set", "@entity.went", "purged"]] }] } },
                { "name": "Signer", "linkedEntity": "Obj",
                  "listens": [{ "event": "SIGN_ASK", "triggers": "SIGN", "source": { "kind": "trait", "trait": "Uploader" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN", "effects": [["set", "@entity.signed", "yes"]] }] } },
                { "name": "Agent", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "GO", "name": "Go", "input": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["set", "@entity.went", "yes"]] }] } },
                { "name": "Runner", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "RUN", "name": "Run", "input": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [["set", "@entity.went", "ran"]] }] } },
                { "name": "Hook", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "PUSH", "inbound": { "name": "pusher", "answers": "PUSH_ANSWERED" } }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "PUSH", "effects": [["set", "@entity.pushed", "yes"]] }] } },
                { "name": "Shipper", "linkedEntity": "Obj", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "TICKED", "effects": [["emit", "SHIP", {}]] }] } },
                { "name": "Meter", "linkedEntity": "Obj",
                  "ticks": [{ "name": "due", "interval": 1000, "effects": [["emit", "SAMPLE", {}]] },
                            { "name": "late", "interval": 1000, "runsInBackground": true, "effects": [["emit", "LATE", {}]] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "SAMPLE", "effects": [["set", "@entity.went", "sampled"]] },
                          { "from": "idle", "to": "idle", "event": "LATE", "effects": [["set", "@entity.went", "late"]] }] } },
                { "name": "Draft", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [
                              ["render-ui", "main", { "type": "button", "label": "Compose", "action": "COMPOSE" }]] },
                          { "from": "idle", "to": "idle", "event": "COMPOSE", "effects": [["emit", "HTTP_ASK", {}]] }] } },
                { "name": "Transport", "linkedEntity": "Obj",
                  "listens": [{ "event": "HTTP_ASK", "triggers": "HTTP_SEND", "source": { "kind": "trait", "trait": "Draft" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "HTTP_SEND", "effects": [["set", "@entity.signed", "http"]] }] } },
                { "name": "Sender", "linkedEntity": "Obj",
                  "listens": [{ "event": "SHIP", "triggers": "SEND", "source": { "kind": "trait", "trait": "Shipper" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "SEND", "effects": [["set", "@entity.signed", "sent"]] }] } }
            ],
            "pages": [
                { "name": "Home", "path": "/", "traits": [{ "ref": "Form" }, { "ref": "Uploader" }, { "ref": "Meter" }, { "ref": "Draft" }, { "ref": "Transport" }, { "ref": "Agent" }] },
                { "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Shipper" }, { "ref": "Sender" }, { "ref": "Runner" }] }
            ]
        }]
    }))
    .expect("the fixture parses")
}

/// The server with the client tab-a mounted, as a browser is before its first event (G-CROSS-706).
fn served() -> EmbeddedServer {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Bucket", "tab-a");
    server
}

fn request(target: Option<&str>, event: &str) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: target.map(str::to_string),
        client_id: Some("tab-a".to_string()),
        ..Default::default()
    }
}

fn finish(server: &EmbeddedServer, request: EventRequest) -> EventResponse {
    match server.start_client("Bucket", request).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    }
}

fn code(response: &EventResponse) -> Option<String> {
    response.rejections.as_ref().and_then(|r| r.first()).map(|r| serde_json::to_value(r.code).unwrap().as_str().unwrap_or_default().to_string())
}

fn field(response: &EventResponse, trait_name: &str, name: &str) -> serde_json::Value {
    let mut frames = BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()[trait_name][name].clone()
}

#[test]
fn attack_an_internal_server_step_is_refused_before_admission() {
    let server = served();
    let refused = finish(&server, request(Some("Signer"), "SIGN"));
    assert_eq!(refused.success, false, "{refused:?}");
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
    assert_ne!(field(&refused, "Signer", "signed"), json!("yes"), "nothing ran");
}

#[test]
fn a_client_request_to_an_orbital_the_program_lacks_is_its_route_404_before_any_event_check() {
    let server = served();
    let refused = server.start_client("Nowhere", request(Some("Signer"), "SIGN")).err().expect("an unknown orbital is refused");
    assert_eq!((refused.code, refused.status), ("ORBITAL_NOT_FOUND", 404), "{refused}");
}

#[test]
fn control_an_input_request_to_an_orbital_the_program_lacks_is_refused_as_an_undeclared_input() {
    let server = served();
    let input = RequestCaller { input: true, ..RequestCaller::default() };
    let refused = match server.start_as("Nowhere", request(Some("Signer"), "SIGN"), input).expect("an input caller learns no route") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    };
    assert_eq!(code(&refused).as_deref(), Some("not-an-external-input"), "{refused:?}");
}

#[test]
fn control_the_programs_own_dispatch_of_an_internal_step_still_runs() {
    let server = served();
    let ran = match server.start("Bucket", request(Some("Signer"), "SIGN")).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    };
    assert_eq!(code(&ran), None, "{ran:?}");
    assert_eq!(field(&ran, "Signer", "signed"), json!("yes"), "an in-program dispatch is the program's own step");
}

#[test]
fn attack_a_discovery_request_for_an_internal_step_is_refused() {
    let server = served();
    let refused = finish(&server, request(None, "SIGN"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

#[test]
fn attack_an_inbound_only_event_is_refused_on_the_events_channel() {
    let server = served();
    let refused = finish(&server, request(Some("Hook"), "PUSH"));
    assert_eq!(code(&refused).as_deref(), Some("inbound-only-event"), "EXEC-INBOUND-1 on every host: {refused:?}");
}

#[test]
fn attack_a_client_trait_on_a_boot_page_starts_nothing_a_client_can_send() {
    let server = served();
    for (target, event) in [("Shipper", "TICKED"), ("Sender", "SEND")] {
        let refused = finish(&server, request(Some(target), event));
        assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{target}.{event}: the host runs a [client] trait no route places (EXEC-ENDPOINT-3a): {refused:?}");
    }
}

fn finish_as(server: &EmbeddedServer, request: EventRequest, caller: RequestCaller) -> EventResponse {
    match server.start_as("Bucket", request, caller).expect("the request starts") {
        ServerProgress::Done(response) => response,
        _ => panic!("nothing here asks the host"),
    }
}

#[test]
fn attack_a_declared_input_of_a_trait_no_route_page_places_is_refused_on_every_client_door() {
    let server = served();
    let events = finish(&server, request(Some("Runner"), "RUN"));
    assert_eq!(code(&events).as_deref(), Some("not-client-sendable"), "the events door: {events:?}");
    for client in [Some(true), None] {
        let inputs = finish_as(&server, request(Some("Runner"), "RUN"), RequestCaller { wire: true, input: true, client });
        assert_eq!(code(&inputs).as_deref(), Some("not-client-sendable"), "the inputs door, client {client:?}: {inputs:?}");
        assert_eq!(inputs.transitioned, false, "nothing ran: {inputs:?}");
    }
}

#[test]
fn control_a_declared_input_of_a_routed_trait_is_admitted_on_every_client_door() {
    let server = served();
    let events = finish(&server, request(Some("Agent"), "GO"));
    assert_eq!(code(&events), None, "{events:?}");
    let inputs = finish_as(&server, request(Some("Agent"), "GO"), RequestCaller { wire: true, input: true, client: Some(true) });
    assert_eq!((code(&inputs), inputs.success), (None, true), "{inputs:?}");
    assert_eq!(inputs.transitioned, true, "the step ran: {inputs:?}");
}

#[test]
fn control_the_program_still_sends_a_declared_input_no_route_page_places() {
    let server = served();
    let ran = finish_as(&server, request(Some("Runner"), "RUN"), RequestCaller { input: true, ..RequestCaller::default() });
    assert_eq!((code(&ran), ran.success), (None, true), "an agent's tool call is the program's own ask: {ran:?}");
    assert_eq!(ran.transitioned, true, "the step ran: {ran:?}");
}

#[test]
fn control_an_event_a_rendered_control_names_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Uploader"), "REFRESH"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Uploader", "refreshed"), json!("yes"));
}

#[test]
fn control_an_event_a_control_names_through_a_binding_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Uploader"), "OPEN"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Uploader", "went"), json!("opened"));
}

#[test]
fn control_an_event_of_a_trait_that_renders_a_bound_tree_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Board"), "VIEW_TASK"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Board", "went"), json!("viewed"));
}

#[test]
fn control_a_control_event_its_trait_publishes_to_listeners_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Cards"), "VIEW_CARD"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Drawer", "went"), json!("drawer"));
}

#[test]
fn attack_an_event_no_control_of_the_trait_names_is_refused_though_a_listener_hears_it() {
    let server = served();
    let refused = finish(&server, request(Some("Cards"), "WIPE_ALL"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

#[test]
fn control_a_control_event_of_an_embedded_trait_is_admitted_on_the_embedding_trait() {
    let server = served();
    let admitted = finish(&server, request(Some("Catalog"), "NEW_ITEM"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Creator", "went"), json!("created"));
}

#[test]
fn attack_an_event_no_embedded_control_names_is_refused_on_the_embedding_trait() {
    let server = served();
    let refused = finish(&server, request(Some("Catalog"), "DROP_ALL"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

#[test]
fn control_an_embedded_action_list_built_by_an_expression_admits_the_embedders_step() {
    let server = served();
    let admitted = finish(&server, request(Some("Ledger"), "SHOW_TEMPLATES"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Ledger", "went"), json!("templates"));
}

#[test]
fn control_an_event_a_callback_prop_names_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Calendar"), "PICK_DAY"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Calendar", "went"), json!("picked"));
}

#[test]
fn attack_a_step_beside_a_callback_prop_that_no_prop_names_is_refused() {
    let server = served();
    let refused = finish(&server, request(Some("Calendar"), "PURGE"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

#[test]
fn control_an_event_a_client_trait_delivers_through_a_listen_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Uploader"), "UPLOAD"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Signer", "signed"), json!("yes"), "the internal step still runs in the host's own cascade");
}

#[test]
fn control_a_declared_external_input_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Agent"), "GO"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Agent", "went"), json!("yes"));
}

#[test]
fn control_a_mount_is_admitted() {
    let server = served();
    let mut mount = request(None, "INIT");
    mount.mount = Some(vec![from_json_value::<MountSeed>(&json!({ "trait": "Uploader", "event": "INIT" })).unwrap()]);
    let admitted = finish(&server, mount);
    assert_eq!(code(&admitted), None, "{admitted:?}");
}

fn route_only(event: &str, route: Option<&str>) -> EventRequest {
    let mut leg = request(None, event);
    leg.mount = Some(Vec::new());
    leg.route = route.map(str::to_string);
    leg
}

// EXEC-SEED-7: a page of only `[client]` traits posts a route-only leg (`mount: []`, the route, no event); it is a mount.
#[test]
fn a_route_only_leg_is_admitted() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let admitted = finish(&server, route_only("", Some("/")));
    assert_eq!(code(&admitted), None, "{admitted:?}");
}

#[test]
fn attack_a_route_only_leg_naming_an_internal_step_is_refused() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let refused = finish(&server, route_only("SIGN", Some("/")));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
    assert_ne!(field(&refused, "Signer", "signed"), json!("yes"), "nothing ran");
}

#[test]
fn control_an_empty_mount_naming_no_route_is_not_a_route_only_leg() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let refused = finish(&server, route_only("", None));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

// G-CROSS-979: the browser fires a mounted trait's ticks that are not `[background]`, server-awaited ones included, and
// posts what they emit; the trait's own arm for that emit is therefore client-sendable (EXEC-TICK-2). A `[background]`
// tick runs on the host only, so its emit is not.
#[test]
fn control_a_server_awaited_traits_own_tick_emit_is_admitted() {
    let server = served();
    let admitted = finish(&server, request(Some("Meter"), "SAMPLE"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Meter", "went"), json!("sampled"));
}

#[test]
fn attack_a_background_ticks_emit_is_refused() {
    let server = served();
    let refused = finish(&server, request(Some("Meter"), "LATE"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
}

// EXEC-DIST-2: the host runs a server emitter's own step and cascades from it, so its server listener is
// never a leg a client sends; only a `[client]` emitter's listener is (`Form` to `Uploader` above).
#[test]
fn attack_a_server_listener_of_a_server_emitter_is_refused() {
    let server = served();
    let refused = finish(&server, request(Some("Transport"), "HTTP_SEND"));
    assert_eq!(code(&refused).as_deref(), Some("not-client-sendable"), "{refused:?}");
    assert_ne!(field(&refused, "Transport", "signed"), json!("http"), "nothing ran");
}

#[test]
fn control_a_server_emitters_own_step_is_admitted_and_the_host_runs_its_listener() {
    let server = served();
    let admitted = finish(&server, request(Some("Draft"), "COMPOSE"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
    assert_eq!(field(&admitted, "Transport", "signed"), json!("http"));
}

#[test]
fn control_a_server_listener_of_a_client_only_emitter_is_still_a_leg() {
    let server = served();
    let admitted = finish(&server, request(Some("Uploader"), "UPLOAD"));
    assert_eq!(code(&admitted), None, "{admitted:?}");
}

// The client twin: the browser posts the server emitter's own step, which the server admits above.
#[test]
fn a_browser_posts_the_server_emitters_step_never_its_server_listener() {
    let program: OrbitalSchema = from_json_value(&json!({
        "name": "Reach", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Bucket",
            "entity": { "name": "Obj", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "auxiliaryEntities": [{ "name": "Note", "persistence": "persistent", "collection": "notes", "fields": [{ "name": "id", "type": "string" }] }],
            "traits": [
                { "name": "Draft", "linkedEntity": "Obj",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "COMPOSE", "effects": [["emit", "HTTP_ASK", {}]] }] } },
                { "name": "Transport", "linkedEntity": "Obj",
                  "listens": [{ "event": "HTTP_ASK", "triggers": "HTTP_SEND", "source": { "kind": "trait", "trait": "Draft" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "HTTP_SEND", "effects": [["persist", "create", "Note", { "id": "n1" }]] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Draft" }, { "ref": "Transport" }] }]
        }]
    }))
    .unwrap();
    let kernel = crate::support::TestKernel::client().register(program);
    kernel.program_turn().mount_traits(["Draft", "Transport"]);
    let legs: Vec<(String, Option<String>)> = kernel
        .program_turn()
        .dispatch_with_server_leg("Bucket", "Draft", None, "COMPOSE", orbital_core_base::value::Value::Null, Some("tab-a"))
        .unwrap()
        .server_legs
        .iter()
        .map(|l| (l.event.clone(), l.target_trait.clone()))
        .collect();
    assert_eq!(legs, vec![("COMPOSE".to_string(), Some("Draft".to_string()))]);
}
