// G-CROSS-1073 (EXEC-ENDPOINT-3a): a `[client]` trait that a server trait drives, on a host with no browser for it (no
// route page places it), is run by the host. Its asynchronous answer must reach it and its next emit must reach the
// server trait that listens, as the same chain does when the trait is server-run.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, TraitFrom};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use serde_json::json;

fn schema(worker_dispatch: &str, placed: bool) -> OrbitalSchema {
    let pages = if placed {
        json!([{ "name": "Home", "path": "/", "traits": [{ "ref": "Worker" }] }])
    } else {
        json!([])
    };
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Starter", "linkedEntity": "Job",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "sent" }],
                      "transitions": [{ "from": "idle", "to": "sent", "event": "GO", "effects": [["emit", "BUILD", {}]] }] },
                  "emits": [{ "event": "BUILD", "scope": "external" }] },
                { "name": "Worker", "linkedEntity": "Job", "dispatch": worker_dispatch,
                  "listens": [{ "event": "BUILD", "triggers": "PLAN", "source": { "kind": "trait", "trait": "Starter" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "planning" }, { "name": "planned" }],
                      "transitions": [
                          { "from": "idle", "to": "planning", "event": "PLAN", "effects": [["call-service", "svc", "plan", {}, { "emit": { "success": "PLANNED" } }]] },
                          { "from": "planning", "to": "planned", "event": "PLANNED", "effects": [["emit", "PROGRESS", {}]] }] },
                  "emits": [{ "event": "PROGRESS", "scope": "external" }] },
                { "name": "Listener", "linkedEntity": "Job",
                  "listens": [{ "event": "PROGRESS", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Worker" } }],
                  "stateMachine": { "states": [{ "name": "waiting", "isInitial": true }, { "name": "heard" }],
                      "transitions": [{ "from": "waiting", "to": "heard", "event": "HEARD" }] } }
            ],
            "pages": pages
        }]
    }))
    .unwrap()
}

fn states_after_chain(worker_dispatch: &str, placed: bool) -> std::collections::BTreeMap<String, String> {
    let server = EmbeddedServer::new(schema(worker_dispatch, placed), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let go = EventRequest {
        event: "GO".to_string(),
        target_trait: Some("Starter".to_string()),
        client_id: Some("tab-a".to_string()),
        ..Default::default()
    };
    let mut progress = server.start("Main", go).unwrap();
    let mut states = std::collections::BTreeMap::new();
    for _ in 0..4 {
        match progress {
            ServerProgress::Done(response) => {
                collect(&mut states, &response);
                return states;
            }
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
    panic!("the chain never settled");
}

fn collect(into: &mut std::collections::BTreeMap<String, String>, response: &EventResponse) {
    into.extend(response.states.iter().map(|(k, v)| (k.clone(), v.clone())));
}

#[test]
fn control_a_server_trait_worker_answers_and_its_next_emit_reaches_the_server_listener() {
    let states = states_after_chain("server", false);
    assert_eq!(states.get("Worker").map(String::as_str), Some("planned"), "{states:?}");
    assert_eq!(states.get("Listener").map(String::as_str), Some("heard"), "{states:?}");
}

#[test]
fn a_client_worker_no_route_places_is_run_by_the_host_and_its_async_answer_and_next_emit_arrive() {
    let states = states_after_chain("client", false);
    assert_eq!(states.get("Worker").map(String::as_str), Some("planned"), "{states:?}");
    assert_eq!(states.get("Listener").map(String::as_str), Some("heard"), "{states:?}");
}

/// A `[client]` Worker a route page places is the browser's: the host's GO answer leaves BUILD to it, and the browser's
/// own PLAN step posts its `call-service` as a leg. The host runs that leg's server work, and the answer's PLANNED
/// step and its PROGRESS emit must reach the server Listener on the host exactly as the server-run chain does.
#[test]
fn a_placed_client_worker_leg_answers_and_its_next_emit_reaches_the_server_listener() {
    let server = EmbeddedServer::new(schema("client", true), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let go = EventRequest {
        event: "GO".to_string(),
        target_trait: Some("Starter".to_string()),
        client_id: Some("tab-a".to_string()),
        ..Default::default()
    };
    let ServerProgress::Done(first) = server.start("Main", go).unwrap() else { panic!("GO asks nothing of the host") };
    assert!(first.emitted_events.iter().any(|e| e.event == "BUILD"), "the browser hears BUILD: {first:?}");
    let leg = EventRequest {
        event: "PLAN".to_string(),
        target_trait: Some("Worker".to_string()),
        source_trait: Some("Worker".to_string()),
        client_id: Some("tab-a".to_string()),
        traits: Some(vec![TraitFrom { r#trait: "Worker".to_string(), from: "idle".to_string(), event: Some("PLAN".to_string()) }]),
        ..Default::default()
    };
    let mut progress = server.start("Main", leg).unwrap();
    let mut states = std::collections::BTreeMap::new();
    for _ in 0..4 {
        match progress {
            ServerProgress::Done(response) => {
                collect(&mut states, &response);
                assert_eq!(states.get("Worker").map(String::as_str), Some("planned"), "{states:?}");
                assert_eq!(states.get("Listener").map(String::as_str), Some("heard"), "{states:?}");
                return;
            }
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| IoReply { id: p.id, answer: IoAnswer::Service(Ok(orbital_core_base::value::Value::Null)) })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
    panic!("the leg never settled");
}

/// The browser's side of the same chain (EXEC-DIST-9, EXEC-QUEUE-10, EXEC-ENDPOINT-3a): a server trait's emit reaches a
/// `[client]` Worker the browser runs, its `call-service` is posted as a leg that the host defers, and the host's later
/// answer is pushed to the browser as a dispatch it folds. The Worker's next emit must reach the server Listener, and a
/// second round must complete the same way.
mod browser {
    use super::*;
    use orbital_core_base::value::Value;
    use orbital_core_runtime::client::bridge::{HostTopology, ServerBridge};
    use crate::support::client::Client;
    use orbital_core_runtime::client::http::BridgeError;
    use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
    use orbital_core_runtime::embed::server::CompletionWire;
    use orbital_core_runtime::embed::wire::{AskerWire, CallSiteWire};
    use orbital_core_runtime::resumable::IoRequest;
    use orbital_core_runtime::HostRan;
    use std::sync::{Arc, Mutex};

    const TAB: &str = "tab-a";

    fn program() -> OrbitalSchema {
        from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Starter", "linkedEntity": "Job", "dispatch": "server",
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "sent" }],
                          "transitions": [
                              { "from": "idle", "to": "sent", "event": "GO", "effects": [["emit", "BUILD", {}]] },
                              { "from": "sent", "to": "sent", "event": "GO", "effects": [["emit", "BUILD", {}]] }] },
                      "emits": [{ "event": "BUILD", "scope": "external" }] },
                    { "name": "Worker", "linkedEntity": "Job", "dispatch": "client",
                      "listens": [{ "event": "BUILD", "triggers": "PLAN", "source": { "kind": "trait", "trait": "Starter" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "planning" }, { "name": "planned" }],
                          "transitions": [
                              { "from": "idle", "to": "planning", "event": "PLAN", "effects": [["call-service", "svc", "plan", {}, { "emit": { "success": "PLANNED" } }]] },
                              { "from": "planned", "to": "planning", "event": "PLAN", "effects": [["call-service", "svc", "plan", {}, { "emit": { "success": "PLANNED" } }]] },
                              { "from": "planning", "to": "planned", "event": "PLANNED", "effects": [["emit", "PROGRESS", {}]] }] },
                      "emits": [{ "event": "PROGRESS", "scope": "external" }] },
                    { "name": "Listener", "linkedEntity": "Job", "dispatch": "server",
                      "listens": [{ "event": "PROGRESS", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Worker" } }],
                      "stateMachine": { "states": [{ "name": "waiting", "isInitial": true }, { "name": "first" }, { "name": "second" }],
                          "transitions": [
                              { "from": "waiting", "to": "first", "event": "HEARD" },
                              { "from": "first", "to": "second", "event": "HEARD" }] } }
                ],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Starter" }, { "ref": "Worker" }] }]
            }]
        }))
        .unwrap()
    }

    /// The host behind the browser's bridge: it defers every `call-service` and remembers its site, and keeps the
    /// latest state it answered for each trait.
    struct Host {
        server: EmbeddedServer,
        deferred: Mutex<Vec<CallSiteWire>>,
        states: Mutex<std::collections::BTreeMap<String, String>>,
    }

    impl Host {
        fn run(&self, orbital: &str, mut request: EventRequest) -> Result<EventResponse, String> {
            if request.client_id.is_some() {
                request.client_id = Some(TAB.to_string());
            }
            let mut progress = self.server.start(orbital, request)?;
            let response = loop {
                match progress {
                    ServerProgress::Done(response) => break response,
                    ServerProgress::Await { flight, requests } => {
                        let replies = requests
                            .into_iter()
                            .map(|pending| IoReply {
                                id: pending.id,
                                answer: match pending.request {
                                    IoRequest::CallService { site, .. } => {
                                        let site = site.expect("the call declares its routes");
                                        self.deferred.lock().unwrap().push(CallSiteWire::from(&site));
                                        IoAnswer::ServiceDeferred
                                    }
                                    IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
                                    IoRequest::CreateRow { data, .. } | IoRequest::WriteRow { data, .. } => IoAnswer::Row(Ok(data)),
                                    other => panic!("the fixture host answers no {other:?}"),
                                },
                            })
                            .collect();
                        progress = self.server.resume(flight, replies)?;
                    }
                    ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
                }
            };
            self.states.lock().unwrap().extend(response.states.iter().map(|(k, v)| (k.clone(), v.clone())));
            Ok(response)
        }

        fn state(&self, trait_name: &str) -> Option<String> {
            self.states.lock().unwrap().get(trait_name).cloned()
        }
    }

    struct Bridge(Arc<Host>);

    impl ServerBridge for Bridge {
        fn register(&self, _schema: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
            Ok(HostTopology::HoldsCircuitState)
        }

        fn send_event_with_options(&self, _: &str, event: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
            panic!("the Rust client posts whole requests; it sent {event} without one")
        }

        fn send_request(&self, orbital: &str, request: &EventRequest) -> Result<EventResponse, BridgeError> {
            match self.0.run(orbital, request.clone()) {
                Ok(answer) => Ok(answer),
                Err(refusal) if refusal.starts_with("SESSION_ENDED") => Err(BridgeError::SessionEnded(refusal)),
                Err(refusal) => panic!("the host refused {}: {refusal}", request.event),
            }
        }
    }

    fn browser() -> (Client, Arc<Host>) {
        let server = EmbeddedServer::new(program(), crate::support::SCHEDULER).unwrap();
        server.set_stateful(true);
        let host = Arc::new(Host { server, deferred: Mutex::new(Vec::new()), states: Mutex::new(Default::default()) });
        let client = Client::new(program(), Some(Arc::new(Bridge(Arc::clone(&host))) as Arc<dyn ServerBridge>)).unwrap();
        let traits = ["Starter", "Worker", "Listener"].map(String::from);
        client.embedded().mount(traits.to_vec()).unwrap();
        let seeds: Vec<MountSeed> = traits.iter().map(|t| MountSeed { r#trait: t.clone(), event: LifecycleEvent::Init }).collect();
        client.mount(None, &seeds, Value::Null).expect("the browser mounts and the mount settles");
        (client, host)
    }

    /// The host's answer to the deferred call the browser's PLAN leg left, pushed to the browser as the live stream
    /// pushes it (`host_dispatch_item`) and folded as the browser folds it.
    fn answer_the_deferred_call(client: &Client, host: &Host) {
        let mut site = host.deferred.lock().unwrap().pop().expect("the PLAN leg left a deferred call-service");
        site.asker = Some(AskerWire { client_id: Some(TAB.to_string()), locale: None });
        let completion: CompletionWire = serde_json::from_value(json!({
            "kind": "call", "site": serde_json::to_value(&site).unwrap(), "outcome": { "ok": {} }
        }))
        .unwrap();
        let (orbital, request) = host.server.completion_request(completion).unwrap().expect("the success route fires PLANNED");
        assert_eq!((request.event.as_str(), request.target_trait.as_deref()), ("PLANNED", Some("Worker")));
        let response = host.run(&orbital, request.clone()).expect("the host runs the completion");
        let payload = request.payload.clone().unwrap_or(Value::Null);
        let ran = HostRan { orbital: Some(orbital.clone()), trait_name: "Worker", event: "PLANNED", payload: &payload, entity_id: request.entity_id.as_deref() };
        let item = host
            .server
            .kernel()
            .host_dispatch_item(&ran, response, Some(TAB))
            .expect("a browser runs Worker, so its completion is pushed to the asking tab");
        let pushed = item.dispatch.expect("a dispatch item");
        client
            .frame(&json!({
                "type": "dispatch",
                "orbitalName": pushed.orbital_name,
                "request": serde_json::to_value(&pushed.request).unwrap(),
                "response": serde_json::to_value(&pushed.response).unwrap(),
            }))
            .expect("the pushed completion folds");
    }

    fn worker(client: &Client) -> String {
        client.snapshot_trait("Worker", None).state
    }

    #[test]
    fn a_browser_run_worker_completed_by_a_pushed_async_answer_reaches_the_server_listener_twice() {
        let (client, host) = browser();

        client.dispatch("Starter", "GO", Value::Null).expect("round one starts");
        assert_eq!(worker(&client), "planning", "BUILD reached the browser's Worker and its PLAN step ran");
        assert_eq!(host.deferred.lock().unwrap().len(), 1, "the PLAN leg reached the host, which deferred its call");
        answer_the_deferred_call(&client, &host);
        assert_eq!(worker(&client), "planned", "the pushed answer completed the browser's Worker");
        assert_eq!(host.state("Listener").as_deref(), Some("first"), "its PROGRESS reached the server Listener");

        client.dispatch("Starter", "GO", Value::Null).expect("round two starts");
        assert_eq!(worker(&client), "planning", "the second BUILD reached the browser's Worker");
        assert_eq!(host.deferred.lock().unwrap().len(), 1, "the second PLAN leg reached the host");
        answer_the_deferred_call(&client, &host);
        assert_eq!(worker(&client), "planned", "the second pushed answer completed the Worker");
        assert_eq!(host.state("Listener").as_deref(), Some("second"), "the second PROGRESS reached the server Listener");
    }
}

// Ruling (4) on in-flight calls: a second click is sent when made; it never waits for the first answer.
#[test]
fn a_ported_second_click_is_posted_before_the_first_is_answered() {
    use orbital_core_runtime::client::{ClientIn, ClientOut, ClientPort, LegAnswer};
    let books: OrbitalSchema = from_json_value(&json!({
        "name": "books", "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "invoices",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice",
                "emits": [{ "event": "ADDED", "scope": "external" }],
                "stateMachine": {
                    "states": [{ "name": "browsing", "isInitial": true }],
                    "transitions": [
                        { "from": "browsing", "to": "browsing", "event": "INIT", "effects": [] },
                        { "from": "browsing", "to": "browsing", "event": "ADDED", "effects": [] },
                        { "from": "browsing", "to": "browsing", "event": "ADD", "effects": [["persist", "create", "Invoice", {}, { "emit": { "success": "ADDED" } }]] }] } }]
        }]
    }))
    .unwrap();
    let add = || ClientIn::Dispatch { trait_name: "InvoiceList".into(), entity_id: None, event: "ADD".into(), payload: None };
    let port = ClientPort::new(books, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(add());
    port.post(add());
    port.run(0);
    let posts = std::iter::from_fn(|| port.take()).filter(|out| matches!(out, ClientOut::Post { .. })).count();
    assert_eq!(posts, 2, "the second click waited for the first answer");
}
