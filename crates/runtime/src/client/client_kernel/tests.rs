use orbital_core_base::json_value::{from_json_str, from_json_value};
use crate::effects::response::PageSight;
use super::*;
use crate::support::client::{Client, Settled};
use crate::entity_source::EntitySource;
use crate::kernel::hop::HopKind;
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::ValueMap;
use std::collections::HashMap;
use {
    crate::effects::response::EventResponse,
    orbital_core_base::bus_event::{BusEventSource, EmittedEvent},
};

fn persisted_awaited_with_watcher_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [
                { "name": "id", "type": "string" },
                { "name": "title", "type": "string" }
            ] },
            "traits": [
                {
                    "name": "Persistor",
                    "linkedEntity": "Note",
                    "stateMachine": {
                        "states": [
                            { "name": "idle", "isInitial": true },
                            { "name": "created" }
                        ],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            {
                                "from": "idle", "to": "created", "event": "CREATE",
                                "effects": [
                                    ["set", "@entity.title", "Hello"],
                                    ["persist", "create", "Note", {}],
                                    ["emit", "CREATED", {}]
                                ]
                            }
                        ]
                    }
                },
                {
                    "name": "Watcher",
                    "listens": [{
                        "event": "CREATED", "triggers": "WATCH",
                        "source": { "kind": "trait", "trait": "Persistor" }
                    }],
                    "stateMachine": {
                        "states": [
                            { "name": "idle", "isInitial": true },
                            { "name": "watched" },
                            { "name": "watched-twice" }
                        ],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "INIT" },
                            { "from": "idle", "to": "watched", "event": "WATCH" },
                            { "from": "watched", "to": "watched-twice", "event": "WATCH" }
                        ]
                    }
                }
            ]
        }]
    })))
    .unwrap()
}

/// `LocalToggle` is a `[client]` trait whose `CREATE` step persists, so it owes the host that one step.
fn hybrid_with_stray_persist_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "LocalToggle",
                "linkedEntity": "Note",
                "dispatch": "client",
                "stateMachine": {
                    "states": [
                        { "name": "idle", "isInitial": true },
                        { "name": "created" }
                    ],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        {
                            "from": "idle", "to": "created", "event": "CREATE",
                            "effects": [["persist", "create", "Note", {}]]
                        }
                    ]
                }
            }]
        }]
    })))
    .unwrap()
}

/// Records every call and panics — proves a code path that must never touch the
/// bridge really doesn't.
struct PanicBridge;
impl ServerBridge for PanicBridge {
    fn send_event_with_options(
        &self,
        _orbital: &str,
        _event: &str,
        _entity_id: Option<&str>,
        _trait_name: Option<&str>,
        _payload: Value,
    ) -> Result<EventResponse, BridgeError> {
        panic!("PanicBridge::send_event_with_options must never be called");
    }
    fn send_request(
        &self,
        _orbital: &str,
        _request: &crate::effects::response::EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        panic!("PanicBridge::send_request must never be called");
    }
}

/// Scripted responses, one per call, returned in order.
struct ScriptedBridge {
    responses: Mutex<Vec<Result<EventResponse, String>>>,
    calls: Mutex<Vec<crate::effects::response::EventRequest>>,
}
impl ScriptedBridge {
    fn new(responses: Vec<Result<EventResponse, String>>) -> Self {
        Self {
            responses: Mutex::new(responses),
            calls: Mutex::new(Vec::new()),
        }
    }
}
impl ServerBridge for ScriptedBridge {
    fn send_event_with_options(
        &self,
        _orbital: &str,
        _event: &str,
        _entity_id: Option<&str>,
        _trait_name: Option<&str>,
        _payload: Value,
    ) -> Result<EventResponse, BridgeError> {
        panic!("ScriptedBridge only answers send_request in these tests");
    }
    fn send_request(
        &self,
        _orbital: &str,
        request: &crate::effects::response::EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        self.calls.lock().push(request.clone());
        match self.responses.lock().remove(0) {
            Ok(r) => Ok(r),
            Err(e) => Err(BridgeError::Network(e)),
        }
    }
}

fn settled_effect_results(
    server: EventResponse,
) -> Option<Vec<crate::effects::response::ServerEffectResult>> {
    let bridge: Arc<dyn ServerBridge> = Arc::new(ScriptedBridge::new(vec![Ok(server)]));
    let kernel = Client::new(persisted_awaited_with_watcher_schema(), Some(bridge)).unwrap();
    whole(kernel.dispatch("Persistor", "CREATE", Value::Null).unwrap()).effect_results
}

#[test]
fn a_server_denied_persist_reaches_the_settled_response() {
    let denied = crate::effects::response::ServerEffectResult {
        effect: crate::effects::response::ServerEffectKind::Persist,
        action: Some("create".into()),
        entity_type: Some("Note".into()),
        name: None,
        data: None,
        success: false,
        denied: Some(true),
        error: Some("access denied".into()),
        code: None,
        target: None,
        routed: None,
        persist_before: false,
    };
    let results = settled_effect_results(EventResponse {
        success: true,
        effect_results: Some(vec![denied.clone()]),
        ..Default::default()
    })
    .expect("the server's verdict is carried");
    assert!(results.contains(&denied));
}

#[test]
fn control_a_server_answer_with_no_outcomes_adds_no_server_results() {
    let results = settled_effect_results(EventResponse {
        success: true,
        ..Default::default()
    });
    assert!(results.iter().flatten().all(|r| r.denied.is_none()));
}

/// `Remote` declares nothing (a server trait); `Local` is `[client]`. Both set `note` on `PING`.
fn frames_only_schema() -> OrbitalSchema {
    let ping = |name: &str, dispatch: Option<&str>| {
        let mut declared = serde_json::json!({
            "name": name,
            "linkedEntity": "Note",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "pinged" }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT" },
                    { "from": "idle", "to": "pinged", "event": "PING", "effects": [["set", "@entity.title", "ping"]] }
                ]
            }
        });
        if let Some(dispatch) = dispatch {
            declared["dispatch"] = serde_json::json!(dispatch);
        }
        declared
    };
    from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "title", "type": "string" }
            ] },
            "traits": [ping("Remote", None), ping("Local", Some("client"))]
        }]
    }))
    .unwrap()
}

fn host_frames(frame: &str, title: &str) -> EventResponse {
    EventResponse {
        success: true,
        frames: Some(crate::effects::FrameDelta::absolute([(
            frame.to_string(),
            from_json_value::<ValueMap>(&serde_json::json!({ "id": "n1", "title": title })).unwrap(),
        )])),
        ..Default::default()
    }
}

/// A host run queued on the program's mailbox, and the flag it raises when it runs.
fn queued_program_work(kernel: &ClientKernel) -> Arc<std::sync::atomic::AtomicBool> {
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raise = Arc::clone(&ran);
    kernel.embedded().kernel().post_host_run(None, false, Box::new(move |_| raise.store(true, std::sync::atomic::Ordering::SeqCst)));
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "queued, not yet run");
    ran
}

#[test]
fn a_server_answer_folds_as_a_message_of_the_program() {
    let kernel = Client::new(frames_only_schema(), None).unwrap();
    let ran = queued_program_work(&kernel);
    kernel.embedded().apply_server_response(&host_frames("Remote", "from the host"), &Default::default()).unwrap();
    assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "the answer's fold waited its turn behind the queued work");
    let ran = queued_program_work(&kernel);
    kernel
        .embedded()
        .apply_peer_emit(EmittedEvent { external: None, event: "PING".into(), payload: None, source: None })
        .unwrap();
    assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "the emit's fold waited its turn behind the queued work");
}

#[test]
fn control_a_folded_server_answer_holds_the_hosts_row_and_posts_nothing() {
    let kernel = Client::new(frames_only_schema(), None).unwrap();
    let mut answer = host_frames("Remote", "from the host");
    answer.emitted_events = vec![EmittedEvent { external: None, event: "PING".into(), payload: None, source: None }];
    let applied = kernel.embedded().apply_server_response(&answer, &Default::default()).unwrap();
    assert!(applied.applied.is_empty() && applied.server_legs.is_empty());
    let held = serde_json::to_value(kernel.snapshot_trait("Remote", None).entity).unwrap();
    assert_eq!(held["title"], serde_json::json!("from the host"), "{held}");
}

struct RecordingBridge {
    posts: Mutex<Vec<(String, String)>>,
}
impl RecordingBridge {
    fn new() -> Self {
        Self {
            posts: Mutex::new(Vec::new()),
        }
    }
}
impl ServerBridge for RecordingBridge {
    fn send_event_with_options(
        &self,
        _orbital: &str,
        _event: &str,
        _entity_id: Option<&str>,
        _trait_name: Option<&str>,
        _payload: Value,
    ) -> Result<EventResponse, BridgeError> {
        panic!("only send_request is used");
    }
    fn send_request(
        &self,
        orbital: &str,
        request: &crate::effects::response::EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        self.posts
            .lock()
            .push((orbital.to_string(), request.event.clone()));
        Ok(EventResponse {
            success: true,
            ..Default::default()
        })
    }
}

fn ticker_trait(ticks: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "name": "Ticker", "dispatch": "client",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "active" }],
            "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT" },
                { "from": "idle", "to": "active", "event": "GO" }
            ]
        },
        "ticks": ticks
    })
}

fn listener_trait() -> serde_json::Value {
    serde_json::json!({
        "name": "Listener", "dispatch": "client",
        "listens": [{ "event": "BEAT", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Ticker" } }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
            "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD" }]
        }
    })
}

fn persistor_trait() -> serde_json::Value {
    serde_json::json!({
        "name": "Persistor", "linkedEntity": "Task",
        "listens": [{ "event": "BEAT", "triggers": "DO_CREATE", "source": { "kind": "orbital", "orbital": "Alpha", "trait": "Ticker" } }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "DO_CREATE",
                "effects": [["persist", "create", "Task", {}]] }]
        }
    })
}

fn orbital(name: &str, entity: &str, traits: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "entity": { "name": entity, "fields": [{ "name": "id", "type": "string" }] },
        "traits": traits
    })
}

fn schema_of(orbitals: Vec<serde_json::Value>) -> OrbitalSchema {
    from_json_value(&(serde_json::json!({ "name": "App", "typeContractVersion": 1, "orbitals": orbitals })))
    .unwrap()
}

const BEAT_TICK: &str =
    r#"[{ "name": "beat", "interval": 1000, "effects": [["emit", "BEAT", {}]] }]"#;
const QUIET_TICK: &str = r#"[{ "name": "beat", "interval": 1000, "effects": [["log", "tick"]] }]"#;

fn ticks(raw: &str) -> serde_json::Value {
    from_json_str(raw).unwrap()
}

fn fan_out_kernel(tick: &str) -> Client {
    let schema = schema_of(vec![orbital(
        "Main",
        "Note",
        vec![ticker_trait(ticks(tick)), listener_trait()],
    )]);
    let kernel = Client::new(schema, None).unwrap();
    kernel.embedded().mount(vec!["Ticker".into(), "Listener".into()]).unwrap();
    kernel
        .dispatch("Ticker", "INIT", Value::Null)
        .unwrap();
    kernel
}

fn two_orbital_kernel(
    listener_orbital_is_ticker_orbital: bool,
    bridge: Arc<RecordingBridge>,
) -> Client {
    let schema = if listener_orbital_is_ticker_orbital {
        schema_of(vec![
            orbital(
                "Alpha",
                "Task",
                vec![ticker_trait(ticks(BEAT_TICK)), persistor_trait()],
            ),
            orbital("Beta", "Other", vec![listener_trait_named("Bystander")]),
        ])
    } else {
        schema_of(vec![
            orbital("Alpha", "Note", vec![ticker_trait(ticks(BEAT_TICK))]),
            orbital("Beta", "Task", vec![persistor_trait()]),
        ])
    };
    let kernel = Client::new(schema, Some(bridge as Arc<dyn ServerBridge>)).unwrap();
    kernel.embedded().mount(vec!["Ticker".into()]).unwrap();
    kernel
        .dispatch("Ticker", "INIT", Value::Null)
        .unwrap();
    kernel
}

fn listener_trait_named(name: &str) -> serde_json::Value {
    let mut t = listener_trait();
    t["name"] = serde_json::Value::String(name.to_string());
    t
}

fn applies_to_kernel(applies_to: serde_json::Value) -> Client {
    let mut tick =
        serde_json::json!({ "name": "beat", "interval": 1000, "effects": [["emit", "BEAT", {}]] });
    if !applies_to.is_null() {
        tick["appliesTo"] = applies_to;
    }
    let schema = schema_of(vec![orbital(
        "Main",
        "Note",
        vec![ticker_trait(serde_json::json!([tick])), listener_trait()],
    )]);
    let kernel = Client::new(schema, None).unwrap();
    kernel.embedded().mount(vec!["Ticker".into(), "Listener".into()]).unwrap();
    kernel
        .dispatch("Ticker", "INIT", Value::Null)
        .unwrap();
    kernel
}

fn mount_schema() -> OrbitalSchema {
    let loading = |label: &str| serde_json::json!(["render-ui", "main", { "type": "skeleton", "variant": "text", "content": label }]);
    from_json_value(&(serde_json::json!({
        "name": "MountApp",
        "typeContractVersion": 1, "orbitals": [{
            "name": "PageOrbital",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "List", "linkedEntity": "Item", "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": [["fetch", "Item", { "emit": { "success": "LOADED" } }], loading("list")] },
                        { "from": "loading", "to": "ready", "event": "LOADED" }
                    ] } },
                { "name": "Stats", "linkedEntity": "Item", "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "LOAD", "effects": [["fetch", "Item", {}], loading("stats")] }
                    ] } },
                { "name": "Title", "dispatch": "client", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [loading("title")] }
                    ] } }
            ]
        }]
    })))
    .unwrap()
}

/// The in-process server ([`crate::client::bridge::KernelBridge`]) behind a request recorder.
struct RecordingServer {
    server: crate::client::bridge::KernelBridge,
    sent: Mutex<Vec<crate::effects::response::EventRequest>>,
    fail: bool,
}
impl ServerBridge for RecordingServer {
    fn send_event_with_options(
        &self,
        _orbital: &str,
        _event: &str,
        _entity_id: Option<&str>,
        _trait_name: Option<&str>,
        _payload: Value,
    ) -> Result<EventResponse, BridgeError> {
        panic!("RecordingServer only answers send_request");
    }
    fn send_request(
        &self,
        orbital: &str,
        request: &crate::effects::response::EventRequest,
    ) -> Result<EventResponse, BridgeError> {
        self.sent.lock().push(request.clone());
        if self.fail {
            return Err(BridgeError::Network("network down".into()));
        }
        self.server.send_request(orbital, request)
    }
}

fn mount_kernel(fail: bool) -> (Client, Arc<RecordingServer>) {
    let server = Arc::new(RecordingServer {
        server: crate::client::bridge::KernelBridge::new(mount_schema(), crate::support::SCHEDULER).unwrap(),
        sent: Mutex::new(Vec::new()),
        fail,
    });
    let kernel = Client::new(
        mount_schema(),
        Some(Arc::clone(&server) as Arc<dyn ServerBridge>),
    )
    .unwrap();
    (kernel, server)
}

fn seed(t: &str, e: &str) -> crate::effects::response::MountSeed {
    crate::effects::response::MountSeed {
        r#trait: t.to_string(),
        event: crate::effects::response::LifecycleEvent::parse(e).expect("a lifecycle event"),
    }
}

fn books_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "books", "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "invoices",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice",
                "emits": [{ "event": "ADDED", "scope": "external" }],
                "stateMachine": {
                    "states": [{ "name": "browsing", "isInitial": true }, { "name": "loading" }],
                    "transitions": [
                        { "from": "browsing", "to": "browsing", "event": "ADD", "effects": [["persist", "create", "Invoice", {}, { "emit": { "success": "ADDED" } }]] },
                        { "from": "browsing", "to": "loading", "event": "ADDED", "effects": [["fetch", "Invoice", {}]] }] } }]
        }]
    })))
    .unwrap()
}

fn added_answer() -> EventResponse {
    EventResponse {
        success: true,
        transitioned: true,
        emitted_events: vec![EmittedEvent { external: None,
            event: "ADDED".to_string(),
            payload: None,
            source: Some(BusEventSource {
                r#trait: Some("InvoiceList".to_string()),
                ..Default::default()
            }),
        }],
        ..Default::default()
    }
}

/// The listen-source shape the web shell dispatches (`listen-source-routing.test.ts`, "RouteCatalog.CREATE ->
/// RouteCreate"): the emitter declares no arm for the event, a listener names it as its source. The hops below
/// are the delivery both hosts must answer with, hop for hop.
fn listen_source_kernel() -> Client {
    let catalog = serde_json::json!({
        "name": "RouteCatalog", "dispatch": "client",
        "stateMachine": { "states": [{ "name": "browsing", "isInitial": true }], "transitions": [] }
    });
    let create = serde_json::json!({
        "name": "RouteCreate", "dispatch": "client",
        "listens": [{ "event": "CREATE", "triggers": "CREATE", "source": { "kind": "trait", "trait": "RouteCatalog" } }],
        "stateMachine": {
            "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
            "transitions": [{ "from": "closed", "to": "open", "event": "CREATE" }]
        }
    });
    Client::new(
        schema_of(vec![orbital(
            "RouteOrbital",
            "Route",
            vec![catalog, create],
        )]),
        None,
    )
    .unwrap()
}

fn delivered_states(response: &EventResponse) -> Vec<(String, String)> {
    let mut states: Vec<(String, String)> = response
        .states
        .iter()
        .map(|(t, s)| (t.clone(), s.clone()))
        .collect();
    states.sort();
    states
}

#[test]
fn a_listen_source_dispatch_delivers_the_listener_with_the_states_the_web_shell_gets() {
    let kernel = listen_source_kernel();
    let response = whole(kernel.dispatch("RouteCatalog", "CREATE", Value::Null).unwrap());
    assert!(response.transitioned);
    assert_eq!(
        delivered_states(&response),
        vec![
            ("RouteCatalog".to_string(), "browsing".to_string()),
            ("RouteCreate".to_string(), "open".to_string())
        ]
    );
}

#[test]
fn control_an_event_nobody_listens_to_delivers_nothing() {
    let kernel = listen_source_kernel();
    let response = whole(kernel.dispatch("RouteCatalog", "UNRELATED", Value::Null).unwrap());
    assert!(!response.transitioned);
    assert!(delivered_states(&response)
        .iter()
        .all(|(t, s)| t != "RouteCreate" || s == "closed"));
}

/// `Link` (`[client]`) INIT emits LINKED; `Home` (`[client]`) hears it and emits WANT; `Data` (server) hears WANT (or,
/// with `direct`, LINKED itself) and fetches. One route page places the three.
fn browser_chain_kernel(direct: bool) -> (Client, Arc<RecordingBridge>) {
    let (data_source, data_event) = if direct { ("Link", "LINKED") } else { ("Home", "WANT") };
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "linked",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Links",
            "entity": { "name": "Person", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "people",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Link", "dispatch": "client",
                  "emits": [{ "event": "LINKED", "scope": "external" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["emit", "LINKED", {}]] }] } },
                { "name": "Home", "dispatch": "client",
                  "emits": [{ "event": "WANT", "scope": "external" }],
                  "listens": [{ "event": "LINKED", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Link" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["emit", "WANT", {}]] }] } },
                { "name": "Data", "linkedEntity": "Person",
                  "listens": [{ "event": data_event, "triggers": "LOAD", "source": { "kind": "trait", "trait": data_source } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Person", {}]] }] } }
            ],
            "pages": [{ "name": "Linked", "path": "/:id", "traits": [{ "ref": "Link" }, { "ref": "Home" }, { "ref": "Data" }] }]
        }]
    })))
    .unwrap();
    let bridge = Arc::new(RecordingBridge::new());
    let kernel = Client::new(schema, Some(Arc::clone(&bridge) as Arc<dyn ServerBridge>)).unwrap();
    (kernel, bridge)
}

/// G-ORBITAL-CORE-146 + EXEC-SEED-7: the native client kernel delivers a route's `$MOUNT` to its `[client]` route
/// listeners before the seeds, and posts the server work their cascade reaches before the mount leg.
fn mount_announce_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "Trail",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Docs",
            "entity": { "name": "Person", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "people", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Nav", "dispatch": "client", "linkedEntity": "Trail",
                  "listens": [{ "event": "$MOUNT", "triggers": "SEEN" }],
                  "emits": [{ "event": "WANT", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "seen", "to": "seen", "event": "INIT" },
                        { "from": "idle", "to": "seen", "event": "SEEN", "guard": ["=", "@payload.crumb", "Seven"], "effects": [["emit", "WANT", {}]] }] } },
                { "name": "Data", "linkedEntity": "Person",
                  "listens": [{ "event": "WANT", "triggers": "LOAD", "source": { "kind": "trait", "trait": "Nav" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Person", {}]] },
                        { "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Person", {}]] }] } }
            ],
            "pages": [{ "name": "Doc", "path": "/docs/:id", "traits": [{ "ref": "Nav" }, { "ref": "Data" }] }]
        }, {
            "name": "Trails",
            "entity": { "name": "Trail", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": []
        }]
    })))
    .unwrap()
}

fn mount_seeds() -> Vec<crate::effects::response::MountSeed> {
    ["Nav", "Data"]
        .into_iter()
        .map(|t| crate::effects::response::MountSeed { r#trait: t.to_string(), event: crate::effects::response::LifecycleEvent::Init })
        .collect()
}

/// G-ORBITAL-SHELL-RUST-068: `Library` (`[client]`) INIT emits READ; `LibraryRows` (server) hears it, fetches and answers
/// ROWS, which moves `Library` to ready. With `emits_read` false, `Library` INIT emits nothing.
fn library_kernel(emits_read: bool) -> (Client, Arc<RecordingServer>, OrbitalSchema) {
    let init_effects = if emits_read { serde_json::json!([["emit", "READ", {}]]) } else { serde_json::json!([]) };
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "library", "typeContractVersion": 1, "orbitals": [{
            "name": "LibraryPage",
            "entity": { "name": "Playlist", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "playlists",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Library", "dispatch": "client",
                  "emits": [{ "event": "READ", "scope": "external" }],
                  "listens": [{ "event": "ROWS", "triggers": "LOADED", "source": { "kind": "trait", "trait": "LibraryRows" } }],
                  "stateMachine": { "states": [{ "name": "waiting", "isInitial": true }, { "name": "ready" }],
                    "transitions": [
                        { "from": "waiting", "to": "waiting", "event": "INIT", "effects": init_effects },
                        { "from": "waiting", "to": "ready", "event": "LOADED" }] } },
                { "name": "LibraryRows", "linkedEntity": "Playlist",
                  "emits": [{ "event": "ROWS", "scope": "external" }],
                  "listens": [{ "event": "READ", "triggers": "READ", "source": { "kind": "trait", "trait": "Library" } }],
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [
                        { "from": "ready", "to": "ready", "event": "INIT" },
                        { "from": "ready", "to": "ready", "event": "READ", "effects": [["fetch", "Playlist", { "emit": { "success": "GOT" } }]] },
                        { "from": "ready", "to": "ready", "event": "GOT", "effects": [["emit", "ROWS", { "data": "@payload.data" }]] }] } }
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Library" }, { "ref": "LibraryRows" }] }]
        }]
    })))
    .unwrap();
    let server = Arc::new(RecordingServer {
        server: crate::client::bridge::KernelBridge::new(schema.clone(), crate::support::SCHEDULER).unwrap(),
        sent: Mutex::new(Vec::new()),
        fail: false,
    });
    let kernel = Client::new(schema.clone(), Some(Arc::clone(&server) as Arc<dyn ServerBridge>)).unwrap();
    (kernel, server, schema)
}

fn library_seeds() -> Vec<crate::effects::response::MountSeed> {
    vec![seed("Library", "INIT"), seed("LibraryRows", "INIT")]
}

/// The in-process server behind a bridge that ends the client's session once: the first request that is not a mount,
/// after `end_after` requests, is refused `SESSION_ENDED` (EXEC-DIST-19), as `orb serve` answers 409 once a session's streams
/// dropped. A mount is always admitted, since it revives the session.
struct EndingServer {
    server: crate::client::bridge::KernelBridge,
    sent: Mutex<Vec<crate::effects::response::EventRequest>>,
    end_after: Option<usize>,
}
impl ServerBridge for EndingServer {
    fn send_event_with_options(&self, _: &str, _: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
        panic!("EndingServer only answers send_request");
    }
    fn send_request(&self, orbital: &str, request: &crate::effects::response::EventRequest) -> Result<EventResponse, BridgeError> {
        let mut sent = self.sent.lock();
        let ended = self.end_after == Some(sent.len()) && request.mount.is_none();
        sent.push(request.clone());
        drop(sent);
        if ended {
            return Err(BridgeError::SessionEnded("the client session ended: mount again with the frames the client holds".into()));
        }
        self.server.send_request(orbital, request)
    }
}

fn ending_kernel(end_after: Option<usize>) -> (Client, Arc<EndingServer>) {
    let server = Arc::new(EndingServer {
        server: crate::client::bridge::KernelBridge::new(mount_schema(), crate::support::SCHEDULER).unwrap(),
        sent: Mutex::new(Vec::new()),
        end_after,
    });
    let kernel = Client::new(mount_schema(), Some(Arc::clone(&server) as Arc<dyn ServerBridge>)).unwrap();
    kernel.mount(None, &[seed("List", "INIT"), seed("Stats", "LOAD")], Value::Null).unwrap();
    (kernel, server)
}

fn posted(server: &EndingServer) -> Vec<String> {
    server
        .sent
        .lock()
        .iter()
        .map(|r| match &r.mount {
            Some(seeds) => format!("mount {}", seeds.iter().map(|s| s.r#trait.as_str()).collect::<Vec<_>>().join(",")),
            None => r.event.clone(),
        })
        .collect()
}

/// A host that sets a client's session up only on a mount (G-CROSS-706): a request but a mount before one is refused
/// `SESSION_ENDED`; with `always`, every request but a mount is, as a host whose session never takes.
struct AdmittingServer {
    server: crate::client::bridge::KernelBridge,
    sent: Mutex<Vec<crate::effects::response::EventRequest>>,
    set_up: Mutex<bool>,
    always: bool,
}
impl ServerBridge for AdmittingServer {
    fn send_event_with_options(&self, _: &str, _: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
        panic!("AdmittingServer only answers send_request");
    }
    fn send_request(&self, orbital: &str, request: &crate::effects::response::EventRequest) -> Result<EventResponse, BridgeError> {
        self.sent.lock().push(request.clone());
        if crate::kernel::RuntimeKernel::request_mounts(request) {
            *self.set_up.lock() = true;
        } else if self.always || !*self.set_up.lock() {
            return Err(BridgeError::SessionEnded("session never set up: mount first".into()));
        }
        self.server.send_request(orbital, request)
    }
}

/// `Saver`'s `SAVE` (no lifecycle event) fetches a server-held row, so it posts a leg; `/` is its page.
fn saving_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "SaveApp", "typeContractVersion": 1, "orbitals": [{
            "name": "PageOrbital",
            "entity": { "name": "Item", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Saver", "linkedEntity": "Item", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT" },
                    { "from": "idle", "to": "idle", "event": "SAVE", "effects": [["fetch", "Item", {}]] }
                ] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Saver" }] }]
        }]
    }))
    .unwrap()
}

fn admitting_kernel(always: bool) -> (Client, Arc<AdmittingServer>) {
    let server = Arc::new(AdmittingServer {
        server: crate::client::bridge::KernelBridge::new(saving_schema(), crate::support::SCHEDULER).unwrap(),
        sent: Mutex::new(Vec::new()),
        set_up: Mutex::new(false),
        always,
    });
    let kernel = Client::new(saving_schema(), Some(Arc::clone(&server) as Arc<dyn ServerBridge>)).unwrap();
    (kernel, server)
}

fn admitted_posts(server: &AdmittingServer) -> Vec<String> {
    server
        .sent
        .lock()
        .iter()
        .map(|r| match (&r.mount, &r.route) {
            (Some(seeds), route) => format!("{} mount [{}] {}", r.event, seeds.iter().map(|s| s.r#trait.as_str()).collect::<Vec<_>>().join(","), route.as_deref().unwrap_or("-")),
            (None, _) => r.event.clone(),
        })
        .collect()
}

/// A bridge that counts the live streams it opens and how many are still held.
struct FeedCounter {
    opened: Arc<std::sync::atomic::AtomicUsize>,
    live: Arc<std::sync::atomic::AtomicUsize>,
}
struct CountedFeed(Arc<std::sync::atomic::AtomicUsize>);
impl crate::client::http::HostFeed for CountedFeed {
    fn drain(&self) -> Vec<crate::client::http::FeedEvent> {
        Vec::new()
    }
}
impl Drop for CountedFeed {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
impl ServerBridge for FeedCounter {
    fn send_event_with_options(&self, _: &str, _: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
        Ok(EventResponse::success(""))
    }
    fn send_request(&self, _: &str, _: &crate::effects::response::EventRequest) -> Result<EventResponse, BridgeError> {
        Ok(EventResponse::success(""))
    }
    fn open_feed(&self, _: &str, _: Option<&str>) -> Option<Box<dyn crate::client::http::HostFeed>> {
        self.opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some(Box::new(CountedFeed(Arc::clone(&self.live))))
    }
}

/// G-ORBITAL-SHELL-RUST-070: every page mount asks for the live stream, and the client keeps the one it opened (the web
/// opens one per client): replacing it dropped the session's only stream, so the host freed the session (EXEC-DIST-9).
#[test]
fn a_second_page_mount_keeps_the_live_stream_it_opened() {
    let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let bridge = Arc::new(FeedCounter { opened: Arc::clone(&opened), live: Arc::clone(&live) });
    let driver = PortDriver::new(mount_schema(), "c1", Some(bridge as Arc<dyn ServerBridge>), None, crate::support::SCHEDULER).unwrap();
    driver.post(ClientIn::Views { frames: true, feed: true });
    driver.run_blocking(0);
    assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 1, "one stream per client");
    driver.post(ClientIn::Views { frames: true, feed: true });
    driver.run_blocking(0);
    assert_eq!(opened.load(std::sync::atomic::Ordering::SeqCst), 1, "a second ask opens no second stream");
    assert_eq!(live.load(std::sync::atomic::Ordering::SeqCst), 1, "the stream stays held");
}

#[test]
fn control_a_driver_with_no_bridge_opens_no_stream() {
    let driver = PortDriver::new(mount_schema(), "c1", None, None, crate::support::SCHEDULER).unwrap();
    assert!(!driver.feeds());
    driver.post(ClientIn::Views { frames: true, feed: true });
    driver.run_blocking(0);
}

/// G-ORBITAL-SHELL-RUST-071: `Reader` (`[client]`) asks `Vault` (server) for a part with LOAD; the vault's read finishes
/// on the host and reaches this client on its live stream as a dispatch of READ that emitted PART. `Reader` hears PART as
/// GOT and asks for the next part until `parts` arrived.
fn vault_chain_kernel() -> (Client, Arc<RecordingServer>) {
    let schema: OrbitalSchema = from_json_value(&(serde_json::json!({
        "name": "vault", "typeContractVersion": 1, "orbitals": [{
            "name": "LivePage",
            "entity": { "name": "Track", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "tracks",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Reader", "dispatch": "client",
                  "emits": [{ "event": "LOAD", "scope": "external", "payloadSchema": [{ "name": "offset", "type": "number", "required": true }] }],
                  "listens": [{ "event": "PART", "triggers": "GOT", "source": { "kind": "trait", "trait": "Vault" } }],
                  "stateMachine": { "states": [{ "name": "loading", "isInitial": true }, { "name": "loaded" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": [["emit", "LOAD", { "offset": 0 }]] },
                        { "from": "loading", "to": "loading", "event": "GOT", "guard": ["<", "@payload.offset", 2], "effects": [["emit", "LOAD", { "offset": ["+", "@payload.offset", 1] }]] },
                        { "from": "loading", "to": "loaded", "event": "GOT", "guard": [">=", "@payload.offset", 2] }] } },
                { "name": "Vault", "linkedEntity": "Track",
                  "emits": [{ "event": "PART", "scope": "external", "payloadSchema": [{ "name": "offset", "type": "number", "required": true }] }],
                  "listens": [{ "event": "LOAD", "triggers": "LOAD", "source": { "kind": "trait", "trait": "Reader" } }],
                  "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [
                        { "from": "ready", "to": "ready", "event": "INIT" },
                        { "from": "ready", "to": "ready", "event": "LOAD", "effects": [["fetch", "Track", {}]] },
                        { "from": "ready", "to": "ready", "event": "READ", "effects": [["emit", "PART", { "offset": "@payload.offset" }]] }] } }
            ],
            "pages": [{ "name": "Live", "path": "/live", "traits": [{ "ref": "Reader" }, { "ref": "Vault" }] }]
        }]
    })))
    .unwrap();
    let server = Arc::new(RecordingServer {
        server: crate::client::bridge::KernelBridge::new(schema.clone(), crate::support::SCHEDULER).unwrap(),
        sent: Mutex::new(Vec::new()),
        fail: false,
    });
    let kernel = Client::new(schema, Some(Arc::clone(&server) as Arc<dyn ServerBridge>)).unwrap();
    kernel.embedded().remount(["Reader", "Vault"].map(String::from).to_vec()).unwrap();
    kernel.mount(Some("/live"), &[seed("Reader", "INIT"), seed("Vault", "INIT")], Value::Null).unwrap();
    (kernel, server)
}

fn pushed_part(offset: f64) -> crate::client::http::PushedDispatch {
    let payload: Value = from_json_value(&serde_json::json!({ "offset": offset })).unwrap();
    crate::client::http::PushedDispatch {
        orbital_name: "LivePage".into(),
        request: crate::effects::response::EventRequest {
            event: "READ".into(),
            target_trait: Some("Vault".into()),
            payload: Some(payload.clone()),
            ..Default::default()
        },
        response: EventResponse {
            success: true,
            emitted_events: vec![EmittedEvent { external: None,
                event: "PART".into(),
                payload: Some(payload),
                source: Some(BusEventSource { orbital: Some("LivePage".into()), r#trait: Some("Vault".into()), dispatched: Some(true), ..Default::default() }),
            }],
            ..Default::default()
        },
    }
}

fn loads_posted(server: &RecordingServer) -> Vec<String> {
    server
        .sent
        .lock()
        .iter()
        .filter(|r| r.event == "LOAD" && r.mount.is_none())
        .map(|r| format!("{:?}", r.payload.as_ref().and_then(|p| p.as_object()).and_then(|o| o.get("offset")).cloned()))
        .collect()
}

fn remount_payload(payload: Value) -> Option<serde_json::Value> {
    let server = Arc::new(EndingServer {
        server: crate::client::bridge::KernelBridge::new(mount_schema(), crate::support::SCHEDULER).unwrap(),
        sent: Mutex::new(Vec::new()),
        end_after: Some(1),
    });
    let kernel = Client::new(mount_schema(), Some(Arc::clone(&server) as Arc<dyn ServerBridge>)).unwrap();
    kernel.mount(None, &[seed("List", "INIT"), seed("Stats", "LOAD")], payload).unwrap();
    kernel.dispatch("Stats", "LOAD", Value::Null).unwrap();
    let sent = server.sent.lock();
    let mounts: Vec<&crate::effects::response::EventRequest> = sent.iter().filter(|r| r.mount.is_some()).collect();
    assert_eq!(mounts.len(), 2, "the mount, then the one that revives the session: {sent:?}");
    mounts[1].payload.as_ref().map(|p| serde_json::to_value(p).unwrap())
}

/// A mount that revives an ended session sends no payload when the page was mounted with none, as the web's `remount`.
#[test]
fn a_remount_of_a_page_mounted_without_a_payload_sends_none() {
    assert_eq!(remount_payload(Value::Null), None);
}

#[test]
fn control_a_remount_carries_the_payload_the_page_was_mounted_with() {
    let payload: Value = from_json_value(&serde_json::json!({ "page": 2.0 })).unwrap();
    assert_eq!(remount_payload(payload), Some(serde_json::json!({ "page": 2.0 })));
}

/// A host of a declared topology that answers each request with `answer` and records it.
struct TopologyHost {
    topology: HostTopology,
    /// The program names the client told the host when it asked for its topology.
    registered: Mutex<Vec<String>>,
    sent: Mutex<Vec<crate::effects::response::EventRequest>>,
    answer: fn(&crate::effects::response::EventRequest) -> EventResponse,
}
impl ServerBridge for TopologyHost {
    fn register(&self, schema: &OrbitalSchema) -> Result<HostTopology, BridgeError> {
        self.registered.lock().push(schema.name.clone());
        Ok(self.topology)
    }
    fn send_event_with_options(&self, _: &str, _: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
        panic!("TopologyHost only answers send_request");
    }
    fn send_request(&self, _orbital: &str, request: &crate::effects::response::EventRequest) -> Result<EventResponse, BridgeError> {
        self.sent.lock().push(request.clone());
        Ok((self.answer)(request))
    }
}

fn answered(_: &crate::effects::response::EventRequest) -> EventResponse {
    EventResponse { success: true, ..Default::default() }
}

fn topology_kernel(
    schema: OrbitalSchema,
    topology: HostTopology,
    answer: fn(&crate::effects::response::EventRequest) -> EventResponse,
) -> (Client, Arc<TopologyHost>) {
    let host = Arc::new(TopologyHost { topology, registered: Mutex::new(Vec::new()), sent: Mutex::new(Vec::new()), answer });
    let kernel = Client::new(schema, Some(Arc::clone(&host) as Arc<dyn ServerBridge>)).unwrap();
    (kernel, host)
}

/// `Lister`'s `OPEN` is server-backed and delegates nothing; `LOAD` fetches; `Badge` is client-only.
fn shop_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "shop", "typeContractVersion": 1, "orbitals": [{
            "name": "Shop",
            "entity": { "name": "Item", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "items",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Lister", "linkedEntity": "Item", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "open" }],
                    "transitions": [
                        { "from": "idle", "to": "open", "event": "INIT", "effects": [] },
                        { "from": "idle", "to": "open", "event": "OPEN", "effects": [] },
                        { "from": "open", "to": "open", "event": "LOAD", "effects": [["fetch", "Item", {}]] }] } },
                { "name": "Loader", "linkedEntity": "Item", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }],
                    "transitions": [{ "from": "idle", "to": "ready", "event": "INIT", "effects": [["fetch", "Item", {}]] }] } },
                { "name": "Badge", "linkedEntity": "Scratch", "dispatch": "client", "stateMachine": {
                    "states": [{ "name": "off", "isInitial": true }, { "name": "on" }],
                    "transitions": [
                        { "from": "off", "to": "on", "event": "INIT", "effects": [] },
                        { "from": "off", "to": "on", "event": "FLIP", "effects": [] }] } }
            ]
        }, {
            "name": "Scratchpad",
            "entity": { "name": "Scratch", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": []
        }]
    }))
    .unwrap()
}

fn posted_events(host: &TopologyHost) -> Vec<(String, Option<String>)> {
    host.sent.lock().iter().map(|r| (r.event.clone(), r.target_trait.clone())).collect()
}

fn posted_load(topology: HostTopology) -> (crate::effects::response::EventRequest, serde_json::Value, Client) {
    let (kernel, host) = topology_kernel(shop_schema(), topology, answered);
    kernel.dispatch("Lister", "OPEN", Value::Null).unwrap();
    let loading = kernel.begin("Lister", "LOAD", Value::Null);
    let planned = kernel.asked().pop().expect("LOAD is posted").1;
    kernel.settle(loading).unwrap();
    let sent = serde_json::to_value(host.sent.lock().last().unwrap()).unwrap();
    (planned, sent, kernel)
}

/// A server leg posted to a host that holds the circuit state is shaped for it: no carried states (`stateful_leg`).
#[test]
fn a_host_that_holds_the_circuit_state_is_posted_the_server_leg_without_the_states_it_carries() {
    let (planned, sent, kernel) = posted_load(HostTopology::HoldsCircuitState);
    assert_eq!(sent, serde_json::to_value(kernel.embedded.stateful_leg(planned)).unwrap());
    assert!(sent.get("traits").is_none_or(serde_json::Value::is_null), "{sent}");
}

#[test]
fn control_a_host_that_carries_the_circuit_state_is_posted_the_server_leg_as_planned() {
    let (planned, sent, _) = posted_load(HostTopology::CarriesCircuitState);
    assert_eq!(sent, serde_json::to_value(planned).unwrap());
}

fn mounted_traits(topology: HostTopology) -> Vec<Vec<String>> {
    let (kernel, host) = topology_kernel(shop_schema(), topology, answered);
    let seeds = [seed("Lister", "INIT"), seed("Loader", "INIT"), seed("Badge", "INIT")];
    kernel.mount(None, &seeds, Value::Null).unwrap();
    let sent = host.sent.lock();
    sent.iter()
        .filter_map(|r| r.mount.as_ref())
        .map(|seeds| seeds.iter().map(|s| s.r#trait.clone()).collect())
        .collect()
}

/// A host that holds the circuit state is posted the mount of every server-backed seed, the one that delegated nothing
/// included (`MountWire.stateful_legs`, the web's `settleMount`).
#[test]
fn a_host_that_holds_the_circuit_state_is_posted_the_mount_of_the_seed_that_delegated_nothing() {
    assert_eq!(mounted_traits(HostTopology::HoldsCircuitState), [vec!["Lister".to_string(), "Loader".to_string()]]);
}

#[test]
fn control_a_host_that_carries_the_circuit_state_is_posted_the_mount_of_every_server_seed_too() {
    assert_eq!(mounted_traits(HostTopology::CarriesCircuitState), [vec!["Lister".to_string(), "Loader".to_string()]]);
}

/// `Editor`'s `SAVE` writes the note locally and fetches, so its leg carries the row it was dispatched from.
fn editor_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "EditApp", "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Item", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "items", "fields": [
                { "name": "id", "type": "string" }, { "name": "note", "type": "string" }, { "name": "count", "type": "number" }] },
            "traits": [{ "name": "Editor", "linkedEntity": "Item", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE",
                    "effects": [["set", "@entity.note", "@payload.note"], ["fetch", "Item", {}]] }] } }]
        }]
    }))
    .unwrap()
}

/// The host answers as a host that ran SAVE from the row the leg carried does: the note SAVE set, and a field of its own
/// changed (a seal sends each written field as the frame holds it, EXEC-DIST-7).
fn echo_carried(request: &crate::effects::response::EventRequest) -> EventResponse {
    let rows = serde_json::to_value(&request.entity_by_trait).unwrap();
    let mut row = rows["Editor"].clone();
    assert!(row.is_object(), "the leg carries the row it was dispatched from: {rows}");
    row["note"] = serde_json::to_value(&request.payload).unwrap()["note"].clone();
    row["count"] = serde_json::json!(4.0);
    EventResponse {
        success: true,
        frames: Some(crate::effects::FrameDelta::absolute([("Editor".to_string(), from_json_value::<ValueMap>(&row).unwrap())])),
        ..Default::default()
    }
}

/// `Writer`'s `LOAD` fetches, so it posts a leg whose answer carries a frame delta.
fn writer_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "WriteApp", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Doc", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "docs", "fields": [
                { "name": "id", "type": "string" }, { "name": "v", "type": "string" }] },
            "traits": [{ "name": "Writer", "linkedEntity": "Doc", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "LOAD", "effects": [["fetch", "Doc", {}]] }] } }]
        }]
    }))
    .unwrap()
}

/// The leg's answer starts past the version held (frames 1 and 2 were lost); `$FRAMES` answers the snapshot.
fn gap_then_snapshot(request: &crate::effects::response::EventRequest) -> EventResponse {
    let fields = |v: &str| from_json_value::<ValueMap>(&serde_json::json!({ "v": v })).unwrap();
    let frames = if request.event == "$FRAMES" {
        crate::effects::FrameDelta {
            session: Some("host-session".into()),
            from: 0,
            to: 3,
            ops: vec![crate::effects::FrameOp::Clear, crate::effects::FrameOp::Put { frame: "Writer".into(), fields: fields("three") }],
            ..Default::default()
        }
    } else {
        crate::effects::FrameDelta {
            session: Some("host-session".into()),
            from: 2,
            to: 3,
            ops: vec![crate::effects::FrameOp::Set { frames: vec![("Writer".into(), fields("three"))] }],
            ..Default::default()
        }
    };
    EventResponse { success: true, frames: Some(frames), ..Default::default() }
}

/// [`writer_schema`] whose writer also loads on mount.
fn mounting_writer_schema() -> OrbitalSchema {
    let mut schema = serde_json::to_value(writer_schema()).unwrap();
    let transitions = schema["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
    let mut init = transitions[0].clone();
    init["event"] = serde_json::json!("INIT");
    transitions.push(init);
    from_json_value(&schema).unwrap()
}

/// The `$FRAMES` requests posted on folding a mount answer past the version held, with `older` flights opened before the
/// mount and `newer` dispatches after it still out.
fn resyncs_on_a_gapped_mount_answer(older: usize, newer: usize) -> usize {
    let port = ClientPort::new(mounting_writer_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    for _ in 0..older {
        port.kernel().embedded.open_flight();
    }
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Writer", "INIT")], payload: None });
    for _ in 0..newer {
        port.post(ClientIn::Dispatch { trait_name: "Writer".into(), entity_id: None, event: "LOAD".into(), payload: None });
    }
    port.run(0);
    let outs = taken(&port);
    let (ask, leg) = outs.iter().find_map(|out| if let ClientOut::Post { ask, leg, .. } = out { Some((*ask, leg)) } else { None }).unwrap();
    let after = answer(&port, ask, as_http(Ok(gap_then_snapshot(leg))));
    places(&after).iter().filter(|(event, ..)| event == "$FRAMES").count()
}

/// EXEC-DIST-7: only a flight opened before the folding one can still close its gap, a mount's included.
#[test]
fn a_mount_answer_past_the_version_held_asks_though_a_later_dispatch_is_out() {
    assert_eq!(resyncs_on_a_gapped_mount_answer(0, 1), 1);
}

#[test]
fn control_a_mount_answer_past_the_version_held_waits_for_the_flight_opened_before_it() {
    assert_eq!(resyncs_on_a_gapped_mount_answer(1, 0), 0);
}

/// The `$FRAMES` requests posted on folding the first of two overlapping frame legs past the version held, with `older`
/// flights opened before both.
fn resyncs_on_overlapping_frame_legs(older: usize) -> usize {
    let effects = serde_json::json!([["persist", "create", "Notes", { "text": "x" }]]);
    let port = ClientPort::new(browser_store_ticker(effects), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Editor".into()] });
    for _ in 0..older {
        port.kernel().embedded.open_flight();
    }
    let mut legs = Vec::new();
    for now_ms in [0, 16] {
        port.post(ClientIn::Wake { picture: true });
        port.run(now_ms);
        legs.extend(taken(&port).into_iter().filter_map(|out| if let ClientOut::Post { ask, leg, .. } = out { Some((ask, *leg)) } else { None }));
    }
    assert_eq!(legs.len(), 2, "both frames' legs are out: {legs:?}");
    let gap = crate::effects::FrameDelta {
        session: Some("host-session".into()),
        from: 2,
        to: 3,
        ops: vec![crate::effects::FrameOp::Set { frames: vec![("Editor".to_string(), ValueMap::default())] }],
        ..Default::default()
    };
    let outs = answer(&port, legs[0].0, as_http(Ok(EventResponse { success: true, frames: Some(gap), ..Default::default() })));
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Failed { .. })), "the gapped answer folds: {outs:?}");
    frames_posts(&outs).len()
}

/// EXEC-DIST-7: frame legs that overlap at every fold still ask for a gap.
#[test]
fn the_oldest_of_overlapping_frame_legs_asks_for_the_frames_it_misses() {
    assert_eq!(resyncs_on_overlapping_frame_legs(0), 1);
}

#[test]
fn control_a_frame_leg_behind_an_older_open_flight_waits() {
    assert_eq!(resyncs_on_overlapping_frame_legs(1), 0);
}

/// Whether a push two versions ahead folds once leg A is answered, with leg B dispatched before or after it arrived.
fn push_folds_after_leg_a(b_before_the_push: bool) -> bool {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let (_, ask_a) = leg_a_open(&port);
    let dispatch_b = || {
        port.post(ClientIn::Dispatch { trait_name: "Session".into(), entity_id: None, event: "GO".into(), payload: None });
        port.run(0);
    };
    if b_before_the_push {
        dispatch_b();
    }
    let push = port.post(pushed_at_version(2));
    port.run(0);
    if !b_before_the_push {
        dispatch_b();
    }
    taken(&port);
    answer(&port, ask_a, answer_of_leg_a())
        .iter()
        .any(|out| matches!(out, ClientOut::Folded { input, .. } | ClientOut::Done { input, .. } if *input == push))
}

/// EXEC-DIST-9: a request made after a push arrived does not hold it.
#[test]
fn a_push_ahead_does_not_wait_for_a_request_made_after_it_arrived() {
    assert!(push_folds_after_leg_a(false));
}

#[test]
fn control_a_push_ahead_waits_for_every_request_made_before_it_arrived() {
    assert!(!push_folds_after_leg_a(true));
}

fn frames_at_version_one() -> LegAnswer {
    let delta = crate::effects::FrameDelta {
        session: Some("port-test".into()),
        from: 0,
        to: 1,
        ops: vec![crate::effects::FrameOp::Set { frames: vec![("InvoiceList".into(), ValueMap::default())] }],
        ..Default::default()
    };
    as_http(Ok(EventResponse { success: true, frames: Some(delta), ..Default::default() }))
}

fn frames_posts(outs: &[ClientOut]) -> Vec<(String, Option<u64>, Option<String>)> {
    outs.iter()
        .filter_map(|out| match out {
            ClientOut::Post { orbital, leg, .. } if leg.event == "$FRAMES" => Some((orbital.clone(), leg.frames_since, leg.client_id.clone())),
            _ => None,
        })
        .collect()
}

/// A `resync` live frame tells a reader that fell behind to refetch: it fetches its frames since the version it holds,
/// from each orbital it mounted, under its own client id (EXEC-DIST-7).
#[test]
fn a_resync_live_frame_makes_the_client_fetch_its_frames_since_the_version_it_holds() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("InvoiceList", "INIT")], payload: None });
    port.post(add_invoice());
    answered_by(&port, frames_at_version_one);
    assert_eq!(port.kernel().embedded.held_frames().iter().map(|h| (h.session.as_str(), h.since)).collect::<Vec<_>>(), [("port-test", 1)]);
    port.post(ClientIn::FeedFrame { id: None, data: serde_json::json!({ "type": "resync" }).to_string() });
    port.run(0);
    assert_eq!(frames_posts(&taken(&port)), vec![("Books".to_string(), Some(1), Some("port-test".to_string()))]);
}

/// Control: a frame type the client does not read still does nothing.
#[test]
fn control_an_unknown_live_frame_type_fetches_no_frames() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("InvoiceList", "INIT")], payload: None });
    port.post(add_invoice());
    answered_by(&port, frames_at_version_one);
    let input = port.post(ClientIn::FeedFrame { id: None, data: serde_json::json!({ "type": "elsewhere" }).to_string() });
    port.run(0);
    let outs = taken(&port);
    assert!(frames_posts(&outs).is_empty(), "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)), "{outs:?}");
}

/// Control: a client that holds no versioned record has no gap to fetch.
#[test]
fn control_a_resync_live_frame_to_a_client_holding_no_record_fetches_nothing() {
    let port = registered_port();
    let input = port.post(ClientIn::FeedFrame { id: None, data: serde_json::json!({ "type": "resync" }).to_string() });
    port.run(0);
    let outs = taken(&port);
    assert!(frames_posts(&outs).is_empty(), "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)), "{outs:?}");
}

/// `Alpha` (orbital `First`) and `Beta` (orbital `Second`) each fetch on `INIT`: one mount group each.
fn two_group_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "TwoGroups", "typeContractVersion": 1, "orbitals": [{
            "name": "First",
            "entity": { "name": "Item", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "items", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Alpha", "linkedEntity": "Item", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }],
                "transitions": [{ "from": "idle", "to": "ready", "event": "INIT", "effects": [["fetch", "Item", {}]] }] } }]
        }, {
            "name": "Second",
            "entity": { "name": "Thing", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "things", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Beta", "linkedEntity": "Thing", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "ready" }],
                "transitions": [{ "from": "idle", "to": "ready", "event": "INIT", "effects": [["fetch", "Thing", {}]] }] } }]
        }]
    }))
    .unwrap()
}

/// The host refuses the mount that carries `Alpha`.
fn refuses_alpha(request: &crate::effects::response::EventRequest) -> EventResponse {
    let alpha = request.mount.iter().flatten().any(|s| s.r#trait == "Alpha");
    EventResponse { success: !alpha, error: alpha.then(|| "refused".to_string()), ..Default::default() }
}

fn group(orbital: &str, seeds: &[&str]) -> MountLegWire {
    MountLegWire {
        orbital: orbital.to_string(),
        seeds: seeds
            .iter()
            .map(|t| crate::embed::wire::SeedWire { trait_name: t.to_string(), event: "INIT".to_string() })
            .collect(),
        leg: Default::default(),
        already_delivered: Vec::new(),
        awaiting: Vec::new(),
    }
}

fn orbitals(groups: &[MountLegWire]) -> Vec<&str> {
    groups.iter().map(|g| g.orbital.as_str()).collect()
}

/// Mount groups go in the order of their oldest seed's flight, as the web posts them: a group whose first seed opened
/// no flight goes by its oldest seed that did.
#[test]
fn mount_groups_go_in_the_order_of_their_oldest_flight() {
    let seeds = [("Quiet", false), ("Early", true), ("Late", true)].map(|(t, flown)| (t.to_string(), "INIT".to_string(), flown));
    let groups = in_flight_order(vec![group("A", &["Quiet", "Late"]), group("B", &["Early"]), group("C", &[])], &seeds);
    assert_eq!(orbitals(&groups), ["B", "A", "C"]);
}

#[test]
fn control_groups_already_in_flight_order_keep_it() {
    let seeds = [("One", true), ("Two", true)].map(|(t, flown)| (t.to_string(), "INIT".to_string(), flown));
    let groups = in_flight_order(vec![group("A", &["One"]), group("B", &["Two"])], &seeds);
    assert_eq!(orbitals(&groups), ["A", "B"]);
}

/// G-ORB-676: a control's event that its own server-run trait routes to itself (`Panel.ADD -> HIDE`) while another
/// server-run trait listens too (`Panel.ADD -> PICK`) must reach both (EXEC-SEED-3, EXEC-QUEUE-2). The web client sent
/// only `HIDE`, so Friday's people picker never opened ("adding people to chat does not work").
fn self_routed_control_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "chat", "typeContractVersion": 1, "orbitals": [{
            "name": "Chat",
            "entity": { "name": "Member", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Panel", "linkedEntity": "Member",
                  "emits": [{ "event": "ADD", "scope": "external" }],
                  "listens": [{ "event": "ADD", "triggers": "HIDE", "source": { "kind": "trait", "trait": "Panel" } }],
                  "stateMachine": { "states": [{ "name": "open", "isInitial": true }, { "name": "closed" }],
                      "transitions": [{ "from": "open", "to": "closed", "event": "HIDE" }] } },
                { "name": "Picker", "linkedEntity": "Member",
                  "listens": [{ "event": "ADD", "triggers": "PICK", "source": { "kind": "trait", "trait": "Panel" } }],
                  "stateMachine": { "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
                      "transitions": [{ "from": "closed", "to": "open", "event": "PICK", "effects": [["fetch", "Member", {}]] }] } }
            ]
        }]
    })))
    .unwrap()
}

fn as_http(answer: Result<EventResponse, BridgeError>) -> LegAnswer {
    match answer {
        Ok(response) => LegAnswer::Answered { status: 200, body: serde_json::to_string(&response).unwrap() },
        Err(BridgeError::SessionEnded(reason)) => {
            LegAnswer::Answered { status: 409, body: serde_json::json!({ "code": "SESSION_ENDED", "error": reason }).to_string() }
        }
        Err(BridgeError::Network(message)) => LegAnswer::Unreachable { message },
        Err(other) => LegAnswer::Answered { status: 500, body: other.to_string() },
    }
}

fn taken(port: &ClientPort) -> Vec<ClientOut> {
    std::iter::from_fn(|| port.take()).collect()
}

/// A host on the port: it answers the register as a host with no register route, and posts every leg raw to `server`.
fn host_on(port: &ClientPort, server: &dyn ServerBridge) -> Vec<ClientOut> {
    let mut seen = Vec::new();
    loop {
        port.run(0);
        let outs = taken(port);
        if !outs.iter().any(|out| matches!(out, ClientOut::Register | ClientOut::Post { .. })) {
            seen.extend(outs);
            return seen;
        }
        for out in &outs {
            match out {
                ClientOut::Register => {
                    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
                }
                ClientOut::Post { ask, orbital, leg } => {
                    port.post(ClientIn::Answer { ask: *ask, answer: as_http(server.send_request(orbital, leg)) });
                }
                _ => {}
            }
        }
        seen.extend(outs);
    }
}

fn add_invoice() -> ClientIn {
    ClientIn::Dispatch { trait_name: "InvoiceList".into(), entity_id: None, event: "ADD".into(), payload: None }
}

fn ok_answer() -> LegAnswer {
    as_http(Ok(EventResponse { success: true, ..Default::default() }))
}

/// P-058 W12, Track B ask n: the port asks the host for its register answer first; meanwhile every input paints and
/// only its posts wait (the web's legacy client painted every local arm at once).
#[test]
fn a_port_paints_before_the_register_answer_and_holds_only_its_posts() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(add_invoice());
    port.run(0);
    let first = taken(&port);
    assert!(matches!(first.first(), Some(ClientOut::Register)), "{first:?}");
    assert!(first.iter().any(|out| matches!(out, ClientOut::Local { input: i, .. } if *i == input)), "it paints now: {first:?}");
    assert!(!first.iter().any(|out| matches!(out, ClientOut::Post { .. })), "nothing is posted yet: {first:?}");
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    let answered = taken(&port);
    assert!(answered.iter().any(|out| matches!(out, ClientOut::Post { .. })), "control: its leg goes once answered: {answered:?}");
    assert!(!answered.iter().any(|out| matches!(out, ClientOut::Local { .. })), "control: it does not paint again: {answered:?}");
}

/// Track B ask n: a mount paints its seeds before the register answer; its legs go after it.
#[test]
fn a_port_mounts_before_the_register_answer_and_posts_after_it() {
    let port = ClientPort::new(two_group_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Alpha", "INIT")], payload: None });
    port.run(0);
    let first = taken(&port);
    assert!(first.iter().any(|out| matches!(out, ClientOut::Mounted { input: i, .. } if *i == input)), "{first:?}");
    assert!(!first.iter().any(|out| matches!(out, ClientOut::Post { .. })), "{first:?}");
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    let answered = taken(&port);
    assert!(answered.iter().any(|out| matches!(out, ClientOut::Post { .. })), "control: {answered:?}");
}

/// A host that could not register the program fails each input waiting on it with the refusal, so no page waits on a
/// host that is not there; the next input asks again.
#[test]
fn an_unreachable_register_fails_the_inputs_that_waited_on_it_and_the_next_input_asks_again() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(add_invoice());
    port.run(0);
    taken(&port);
    port.post(ClientIn::Registered { answer: LegAnswer::Unreachable { message: "connection refused".into() } });
    port.run(0);
    let outs = taken(&port);
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, cause: Some(FailedCause::Unreachable { .. }), .. } if *i == input)),
        "{outs:?}"
    );
    port.post(add_invoice());
    port.run(0);
    let again = taken(&port);
    assert!(matches!(again.first(), Some(ClientOut::Register)), "control: the next input asks again: {again:?}");
}

/// Track B ask n + P-071: a server dispatch names what it awaits when it paints, on every host, so a host that declares
/// after the input began that it holds the circuit state is told nothing more; the input's leg still leaves.
#[test]
fn a_stateful_register_answer_names_nothing_beyond_what_an_earlier_input_painted() {
    let outs = registered_after_open(LegAnswer::Answered { status: 200, body: r#"{"success":true,"topology":"stateful"}"#.into() });
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Awaiting { .. })), "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Post { .. })), "{outs:?}");
}

#[test]
fn control_a_stateless_register_answer_names_nothing_more() {
    let outs = registered_after_open(LegAnswer::Answered { status: 404, body: String::new() });
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Awaiting { .. })), "{outs:?}");
}

fn registered_after_open(answer: LegAnswer) -> Vec<ClientOut> {
    let port = ClientPort::new(shop_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Dispatch { trait_name: "Lister".into(), entity_id: None, event: "OPEN".into(), payload: None });
    port.run(0);
    taken(&port);
    port.post(ClientIn::Registered { answer });
    port.run(0);
    taken(&port)
}

/// Track B ask o: a leg the host refused fails its input with the refusal's status and body, so a host tells a refusal
/// from a missing answer without reading the message.
#[test]
fn a_refused_leg_fails_its_input_with_the_refusal() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(add_invoice());
    let outs = answered_by(&port, || LegAnswer::Answered { status: 429, body: r#"{"error":"Too many requests"}"#.into() });
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, cause: Some(FailedCause::Refused { status: 429, .. }), .. } if *i == input)),
        "{outs:?}"
    );
}

#[test]
fn control_an_unanswered_leg_fails_its_input_as_unreachable() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(add_invoice());
    let outs = answered_by(&port, || LegAnswer::Unreachable { message: "offline".into() });
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, cause: Some(FailedCause::Unreachable { .. }), .. } if *i == input)),
        "{outs:?}"
    );
}

/// EXEC-CONC-8: two dispatches both paint and both post before either is answered; each settles with its own answer.
#[test]
fn two_dispatches_post_before_either_is_answered() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    let first = port.post(add_invoice());
    let second = port.post(add_invoice());
    port.run(0);
    let outs = taken(&port);
    let painted: Vec<u64> = outs.iter().filter_map(|out| if let ClientOut::Local { input, .. } = out { Some(*input) } else { None }).collect();
    assert_eq!(painted, [first, second], "both paint at once: {outs:?}");
    let asks = posted_asks(&outs);
    assert_eq!(asks.len(), 2, "both legs are out: {outs:?}");
    port.post(ClientIn::Answer { ask: asks[0], answer: ok_answer() });
    port.run(0);
    let after = taken(&port);
    assert!(matches!(after.first(), Some(ClientOut::Folded { input, .. }) if *input == first), "the answer paints as it folds: {after:?}");
    assert!(matches!(after.get(1), Some(ClientOut::Done { input, .. }) if *input == first), "{after:?}");
    assert!(done_at(&after, second).is_none(), "control: the later one waits for its own answer: {after:?}");
}

/// P-058 W12, G-CROSS-994: a ported client revives a session the host ended and posts the leg again, the same posts the
/// blocking client makes (`g_cross_706_a_client_with_nothing_mounted_sets_its_session_up_and_resends_the_refused_leg`).
#[test]
fn a_ported_client_revives_an_ended_session_and_resends_the_leg() {
    let (_, server) = admitting_kernel(false);
    let port = ClientPort::new(saving_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Dispatch { trait_name: "Saver".into(), entity_id: None, event: "SAVE".into(), payload: None });
    let seen = host_on(&port, server.as_ref());
    assert!(seen.iter().any(|out| matches!(out, ClientOut::Done { input: done, .. } if *done == input)), "{seen:?}");
    assert_eq!(admitted_posts(&server), ["SAVE", "$MOUNT mount [] -", "SAVE"]);
}

/// Control: a second refusal fails the input after one retry, as the blocking client's does.
#[test]
fn control_a_ported_client_fails_the_input_on_a_second_refusal() {
    let (_, server) = admitting_kernel(true);
    let port = ClientPort::new(saving_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Dispatch { trait_name: "Saver".into(), entity_id: None, event: "SAVE".into(), payload: None });
    let seen = host_on(&port, server.as_ref());
    assert!(seen.iter().any(|out| matches!(out, ClientOut::Failed { input: failed, .. } if *failed == input)), "{seen:?}");
    assert_eq!(admitted_posts(&server), ["SAVE", "$MOUNT mount [] -", "SAVE"]);
}

/// Edge: a leg the network never answered fails its own input at once; the next dispatch, already posted, settles.
#[test]
fn edge_an_unreachable_host_fails_the_input_and_leaves_the_next() {
    let port = registered_port();
    let (first, second) = (port.post(add_invoice()), port.post(add_invoice()));
    port.run(0);
    let asks = posted_asks(&taken(&port));
    port.post(ClientIn::Answer { ask: asks[0], answer: LegAnswer::Unreachable { message: "offline".into() } });
    port.post(ClientIn::Answer { ask: asks[1], answer: ok_answer() });
    port.run(0);
    let after = taken(&port);
    assert!(matches!(after.first(), Some(ClientOut::Failed { input, .. }) if *input == first), "{after:?}");
    assert!(done_at(&after, second).is_some(), "{after:?}");
}

/// The port's messages are kind-tagged JSON a host writes and reads; an absent optional field is none.
#[test]
fn a_port_message_reads_from_its_kind_tagged_json() {
    let read: ClientIn = serde_json::from_str(r#"{"kind":"dispatch","trait":"Saver","event":"SAVE"}"#).unwrap();
    assert_eq!(read, ClientIn::Dispatch { trait_name: "Saver".into(), entity_id: None, event: "SAVE".into(), payload: None });
    let answer: ClientIn = serde_json::from_str(r#"{"kind":"answer","ask":3,"answer":{"kind":"unreachable","message":"x"}}"#).unwrap();
    assert_eq!(answer, ClientIn::Answer { ask: 3, answer: LegAnswer::Unreachable { message: "x".into() } });
    let wake = serde_json::to_value(ClientOut::NextWake { in_ms: Some(5), picture: false }).unwrap();
    assert_eq!(wake, serde_json::json!({ "kind": "nextWake", "inMs": 5, "picture": false }));
}

fn registered_port() -> ClientPort {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    taken(&port);
    port
}

/// A registered port whose first leg the host accepted, so the host has its session.
fn joined_port() -> ClientPort {
    let port = registered_port();
    join(&port);
    taken(&port);
    port
}

fn post_leg(port: &ClientPort) -> u64 {
    port.post(add_invoice());
    port.run(0);
    taken(port).into_iter().find_map(|out| if let ClientOut::Post { ask, .. } = out { Some(ask) } else { None }).unwrap()
}

fn join(port: &ClientPort) {
    let ask = post_leg(port);
    port.post(ClientIn::Answer { ask, answer: ok_answer() });
    port.run(0);
}

fn opens(outs: &[ClientOut]) -> Vec<Option<String>> {
    outs.iter().filter_map(|out| if let ClientOut::OpenFeed { since } = out { Some(since.clone()) } else { None }).collect()
}

fn next_wake(outs: &[ClientOut]) -> Option<Option<u64>> {
    outs.iter().rev().find_map(|out| if let ClientOut::NextWake { in_ms, .. } = out { Some(*in_ms) } else { None })
}

fn failed_dispatch_frame() -> String {
    serde_json::json!({ "type": "dispatch", "orbitalName": "Books", "request": { "event": "SAVE" }, "response": { "success": false } }).to_string()
}

/// P-058 W12: the port owns the live stream's reopen: a dropped stream is asked for again after the reopen delay, named as
/// the next wake, resuming after the last numbered frame.
#[test]
fn a_port_reopens_a_dropped_stream_after_the_delay_resuming_after_the_last_frame() {
    let port = registered_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.run(0);
    assert_eq!(opens(&taken(&port)), vec![None]);
    port.post(ClientIn::FeedOpened);
    port.post(ClientIn::FeedFrame { id: Some("boot-1".into()), data: serde_json::json!({ "type": "ping" }).to_string() });
    port.post(ClientIn::FeedClosed { refused: false });
    port.run(10);
    let outs = taken(&port);
    assert!(opens(&outs).is_empty(), "control: nothing reopens before the delay: {outs:?}");
    assert_eq!(next_wake(&outs), Some(Some(1_000)), "{outs:?}");
    port.run(1_009);
    assert!(opens(&taken(&port)).is_empty(), "edge: one millisecond early");
    port.run(1_010);
    assert_eq!(opens(&taken(&port)), vec![Some("boot-1".to_string())]);
}

#[test]
fn a_replayed_frame_is_dropped_and_a_new_one_folds() {
    let port = registered_port();
    for id in ["boot-2", "boot-2", "boot-1", "boot-3"] {
        port.post(ClientIn::FeedFrame { id: Some(id.into()), data: failed_dispatch_frame() });
    }
    port.run(0);
    let done: Vec<usize> =
        taken(&port).iter().filter_map(|out| if let ClientOut::Done { responses, .. } = out { Some(responses.len()) } else { None }).collect();
    assert_eq!(done, vec![1, 0, 0, 1], "a replay and an older frame fold nothing; a later one folds");
}

#[test]
fn a_refused_open_backs_off_doubling_up_to_the_cap() {
    let port = registered_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    let mut now = 0;
    port.run(now);
    taken(&port);
    let mut waits = Vec::new();
    for _ in 0..7 {
        port.post(ClientIn::FeedClosed { refused: true });
        port.run(now);
        let wait = next_wake(&taken(&port)).flatten().unwrap();
        waits.push(wait);
        now += wait;
        port.run(now);
        assert_eq!(opens(&taken(&port)).len(), 1);
    }
    assert_eq!(waits, vec![1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000]);
    port.post(ClientIn::FeedOpened);
    port.post(ClientIn::FeedClosed { refused: true });
    port.run(now);
    assert_eq!(next_wake(&taken(&port)), Some(Some(1_000)), "control: an open stream resets the backoff");
}

#[test]
fn a_page_away_past_the_delay_closes_the_stream_and_reopens_it_when_back() {
    let port = registered_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.post(ClientIn::FeedOpened);
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(0);
    taken(&port);
    port.post(ClientIn::Presence { away: false, leaving: false });
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(30_000);
    assert_eq!(next_wake(&taken(&port)), Some(Some(60_000)), "control: coming back restarts the away delay");
    port.run(89_999);
    assert!(!taken(&port).iter().any(|out| matches!(out, ClientOut::CloseFeed)), "edge: one millisecond early");
    port.run(90_000);
    assert!(taken(&port).iter().any(|out| matches!(out, ClientOut::CloseFeed)));
    port.post(ClientIn::Presence { away: false, leaving: false });
    port.run(95_000);
    assert_eq!(opens(&taken(&port)), vec![None]);
}

/// What `port` told its host of the page since the last read.
fn sights(port: &ClientPort) -> Vec<PageSight> {
    taken(port).into_iter().filter_map(|out| if let ClientOut::Post { leg, .. } = out { leg.sight } else { None }).collect()
}

fn streaming_port() -> ClientPort {
    let port = joined_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.post(ClientIn::FeedOpened);
    port.run(0);
    taken(&port);
    port
}

/// EXEC-DIST-9: the host hears it as it happens, once, and again only when it changes.
#[test]
fn a_page_going_out_of_sight_says_so_at_once_and_says_when_it_is_back() {
    let port = streaming_port();
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    assert_eq!(sights(&port), vec![PageSight::Hidden]);
    port.post(ClientIn::Presence { away: false, leaving: false });
    port.run(20);
    assert_eq!(sights(&port), vec![PageSight::Visible]);
}

/// A browser reports a closed page hidden after it reported it leaving.
#[test]
fn a_visible_page_that_closes_never_says_it_is_out_of_sight() {
    let port = streaming_port();
    port.post(ClientIn::Presence { away: true, leaving: true });
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    assert_eq!(sights(&port), Vec::<PageSight>::new());
}

#[test]
fn a_page_closed_long_after_it_went_out_of_sight_says_it_is_gone() {
    let port = streaming_port();
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    port.run(60_010);
    taken(&port);
    port.post(ClientIn::Presence { away: true, leaving: true });
    port.run(70_000);
    assert_eq!(sights(&port), vec![PageSight::Closing]);
}

/// Its host still counts it hidden until the stream it asked for is open: with none open, no drop tells of the close.
#[test]
fn a_page_that_came_back_and_closes_before_its_stream_is_open_says_it_is_gone() {
    let port = streaming_port();
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    port.run(60_010);
    port.post(ClientIn::Presence { away: false, leaving: false });
    port.run(60_020);
    taken(&port);
    port.post(ClientIn::Presence { away: true, leaving: true });
    port.run(60_030);
    assert_eq!(sights(&port), vec![PageSight::Closing]);
}

#[test]
fn a_page_closed_while_out_of_sight_takes_its_word_back() {
    let port = streaming_port();
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    taken(&port);
    port.post(ClientIn::Presence { away: true, leaving: true });
    port.run(20);
    assert_eq!(sights(&port), vec![PageSight::Closing]);
}

#[test]
fn a_page_back_after_its_stream_closed_says_so_and_opens_it() {
    let port = streaming_port();
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    taken(&port);
    port.run(60_010);
    assert!(taken(&port).iter().any(|out| matches!(out, ClientOut::CloseFeed)));
    port.post(ClientIn::Presence { away: false, leaving: false });
    port.run(70_000);
    let outs = taken(&port);
    assert_eq!(opens(&outs), vec![None]);
    let said: Vec<_> = outs.iter().filter_map(|out| if let ClientOut::Post { leg, .. } = out { leg.sight } else { None }).collect();
    assert_eq!(said, vec![PageSight::Visible]);
}

/// A stream that opens takes the word back at the host, so a page still out of sight says it again.
#[test]
fn a_stream_opened_again_out_of_sight_is_followed_by_the_word() {
    let port = streaming_port();
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    taken(&port);
    port.post(ClientIn::FeedClosed { refused: false });
    port.run(2_000);
    port.post(ClientIn::FeedOpened);
    port.run(2_010);
    assert_eq!(sights(&port), vec![PageSight::Hidden]);
}

#[test]
fn control_a_client_whose_host_has_no_session_yet_says_nothing() {
    let port = registered_port();
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    assert_eq!(sights(&port), Vec::<PageSight>::new());
}

/// P-058 W12: the host's background and foreground are inputs, ordered with the rest: a paused clock names no wake for its
/// ticks, and a resumed one names one again.
#[test]
fn a_paused_port_names_no_tick_wake_and_a_resumed_one_does() {
    let schema = schema_of(vec![orbital("Main", "Note", vec![ticker_trait(ticks(QUIET_TICK)), listener_trait()])]);
    let port = ClientPort::new(schema, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Ticker".into(), "Listener".into()] });
    port.post(ClientIn::Dispatch { trait_name: "Ticker".into(), entity_id: None, event: "INIT".into(), payload: None });
    port.post(ClientIn::Wake { picture: true });
    port.run(0);
    let armed = next_wake(&taken(&port)).flatten();
    assert!(armed.is_some(), "control: a running clock names its next tick");
    port.post(ClientIn::Views { frames: false, feed: false });
    port.run(10);
    assert_eq!(next_wake(&taken(&port)), Some(None));
    port.post(ClientIn::Views { frames: true, feed: false });
    port.run(20);
    assert!(next_wake(&taken(&port)).flatten().is_some());
}

const VISIBLE_TICK: &str = r#"[{ "name": "beat", "interval": 1000, "whileVisible": true, "effects": [["log", "tick"]] }]"#;

fn ticking_port(tick: &str) -> ClientPort {
    let schema = schema_of(vec![orbital("Main", "Note", vec![ticker_trait(ticks(tick)), listener_trait()])]);
    let port = ClientPort::new(schema, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Ticker".into(), "Listener".into()] });
    port.post(ClientIn::Dispatch { trait_name: "Ticker".into(), entity_id: None, event: "INIT".into(), payload: None });
    port.post(ClientIn::Wake { picture: true });
    port.run(0);
    taken(&port);
    port
}

/// EXEC-TICK-4: away pauses a `[visible]` tick; the only wake left is the stream's away deadline.
#[test]
fn away_pauses_a_visible_tick() {
    let port = ticking_port(VISIBLE_TICK);
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    assert_eq!(next_wake(&taken(&port)), Some(Some(60_000)));
    assert_eq!(port.kernel().embedded.next_wake_in_ms(10), None);
}

#[test]
fn back_resumes_it() {
    let port = ticking_port(VISIBLE_TICK);
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    taken(&port);
    port.post(ClientIn::Presence { away: false, leaving: false });
    port.run(20);
    assert!(next_wake(&taken(&port)).flatten().is_some_and(|wait| wait <= 1_000));
}

#[test]
fn control_away_leaves_an_untagged_tick_running() {
    let port = ticking_port(QUIET_TICK);
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    assert_eq!(port.kernel().embedded.next_wake_in_ms(10), Some(990));
}

#[test]
fn views_holding_no_stream_close_it() {
    let port = registered_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.post(ClientIn::FeedOpened);
    port.run(0);
    taken(&port);
    port.post(ClientIn::Views { frames: true, feed: false });
    port.run(10);
    assert!(taken(&port).iter().any(|out| matches!(out, ClientOut::CloseFeed)));
}

#[test]
fn control_views_holding_a_stream_open_one() {
    let port = registered_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.run(0);
    assert_eq!(opens(&taken(&port)), vec![None]);
}

/// G-ORBITAL-CORE-624: a host refuses a stream for a session it never set up (EXEC-DIST-19), so while the first leg of a
/// client is on its way the stream waits for it. A page that posts none opens its stream at once
/// ([`control_views_holding_a_stream_open_one`]).
#[test]
fn a_stream_wanted_while_the_first_leg_is_on_its_way_opens_when_the_host_accepts_it() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.post(add_invoice());
    port.run(0);
    assert!(opens(&taken(&port)).is_empty(), "the host has not registered the program yet");
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    let outs = taken(&port);
    let ask = outs.iter().find_map(|out| if let ClientOut::Post { ask, .. } = out { Some(*ask) } else { None }).unwrap();
    assert!(opens(&outs).is_empty(), "{outs:?}");
    port.run(10);
    assert!(opens(&taken(&port)).is_empty(), "the leg is not answered yet");
    port.post(ClientIn::Answer { ask, answer: ok_answer() });
    port.run(0);
    assert_eq!(opens(&taken(&port)), vec![None]);
}

#[test]
fn a_first_leg_the_network_lost_does_not_hold_the_stream_back() {
    let port = registered_port();
    let ask = post_leg(&port);
    port.post(ClientIn::Views { frames: true, feed: true });
    port.run(0);
    assert!(opens(&taken(&port)).is_empty(), "the leg is not answered yet");
    port.post(ClientIn::Answer { ask, answer: LegAnswer::Unreachable { message: "offline".into() } });
    port.run(0);
    assert_eq!(opens(&taken(&port)), vec![None]);
}

/// A register the host refused is asked again on the next run, and the stream's reopen is what brings that run.
#[test]
fn a_refused_register_does_not_hold_the_stream_back() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.run(0);
    taken(&port);
    port.post(ClientIn::Registered { answer: LegAnswer::Unreachable { message: "offline".into() } });
    port.run(0);
    assert_eq!(opens(&taken(&port)), vec![None]);
}

#[test]
fn a_stream_dropped_with_its_session_waits_for_the_page_to_join_again() {
    let port = joined_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.post(ClientIn::FeedOpened);
    port.run(0);
    let ask = post_leg(&port);
    port.post(ClientIn::FeedClosed { refused: false });
    port.post(ClientIn::Answer { ask, answer: as_http(Err(BridgeError::SessionEnded("freed".into()))) });
    port.run(0);
    let again = taken(&port).into_iter().find_map(|out| if let ClientOut::Post { ask, .. } = out { Some(ask) } else { None }).unwrap();
    port.run(1_000);
    assert!(opens(&taken(&port)).is_empty(), "the host freed the session");
    port.post(ClientIn::Answer { ask: again, answer: ok_answer() });
    port.run(1_000);
    assert_eq!(opens(&taken(&port)), vec![None]);
}

/// `Ticker`'s `[visible]` beat, on an entity `Watcher` shares when `shared`.
fn visible_port(shared: bool) -> (ClientPort, Vec<Vec<String>>) {
    let mut schema = serde_json::to_value(schema_of(vec![orbital("Main", "Note", vec![ticker_trait(ticks(VISIBLE_TICK)), listener_trait()])])).unwrap();
    schema["orbitals"][0]["entity"]["shared"] = serde_json::json!(shared);
    let port = ClientPort::new(from_json_value(&schema).unwrap(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Ticker".into(), "Listener".into()] });
    port.post(ClientIn::Dispatch { trait_name: "Ticker".into(), entity_id: None, event: "INIT".into(), payload: None });
    port.run(0);
    let named = watched(&taken(&port));
    (port, named)
}

fn watched(outs: &[ClientOut]) -> Vec<Vec<String>> {
    outs.iter().filter_map(|out| if let ClientOut::Watch { traits } = out { Some(traits.clone()) } else { None }).collect()
}

fn show(port: &ClientPort, trait_name: &str, output: TraitOutput) {
    port.post(ClientIn::Shown { trait_name: trait_name.into(), output });
    port.run(10);
}

/// EXEC-TICK-4 (G-CROSS-1267): the kernel names the traits a host watches and decides what their outputs pause.
#[test]
fn a_shared_frame_pauses_its_visible_tick_only_when_no_member_is_on_screen() {
    let (port, traits) = visible_port(true);
    assert_eq!(traits.len(), 1);
    let other = traits[0].iter().find(|name| *name != "Ticker").expect("the trait sharing the frame is watched").clone();
    let ticks = || port.kernel().embedded.next_wake_in_ms(10).is_some();
    show(&port, "Ticker", TraitOutput::OffScreen);
    assert!(!ticks(), "its output is off screen and no other member has any");
    show(&port, &other, TraitOutput::OnScreen);
    assert!(ticks(), "a member of the frame is on screen");
    show(&port, &other, TraitOutput::OffScreen);
    assert!(!ticks());
    show(&port, "Ticker", TraitOutput::Absent);
    assert!(!ticks(), "the member left with output is off screen");
    show(&port, &other, TraitOutput::Absent);
    assert!(ticks(), "edge: a group that renders nothing is not off screen");
}

#[test]
fn control_an_unshared_trait_is_watched_alone_and_an_untagged_tick_asks_for_nothing() {
    assert_eq!(visible_port(false).1, vec![vec!["Ticker".to_string()]]);
    let schema = schema_of(vec![orbital("Main", "Note", vec![ticker_trait(ticks(QUIET_TICK)), listener_trait()])]);
    let quiet = ClientPort::new(schema, "port-test", crate::support::SCHEDULER).unwrap();
    quiet.run(0);
    assert!(watched(&taken(&quiet)).is_empty());
}

/// Books with a client `Tally` that counts each `ADDED` with `count`, and an `INIT` on `InvoiceList` for a mount.
fn books_with_tally(count: serde_json::Value) -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "books", "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "invoices",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "InvoiceList", "linkedEntity": "Invoice",
                  "emits": [{ "event": "ADDED", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "browsing", "isInitial": true }],
                    "transitions": [
                        { "from": "browsing", "to": "browsing", "event": "INIT", "effects": [] },
                        { "from": "browsing", "to": "browsing", "event": "ADDED", "effects": [] },
                        { "from": "browsing", "to": "browsing", "event": "ADD", "effects": [["persist", "create", "Invoice", {}, { "emit": { "success": "ADDED" } }]] }] } }]
        }, {
            "name": "Counter",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "app", "type": "string" }] },
            "traits": [
                { "name": "Tally", "linkedEntity": "Count", "dispatch": "client",
                  "listens": [{ "event": "ADDED", "source": { "kind": "orbital", "orbital": "Books", "trait": "InvoiceList" }, "triggers": "COUNT" }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "counting" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
                        { "from": "idle", "to": "counting", "event": "COUNT", "effects": count }] } }]
        }]
    }))
    .unwrap()
}

/// Run `port` until it asks nothing more, answering the register as a host with no register route and each post with
/// `answer`; every out, in order.
fn answered_by(port: &ClientPort, answer: impl Fn() -> LegAnswer) -> Vec<ClientOut> {
    let mut seen = Vec::new();
    loop {
        port.run(0);
        let outs = taken(port);
        if !outs.iter().any(|out| matches!(out, ClientOut::Register | ClientOut::Post { .. })) {
            seen.extend(outs);
            return seen;
        }
        for out in &outs {
            match out {
                ClientOut::Register => {
                    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
                }
                ClientOut::Post { ask, .. } => {
                    port.post(ClientIn::Answer { ask: *ask, answer: answer() });
                }
                _ => {}
            }
        }
        seen.extend(outs);
    }
}

/// P-058 W12 (Track B's batch 2): an answer paints as it folds: its addition goes out as `folded` before the input's next
/// post, and `done` carries only what the input added past its folds.
#[test]
fn a_ported_answer_paints_as_it_folds_and_done_carries_only_the_rest() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(tally_init());
    let input = port.post(add_invoice());
    let outs = answered_by(&port, || as_http(Ok(added_answer())));
    let folded: Vec<&EventResponse> =
        outs.iter().filter_map(|out| if let ClientOut::Folded { input: i, response } = out { (*i == input).then_some(&**response) } else { None }).collect();
    assert_eq!(folded.len(), 1, "{outs:?}");
    assert_eq!(folded[0].states.get("Tally").map(String::as_str), Some("counting"), "the fold's cascade is in its own out: {folded:?}");
    let Some(ClientOut::Done { responses, .. }) = outs.iter().find(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)) else {
        panic!("{outs:?}");
    };
    assert!(responses.iter().all(|r| !r.states.contains_key("Tally")), "control: done does not paint the fold again: {responses:?}");
    assert!(responses.last().is_some_and(|r| r.success), "{responses:?}");
}

/// P-058 W12 (Track B's batch 2): the rejections a fold surfaced close the input with it, in fold order.
#[test]
fn a_ported_fold_whose_listener_effect_fails_ends_its_input_with_that_rejection() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([["set", "@entity.app", ["behavior/ref", "Indigo Pioneer"]]])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(tally_init());
    let input = port.post(add_invoice());
    let outs = answered_by(&port, || as_http(Ok(added_answer())));
    let Some(ClientOut::Done { rejections, .. }) = outs.iter().find(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)) else {
        panic!("{outs:?}");
    };
    let codes: Vec<_> = rejections.iter().map(|r| (r.code, r.trait_name.as_deref())).collect();
    assert_eq!(codes, vec![(crate::effects::response::TransitionRejectionCode::EffectFailed, Some("Tally"))]);
}

#[test]
fn control_a_clean_ported_fold_ends_its_input_with_no_rejection() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(tally_init());
    let input = port.post(add_invoice());
    let outs = answered_by(&port, || as_http(Ok(added_answer())));
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, rejections, .. } if *i == input && rejections.is_empty())), "{outs:?}");
}

/// P-058 W12 (Track B's batch 2): a mount's local paint is its own out, one entry per lifecycle event it ran, with the
/// trait's dispatch mode.
#[test]
fn a_ported_mount_paints_each_seed_with_its_event_and_mode() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("InvoiceList", "INIT")], payload: None });
    let outs = answered_by(&port, ok_answer);
    let Some(ClientOut::Mounted { seeds, .. }) = outs.iter().find(|out| matches!(out, ClientOut::Mounted { input: i, .. } if *i == input)) else {
        panic!("{outs:?}");
    };
    let named: Vec<_> = seeds.iter().map(|s| (s.trait_name.as_str(), s.event.as_str(), s.mode)).collect();
    assert_eq!(named, vec![("InvoiceList", "INIT", DispatchMode::PersistedAwaited)]);
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Local { input: i, .. } if *i == input)), "control: a mount paints as mounted only: {outs:?}");
}

/// P-058 W12 (Track B's batch 2): an input whose request failed names the orbital it was posted to.
#[test]
fn a_ported_input_whose_request_fails_names_its_orbital() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(add_invoice());
    let outs = answered_by(&port, || LegAnswer::Unreachable { message: "offline".into() });
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, orbital: Some(o), .. } if *i == input && o == "Books")),
        "{outs:?}"
    );
}

#[test]
fn control_an_input_that_fails_before_any_request_names_no_orbital() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Dispatch { trait_name: "Nowhere".into(), entity_id: None, event: "ADD".into(), payload: None });
    let outs = answered_by(&port, ok_answer);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, orbital: None, .. } if *i == input)), "{outs:?}");
}

fn tally_init() -> ClientIn {
    ClientIn::Dispatch { trait_name: "Tally".into(), entity_id: None, event: "INIT".into(), payload: None }
}

fn enter(key: &str, traits: &[&str]) -> ClientIn {
    ClientIn::Enter { route: None, mount_key: key.into(), traits: traits.iter().map(|t| t.to_string()).collect() }
}

fn release_posts(outs: &[ClientOut]) -> Vec<(u64, String)> {
    outs.iter().filter_map(|out| if let ClientOut::Post { ask, orbital, .. } = out { Some((*ask, orbital.clone())) } else { None }).collect()
}

/// P-058 W12: a page entered under a new key answers the traits that left, and the port posts the legs that release them
/// on their hosts; their answers fold nothing, and a failed one fails no input.
#[test]
fn a_ported_page_entered_under_a_new_key_releases_the_traits_the_old_page_held() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(enter("a", &["InvoiceList", "Tally"]));
    port.run(0);
    assert!(release_posts(&taken(&port)).is_empty(), "a first page releases nothing");
    let input = port.post(enter("b", &["Tally"]));
    port.run(0);
    let outs = taken(&port);
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Entered { input: i, left, .. } if *i == input && left == &["InvoiceList".to_string()])),
        "{outs:?}"
    );
    let posts = release_posts(&outs);
    assert_eq!(posts.iter().map(|(_, orbital)| orbital.as_str()).collect::<Vec<_>>(), ["Books"], "{outs:?}");
    port.post(ClientIn::Answer { ask: posts[0].0, answer: LegAnswer::Unreachable { message: "offline".into() } });
    port.run(0);
    let after = taken(&port);
    assert!(!after.iter().any(|out| matches!(out, ClientOut::Failed { .. } | ClientOut::Folded { .. })), "{after:?}");
}

/// P-058 W12: a page that closes posts the legs that release what it entered; a page closing after another entered
/// leaves nothing.
#[test]
fn a_ported_page_that_closes_releases_its_traits() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(enter("a", &["Tally"]));
    port.post(enter("b", &["Tally", "InvoiceList"]));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Leave { mount_key: Some("a".into()) });
    port.run(0);
    assert!(release_posts(&taken(&port)).is_empty(), "control: the page that entered first already left");
    port.post(ClientIn::Leave { mount_key: Some("b".into()) });
    port.run(0);
    let mut released: Vec<String> = release_posts(&taken(&port)).into_iter().map(|(_, orbital)| orbital).collect();
    released.sort();
    assert_eq!(released, ["Books", "Counter"]);
}

fn bus_frame(event: &str, trait_name: &str, target: Option<&str>) -> ClientIn {
    let mut frame = serde_json::json!({ "type": "bus", "event": event, "source": { "orbital": "Counter", "trait": trait_name } });
    if let Some(target) = target {
        frame["target"] = serde_json::json!(target);
    }
    ClientIn::FeedFrame { id: None, data: frame.to_string() }
}

fn responses_of(outs: &[ClientOut], input: u64) -> Vec<&EventResponse> {
    outs.iter()
        .flat_map(|out| match out {
            ClientOut::Folded { input: i, response } if *i == input => vec![&**response],
            ClientOut::Done { input: i, responses, .. } if *i == input => responses.iter().collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// P-058 step 11 (Track B's ask d): a live message of this client's own running call runs as the caller's own event while
/// that call is still in flight, and its done names what it folded.
#[test]
fn a_live_message_of_the_running_call_runs_as_the_callers_event_while_the_call_is_in_flight() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    let init = port.post(tally_init());
    let add = port.post(add_invoice());
    port.run(0);
    let first = taken(&port);
    assert!(first.iter().any(|out| matches!(out, ClientOut::Post { .. })), "the call is in flight: {first:?}");
    assert!(first.iter().any(|out| matches!(out, ClientOut::Done { input, item: None, .. } if *input == init)), "control: a dispatch's done names no frame: {first:?}");
    let live = port.post(bus_frame("COUNT", "Tally", Some("origin")));
    port.run(0);
    let outs = taken(&port);
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Done { input, item: Some(FeedFolded::Peer { event, target: crate::effects::LiveTarget::Origin, trait_name: Some(t) }), .. }
            if *input == live && event == "COUNT" && t == "Tally")),
        "{outs:?}"
    );
    assert!(responses_of(&outs, live).iter().any(|r| r.states.get("Tally").map(String::as_str) == Some("counting")), "{outs:?}");
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Done { input, .. } if *input == add)), "the call is still open: {outs:?}");
}

#[test]
fn control_a_peer_frame_of_the_same_event_reaches_listeners_only() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(tally_init());
    port.run(0);
    taken(&port);
    let live = port.post(bus_frame("COUNT", "Tally", None));
    port.run(0);
    let outs = taken(&port);
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Done { input, item: Some(FeedFolded::Peer { target: crate::effects::LiveTarget::Peers, trait_name: None, .. }), .. } if *input == live)),
        "{outs:?}"
    );
    assert!(!responses_of(&outs, live).iter().any(|r| r.states.get("Tally").map(String::as_str) == Some("counting")), "{outs:?}");
}

/// P-058 step 11 (Track B's ask g): a mount whose seed's own lifecycle event failed here names that seed.
#[test]
fn a_ported_mount_whose_seed_fails_here_names_the_seed() {
    let port = registered_port();
    let input = port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Nowhere", "INIT")], payload: None });
    port.run(0);
    let outs = taken(&port);
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, trait_name: Some(t), event: Some(e), .. } if *i == input && t == "Nowhere" && e == "INIT")),
        "{outs:?}"
    );
}

#[test]
fn control_a_failed_dispatch_names_no_seed() {
    let port = registered_port();
    let input = port.post(ClientIn::Dispatch { trait_name: "Nowhere".into(), entity_id: None, event: "INIT".into(), payload: None });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, trait_name: None, event: None, .. } if *i == input)), "{outs:?}");
}

/// Track B's ask p: a fold reports the state each `state` op of the answer moved, since a host paints states only from
/// what an out reports.
#[test]
fn a_folded_answer_reports_the_states_its_state_ops_moved() {
    let folded = loaded_with(vec![crate::effects::frame_delta::FrameOp::State { frame: "Loader".into(), state: "ready".into() }]);
    assert_eq!(folded.states.get("Loader").map(String::as_str), Some("ready"), "{folded:?}");
}

#[test]
fn control_an_answer_with_no_state_op_reports_no_state_it_did_not_move() {
    let folded = loaded_with(Vec::new());
    assert!(!folded.states.contains_key("Loader"), "{folded:?}");
}

/// Track B's ask p: a host whose record is not versioned answers `states`; the states the fold adopts from them are
/// reported too.
#[test]
fn a_folded_answer_reports_the_states_it_adopted_from_an_unversioned_host() {
    let folded = loaded_by(EventResponse { success: true, states: [("Loader".to_string(), "ready".to_string())].into_iter().collect(), ..Default::default() });
    assert_eq!(folded.states.get("Loader").map(String::as_str), Some("ready"), "{folded:?}");
}

fn loaded_with(ops: Vec<crate::effects::frame_delta::FrameOp>) -> EventResponse {
    let frames = (!ops.is_empty()).then(|| crate::effects::frame_delta::FrameDelta { from: 0, to: 1, ops, ..Default::default() });
    loaded_by(EventResponse { success: true, frames, ..Default::default() })
}

fn loaded_by(answer: EventResponse) -> EventResponse {
    let port = ClientPort::new(shop_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Dispatch { trait_name: "Lister".into(), entity_id: None, event: "LOAD".into(), payload: None });
    let outs = answered_by(&port, || as_http(Ok(answer.clone())));
    outs.iter()
        .find_map(|out| if let ClientOut::Folded { input: i, response } = out { (*i == input).then(|| (**response).clone()) } else { None })
        .unwrap_or_else(|| panic!("no fold: {outs:?}"))
}

fn books_in_two_locales() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "books", "locales": ["en", "sl"], "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "invoices",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "InvoiceList", "linkedEntity": "Invoice",
                  "stateMachine": {
                    "states": [{ "name": "browsing", "isInitial": true }],
                    "transitions": [
                        { "from": "browsing", "to": "browsing", "event": "ADD", "effects": [["persist", "create", "Invoice", {}]] }] } }]
        }]
    }))
    .unwrap()
}

fn posted_locales(outs: &[ClientOut]) -> Vec<(u64, Option<String>)> {
    outs.iter().filter_map(|out| if let ClientOut::Post { ask, leg, .. } = out { Some((*ask, leg.locale.clone())) } else { None }).collect()
}

/// P-058 step 11 (Track B's ask h): every leg carries the page's locale in force when its input was posted; a locale
/// change is ordered with the dispatches around it.
#[test]
fn a_ported_leg_carries_the_page_locale_its_input_was_posted_under() {
    let port = ClientPort::new(books_in_two_locales(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(add_invoice());
    port.post(add_invoice());
    port.post(ClientIn::ViewerLocale { locale: Some("sl".into()) });
    port.post(add_invoice());
    let mut locales = Vec::new();
    port.run(0);
    loop {
        let posted = posted_locales(&taken(&port));
        if posted.is_empty() {
            break;
        }
        for (ask, locale) in posted {
            locales.push(locale);
            port.post(ClientIn::Answer { ask, answer: ok_answer() });
        }
        port.run(0);
    }
    assert_eq!(locales, vec![None, None, Some("sl".to_string())], "control: the two legs queued before the change keep the old locale");
}

#[test]
fn edge_a_locale_the_program_does_not_declare_fails_its_input() {
    let port = ClientPort::new(books_in_two_locales(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    let input = port.post(ClientIn::ViewerLocale { locale: Some("fr".into()) });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, .. } if *i == input)), "{outs:?}");
}

/// P-058 step 11 (Track B's ask i): a host that declares it has no host gets the local paint and no post, and the input
/// settles.
#[test]
fn a_port_whose_host_declares_no_host_paints_and_settles_without_posting() {
    let port = ClientPort::new(books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(add_invoice());
    port.run(0);
    let mut outs = taken(&port);
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.run(0);
    let later = taken(&port);
    assert!(!later.iter().any(|out| matches!(out, ClientOut::Local { .. })), "it painted before the answer: {later:?}");
    outs.extend(later);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Local { input: i, .. } if *i == input)), "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)), "{outs:?}");
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Post { .. })), "{outs:?}");
}

#[test]
fn control_no_host_answers_only_the_register() {
    let port = registered_port();
    port.post(add_invoice());
    port.run(0);
    let ask = taken(&port).into_iter().find_map(|out| if let ClientOut::Post { ask, .. } = out { Some(ask) } else { None }).unwrap();
    port.post(ClientIn::Answer { ask, answer: LegAnswer::NoHost });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { .. })), "{outs:?}");
}

/// P-058 step 11 (Track B's ask j): an emit raised on the page outside any trait runs its source trait's own arm, then
/// every other listener hears it.
#[test]
fn a_page_emit_runs_its_source_traits_own_arm() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(tally_init());
    port.run(0);
    taken(&port);
    let source = BusEventSource { r#trait: Some("Tally".into()), ..Default::default() };
    let input = port.post(ClientIn::Emit { event: "COUNT".into(), payload: None, source: Some(source) });
    port.run(0);
    let outs = taken(&port);
    assert!(responses_of(&outs, input).iter().any(|r| r.states.get("Tally").map(String::as_str) == Some("counting")), "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)), "{outs:?}");
}

#[test]
fn control_a_page_emit_with_no_source_reaches_listeners_only() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(tally_init());
    port.run(0);
    taken(&port);
    let input = port.post(ClientIn::Emit { event: "COUNT".into(), payload: None, source: None });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)), "{outs:?}");
    assert!(!responses_of(&outs, input).iter().any(|r| r.states.get("Tally").map(String::as_str) == Some("counting")), "{outs:?}");
}

/// P-058 step 11 (Track B's ask k): a ported dispatch's local paint carries the hops it ran, as the legacy wire did, for
/// the host's transition observer, once the host declares it observes transitions.
#[test]
fn a_ported_dispatchs_local_paint_carries_the_hops_it_ran() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.kernel().set_observes_transitions(true);
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    let input = port.post(tally_init());
    port.run(0);
    let outs = taken(&port);
    let Some(ClientOut::Local { responses, .. }) = outs.iter().find(|out| matches!(out, ClientOut::Local { input: i, .. } if *i == input)) else {
        panic!("{outs:?}");
    };
    let hops = responses[0].transitions.as_ref().expect("the local paint names its hops");
    assert!(hops.iter().any(|hop| hop.trait_name == "Tally" && hop.event.as_deref() == Some("INIT")), "{hops:?}");
}

fn wakes(outs: &[ClientOut]) -> Vec<Option<u64>> {
    outs.iter().filter_map(|out| if let ClientOut::NextWake { in_ms, .. } = out { Some(*in_ms) } else { None }).collect()
}

/// P-058 step 11 (Track B's ask l): a tick of a trait not on the page never asks for a wake, and every wake names the
/// next one, so a page's tick mounted after the clock started is woken at its beat.
#[test]
fn a_ported_tick_mounted_after_the_clock_started_is_woken_at_its_beat() {
    let schema = schema_of(vec![orbital("Main", "Note", vec![ticker_trait(ticks(QUIET_TICK)), listener_trait()])]);
    let port = ClientPort::new(schema, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "a".into(), traits: vec!["Listener".into()] });
    port.post(ClientIn::Wake { picture: true });
    port.run(0);
    let before = wakes(&taken(&port));
    assert!(!before.contains(&Some(0)), "control: a tick off the page asks for no wake now: {before:?}");
    port.post(ClientIn::Enter { route: None, mount_key: "b".into(), traits: vec!["Ticker".into(), "Listener".into()] });
    port.post(ClientIn::Wake { picture: true });
    port.run(0);
    port.post(ClientIn::Wake { picture: true });
    port.run(0);
    let named = wakes(&taken(&port));
    assert_eq!(named.last(), Some(&Some(1_000)), "the mounted tick is named at its beat: {named:?}");
}

/// A registered page of one `Drawer` whose ticks count into its row: `draw` every frame and `beat` every 100 ms, those of
/// them `named`.
fn drawn_port(named: &[&str], while_visible: bool) -> ClientPort {
    let ticks: Vec<serde_json::Value> = [("draw", serde_json::json!("frame")), ("beat", serde_json::json!(100))]
        .into_iter()
        .filter(|(name, _)| named.contains(name))
        .map(|(name, interval)| {
            let field = format!("@entity.{name}");
            serde_json::json!({ "name": name, "interval": interval, "whileVisible": while_visible, "effects": [["set", field, ["+", field, 1]]] })
        })
        .collect();
    let schema = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Count", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" },
                { "name": "draw", "type": "number", "default": 0 },
                { "name": "beat", "type": "number", "default": 0 }
            ] },
            "traits": [{
                "name": "Drawer", "linkedEntity": "Count", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] },
                "ticks": ticks
            }]
        }]
    }))
    .unwrap();
    let port = ClientPort::new(schema, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Drawer".into()] });
    port.post(ClientIn::Dispatch { trait_name: "Drawer".into(), entity_id: None, event: "INIT".into(), payload: None });
    port.run(0);
    port
}

fn named_wakes(outs: &[ClientOut]) -> Vec<(Option<u64>, bool)> {
    outs.iter().filter_map(|out| if let ClientOut::NextWake { in_ms, picture } = out { Some((*in_ms, *picture)) } else { None }).collect()
}

/// How often `draw` and `beat` ran in a wake at `now_ms`, and the wakes it named.
fn woken(port: &ClientPort, picture: bool, now_ms: u64) -> ([f64; 2], Vec<(Option<u64>, bool)>) {
    let counts = || {
        let row = serde_json::to_value(port.kernel().snapshot_trait("Drawer", None).entity).unwrap();
        ["draw", "beat"].map(|name| row[name].as_f64().unwrap_or(0.0))
    };
    taken(port);
    let before = counts();
    port.post(ClientIn::Wake { picture });
    port.run(now_ms);
    let after = counts();
    ([after[0] - before[0], after[1] - before[1]], named_wakes(&taken(port)))
}

/// EXEC-TICK-11: a `"frame"` tick asks for the next picture, never for a wake now, and asks again after each.
#[test]
fn a_frame_tick_waits_for_each_picture_the_host_draws() {
    let port = drawn_port(&["draw"], false);
    assert_eq!(named_wakes(&taken(&port)).last(), Some(&(None, true)), "nothing timed is due, a picture is waited for");
    for now in [16, 33, 50] {
        assert_eq!(woken(&port, true, now), ([1.0, 0.0], vec![(None, true)]), "one run and one new ask at {now}");
    }
}

/// EXEC-TICK-11: a timed wake between two pictures runs the timed tick alone, and a picture before the timed instant the
/// `"frame"` tick alone.
#[test]
fn a_timed_wake_runs_no_frame_tick_and_a_picture_runs_no_early_interval_tick() {
    let port = drawn_port(&["draw", "beat"], false);
    woken(&port, false, 0);
    assert_eq!(woken(&port, true, 40), ([1.0, 0.0], vec![(Some(60), true)]));
    assert_eq!(woken(&port, false, 100), ([0.0, 1.0], vec![(Some(100), true)]));
}

/// Control: a page whose ticks are all timed waits for no picture, and a picture runs none of them early.
#[test]
fn control_an_interval_tick_waits_for_no_picture() {
    let port = drawn_port(&["beat"], false);
    woken(&port, false, 0);
    assert_eq!(woken(&port, true, 40), ([0.0, 0.0], vec![(Some(60), false)]));
    assert_eq!(woken(&port, false, 100), ([0.0, 1.0], vec![(Some(100), false)]));
}

/// Control: a hidden page's `[visible]` `"frame"` tick asks for no picture, and asks again once the page is back.
#[test]
fn control_a_hidden_pages_visible_frame_tick_waits_for_no_picture() {
    let port = drawn_port(&["draw"], true);
    taken(&port);
    port.post(ClientIn::Presence { away: true, leaving: false });
    port.run(10);
    assert!(!named_wakes(&taken(&port)).last().unwrap().1, "a hidden page asks for no picture");
    port.post(ClientIn::Presence { away: false, leaving: false });
    port.run(20);
    assert!(named_wakes(&taken(&port)).last().unwrap().1, "back on screen it asks again");
}

/// A client `Editor` whose `autosave` tick runs `effects` beside a browser-stored `Notes`.
fn browser_store_ticker(effects: serde_json::Value) -> OrbitalSchema {
    browser_store_ticker_in(serde_json::json!([]), effects)
}

/// [`browser_store_ticker`] whose tick runs in `states` (every state when empty).
fn browser_store_ticker_in(states: serde_json::Value, effects: serde_json::Value) -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Draft", "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "saved", "type": "number" }] },
            "auxiliaryEntities": [
                { "name": "Notes", "persistence": "persistent", "read_policy": true, "create_policy": true, "update_policy": true, "delete_policy": true, "collection": "notes", "browser": true,
                  "fields": [{ "name": "id", "type": "string" }, { "name": "text", "type": "string" }] }
            ],
            "traits": [{
                "name": "Editor", "linkedEntity": "Draft", "dispatch": "client",
                "stateMachine": { "states": [{ "name": "editing", "isInitial": true }, { "name": "saving" }], "transitions": [] },
                "ticks": [{ "name": "autosave", "interval": "frame", "appliesTo": states, "effects": effects }]
            }]
        }]
    }))
    .unwrap()
}

fn woken_posts(effects: serde_json::Value) -> Vec<(String, crate::effects::response::EventRequest)> {
    let port = ClientPort::new(browser_store_ticker(effects), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Editor".into()] });
    port.post(ClientIn::Wake { picture: true });
    port.run(0);
    taken(&port)
        .into_iter()
        .filter_map(|out| if let ClientOut::Post { orbital, leg, .. } = out { Some((orbital, *leg)) } else { None })
        .collect()
}

/// P-058 step 12 (Track B's tick-browser-store): a woken tick's own write to browser-stored data is posted as its
/// `runTick` leg, so the host that owns the store applies it; the frame used to keep the leg and the port dropped it.
#[test]
fn a_woken_tick_posts_its_browser_store_write_as_its_run_tick_leg() {
    let posts = woken_posts(serde_json::json!([["persist", "create", "Notes", { "text": "x" }]]));
    assert_eq!(posts.len(), 1, "{posts:?}");
    let (orbital, leg) = &posts[0];
    assert_eq!(orbital, "Main");
    let run_tick = leg.run_tick.as_ref().expect("a runTick leg");
    assert_eq!((run_tick.trait_name.as_str(), run_tick.tick.as_str()), ("Editor", "autosave"));
}

#[test]
fn control_a_woken_tick_that_writes_only_its_frame_posts_nothing() {
    assert!(woken_posts(serde_json::json!([["set", "@entity.saved", 1]])).is_empty());
}

fn routed_program() -> OrbitalSchema {
    let shows = |title: &str| {
        serde_json::json!([
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": title }]] }
        ])
    };
    from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "locales": ["en", "ar"], "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "ListTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": shows("list") } },
                { "name": "DetailTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": shows("@payload.id") } }
            ],
            "pages": [
                { "name": "ListPage", "path": "/notes", "traits": [{ "ref": "ListTrait" }] },
                { "name": "DetailPage", "path": "/notes/:id", "traits": [{ "ref": "DetailTrait" }] },
                { "name": "ArabicList", "path": "/ar/notes", "traits": [{ "ref": "ListTrait" }] },
                { "name": "MissingPage", "path": "/missing", "isNotFound": true, "traits": [{ "ref": "ListTrait" }] }
            ]
        }]
    }))
    .unwrap()
}

fn routed_port() -> ClientPort {
    let port = ClientPort::new(routed_program(), "nav-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.run(0);
    taken(&port);
    port
}

fn navigate(path: &str) -> ClientIn {
    ClientIn::Navigate { path: path.into(), params: None, crumb: None, replace: None }
}

#[test]
fn a_route_id_with_a_space_opens_the_record_by_address_and_by_a_click() {
    let id = |outs: &[ClientOut]| pages_opened(outs).iter().map(|(_, _, params)| serde_json::json!(params)["id"].clone()).collect::<Vec<_>>();
    let port = routed_port();
    port.post(navigate("/notes/Task%20Id%201"));
    port.run(0);
    assert_eq!(id(&taken(&port)), ["Task Id 1"], "opened by its address");

    let port = routed_port();
    port.post(ClientIn::Navigate { path: "/notes/Task%20Id%201".into(), params: Some(serde_json::from_value::<Value>(serde_json::json!({ "id": "Task Id 1" })).unwrap()), crumb: None, replace: None });
    port.run(0);
    assert_eq!(id(&taken(&port)), ["Task Id 1"], "opened by a click");
    // The host's bar changed, and says so.
    port.post(navigate("/notes/Task%20Id%201"));
    port.run(0);
    assert!(id(&taken(&port)).is_empty(), "the address the click left is the page that is open");
}

/// The page each `Page` out names, with its history step and params.
fn pages_opened(outs: &[ClientOut]) -> Vec<(Option<String>, HistoryStep, Value)> {
    outs.iter()
        .filter_map(|out| if let ClientOut::Page { page, history, params, .. } = out { Some((page.clone(), *history, params.clone())) } else { None })
        .collect()
}

fn seeds_mounted(outs: &[ClientOut]) -> Vec<String> {
    outs.iter()
        .filter_map(|out| if let ClientOut::Mounted { seeds, .. } = out { Some(seeds.iter().map(|seed| seed.trait_name.clone()).collect::<Vec<_>>()) } else { None })
        .flatten()
        .collect()
}

/// P-058 W19b-5: a port host opens pages by path; the kernel resolves the page and its params, keeps the history,
/// enters and mounts the page, and tells the host how to move its address.
#[test]
fn a_ported_navigate_opens_the_page_the_kernel_resolves_and_mounts_it() {
    let port = routed_port();
    port.post(navigate("/notes"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs), [(Some("ListPage".to_string()), HistoryStep::Replace, Value::object(ValueMap::default()))], "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
    port.post(navigate("/notes/42"));
    port.run(0);
    let outs = taken(&port);
    let mut id = ValueMap::default();
    id.insert("id".into(), Value::string("42"));
    assert_eq!(pages_opened(&outs), [(Some("DetailPage".to_string()), HistoryStep::Push, Value::object(id))], "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["DetailTrait"], "{outs:?}");
    port.post(ClientIn::Back);
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs), [(Some("ListPage".to_string()), HistoryStep::Back, Value::object(ValueMap::default()))], "back returns to the page left: {outs:?}");
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
}

/// The page's params are its seeds' lifecycle payload, as a host mounting the page itself passes them.
#[test]
fn a_ported_navigate_mounts_the_page_with_its_params_as_the_payload() {
    let port = ClientPort::new(routed_program(), "nav-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.post(navigate("/notes/42"));
    port.run(0);
    let outs = taken(&port);
    let painted = serde_json::to_string(&outs.iter().find_map(|out| if let ClientOut::Mounted { seeds, .. } = out { Some(seeds.clone()) } else { None })).unwrap();
    assert!(painted.contains("\"title\":\"42\""), "{painted}");
}

/// Control: the open page with the same params opens nothing; explicit params win over the route's.
#[test]
fn control_a_ported_navigate_to_the_open_page_opens_nothing() {
    let port = routed_port();
    port.post(navigate("/notes/42"));
    port.run(0);
    taken(&port);
    let input = port.post(navigate("/notes/42"));
    port.run(0);
    let outs = taken(&port);
    assert!(pages_opened(&outs).is_empty() && seeds_mounted(&outs).is_empty(), "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)), "{outs:?}");
    port.post(ClientIn::Navigate { path: "/notes/42".into(), params: Some(serde_json::from_value::<Value>(serde_json::json!({ "id": "7" })).unwrap()), crumb: None, replace: None });
    port.run(0);
    let outs = taken(&port);
    let mut id = ValueMap::default();
    id.insert("id".into(), Value::string("7"));
    assert_eq!(pages_opened(&outs), [(Some("DetailPage".to_string()), HistoryStep::Push, Value::object(id))], "explicit params win: {outs:?}");
}

/// A replacing navigation to a `?query` path on the open page rewrites its address in place: one `Page` out answering a
/// `Replace` for the same page and the whole new path, no mount; a second `?` rewrites from the page's path, not from
/// the first query. Control: the same without `replace` opens nothing (the page and params are the open ones).
#[test]
fn a_replacing_query_navigation_rewrites_the_open_address_without_mounting_and_control_a_push_opens_nothing() {
    let port = routed_port();
    port.post(navigate("/notes/42"));
    port.run(0);
    taken(&port);
    let replace = |path: &str| ClientIn::Navigate { path: path.into(), params: None, crumb: None, replace: Some(true) };
    let paths = |outs: &[ClientOut]| -> Vec<(String, HistoryStep)> {
        outs.iter().filter_map(|out| if let ClientOut::Page { path, history, .. } = out { Some((path.clone(), *history)) } else { None }).collect()
    };
    port.post(ClientIn::Navigate { path: "?open=task:7".into(), params: None, crumb: None, replace: None });
    port.run(0);
    let outs = taken(&port);
    assert!(pages_opened(&outs).is_empty() && seeds_mounted(&outs).is_empty(), "control: {outs:?}");
    port.post(replace("?open=task:7"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(paths(&outs), [("/notes/42?open=task:7".to_string(), HistoryStep::Replace)], "{outs:?}");
    assert_eq!(pages_opened(&outs)[0].0.as_deref(), Some("DetailPage"), "{outs:?}");
    assert!(seeds_mounted(&outs).is_empty(), "no mount, so no new INIT: {outs:?}");
    port.post(replace("?tab=b"));
    port.run(0);
    assert_eq!(paths(&taken(&port)), [("/notes/42?tab=b".to_string(), HistoryStep::Replace)]);
    port.post(replace("?"));
    port.run(0);
    assert_eq!(paths(&taken(&port)), [("/notes/42".to_string(), HistoryStep::Replace)], "an empty `?` removes the query");
}

/// A `?` path with no page open has no path to take: the input fails. Control: a replace to another path of another page
/// still opens that page and mounts it.
#[test]
fn a_query_navigation_with_no_page_open_fails_and_control_a_replace_to_another_page_mounts_it() {
    let port = routed_port();
    let input = port.post(ClientIn::Navigate { path: "?open=1".into(), params: None, crumb: None, replace: Some(true) });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, .. } if *i == input)), "{outs:?}");
    port.post(ClientIn::Navigate { path: "/notes".into(), params: None, crumb: None, replace: Some(true) });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs).len(), 1, "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
}

/// Edge: an unmatched path opens the declared not-found page; an address the host moved itself asks no address
/// change; back with no page before fails its input.
#[test]
fn edge_a_ported_unmatched_path_opens_the_not_found_page_and_back_with_no_history_fails() {
    let port = routed_port();
    let input = port.post(ClientIn::Back);
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, .. } if *i == input)), "{outs:?}");
    port.post(navigate("/nowhere"));
    port.run(0);
    let outs = taken(&port);
    assert!(
        outs.iter().any(|out| matches!(out, ClientOut::Page { page: Some(page), not_found: true, .. } if page == "MissingPage")),
        "{outs:?}"
    );
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "the page's own traits start: {outs:?}");
    port.post(ClientIn::Location { path: "/notes".into() });
    port.run(0);
    assert_eq!(pages_opened(&taken(&port)), [(Some("ListPage".to_string()), HistoryStep::Keep, Value::object(ValueMap::default()))]);
}

/// The route's locale is followed when a page opens (the native `navigating_sets_the_viewer_locale_from_the_route`).
#[test]
fn a_ported_navigate_follows_the_routes_locale() {
    let port = routed_port();
    port.post(navigate("/ar/notes"));
    port.run(0);
    taken(&port);
    assert_eq!(port.kernel().effective_locale().as_deref(), Some("ar"));
}

/// The start page is the kernel's: with no `[initial]` page, the first route page.
#[test]
fn a_ported_start_opens_the_programs_first_page() {
    let port = routed_port();
    port.post(ClientIn::Start);
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs), [(Some("ListPage".to_string()), HistoryStep::Replace, Value::object(ValueMap::default()))], "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
}

fn two_orbital_port() -> ClientPort {
    let shows = |title: &str| {
        serde_json::json!([
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": title }]] }
        ])
    };
    let client_trait = |name: &str| {
        serde_json::json!({ "name": name, "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": shows(name) } })
    };
    let entity = |name: &str| serde_json::json!({ "name": name, "fields": [{ "name": "id", "type": "string" }] });
    let program = from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [
            {
                "name": "Main", "entity": entity("Note"), "traits": [client_trait("MainTrait")],
                "pages": [{ "name": "ListPage", "path": "/notes", "traits": [{ "ref": "MainTrait" }] }]
            },
            {
                "name": "Other", "entity": entity("Thing"), "traits": [client_trait("OtherTrait")],
                "pages": [
                    { "name": "OtherFirst", "path": "/other-a", "traits": [{ "ref": "OtherTrait" }] },
                    { "name": "OtherInitial", "path": "/other-b", "isInitial": true, "traits": [{ "ref": "OtherTrait" }] }
                ]
            }
        ]
    }))
    .unwrap();
    let port = ClientPort::new(program, "orbital-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.run(0);
    taken(&port);
    port
}

/// An orbital opens on its own first page by the rule `Start` uses for the program; an unknown orbital fails the input.
#[test]
fn a_ported_open_orbital_opens_that_orbitals_initial_page_else_its_first() {
    let port = two_orbital_port();
    port.post(ClientIn::OpenOrbital { orbital: "Other".into() });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs), [(Some("OtherInitial".to_string()), HistoryStep::Replace, Value::object(ValueMap::default()))], "the first page opened replaces the host's entry: {outs:?}");
    assert_eq!(seeds_mounted(&outs), ["OtherTrait"], "{outs:?}");
    port.post(ClientIn::OpenOrbital { orbital: "Main".into() });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs).into_iter().map(|(page, step, _)| (page, step)).collect::<Vec<_>>(), [(Some("ListPage".to_string()), HistoryStep::Push)], "a later orbital pushes: {outs:?}");
    let input = port.post(ClientIn::OpenOrbital { orbital: "Nope".into() });
    port.run(0);
    let outs = taken(&port);
    assert!(pages_opened(&outs).is_empty() && outs.iter().any(|o| matches!(o, ClientOut::Failed { input: i, .. } if *i == input)), "{outs:?}");
}

/// A changed viewer enters the open page again as a new mount, keeping the address; control: with no page open it
/// opens nothing.
#[test]
fn a_ported_viewer_change_mounts_the_open_page_again() {
    let port = routed_port();
    let input = port.post(ClientIn::ViewerChanged);
    port.run(0);
    let outs = taken(&port);
    assert!(pages_opened(&outs).is_empty() && outs.iter().any(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input)), "{outs:?}");
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::ViewerChanged);
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs), [(Some("ListPage".to_string()), HistoryStep::Keep, Value::object(ValueMap::default()))], "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "the page runs from the top: {outs:?}");
}

/// G-ORB-668 (EXEC-DIST-18): a persona switch or an ended session changes the viewer; the page it enters again runs its
/// `INIT` with the params the page was mounted with, as on its first mount.
#[test]
fn g_orb_668_a_ported_viewer_change_mounts_a_parameterised_page_again_with_its_params() {
    let port = routed_port();
    port.post(navigate("/notes/42"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::ViewerChanged);
    port.run(0);
    let outs = taken(&port);
    let mut id = ValueMap::default();
    id.insert("id".into(), Value::string("42"));
    assert_eq!(pages_opened(&outs), [(Some("DetailPage".to_string()), HistoryStep::Keep, Value::object(id))], "{outs:?}");
    let painted = serde_json::to_string(&outs.iter().find_map(|out| if let ClientOut::Mounted { seeds, .. } = out { Some(seeds.clone()) } else { None })).unwrap();
    assert!(painted.contains("\"title\":\"42\""), "the second INIT carries the route params: {painted}");
}

/// The host's own sign-in route is no program page: the port names it so, mounts nothing, and back leaves it.
#[test]
fn a_ported_navigate_to_the_host_sign_in_route_names_the_hosts_screen() {
    let port = routed_port();
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(navigate("/login"));
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Page { host_sign_in: true, page: None, history: HistoryStep::Push, .. })), "{outs:?}");
    assert!(seeds_mounted(&outs).is_empty(), "{outs:?}");
    port.post(ClientIn::Back);
    port.run(0);
    assert_eq!(pages_opened(&taken(&port)), [(Some("ListPage".to_string()), HistoryStep::Back, Value::object(ValueMap::default()))]);
}

fn lazy_routed_port() -> ClientPort {
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program["lazyPages"] = serde_json::json!([{ "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb", "traits": [{ "name": "LateTrait", "dispatchMode": "hybridClientOnly", "embeds": [] }] }]);
    let port = ClientPort::new(from_json_value(&program).unwrap(), "nav-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.run(0);
    taken(&port);
    port
}

fn late_program_text() -> String {
    serde_json::json!({
        "name": "Late", "typeContractVersion": 1, "orbitals": [{
            "name": "Late",
            "entity": { "name": "Memo", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "LateTrait", "dispatch": "client", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", { "type": "page-header", "title": "late" }]] }
            ] } }],
            "pages": [{ "name": "LatePage", "path": "/late", "traits": [{ "ref": "LateTrait" }] }]
        }]
    })
    .to_string()
}

/// A page whose program is lazy and whose host reads files asynchronously: the port asks the host to read the file,
/// opens nothing until it answers, then loads the program and opens and mounts the page.
#[test]
fn a_ported_navigate_to_a_lazy_page_asks_the_host_to_read_it_then_opens_it() {
    let port = lazy_routed_port();
    port.post(navigate("/late"));
    port.run(0);
    let outs = taken(&port);
    let ask = outs.iter().find_map(|out| if let ClientOut::ReadLazy { ask, files } = out { Some((*ask, files.clone())) } else { None });
    let (ask, files) = ask.unwrap_or_else(|| panic!("the port asks for the lazy file: {outs:?} pending {:?}", port.kernel().embedded.kernel().lazy_pending()));
    assert_eq!(files, ["lazy/Late.orb"]);
    assert!(pages_opened(&outs).is_empty(), "nothing opens before the program is read: {outs:?}");
    port.post(ClientIn::LazyRead { ask, answers: vec![LazyAnswer::Read { text: late_program_text(), islands: Vec::new() }] });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs), [(Some("LatePage".to_string()), HistoryStep::Replace, Value::object(ValueMap::default()))], "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["LateTrait"], "{outs:?}");
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(navigate("/late"));
    port.run(0);
    let outs = taken(&port);
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::ReadLazy { .. })), "a loaded program is read once: {outs:?}");
    assert_eq!(pages_opened(&outs).len(), 1, "{outs:?}");
}

fn lazy_page_opened(program: String) -> ClientPort {
    let port = lazy_routed_port();
    port.post(navigate("/late"));
    port.run(0);
    let ask = taken(&port).iter().find_map(|out| if let ClientOut::ReadLazy { ask, .. } = out { Some(*ask) } else { None }).unwrap();
    port.post(ClientIn::LazyRead { ask, answers: vec![LazyAnswer::Read { text: program, islands: Vec::new() }] });
    port.run(0);
    taken(&port);
    port
}

fn memo_reference() -> orbital_core_base::row_set::RowSetRef {
    orbital_core_base::row_set::RowSetRef { entity_type: "Memo".into(), ids: vec!["m1".into()], total: 1, query: Default::default() }
}

/// A lazy page's server-held entity is the server's once its program loads, as a boot entity is.
#[test]
fn a_lazy_pages_server_held_rows_are_resolved_by_the_server() {
    let port = lazy_page_opened(late_program_text());
    let refused = port.kernel().resolve_rows_through(&memo_reference(), None).unwrap_err();
    assert!(refused.contains("held by a server"), "{refused}");
    assert!(port.kernel().held_rows("Memo").is_none());
    assert!(!port.kernel().held_tables().iter().any(|(name, _)| name == "Memo"));
}

#[test]
fn control_a_lazy_pages_client_resident_rows_are_resolved_here() {
    let mut program: serde_json::Value = serde_json::from_str(&late_program_text()).unwrap();
    program["orbitals"][0]["entity"]["persistence"] = serde_json::json!("runtime");
    let port = lazy_page_opened(program.to_string());
    let row = Value::object([("id".to_string().into(), Value::string("m1".to_string()))].into_iter().collect::<ValueMap>());
    port.kernel().seed("Memo", vec![row]).unwrap();
    assert_eq!(port.kernel().resolve_rows_through(&memo_reference(), None).unwrap().rows.len(), 1);
    assert!(port.kernel().held_tables().iter().any(|(name, rows)| name == "Memo" && rows.len() == 1));
}

/// Edge: a lazy file the host could not read fails the navigation by name and opens nothing; control: an eager page
/// asks for no file.
#[test]
fn edge_an_unreadable_lazy_file_fails_the_navigation_and_an_eager_page_asks_for_none() {
    let port = lazy_routed_port();
    let input = port.post(navigate("/late"));
    port.run(0);
    let ask = taken(&port).iter().find_map(|out| if let ClientOut::ReadLazy { ask, .. } = out { Some(*ask) } else { None }).unwrap();
    port.post(ClientIn::LazyRead { ask, answers: vec![LazyAnswer::Unreadable { message: "404".into() }] });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { input: i, message, .. } if *i == input && message.contains("/late") && message.contains("404"))), "{outs:?}");
    assert!(pages_opened(&outs).is_empty(), "{outs:?}");
    port.post(navigate("/notes"));
    port.run(0);
    let outs = taken(&port);
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::ReadLazy { .. })) && pages_opened(&outs).len() == 1, "{outs:?}");
}

/// The page opened names the traits of the page left that no longer run, so the host clears their paint; control: the
/// first page opened leaves none.
#[test]
fn a_ported_page_names_the_traits_its_predecessor_left() {
    let port = routed_port();
    port.post(navigate("/notes"));
    port.run(0);
    let first = taken(&port);
    assert!(first.iter().any(|out| matches!(out, ClientOut::Page { left, .. } if left.is_empty())), "{first:?}");
    port.post(navigate("/notes/7"));
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Page { left, .. } if left == &["ListTrait".to_string()])), "{outs:?}");
}

fn trail_of(outs: &[ClientOut]) -> Option<Vec<(String, String)>> {
    outs.iter().rev().find_map(|out| match out {
        ClientOut::Page { trail, .. } | ClientOut::Trail { trail, .. } => Some(trail.iter().map(|c| (c.href.clone(), c.label.clone())).collect()),
        _ => None,
    })
}

fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries.iter().map(|(h, l)| (h.to_string(), l.to_string())).collect()
}

/// EXEC-NAV-1: the port keeps each orbital's trail: a deep link starts from the page's declared ancestors, a crumbed navigate names
/// its entry, and `navigate-back` opens the entry before the last, popping the history when it is the page left.
#[test]
fn a_ported_trail_starts_from_the_ancestors_and_navigate_back_follows_it() {
    let port = routed_port();
    port.post(navigate("/notes/42"));
    port.run(0);
    assert_eq!(trail_of(&taken(&port)), Some(pairs(&[("/notes", "ListPage"), ("/notes/42", "DetailPage")])));
    port.post(ClientIn::NavigateBack);
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs), [(Some("ListPage".to_string()), HistoryStep::Push, Value::object(ValueMap::default()))], "{outs:?}");
    assert_eq!(trail_of(&outs), Some(pairs(&[("/notes", "ListPage")])));
    port.post(ClientIn::Navigate { path: "/notes/7".into(), params: None, crumb: Some("Groceries".into()), replace: None });
    port.run(0);
    assert_eq!(trail_of(&taken(&port)), Some(pairs(&[("/notes", "ListPage"), ("/notes/7", "Groceries")])));
    port.post(ClientIn::NavigateBack);
    port.run(0);
    let outs = taken(&port);
    assert_eq!(pages_opened(&outs).first().map(|(_, step, _)| *step), Some(HistoryStep::Back), "the page left is popped: {outs:?}");
}

/// The open page relabels its entry, the shell's navigation items label the entries that have no label of their own,
/// and a later start takes the kept trails; edge: `navigate-back` from a trail's first page opens nothing.
#[test]
fn a_ported_trail_takes_labels_and_kept_trails_and_edge_back_from_the_root_opens_nothing() {
    let port = routed_port();
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::NavigateBack);
    port.run(0);
    assert!(pages_opened(&taken(&port)).is_empty());
    port.post(navigate("/notes/42"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::NavLabel { label: "Shopping".into() });
    port.post(ClientIn::NavItems { items: vec![NavItem { href: "/notes".into(), label: "All notes".into() }] });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(trail_of(&outs), Some(pairs(&[("/notes", "All notes"), ("/notes/42", "Shopping")])));
    let kept = outs.iter().rev().find_map(|out| if let ClientOut::KeepTrails { trails } = out { Some(trails.clone()) } else { None }).expect("trails kept");

    let next = routed_port();
    next.post(ClientIn::Kept { identity: None, locale: None, trails: Some(kept), unread: None });
    next.post(navigate("/notes/42"));
    next.run(0);
    assert_eq!(trail_of(&taken(&next)), Some(pairs(&[("/notes", "ListPage"), ("/notes/42", "Shopping")])), "kept labels return; item labels are the shell's to send again");
}

fn gated_port() -> ClientPort {
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program["site"] = serde_json::json!({ "signIn": "/notes" });
    program["orbitals"][0]["pages"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Vault", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "DetailTrait" }] }));
    let port = ClientPort::new(from_json_value(&program).unwrap(), "gate-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.run(0);
    taken(&port);
    port
}

fn verdicts(outs: &[ClientOut]) -> Vec<(Option<String>, &'static str)> {
    use crate::kernel::page_circuit::PageAccessVerdict as V;
    outs.iter()
        .filter_map(|out| match out {
            ClientOut::Page { page, access, .. } => Some((page.clone(), match access { V::Admitted { .. } => "admitted", V::Denied { .. } => "denied", V::Pending => "pending" })),
            _ => None,
        })
        .collect()
}

/// A client kernel decides an `access: authenticated` page from whether its host holds a credential: until the host
/// says, the page is pending and mounts nothing; a held credential opens it where it waits.
#[test]
fn a_ported_gated_page_waits_for_the_hosts_credential_then_opens() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(navigate("/vault"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("Vault".to_string()), "pending")]);
    assert!(seeds_mounted(&outs).is_empty(), "{outs:?}");
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("Vault".to_string()), "admitted")]);
    assert_eq!(seeds_mounted(&outs), ["DetailTrait"]);
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    assert!(verdicts(&taken(&port)).is_empty(), "control: an unchanged credential opens nothing");
}

/// A kept identity is not a credential: while the host restores its sign-in the gated page sends no mount.
#[test]
fn a_client_holding_an_unconfirmed_credential_sends_no_mount_until_the_viewer_is_known() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Kept { identity: Some(from_json_value(&serde_json::json!({ "user": { "id": "u1" } })).unwrap()), locale: None, trails: None, unread: None });
    port.post(ClientIn::Credential { credential: HostCredential::Restoring, subject: None });
    port.post(navigate("/vault"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("Vault".to_string()), "pending")]);
    assert!(seeds_mounted(&outs).is_empty(), "{outs:?}");
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: Some("u1".into()) });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("Vault".to_string()), "admitted")]);
    assert_eq!(seeds_mounted(&outs), ["DetailTrait"]);
}

#[test]
fn a_client_with_no_credential_mounts_as_the_visitor_at_once() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.post(navigate("/notes"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("ListPage".to_string()), "admitted")]);
    assert_eq!(seeds_mounted(&outs), ["ListTrait"]);
}

/// The wait the port last named in its outs, if it named one.
fn wake_named(outs: &[ClientOut]) -> Option<Option<u64>> {
    outs.iter().rev().find_map(|out| if let ClientOut::NextWake { in_ms, .. } = out { Some(*in_ms) } else { None })
}

/// G-CROSS-1302: a page asked for while the host still reads its kept store waits for the answer, then opens; the
/// credential told meanwhile is heard. Control: a host that never says it is reading opens the page at once.
#[test]
fn g_cross_1302_a_page_waits_for_the_kept_store_its_host_is_reading() {
    let port = routed_port();
    port.post(ClientIn::KeptPending);
    port.post(navigate("/notes"));
    port.run(0);
    assert!(pages_opened(&taken(&port)).is_empty(), "no page opens before the kept store is read");
    port.post(ClientIn::Kept { identity: None, locale: None, trails: None, unread: None });
    port.run(10);
    let outs = taken(&port);
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
    let control = routed_port();
    control.post(navigate("/notes"));
    control.run(0);
    assert_eq!(seeds_mounted(&taken(&control)), ["ListTrait"], "control: nothing is being read");
}

/// G-CROSS-1302: a kept store that never answers does not keep the page blank: the port names the wake itself and opens
/// the page when it comes. Control: just before it the page still waits.
#[test]
fn g_cross_1302_a_kept_store_that_never_answers_does_not_keep_the_page_closed() {
    let port = routed_port();
    port.post(ClientIn::KeptPending);
    port.post(navigate("/notes"));
    port.run(100);
    assert_eq!(wake_named(&taken(&port)), Some(Some(super::port::KEPT_WAIT_MS)), "the kernel asks to be woken for its own deadline");
    port.run(100 + super::port::KEPT_WAIT_MS - 1);
    assert!(pages_opened(&taken(&port)).is_empty(), "control: the wait is not over");
    port.run(100 + super::port::KEPT_WAIT_MS);
    let outs = taken(&port);
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { message, .. } if message.contains("did not answer"))), "the wait is reported: {outs:?}");
    port.post(ClientIn::Kept { identity: None, locale: None, trails: None, unread: None });
    port.run(9_000);
    let late = taken(&port);
    assert!(seeds_mounted(&late).is_empty(), "edge: an answer that comes late opens nothing twice: {late:?}");
    assert!(late.iter().any(|out| matches!(out, ClientOut::Done { .. })), "edge: it is still taken: {late:?}");
}

fn reported_unanswered(outs: &[ClientOut]) -> bool {
    outs.iter().any(|out| matches!(out, ClientOut::Failed { message, .. } if message.contains("did not answer")))
}

fn kept_locale(code: &str) -> ClientIn {
    ClientIn::Kept { identity: None, locale: Some(code.into()), trails: None, unread: None }
}

/// G-CROSS-1304: an answer posted before the run that passes the deadline is taken first, not timed out; the page opens
/// once, in the kept locale.
#[test]
fn g_cross_1304_a_kept_answer_posted_before_a_late_run_is_taken_not_timed_out() {
    let port = routed_port();
    port.post(ClientIn::KeptPending);
    port.post(navigate("/notes"));
    port.run(100);
    taken(&port);
    port.post(kept_locale("ar"));
    port.run(100 + super::port::KEPT_WAIT_MS + 500);
    let outs = taken(&port);
    assert!(!reported_unanswered(&outs), "the store answered: {outs:?}");
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
    assert_eq!(page_locales(&outs), [Some("ar".to_string())], "{outs:?}");
}

/// Control of G-CROSS-1304: an answer posted after the deadline's run is too late for that page; it opens in the route's
/// locale, and the late kept locale then enters it again (EXEC-SEED-9).
#[test]
fn control_a_kept_answer_posted_after_the_deadline_run_arrives_too_late() {
    let port = routed_port();
    port.post(ClientIn::KeptPending);
    port.post(navigate("/notes"));
    port.run(100);
    taken(&port);
    port.run(100 + super::port::KEPT_WAIT_MS + 500);
    let outs = taken(&port);
    assert!(reported_unanswered(&outs), "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
    assert_eq!(page_locales(&outs), [Some("en".to_string())], "{outs:?}");
    port.post(kept_locale("ar"));
    port.run(9_000);
    let late = taken(&port);
    assert!(!reported_unanswered(&late), "reported once: {late:?}");
    assert_eq!(seeds_mounted(&late), ["ListTrait"], "{late:?}");
    assert_eq!(page_locales(&late), [Some("ar".to_string())], "{late:?}");
}

/// Edge: an unreadable kept store ends the wait like a read one, and still reports its reason.
#[test]
fn edge_g_cross_1302_an_unreadable_kept_store_ends_the_wait() {
    let port = routed_port();
    port.post(ClientIn::KeptPending);
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Kept { identity: None, locale: None, trails: None, unread: Some("idb: quota".into()) });
    port.run(5);
    let outs = taken(&port);
    assert_eq!(seeds_mounted(&outs), ["ListTrait"], "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { message, .. } if message.contains("idb: quota"))), "{outs:?}");
}

/// G-CROSS-1306: a kept identity admits a gated page before the host says it holds the credential, and the page's mount
/// begins; the held credential then says nothing new, so the page stays as it was opened and is not opened again over
/// its own mount. Control: with nothing kept the page waits for the credential, then opens once.
#[test]
fn g_cross_1306_a_page_a_kept_identity_admitted_is_not_opened_again_when_the_credential_is_held() {
    use crate::kernel::page_circuit::HostCredential;
    let opened = |identity: Option<serde_json::Value>| {
        let port = gated_port();
        port.post(ClientIn::Kept { identity: identity.map(|user| from_json_value(&serde_json::json!({ "user": user })).unwrap()), locale: None, trails: None, unread: None });
        port.post(navigate("/vault"));
        port.run(0);
        let before = taken(&port);
        port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
        port.run(0);
        let after = taken(&port);
        ((verdicts(&before), seeds_mounted(&before)), (verdicts(&after), seeds_mounted(&after)))
    };
    let vault = |verdict| vec![(Some("Vault".to_string()), verdict)];
    let (before, after) = opened(Some(serde_json::json!({ "id": "u1", "name": "Ada" })));
    assert_eq!((before.0, before.1.len()), (vault("admitted"), 1), "the kept identity opens the page");
    assert!(after.0.is_empty() && after.1.is_empty(), "the page is open already: {after:?}");
    let (before, after) = opened(None);
    assert_eq!((before.0, before.1.len()), (vault("pending"), 0), "control: nothing kept, so the page waits");
    assert_eq!((after.0, after.1.len()), (vault("admitted"), 1), "control: and opens once");
}

/// Edge of G-CROSS-1306: a page that waited stays the one the credential opens although an identity arrived meanwhile,
/// and a page opened under a held credential is still left when the host says it holds none.
#[test]
fn edge_g_cross_1306_a_waiting_page_opens_and_a_denied_one_is_left() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Restoring, subject: None });
    port.post(navigate("/vault"));
    port.run(0);
    assert_eq!(verdicts(&taken(&port)), [(Some("Vault".to_string()), "pending")]);
    port.post(ClientIn::Kept { identity: Some(from_json_value(&serde_json::json!({ "user": { "id": "u1" } })).unwrap()), locale: None, trails: None, unread: None });
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!((verdicts(&outs), seeds_mounted(&outs)), (vec![(Some("Vault".to_string()), "admitted")], vec!["DetailTrait".to_string()]));
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.post(navigate("/vault"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Credential { credential: HostCredential::Restoring, subject: None });
    port.run(0);
    assert!(verdicts(&taken(&port)).is_empty(), "a sign-in being restored again leaves the open page");
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.run(0);
    // A credential that settles otherwise than before is another viewer: the kernel names the path, the host starts afresh on it.
    assert_eq!(viewer_changes(&taken(&port)), [Some("/vault".to_string())]);
}

/// Every order in which `later` can fall among `first`, each list keeping its own order.
fn interleaved<T: Clone>(first: &[T], later: &[T]) -> Vec<Vec<T>> {
    let (Some(a), Some(b)) = (first.first(), later.first()) else { return vec![[first, later].concat()] };
    let led_by = |lead: &T, rest: Vec<Vec<T>>| rest.into_iter().map(|tail| [vec![lead.clone()], tail].concat()).collect::<Vec<_>>();
    [led_by(a, interleaved(&first[1..], later)), led_by(b, interleaved(first, &later[1..]))].concat()
}

/// EXEC-ENDPOINT-3 (the class of G-CROSS-1306): however a visit starts, a page opens once and mounts its content once.
/// Every order of the visit, the kept store's answer and the host's credential is played, for a gated and an open page,
/// with and without a kept identity, told a subject or none, run after each message or only at the end.
#[test]
fn exec_endpoint_3_a_page_opens_once_with_its_content_however_the_visit_starts() {
    use crate::kernel::page_circuit::HostCredential;
    #[derive(Clone, Copy, Debug)]
    enum Told {
        Visit,
        Kept,
        Credential(HostCredential),
    }
    let credentials = [vec![Told::Credential(HostCredential::Held)], vec![Told::Credential(HostCredential::Restoring), Told::Credential(HostCredential::Held)]];
    let mut wrong = Vec::new();
    let mut played = 0;
    for (path, page) in [("/vault", "Vault"), ("/notes/42", "DetailPage")] {
        for identity in [None, Some("u1")] {
            for subject in [None, Some("u1")] {
                for each in [true, false] {
                    for credential in &credentials {
                        for order in [[Told::Visit, Told::Kept], [Told::Kept, Told::Visit]].iter().flat_map(|visit| interleaved(visit, credential)) {
                            let port = gated_port();
                            port.post(ClientIn::KeptPending);
                            for told in &order {
                                port.post(match *told {
                                    Told::Visit => navigate(path),
                                    Told::Kept => ClientIn::Kept {
                                        identity: identity.map(|id| from_json_value(&serde_json::json!({ "user": { "id": id } })).unwrap()),
                                        locale: None,
                                        trails: None,
                                        unread: None,
                                    },
                                    Told::Credential(credential) => ClientIn::Credential { credential, subject: subject.filter(|_| credential == HostCredential::Held).map(Into::into) },
                                });
                                if each {
                                    port.run(0);
                                }
                            }
                            port.run(0);
                            let outs = taken(&port);
                            let opened: Vec<_> = verdicts(&outs).into_iter().filter(|(_, verdict)| *verdict != "pending").collect();
                            played += 1;
                            if opened != [(Some(page.to_string()), "admitted")] || seeds_mounted(&outs) != ["DetailTrait"] || !viewer_changes(&outs).is_empty() {
                                wrong.push(format!("{path} kept={identity:?} subject={subject:?} run_each={each} {order:?}: opened {:?}, mounted {:?}, viewer {:?}", verdicts(&outs), seeds_mounted(&outs), viewer_changes(&outs)));
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{} of {played} visits went wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// EXEC-IDENTITY-4: a kept identity is no credential. A host that holds none, told before or after the kept store is read,
/// has the gated page denied, mounts nothing of it and forgets the identity. Control: under a held credential it opens.
#[test]
fn exec_identity_4_a_host_with_no_credential_drops_the_kept_identity() {
    use crate::kernel::page_circuit::HostCredential;
    let kept = || ClientIn::Kept { identity: Some(from_json_value(&serde_json::json!({ "user": { "id": "u1" } })).unwrap()), locale: None, trails: None, unread: None };
    let told = |credential| ClientIn::Credential { credential, subject: None };
    let forgot = |outs: &[ClientOut]| outs.iter().rev().find_map(|out| if let ClientOut::KeepIdentity { identity } = out { Some(identity.is_none()) } else { None });
    for kept_first in [true, false] {
        let port = gated_port();
        let mut inputs = [kept(), told(HostCredential::Absent)];
        if !kept_first {
            inputs.reverse();
        }
        for input in inputs {
            port.post(input);
        }
        port.post(navigate("/vault"));
        port.run(0);
        let outs = taken(&port);
        assert_eq!(verdicts(&outs), [(Some("Vault".to_string()), "denied"), (Some("ListPage".to_string()), "admitted")], "kept_first={kept_first}");
        assert_eq!(seeds_mounted(&outs), ["ListTrait"], "kept_first={kept_first}");
        assert_eq!(forgot(&outs), Some(true), "kept_first={kept_first}: {outs:?}");
    }
    let control = gated_port();
    control.post(kept());
    control.post(told(HostCredential::Held));
    control.post(navigate("/vault"));
    control.run(0);
    let outs = taken(&control);
    assert_eq!(seeds_mounted(&outs), ["DetailTrait"], "{outs:?}");
    assert_eq!(forgot(&outs), Some(false), "{outs:?}");
}

/// Edge: a host that holds no credential has the gated page denied and its declared sign-in page opened instead.
#[test]
fn edge_a_ported_gated_page_with_no_credential_opens_the_sign_in_page() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.post(navigate("/vault"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("Vault".to_string()), "denied"), (Some("ListPage".to_string()), "admitted")]);
    assert_eq!(seeds_mounted(&outs), ["ListTrait"]);
    let return_to = Value::object([("returnTo".to_string().into(), Value::string("/vault"))].into_iter().collect::<ValueMap>());
    assert_eq!(pages_opened(&outs)[1].2, return_to, "the sign-in page reads the path to return to");
}

/// A gated address the host shows is replaced by the sign-in page's; control: a navigation to it pushes the sign-in page.
#[test]
fn a_ported_gated_address_is_replaced_by_the_sign_in_page_and_control_a_navigation_pushes_it() {
    use crate::kernel::page_circuit::HostCredential;
    let steps = |posted: ClientIn| {
        let port = gated_port();
        port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
        port.post(posted);
        port.run(0);
        pages_opened(&taken(&port)).into_iter().map(|(page, step, _)| (page, step)).collect::<Vec<_>>()
    };
    assert_eq!(steps(ClientIn::Location { path: "/vault".into() }), [(Some("Vault".to_string()), HistoryStep::Keep), (Some("ListPage".to_string()), HistoryStep::Replace)]);
    assert_eq!(steps(navigate("/vault")), [(Some("Vault".to_string()), HistoryStep::Keep), (Some("ListPage".to_string()), HistoryStep::Replace)], "the first page opened replaces the host's entry");
}

/// When the declared sign-in is the host's own route, the host's screen is named with the path to return to.
#[test]
fn edge_a_ported_gated_page_whose_sign_in_is_the_hosts_route_names_it_with_the_return_path() {
    use crate::kernel::page_circuit::HostCredential;
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program["site"] = serde_json::json!({ "signIn": orbital_core_base::schema::types::HOST_SIGN_IN_ROUTE });
    program["orbitals"][0]["pages"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Vault", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "DetailTrait" }] }));
    let port = ClientPort::new(from_json_value(&program).unwrap(), "host-sign-in-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.post(navigate("/vault"));
    port.run(0);
    let outs = taken(&port);
    let named = outs.iter().find_map(|out| match out {
        ClientOut::Page { host_sign_in: true, params, .. } => Some(params.clone()),
        _ => None,
    });
    assert_eq!(named, Some(Value::object([("returnTo".to_string().into(), Value::string("/vault"))].into_iter().collect::<ValueMap>())), "{outs:?}");
    assert!(seeds_mounted(&outs).is_empty(), "{outs:?}");
}

/// A host that signs in without leaving the app (native) says the credential is held while its own sign-in screen is
/// open: the port opens the page the viewer was sent from, replacing the screen. Control: an absent credential there
/// keeps the screen.
#[test]
fn a_held_credential_on_the_hosts_sign_in_screen_opens_the_return_path() {
    use crate::kernel::page_circuit::HostCredential;
    let port = signed_out_at_vault();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(viewer_changes(&outs), [Some("/vault".to_string())], "{outs:?}");
    assert!(pages_opened(&outs).is_empty() && seeds_mounted(&outs).is_empty(), "the host restarts before anything opens: {outs:?}");
    port.post(ClientIn::Navigate { path: "/vault".into(), params: None, crumb: None, replace: Some(true) });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(steps_of(&outs), [(Some("Vault".to_string()), HistoryStep::Replace)], "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["DetailTrait"]);
    let port = signed_out_at_vault();
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert!(pages_opened(&outs).is_empty() && viewer_changes(&outs).is_empty(), "control: still signed out, the screen stays: {outs:?}");
}

fn host_sign_in_port() -> ClientPort {
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program["site"] = serde_json::json!({ "signIn": orbital_core_base::schema::types::HOST_SIGN_IN_ROUTE });
    program["orbitals"][0]["pages"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Vault", "path": "/vault", "access": "authenticated", "traits": [{ "ref": "DetailTrait" }] }));
    let port = ClientPort::new(from_json_value(&program).unwrap(), "host-sign-in-return", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.run(0);
    taken(&port);
    port
}

fn signed_out_at_vault() -> ClientPort {
    let port = host_sign_in_port();
    port.post(ClientIn::Credential { credential: crate::kernel::page_circuit::HostCredential::Absent, subject: None });
    port.post(navigate("/vault"));
    port.run(0);
    taken(&port);
    port
}

fn viewer_changes(outs: &[ClientOut]) -> Vec<Option<String>> {
    outs.iter().filter_map(|out| if let ClientOut::ViewerChanged { path, .. } = out { Some(path.clone()) } else { None }).collect()
}

fn steps_of(outs: &[ClientOut]) -> Vec<(Option<String>, HistoryStep)> {
    pages_opened(outs).into_iter().map(|(page, step, _)| (page, step)).collect()
}

#[test]
fn g_cross_1284_a_held_credential_after_a_denied_open_lands_on_return_to() {
    use crate::kernel::page_circuit::HostCredential;
    let port = signed_out_at_vault();
    port.post(ClientIn::Location { path: "/login".into() });
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(viewer_changes(&outs), [Some("/vault".to_string())], "{outs:?}");
    assert!(seeds_mounted(&outs).is_empty(), "{outs:?}");
}

#[test]
fn control_a_held_credential_on_a_sign_in_screen_with_no_return_to_opens_the_initial_page() {
    use crate::kernel::page_circuit::HostCredential;
    let port = host_sign_in_port();
    port.post(ClientIn::Credential { credential: HostCredential::Restoring, subject: None });
    port.post(navigate("/login"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(steps_of(&outs), [(Some("ListPage".to_string()), HistoryStep::Replace)], "{outs:?}");
    assert!(viewer_changes(&outs).is_empty(), "{outs:?}");
}

#[test]
fn held_then_absent_is_a_viewer_change() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(viewer_changes(&outs), [Some("/notes".to_string())], "{outs:?}");
    assert!(pages_opened(&outs).is_empty(), "{outs:?}");
}

#[test]
fn control_restoring_then_held_is_not_a_viewer_change() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Restoring, subject: None });
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert!(viewer_changes(&outs).is_empty(), "{outs:?}");
    assert_eq!(verdicts(&outs), [(Some("ListPage".to_string()), "admitted")]);
}

#[test]
fn navigate_to_sign_in_while_held_lands() {
    use crate::kernel::page_circuit::HostCredential;
    let port = host_sign_in_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.post(navigate("/login"));
    port.run(0);
    let outs = taken(&port);
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Page { host_sign_in: true, .. })), "{outs:?}");
    assert_eq!(steps_of(&outs), [(Some("ListPage".to_string()), HistoryStep::Replace)], "{outs:?}");
}

#[test]
fn return_to_survives_a_fresh_port_via_the_query() {
    use crate::kernel::page_circuit::HostCredential;
    let first = host_sign_in_port();
    first.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    first.post(navigate("/vault"));
    first.run(0);
    let address = taken(&first)
        .into_iter()
        .find_map(|out| if let ClientOut::Page { host_sign_in: true, path, .. } = out { Some(path) } else { None })
        .expect("the sign-in screen is named");
    let fresh = host_sign_in_port();
    fresh.post(ClientIn::Location { path: address });
    fresh.run(0);
    let outs = taken(&fresh);
    let return_to = Value::object([("returnTo".to_string().into(), Value::string("/vault"))].into_iter().collect::<ValueMap>());
    assert_eq!(pages_opened(&outs).first().map(|(_, _, params)| params.clone()), Some(return_to), "{outs:?}");
    fresh.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    fresh.run(0);
    let outs = taken(&fresh);
    assert_eq!(steps_of(&outs), [(Some("Vault".to_string()), HistoryStep::Replace)], "{outs:?}");
    assert_eq!(seeds_mounted(&outs), ["DetailTrait"]);
}

#[test]
fn edge_an_absolute_return_to_is_never_the_landing_page() {
    use crate::kernel::page_circuit::HostCredential;
    let port = host_sign_in_port();
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.post(ClientIn::Location { path: "/login?returnTo=https%3A%2F%2Fevil.example%2Fx".into() });
    port.run(0);
    taken(&port);
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    assert_eq!(viewer_changes(&taken(&port)), [Some("/notes".to_string())]);
}

/// While the host restores a stored sign-in, a page that declares no access waits too, so it never mounts as anonymous
/// and again as the viewer; control: a page declared `access: public` opens at once.
#[test]
fn a_ported_page_with_no_access_waits_while_the_host_restores_and_control_a_public_page_does_not() {
    use crate::kernel::page_circuit::HostCredential;
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program["orbitals"][0]["pages"].as_array_mut().unwrap().push(serde_json::json!({ "name": "Open", "path": "/open", "access": "public", "traits": [{ "ref": "DetailTrait" }] }));
    let restoring = || {
        let port = ClientPort::new(from_json_value(&program).unwrap(), "restore-test", crate::support::SCHEDULER).unwrap();
        port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
        port.post(ClientIn::Credential { credential: HostCredential::Restoring, subject: None });
        port.run(0);
        taken(&port);
        port
    };
    let port = restoring();
    port.post(navigate("/notes"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("ListPage".to_string()), "pending")]);
    assert!(seeds_mounted(&outs).is_empty(), "{outs:?}");
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("ListPage".to_string()), "admitted")]);
    assert_eq!(seeds_mounted(&outs), ["ListTrait"]);
    let port = restoring();
    port.post(navigate("/open"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(verdicts(&outs), [(Some("Open".to_string()), "admitted")]);
}

/// A navigation to the open path with new params mounts the page again with them (its seeds read the new payload);
/// control: the same params in another order open nothing.
#[test]
fn a_ported_navigation_with_new_params_on_the_open_path_mounts_again_and_control_equal_params_do_not() {
    let port = routed_port();
    let with = |pairs: &[(&str, &str)]| ClientIn::Navigate {
        path: "/notes".into(),
        params: Some(Value::object(pairs.iter().map(|(k, v)| (k.to_string().into(), Value::string(*v))).collect::<ValueMap>())),
        crumb: None,
        replace: None,
    };
    port.post(with(&[("tab", "x"), ("id", "a")]));
    port.run(0);
    assert_eq!(seeds_mounted(&taken(&port)), ["ListTrait"]);
    port.post(with(&[("id", "a"), ("tab", "x")]));
    port.run(0);
    assert!(seeds_mounted(&taken(&port)).is_empty(), "equal params are the open page");
    port.post(with(&[("id", "b"), ("tab", "x")]));
    port.run(0);
    assert_eq!(seeds_mounted(&taken(&port)), ["ListTrait"], "new params mount the page again");
}

/// A prefetch asks for a lazy page's file once however often it comes, and the navigation that follows finds the page
/// loaded and reads nothing; control: a prefetch of a loaded page asks for nothing.
#[test]
fn a_ported_prefetch_reads_a_lazy_page_once_and_the_navigation_reads_nothing_and_control_a_loaded_page_asks_nothing() {
    let port = lazy_routed_port();
    port.post(ClientIn::Prefetch { path: "/notes".into() });
    port.run(0);
    assert!(!taken(&port).iter().any(|out| matches!(out, ClientOut::ReadLazy { .. })), "control: a loaded page asks for nothing");
    port.post(ClientIn::Prefetch { path: "/late".into() });
    port.post(ClientIn::Prefetch { path: "/late".into() });
    port.run(0);
    let outs = taken(&port);
    let asks: Vec<u64> = outs.iter().filter_map(|out| if let ClientOut::ReadLazy { ask, .. } = out { Some(*ask) } else { None }).collect();
    assert_eq!(asks.len(), 1, "{outs:?}");
    assert!(pages_opened(&outs).is_empty(), "a prefetch opens nothing: {outs:?}");
    port.post(ClientIn::LazyRead { ask: asks[0], answers: vec![LazyAnswer::Read { text: late_program_text(), islands: Vec::new() }] });
    port.run(0);
    taken(&port);
    port.post(navigate("/late"));
    port.run(0);
    let outs = taken(&port);
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::ReadLazy { .. })), "{outs:?}");
    assert_eq!(pages_opened(&outs).len(), 1, "{outs:?}");
}

/// [`lazy_routed_port`] whose lazy page also places a trait a second lazy orbital owns.
fn two_part_port() -> ClientPort {
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program["lazyPages"] = serde_json::json!([
        { "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb", "places": ["LateTrait", "LaterTrait"], "traits": [{ "name": "LateTrait", "dispatchMode": "hybridClientOnly", "embeds": [] }] },
        { "path": "/later", "name": "LaterPage", "orbital": "Later", "orbRef": "lazy/Later.orb", "places": ["LaterTrait"], "traits": [{ "name": "LaterTrait", "dispatchMode": "hybridClientOnly", "embeds": [] }] }
    ]);
    let port = ClientPort::new(from_json_value(&program).unwrap(), "nav-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.run(0);
    taken(&port);
    port
}

/// Opens `/late` on [`two_part_port`], answers its one ask with `second` for the second file, and answers the outs and
/// how many parts were still pending as each part landed.
fn two_parts_answered(second: LazyAnswer) -> (ClientPort, Vec<ClientOut>, Vec<usize>) {
    let port = two_part_port();
    let pending = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&pending);
    port.kernel().embedded.kernel().on_lazy_loaded(Arc::new(move |kernel: &crate::kernel::RuntimeKernel, _: &OrbitalSchema| seen.lock().push(kernel.lazy_pending().len())));
    port.post(navigate("/late"));
    port.run(0);
    let outs = taken(&port);
    let asks: Vec<(u64, Vec<String>)> = outs.iter().filter_map(|out| if let ClientOut::ReadLazy { ask, files } = out { Some((*ask, files.clone())) } else { None }).collect();
    assert_eq!(asks.len(), 1, "one ask names every file the page needs: {outs:?}");
    assert_eq!(asks[0].1, ["lazy/Late.orb", "lazy/Later.orb"]);
    port.post(ClientIn::LazyRead { ask: asks[0].0, answers: vec![LazyAnswer::Read { text: late_program_text(), islands: Vec::new() }, second] });
    port.run(0);
    let outs = taken(&port);
    let pending = pending.lock().clone();
    (port, outs, pending)
}

#[test]
fn the_files_one_page_needs_are_asked_together_and_published_once() {
    let text = late_program_text().replace("Late", "Later").replace("/late", "/later").replace("Memo", "Jot");
    let (_port, outs, pending) = two_parts_answered(LazyAnswer::Read { text, islands: Vec::new() });
    assert_eq!(pending, [0, 0], "a part was published without the other");
    assert_eq!(pages_opened(&outs).len(), 1, "{outs:?}");
}

#[test]
fn a_missing_file_fails_alone() {
    let (port, outs, _) = two_parts_answered(LazyAnswer::Unreadable { message: "404".into() });
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { message, .. } if message.contains("lazy/Later.orb: 404"))), "{outs:?}");
    assert!(pages_opened(&outs).is_empty(), "{outs:?}");
    assert_eq!(port.kernel().embedded.kernel().lazy_pending(), ["Later"]);
}

struct RegisterCountingBridge {
    registers: Mutex<u32>,
}
impl ServerBridge for RegisterCountingBridge {
    fn register(&self, _schema: &OrbitalSchema) -> Result<crate::client::bridge::HostTopology, BridgeError> {
        *self.registers.lock() += 1;
        Ok(crate::client::bridge::HostTopology::CarriesCircuitState)
    }
    fn send_event_with_options(&self, _: &str, _: &str, _: Option<&str>, _: Option<&str>, _: Value) -> Result<EventResponse, BridgeError> {
        Ok(EventResponse { success: true, ..Default::default() })
    }
}

/// P-058 W19b-5: a native host drives the port through [`PortDriver`]: the program registers on the host's bridge once,
/// however many pages open, and the host paints the pages the port opens from its outs; control: a driver with no bridge
/// registers nowhere and opens the same pages.
#[test]
fn a_driven_port_registers_on_its_bridge_once_and_control_a_driver_with_no_bridge_opens_the_pages_alone() {
    let bridge = Arc::new(RegisterCountingBridge { registers: Mutex::new(0) });
    let driver = PortDriver::new(routed_program(), "driver-test", Some(bridge.clone() as Arc<dyn ServerBridge>), None, crate::support::SCHEDULER).unwrap();
    let opened = |driver: &PortDriver| {
        driver.post(navigate("/notes"));
        driver.post(navigate("/notes/42"));
        let outs = driver.run_blocking(0);
        assert_eq!(seeds_mounted(&outs), ["ListTrait", "DetailTrait"], "{outs:?}");
        pages_opened(&outs).into_iter().map(|(page, ..)| page).collect::<Vec<_>>()
    };
    let pages = [Some("ListPage".to_string()), Some("DetailPage".to_string())];
    assert_eq!(opened(&driver), pages);
    assert_eq!(*bridge.registers.lock(), 1);
    assert_eq!(opened(&PortDriver::new(routed_program(), "driver-test", None, None, crate::support::SCHEDULER).unwrap()), pages);
}

/// Edge: a driven host with no lazy source fails a navigation to a lazy page by name and opens nothing.
#[test]
fn edge_a_driven_port_with_no_lazy_source_fails_a_lazy_page_by_name() {
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program["lazyPages"] = serde_json::json!([{ "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb", "traits": [{ "name": "LateTrait", "dispatchMode": "hybridClientOnly", "embeds": [] }] }]);
    let driver = PortDriver::new(from_json_value(&program).unwrap(), "driver-test", None, None, crate::support::SCHEDULER).unwrap();
    driver.post(navigate("/late"));
    let outs = driver.run_blocking(0);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { message, .. } if message.contains("lazy/Late.orb"))), "{outs:?}");
    assert!(pages_opened(&outs).is_empty(), "{outs:?}");
}

/// EXEC-CONC-2 analogue for the client port: a post waits for the register answer while a later local input paints, and
/// once the answer is in the jobs run in the order they were made.
#[test]
fn a_post_input_before_the_register_answer_waits_while_a_later_local_input_paints() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    let add = port.post(add_invoice());
    port.run(0);
    let mut outs = taken(&port);
    let init = port.post(tally_init());
    port.run(0);
    outs.extend(taken(&port));
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Post { .. })), "nothing posts before the register answer: {outs:?}");
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    outs.extend(taken(&port));
    let at = |wanted: &dyn Fn(&ClientOut) -> bool| outs.iter().position(wanted);
    let local = at(&|out| matches!(out, ClientOut::Local { input, .. } if *input == init)).expect("the later input paints");
    let done = at(&|out| matches!(out, ClientOut::Done { input, .. } if *input == init)).expect("the later input settles");
    let post = at(&|out| matches!(out, ClientOut::Post { .. })).expect("the earlier post goes once registered");
    assert!(local < post && post < done, "{outs:?}");
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Local { input, .. } if *input == add)), "{outs:?}");
}

/// EXEC-CONC-1 analogue for the client port: a process waits only for its own request; what others have out holds neither
/// a later post nor a later local input.
#[test]
fn an_input_behind_an_open_flight_posts_and_a_later_local_input_settles() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(add_invoice());
    port.post(add_invoice());
    let init = port.post(tally_init());
    port.run(0);
    let outs = taken(&port);
    assert_eq!(posted_asks(&outs).len(), 2, "{outs:?}");
    assert!(done_at(&outs, init).is_some(), "the later arrival ran: {outs:?}");
}

fn posted_asks(outs: &[ClientOut]) -> Vec<u64> {
    outs.iter().filter_map(|out| if let ClientOut::Post { ask, .. } = out { Some(*ask) } else { None }).collect()
}

fn done_at(outs: &[ClientOut], input: u64) -> Option<usize> {
    outs.iter().position(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input))
}

/// EXEC-CONC-8 on the port (D2): an answer that comes before an earlier one's is kept and folds after it; the host orders
/// nothing.
#[test]
fn a_later_flights_answer_posted_first_folds_after_the_earlier_one_through_the_port() {
    let port = registered_port();
    let inputs: Vec<u64> = (0..3).map(|_| port.post(add_invoice())).collect();
    port.run(0);
    let asks = posted_asks(&taken(&port));
    for ask in [asks[2], asks[1]] {
        port.post(ClientIn::Answer { ask, answer: ok_answer() });
        port.run(0);
    }
    let early = taken(&port);
    assert!(!early.iter().any(|out| matches!(out, ClientOut::Folded { .. } | ClientOut::Done { .. })), "nothing folds before its turn: {early:?}");
    port.post(ClientIn::Answer { ask: asks[0], answer: ok_answer() });
    port.run(0);
    let after = taken(&port);
    let done: Vec<u64> = after.iter().filter_map(|out| if let ClientOut::Done { input, .. } = out { Some(*input) } else { None }).collect();
    assert_eq!(done, inputs, "{after:?}");
}

/// The `(event, number, floor)` of each post, all numbered by one client kernel.
fn places(outs: &[ClientOut]) -> Vec<(String, u64, u64)> {
    let mut by = std::collections::HashSet::new();
    let places = outs
        .iter()
        .filter_map(|out| if let ClientOut::Post { leg, .. } = out { Some(leg) } else { None })
        .map(|leg| {
            let place = leg.order.as_ref().expect("every request names its place");
            by.insert(place.by.clone());
            (leg.event.clone(), place.number, place.floor)
        })
        .collect();
    assert!(by.len() <= 1, "{by:?}");
    places
}

fn lost() -> LegAnswer {
    LegAnswer::Unreachable { message: "offline".into() }
}

fn ended() -> LegAnswer {
    as_http(Err(BridgeError::SessionEnded("mount first".into())))
}

fn answer(port: &ClientPort, ask: u64, answer: LegAnswer) -> Vec<ClientOut> {
    port.post(ClientIn::Answer { ask, answer });
    port.run(0);
    taken(port)
}

/// EXEC-CONC-8: requests are numbered in the order they are posted, a page's release legs with the rest, and each names
/// the lowest number still unanswered: its own when none is.
#[test]
fn a_posted_request_names_its_number_and_the_lowest_one_unanswered() {
    let port = registered_port();
    port.post(add_invoice());
    port.post(add_invoice());
    port.run(0);
    let outs = taken(&port);
    assert_eq!(places(&outs), [("ADD".into(), 1, 1), ("ADD".into(), 2, 1)]);
    let asks = posted_asks(&outs);
    answer(&port, asks[1], ok_answer());
    port.post(add_invoice());
    port.run(0);
    let third = taken(&port);
    assert_eq!(places(&third), [("ADD".into(), 3, 1)], "an answer that waits its turn does not raise the floor past an older one");
    answer(&port, asks[0], ok_answer());
    port.post(add_invoice());
    port.run(0);
    let fourth = taken(&port);
    assert_eq!(places(&fourth), [("ADD".into(), 4, 3)]);
    answer(&port, posted_asks(&third)[0], ok_answer());
    answer(&port, posted_asks(&fourth)[0], ok_answer());
    port.post(add_invoice());
    port.run(0);
    assert_eq!(places(&taken(&port)), [("ADD".into(), 5, 5)]);
}

#[test]
fn a_release_leg_takes_its_place_among_the_requests() {
    let port = ClientPort::new(two_group_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    port.post(enter("first", &["Alpha"]));
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Alpha", "INIT")], payload: None });
    port.post(enter("second", &["Beta"]));
    port.run(0);
    let outs = taken(&port);
    let placed = places(&outs);
    assert_eq!(placed.iter().map(|(_, number, _)| *number).collect::<Vec<_>>(), (1..=placed.len() as u64).collect::<Vec<_>>(), "{placed:?}");
    assert_eq!(placed.last().map(|(event, ..)| event.as_str()), Some("$UNMOUNT"), "{placed:?}");
    assert!(placed.len() > 1, "control: the mount went before it: {placed:?}");
}

/// A host process that starts a client kernel over keeps its client id, so the new one names itself: its first request is
/// not the old one's first request again.
#[test]
fn two_client_kernels_of_one_process_number_their_requests_apart() {
    let by = |port: &ClientPort| {
        port.post(add_invoice());
        port.run(0);
        taken(port).iter().find_map(|out| if let ClientOut::Post { leg, .. } = out { leg.order.clone() } else { None }).expect("a place")
    };
    let (first, second) = (by(&registered_port()), by(&registered_port()));
    assert_eq!((first.number, second.number), (1, 1));
    assert_ne!(first.by, second.by);
}

/// EXEC-CONC-8: the host holds what was made after a lost request until it learns that one is not coming, so the client
/// tells it with a request of its own when it has no other to make.
#[test]
fn a_lost_request_with_successors_is_told_to_the_host() {
    let port = registered_port();
    let inputs: Vec<u64> = (0..3).map(|_| port.post(add_invoice())).collect();
    port.run(0);
    let asks = posted_asks(&taken(&port));
    answer(&port, asks[0], ok_answer());
    let after = answer(&port, asks[1], lost());
    assert!(after.iter().any(|out| matches!(out, ClientOut::Failed { input, .. } if *input == inputs[1])), "{after:?}");
    assert_eq!(places(&after), [("$FRAMES".into(), 4, 3)], "its floor is past the lost number 2");
    let told = posted_asks(&after)[0];
    let after = answer(&port, asks[2], ok_answer());
    assert!(done_at(&after, inputs[2]).is_some(), "{after:?}");
    assert!(places(&answer(&port, told, ok_answer())).is_empty(), "the host was told once");
}

/// A host that sends one request at a time takes the next after the last was answered: its place says so, or the server
/// would hold it for a request nobody will send.
#[test]
fn a_request_taken_after_an_earlier_ones_answer_names_a_floor_past_it() {
    let port = registered_port();
    port.post(add_invoice());
    port.post(add_invoice());
    port.run(0);
    let next = || std::iter::from_fn(|| port.take()).find(|out| matches!(out, ClientOut::Post { .. })).into_iter().collect::<Vec<_>>();
    let first = next();
    assert_eq!(places(&first), [("ADD".into(), 1, 1)]);
    port.post(ClientIn::Answer { ask: posted_asks(&first)[0], answer: lost() });
    port.run(0);
    assert_eq!(places(&next()), [("ADD".into(), 2, 2)]);
    assert!(next().is_empty(), "request 2 tells of the loss itself");
}

#[test]
fn control_a_lost_request_with_none_behind_it_asks_for_nothing() {
    let port = registered_port();
    let ask = post_leg(&port);
    assert!(places(&answer(&port, ask, lost())).is_empty());
}

/// A request older than the lost one is still out: the floor cannot pass it yet, so the host is told when it is answered.
#[test]
fn edge_a_loss_behind_an_open_request_is_told_once_that_one_is_answered() {
    let port = registered_port();
    (0..3).for_each(|_| {
        port.post(add_invoice());
    });
    port.run(0);
    let asks = posted_asks(&taken(&port));
    assert!(places(&answer(&port, asks[1], lost())).is_empty());
    assert_eq!(places(&answer(&port, asks[0], ok_answer())), [("$FRAMES".into(), 4, 3)]);
}

/// The request that tells of a loss is lost too: it is made again when something is heard, not over and over.
#[test]
fn edge_a_loss_told_in_vain_is_told_again_when_anything_is_heard() {
    let port = registered_port();
    (0..2).for_each(|_| {
        port.post(add_invoice());
    });
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let told = answer(&port, asks[0], lost());
    assert_eq!(places(&told), [("$FRAMES".into(), 3, 2)]);
    assert!(places(&answer(&port, posted_asks(&told)[0], lost())).is_empty());
    port.post(ClientIn::FeedOpened);
    port.run(0);
    assert_eq!(places(&taken(&port)), [("$FRAMES".into(), 4, 2)]);
}

/// What `outs` tell of an input: the kinds and the input numbers.
fn told_of(outs: &[ClientOut]) -> Vec<(&'static str, u64)> {
    outs.iter()
        .filter_map(|out| match out {
            ClientOut::Folded { input, .. } => Some(("folded", *input)),
            ClientOut::Done { input, .. } => Some(("done", *input)),
            ClientOut::Failed { input, .. } => Some(("failed", *input)),
            _ => None,
        })
        .collect()
}

/// The request that tells of a loss is the port's own, so the host hears nothing of it, answered or lost.
#[test]
fn a_request_that_tells_of_a_loss_is_told_of_to_nobody() {
    for reply in [ok_answer(), lost()] {
        let port = registered_port();
        let inputs = [port.post(add_invoice()), port.post(add_invoice())];
        port.run(0);
        let asks = posted_asks(&taken(&port));
        let outs = answer(&port, asks[0], lost());
        assert_eq!(told_of(&outs), [("failed", inputs[0])], "{outs:?}");
        let told = answer(&port, posted_asks(&outs)[0], reply);
        assert!(told_of(&told).is_empty(), "{told:?}");
        let last = answer(&port, asks[1], ok_answer());
        assert!(told_of(&last).iter().all(|(_, input)| *input == inputs[1]) && done_at(&last, inputs[1]).is_some(), "{last:?}");
    }
}

/// A stream that drops and opens again wakes a loss told in vain: the port asks for the stream after its delay though a
/// request is still out, and the open is followed by the telling.
#[test]
fn a_reopened_stream_is_followed_by_the_loss_told_in_vain() {
    let port = joined_port();
    port.post(ClientIn::Views { frames: true, feed: true });
    port.post(ClientIn::FeedOpened);
    port.post(add_invoice());
    port.post(add_invoice());
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let told = answer(&port, asks[0], lost());
    assert!(places(&answer(&port, posted_asks(&told)[0], lost())).is_empty());
    port.post(ClientIn::FeedClosed { refused: false });
    port.run(0);
    let dropped = taken(&port);
    assert!(places(&dropped).is_empty(), "control: a drop reaches nobody: {dropped:?}");
    assert_eq!(next_wake(&dropped), Some(Some(1_000)));
    port.run(1_000);
    let reopening = taken(&port);
    assert_eq!((opens(&reopening).len(), places(&reopening).len()), (1, 0), "{reopening:?}");
    port.post(ClientIn::FeedOpened);
    port.run(1_001);
    assert_eq!(places(&taken(&port)), [("$FRAMES".into(), 5, 3)]);
}

#[test]
fn a_frame_of_a_stream_that_stayed_open_is_followed_by_the_loss_told_in_vain() {
    let port = registered_port();
    port.post(add_invoice());
    port.post(add_invoice());
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let told = answer(&port, asks[0], lost());
    assert!(places(&answer(&port, posted_asks(&told)[0], lost())).is_empty());
    port.post(ClientIn::FeedFrame { id: None, data: serde_json::json!({ "type": "ping" }).to_string() });
    port.run(0);
    assert_eq!(places(&taken(&port)), [("$FRAMES".into(), 4, 2)]);
}

/// The failed mount of a revival takes its turn: requests refused after it was lost are its revival's too, so they fail
/// together, in order, and none runs without the ones before it.
#[test]
fn a_reseed_lost_before_the_other_refusals_come_fails_every_refused_request_in_order() {
    let port = registered_port();
    let inputs: Vec<u64> = (0..3).map(|_| port.post(add_invoice())).collect();
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let reseed = answer(&port, asks[0], ended());
    assert_eq!(places(&reseed), [("$MOUNT".into(), 4, 2)]);
    let early = answer(&port, posted_asks(&reseed)[0], lost());
    assert!(told_of(&early).is_empty(), "its failure waits for the refusals before it: {early:?}");
    let second = answer(&port, asks[1], ended());
    assert!(told_of(&second).is_empty() && !places(&second).iter().any(|(event, ..)| event == "$MOUNT"), "{second:?}");
    let last = answer(&port, asks[2], ended());
    assert_eq!(told_of(&last), inputs.iter().map(|input| ("failed", *input)).collect::<Vec<_>>(), "{last:?}");
    assert!(places(&last).is_empty(), "no second revival: {last:?}");
}

/// The mount counted on is lost while a request before it is still out: one mount is then made for both refusals.
#[test]
fn a_counted_on_mount_lost_before_another_refusal_comes_is_made_once_for_both() {
    let mount = || ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("List", "INIT"), seed("Stats", "LOAD")], payload: None };
    let load = || ClientIn::Dispatch { trait_name: "Stats".into(), entity_id: None, event: "LOAD".into(), payload: None };
    let port = ClientPort::new(mount_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    port.post(mount());
    answered_by(&port, ok_answer);
    for input in [load(), load(), mount()] {
        port.post(input);
    }
    port.run(0);
    let asks = posted_asks(&taken(&port));
    assert!(places(&answer(&port, asks[0], ended())).is_empty(), "control: the mount out is counted on");
    let early = answer(&port, asks[2], lost());
    assert!(told_of(&early).is_empty(), "{early:?}");
    let after = answer(&port, asks[1], ended());
    assert_eq!(places(&after).len(), 1, "one mount: {after:?}");
    let again = answer(&port, posted_asks(&after)[0], ok_answer());
    assert_eq!(places(&again).iter().map(|(event, ..)| event.as_str()).collect::<Vec<_>>(), ["LOAD", "LOAD"], "{again:?}");
}

/// EXEC-DIST-7: a push folded while requests are out leaves its gap to them; when the oldest is lost, its input asks for
/// the frames and paints them before it is told failed.
#[test]
fn a_lost_oldest_input_asks_for_the_frames_a_push_left_missing() {
    let port = ClientPort::new(writer_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    let load = || ClientIn::Dispatch { trait_name: "Writer".into(), entity_id: None, event: "LOAD".into(), payload: None };
    let inputs = [port.post(load()), port.post(load())];
    port.run(0);
    let outs = taken(&port);
    let legs: Vec<_> = outs.iter().filter_map(|out| if let ClientOut::Post { ask, leg, .. } = out { Some((*ask, leg.clone())) } else { None }).collect();
    let pushed = port.kernel().embedded.apply_server_response_since(&gap_then_snapshot(&legs[0].1), &Default::default(), None).unwrap();
    assert!(pushed.resync.is_none(), "control: the requests still out could close the gap");
    let asked = answer(&port, legs[0].0, lost());
    assert_eq!(frames_posts(&asked).len(), 1, "{asked:?}");
    assert!(told_of(&asked).is_empty(), "{asked:?}");
    let ClientOut::Post { ask, leg, .. } = asked.iter().find(|out| matches!(out, ClientOut::Post { .. })).unwrap() else { unreachable!() };
    answer(&port, legs[1].0, lost());
    let painted = answer(&port, *ask, as_http(Ok(gap_then_snapshot(leg))));
    assert_eq!(told_of(&painted).last(), Some(&("failed", inputs[0])), "{painted:?}");
    assert!(told_of(&painted).contains(&("folded", inputs[0])), "{painted:?}");
}

/// EXEC-DIST-19: requests refused together revive the session once and go again in their order, under new numbers.
#[test]
fn three_requests_refused_for_an_ended_session_mount_it_once_and_go_again_in_order() {
    let port = registered_port();
    let inputs: Vec<u64> = (0..3).map(|_| port.post(add_invoice())).collect();
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let refused: Vec<ClientOut> = asks.iter().flat_map(|ask| answer(&port, *ask, ended())).collect();
    assert_eq!(places(&refused), [("$MOUNT".into(), 4, 2)], "{refused:?}");
    let late = port.post(add_invoice());
    port.run(0);
    assert!(places(&taken(&port)).is_empty(), "what is made meanwhile needs the session too");
    let again = answer(&port, posted_asks(&refused)[0], ok_answer());
    assert_eq!(places(&again), (5..=8).map(|number| ("ADD".to_string(), number, 5)).collect::<Vec<_>>(), "{again:?}");
    let settled: Vec<ClientOut> = posted_asks(&again).into_iter().flat_map(|ask| answer(&port, ask, ok_answer())).collect();
    let done: Vec<u64> = settled.iter().filter_map(|out| if let ClientOut::Done { input, .. } = out { Some(*input) } else { None }).collect();
    assert_eq!(done, [inputs[0], inputs[1], inputs[2], late], "{settled:?}");
}

#[test]
fn control_a_revival_that_fails_fails_each_refused_request() {
    let port = registered_port();
    let inputs: Vec<u64> = (0..2).map(|_| port.post(add_invoice())).collect();
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let refused: Vec<ClientOut> = asks.iter().flat_map(|ask| answer(&port, *ask, ended())).collect();
    let after = answer(&port, posted_asks(&refused)[0], lost());
    let failed: Vec<u64> = after.iter().filter_map(|out| if let ClientOut::Failed { input, .. } = out { Some(*input) } else { None }).collect();
    assert_eq!(failed, inputs, "{after:?}");
}

/// A mounted page, then its `LOAD` (number 2) and its own next mount (number 3), both out; the host ended the session before
/// the `LOAD`.
fn load_refused_behind_a_mount() -> (ClientPort, Vec<u64>, Vec<ClientOut>) {
    let mount = || ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("List", "INIT"), seed("Stats", "LOAD")], payload: None };
    let port = ClientPort::new(mount_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    port.post(mount());
    answered_by(&port, ok_answer);
    port.post(ClientIn::Dispatch { trait_name: "Stats".into(), entity_id: None, event: "LOAD".into(), payload: None });
    port.post(mount());
    port.run(0);
    let outs = taken(&port);
    assert_eq!(places(&outs).iter().map(|(_, number, floor)| (*number, *floor)).collect::<Vec<_>>(), [(2, 2), (3, 2)], "{outs:?}");
    let asks = posted_asks(&outs);
    let refused = answer(&port, asks[0], ended());
    (port, asks, refused)
}

/// EXEC-DIST-19: the page's own later mount already revives the session, so none is made for the refused request; it goes
/// again once that mount folded.
#[test]
fn a_later_mount_already_out_revives_the_session_for_a_refused_request() {
    let (port, asks, refused) = load_refused_behind_a_mount();
    assert!(places(&refused).is_empty(), "{refused:?}");
    assert_eq!(places(&answer(&port, asks[1], ok_answer())), [("LOAD".into(), 4, 4)]);
}

#[test]
fn control_a_later_mount_that_is_lost_revives_nothing_and_one_is_made() {
    let (port, asks, _) = load_refused_behind_a_mount();
    let after = answer(&port, asks[1], lost());
    let mounts: Vec<bool> = after.iter().filter_map(|out| if let ClientOut::Post { leg, .. } = out { Some(leg.mount.is_some()) } else { None }).collect();
    assert_eq!(mounts, [true], "{after:?}");
    assert_eq!(places(&answer(&port, posted_asks(&after)[0], ok_answer())), [("LOAD".into(), 5, 5)]);
}

/// Units of one input that do not read each other's answers go out together.
#[test]
fn a_mount_of_two_groups_posts_both_at_once() {
    let port = ClientPort::new(two_group_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    let mount = port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Alpha", "INIT"), seed("Beta", "INIT")], payload: None });
    port.run(0);
    let outs = taken(&port);
    let orbitals: Vec<&str> = outs.iter().filter_map(|out| if let ClientOut::Post { orbital, .. } = out { Some(orbital.as_str()) } else { None }).collect();
    assert_eq!(orbitals, ["First", "Second"], "{outs:?}");
    let asks = posted_asks(&outs);
    assert!(done_at(&answer(&port, asks[0], ok_answer()), mount).is_none(), "control: the mount is over with its last answer");
    assert!(done_at(&answer(&port, asks[1], ok_answer()), mount).is_some());
}

/// Pillar 1: a request nobody has answered holds no other process's post.
#[test]
fn a_slow_request_of_one_process_holds_no_post_of_another() {
    let port = ClientPort::new(two_group_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    let mount = |trait_name: &str| ClientIn::Mount { route: None, crumb: None, seeds: vec![seed(trait_name, "INIT")], payload: None };
    let mut posted = Vec::new();
    for trait_name in ["Alpha", "Beta"] {
        port.post(mount(trait_name));
        port.run(0);
        posted.push(posted_asks(&taken(&port)).len());
    }
    assert_eq!(posted, [1, 1]);
}

/// A failed request cancels neither what the same input already posted nor its fold; the input is reported failed once.
#[test]
fn a_failed_group_fails_its_mount_once_the_other_folded() {
    let port = ClientPort::new(two_group_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Alpha", "INIT"), seed("Beta", "INIT")], payload: None });
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let first = answer(&port, asks[0], lost());
    assert!(!first.iter().any(|out| matches!(out, ClientOut::Failed { .. })), "{first:?}");
    let rest = answer(&port, asks[1], ok_answer());
    let failed: Vec<Option<String>> = rest.iter().filter_map(|out| if let ClientOut::Failed { orbital, .. } = out { Some(orbital.clone()) } else { None }).collect();
    assert_eq!(failed, [Some("First".to_string())], "{rest:?}");
    assert!(rest.iter().any(|out| matches!(out, ClientOut::Folded { .. })), "{rest:?}");
}

/// EXEC-DIST-7: the frames a fold finds missing are asked for after that fold; it holds no other process's request.
#[test]
fn a_resync_waits_for_its_own_fold_and_holds_no_other_post() {
    let port = ClientPort::new(writer_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post_registered(Ok(HostTopology::CarriesCircuitState));
    let load = || ClientIn::Dispatch { trait_name: "Writer".into(), entity_id: None, event: "LOAD".into(), payload: None };
    port.post(load());
    port.run(0);
    let first = taken(&port);
    let gap = |leg: &crate::effects::response::EventRequest| as_http(Ok(gap_then_snapshot(leg)));
    let ClientOut::Post { ask, leg, .. } = first.iter().find(|out| matches!(out, ClientOut::Post { .. })).unwrap() else { unreachable!() };
    let after = answer(&port, *ask, gap(leg));
    assert_eq!(places(&after), [("$FRAMES".into(), 2, 2)], "{after:?}");
    port.post(load());
    port.run(0);
    assert_eq!(places(&taken(&port)), [("LOAD".into(), 3, 2)], "the later request does not wait for the resync");
}

#[test]
fn answers_in_dispatch_order_fold_at_once() {
    let port = registered_port();
    let first = port.post(add_invoice());
    let second = port.post(add_invoice());
    let mut seen = Vec::new();
    for _ in 0..2 {
        port.run(0);
        let outs = taken(&port);
        for ask in posted_asks(&outs) {
            port.post(ClientIn::Answer { ask, answer: ok_answer() });
        }
        seen.extend(outs);
    }
    port.run(0);
    seen.extend(taken(&port));
    let first_done = done_at(&seen, first).expect("the first settles");
    let second_done = done_at(&seen, second).expect("the second settles");
    assert!(first_done < second_done, "{seen:?}");
    assert!(!seen.iter().any(|out| matches!(out, ClientOut::Failed { .. })), "{seen:?}");
}

#[test]
fn a_flight_the_host_abandons_frees_the_ones_behind_it() {
    let port = registered_port();
    let first = port.post(add_invoice());
    let second = port.post(add_invoice());
    port.run(0);
    let asks = posted_asks(&taken(&port));
    let early = answer(&port, asks[1], ok_answer());
    assert!(done_at(&early, second).is_none(), "control: its answer waits behind the open flight: {early:?}");
    let after = answer(&port, asks[0], lost());
    assert!(after.iter().any(|out| matches!(out, ClientOut::Failed { input, .. } if *input == first)), "{after:?}");
    assert!(done_at(&after, second).is_some(), "{after:?}");
}

#[test]
fn a_flight_of_no_legs_opens_no_flight() {
    let port = ClientPort::new(books_with_tally(serde_json::json!([])), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    let init = port.post(tally_init());
    port.run(0);
    let outs = taken(&port);
    assert!(done_at(&outs, init).is_some(), "{outs:?}");
    assert!(posted_asks(&outs).is_empty(), "{outs:?}");
    assert!(!port.kernel().embedded.end_flight(0), "no flight was opened for it");
}

fn self_listening_port() -> ClientPort {
    let schema: OrbitalSchema = from_json_value(&serde_json::json!({
        "name": "app", "typeContractVersion": 1, "orbitals": [{
            "name": "O",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Caller", "linkedEntity": "E", "dispatch": "client", "emits": [{ "event": "PROGRESS" }],
                  "listens": [{ "event": "PROGRESS", "triggers": "PROGRESS", "source": { "kind": "trait", "trait": "Caller" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "once" }, { "name": "twice" }],
                      "transitions": [
                          { "from": "idle", "to": "once", "event": "PROGRESS", "effects": [] },
                          { "from": "once", "to": "twice", "event": "PROGRESS", "effects": [] }] } },
                { "name": "Watcher", "linkedEntity": "E", "dispatch": "client",
                  "listens": [{ "event": "PROGRESS", "triggers": "SEEN", "source": { "kind": "trait", "trait": "Caller" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "seen" }],
                      "transitions": [{ "from": "idle", "to": "seen", "event": "SEEN", "effects": [] }] } }
            ]
        }]
    }))
    .unwrap();
    let port = ClientPort::new(schema, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port
}

fn caller_progress_frame(target: Option<&str>) -> ClientIn {
    let mut frame = serde_json::json!({ "type": "bus", "event": "PROGRESS", "source": { "orbital": "O", "trait": "Caller" } });
    if let Some(target) = target {
        frame["target"] = serde_json::json!(target);
    }
    ClientIn::FeedFrame { id: None, data: frame.to_string() }
}

fn state_of(port: &ClientPort, trait_name: &str) -> String {
    port.kernel().embedded.get_state(trait_name, None)
}

/// A live message of the running call runs the caller's own arm once and does not run a self-listening caller a second
/// time through its own listener route; every other listener hears it.
#[test]
fn an_origin_frame_does_not_run_a_self_listening_caller_a_second_time() {
    let port = self_listening_port();
    port.post(caller_progress_frame(Some("origin")));
    port.run(0);
    taken(&port);
    assert_eq!(state_of(&port, "Caller"), "once");
    assert_eq!(state_of(&port, "Watcher"), "seen");
}

#[test]
fn control_a_peer_frame_after_the_callers_own_arm_ran_runs_the_self_route_again() {
    let port = self_listening_port();
    port.post(ClientIn::Dispatch { trait_name: "Caller".into(), entity_id: None, event: "PROGRESS".into(), payload: None });
    port.run(0);
    taken(&port);
    assert_eq!(state_of(&port, "Caller"), "once");
    port.post(caller_progress_frame(None));
    port.run(0);
    taken(&port);
    assert_eq!(state_of(&port, "Caller"), "twice", "the double run the origin delivery removes");
    assert_eq!(state_of(&port, "Watcher"), "seen");
}

fn guest_stage_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Session", "linkedEntity": "Run",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT", "effects": [["fetch", "Run", {}]] },
                          { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["persist", "create", "Run", {}]] }
                      ] } },
                { "name": "Stage", "dispatch": "client",
                  "listens": [{ "event": "PAINTS", "triggers": "PAINTS", "source": { "kind": "trait", "trait": "Session" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT" },
                          { "from": "idle", "to": "idle", "event": "PAINTS", "effects": [["emit", "SHOWN", {}]] },
                          { "from": "idle", "to": "shown", "event": "SHOWN", "effects": [["render-ui", "main", { "type": "typography", "content": "guest" }]] }
                      ] } }
            ]
        }]
    }))
    .unwrap()
}

#[test]
fn a_server_emit_heard_by_a_client_trait_paints_in_the_ports_fold_for_that_dispatch() {
    use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
    let port = ClientPort::new(guest_stage_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Session", "INIT"), seed("Stage", "INIT")], payload: None });
    answered_by(&port, || as_http(Ok(EventResponse { success: true, ..Default::default() })));
    let input = port.post(ClientIn::Dispatch { trait_name: "Session".into(), entity_id: None, event: "OPEN".into(), payload: None });
    let outs = answered_by(&port, || {
        as_http(Ok(EventResponse {
            success: true,
            emitted_events: vec![EmittedEvent { external: None,
                event: "PAINTS".to_string(),
                payload: None,
                source: Some(BusEventSource { r#trait: Some("Session".to_string()), orbital: Some("Main".to_string()), ..Default::default() }),
            }],
            ..Default::default()
        }))
    });
    let painted = outs.iter().any(|out| match out {
        ClientOut::Folded { input: i, response } if *i == input => {
            response.client_effects_by_trait.as_ref().is_some_and(|by| by.iter().any(|t| t.trait_name == "Stage"))
        }
        _ => false,
    });
    assert!(painted, "Stage paints in the fold of the dispatch that brought PAINTS: {outs:#?}");
}

#[test]
fn a_server_emit_in_a_mount_answer_paints_the_client_listener_in_that_mount() {
    use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
    let port = ClientPort::new(guest_stage_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let input = port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Session", "INIT"), seed("Stage", "INIT")], payload: None });
    let outs = answered_by(&port, || {
        as_http(Ok(EventResponse {
            success: true,
            emitted_events: vec![EmittedEvent { external: None,
                event: "PAINTS".to_string(),
                payload: None,
                source: Some(BusEventSource { r#trait: Some("Session".to_string()), orbital: Some("Main".to_string()), ..Default::default() }),
            }],
            ..Default::default()
        }))
    });
    let painted = outs.iter().any(|out| match out {
        ClientOut::Folded { input: i, response } if *i == input => {
            response.client_effects_by_trait.as_ref().is_some_and(|by| by.iter().any(|t| t.trait_name == "Stage" && t.event.as_deref() == Some("SHOWN")))
        }
        _ => false,
    });
    assert!(painted, "Stage paints SHOWN in the mount's fold: {outs:#?}");
}

/// `Host` (server) is pushed a dispatch that emits KICK; `Opener` (client) hears it, paints, and emits GO; `Session`
/// (server) hears GO and owes the host a leg, whose answer emits PAINTS; `Stage` (client) hears PAINTS and paints.
fn pushed_cascade_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Host", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }, { "from": "idle", "to": "idle", "event": "PUSHED", "effects": [["emit", "KICK", {}]] }] } },
                { "name": "Opener", "dispatch": "client",
                  "listens": [{ "event": "KICK", "triggers": "KICK", "source": { "kind": "trait", "trait": "Host" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "opening" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT" },
                          { "from": "idle", "to": "opening", "event": "KICK", "effects": [["render-ui", "main", { "type": "typography", "content": "opening" }], ["emit", "GO", {}]] }
                      ] } },
                { "name": "Session", "linkedEntity": "Run",
                  "listens": [{ "event": "GO", "triggers": "GO", "source": { "kind": "trait", "trait": "Opener" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }, { "from": "idle", "to": "idle", "event": "GO", "effects": [["persist", "create", "Run", {}]] }] } },
                { "name": "Stage", "dispatch": "client",
                  "listens": [{ "event": "PAINTS", "triggers": "PAINTS", "source": { "kind": "trait", "trait": "Session" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "shown" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "INIT" },
                          { "from": "idle", "to": "shown", "event": "PAINTS", "effects": [["render-ui", "main", { "type": "typography", "content": "guest" }]] }
                      ] } }
            ]
        }]
    }))
    .unwrap()
}

fn painted_in_order(outs: &[ClientOut], input: u64) -> Vec<String> {
    let mut seen = Vec::new();
    for out in outs {
        let responses: Vec<&EventResponse> = match out {
            ClientOut::Folded { input: i, response } if *i == input => vec![&**response],
            ClientOut::Done { input: i, responses, .. } if *i == input => responses.iter().collect(),
            _ => continue,
        };
        for response in responses {
            for effect in response.client_effects_by_trait.iter().flatten() {
                seen.push(effect.trait_name.clone());
            }
        }
    }
    seen
}

/// A live frame's own fold is handed out before the folds of the legs it owed: what painted first in the kernel paints
/// first on the host, so a later fold is never overwritten by the earlier one.
#[test]
fn a_live_frames_own_fold_is_handed_out_before_the_folds_of_the_legs_it_owed() {
    use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed("Opener", "INIT"), seed("Stage", "INIT")], payload: None });
    answered_by(&port, || as_http(Ok(EventResponse { success: true, ..Default::default() })));
    let frame = serde_json::json!({
        "type": "dispatch",
        "orbitalName": "Main",
        "request": { "event": "PUSHED", "targetTrait": "Host" },
        "response": { "success": true, "transitioned": true, "states": { "Host": "idle" },
            "emittedEvents": [{ "event": "KICK", "source": { "trait": "Host", "orbital": "Main" } }] }
    });
    let input = port.post(ClientIn::FeedFrame { id: None, data: frame.to_string() });
    let outs = answered_by(&port, || {
        as_http(Ok(EventResponse {
            success: true,
            emitted_events: vec![EmittedEvent { external: None,
                event: "PAINTS".to_string(),
                payload: None,
                source: Some(BusEventSource { r#trait: Some("Session".to_string()), orbital: Some("Main".to_string()), ..Default::default() }),
            }],
            ..Default::default()
        }))
    });
    assert_eq!(painted_in_order(&outs, input), ["Opener", "Stage"], "{outs:#?}");
}

fn leg_a_open(port: &ClientPort) -> (u64, u64) {
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    let input = port.post(ClientIn::Dispatch { trait_name: "Session".into(), entity_id: None, event: "GO".into(), payload: None });
    port.run(0);
    let ask = taken(port).iter().find_map(|out| if let ClientOut::Post { ask, .. } = out { Some(*ask) } else { None });
    (input, ask.expect("leg A is posted"))
}

fn pushed_at_version(from: u64) -> ClientIn {
    let frame = serde_json::json!({
        "type": "dispatch",
        "orbitalName": "Main",
        "request": { "event": "PUSHED", "targetTrait": "Host" },
        "response": { "success": true, "transitioned": true, "states": { "Host": "idle" },
            "frames": { "session": "port-test", "epoch": { "boot": 1, "life": 1 }, "from": from, "to": from + 1, "ops": [] },
            "emittedEvents": [{ "event": "KICK", "source": { "trait": "Host", "orbital": "Main" } }] }
    });
    ClientIn::FeedFrame { id: None, data: frame.to_string() }
}

/// EXEC-DIST-9: a push of a later dispatch that overtakes the answer of an earlier leg folds after it, as delivered
/// in order.
#[test]
fn a_push_that_overtakes_an_earlier_answer_folds_after_it() {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let (leg_a, ask) = leg_a_open(&port);
    let push = port.post(pushed_at_version(1));
    port.run(0);
    let early = taken(&port);
    assert!(!early.iter().any(|out| matches!(out, ClientOut::Post { .. })), "the push waits for leg A: {early:#?}");
    assert!(painted_in_order(&early, push).is_empty(), "{early:#?}");
    let answer: EventResponse = from_json_value(&serde_json::json!({
        "success": true,
        "frames": { "session": "port-test", "epoch": { "boot": 1, "life": 1 }, "from": 0, "to": 1, "ops": [] },
        "emittedEvents": [{ "event": "PAINTS", "source": { "trait": "Session", "orbital": "Main" } }]
    }))
    .unwrap();
    port.post(ClientIn::Answer { ask, answer: as_http(Ok(answer)) });
    let outs = answered_by(&port, || as_http(Ok(EventResponse { success: true, ..Default::default() })));
    assert_eq!(painted_in_order(&outs, leg_a), ["Stage"], "{outs:#?}");
    assert_eq!(painted_in_order(&outs, push), ["Opener"], "{outs:#?}");
    let done_at = |input: u64| outs.iter().position(|out| matches!(out, ClientOut::Done { input: i, .. } if *i == input));
    assert!(done_at(leg_a) < done_at(push), "{outs:#?}");
}

/// The host sealed leg A, a push, then leg B: they fold in that order though B's answer comes first and A's last.
#[test]
fn a_push_sealed_between_two_open_requests_folds_between_them() {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let (leg_a, ask_a) = leg_a_open(&port);
    let leg_b = port.post(ClientIn::Dispatch { trait_name: "Session".into(), entity_id: None, event: "GO".into(), payload: None });
    port.run(0);
    let ask_b = posted_asks(&taken(&port))[0];
    let sealed = |from: u64| -> LegAnswer {
        let written = crate::effects::FrameOp::Set { frames: vec![("Session".into(), ValueMap::default())] };
        let frames = serde_json::json!({ "session": "port-test", "epoch": { "boot": 1, "life": 1 }, "from": from, "to": from + 1, "ops": [written] });
        as_http(Ok(from_json_value(&serde_json::json!({ "success": true, "frames": frames })).unwrap()))
    };
    let mut outs = answer(&port, ask_b, sealed(2));
    let push = port.post(pushed_at_version(1));
    port.run(0);
    outs.extend(taken(&port));
    assert!(done_at(&outs, leg_b).is_none() && painted_in_order(&outs, push).is_empty(), "{outs:#?}");
    let after = answer(&port, ask_a, sealed(0));
    let painted = after.iter().position(|out| matches!(out, ClientOut::Folded { input, .. } if *input == push)).expect("the push folds");
    assert!(done_at(&after, leg_a).unwrap() < painted && painted < done_at(&after, leg_b).unwrap(), "{after:#?}");
    assert!(frames_posts(&after).is_empty(), "the versions came without a gap: {after:#?}");
}

#[test]
fn control_a_push_at_the_version_held_folds_while_a_leg_is_open() {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    leg_a_open(&port);
    port.post(pushed_at_version(0));
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Post { .. })), "the push ran and posted what it owes: {outs:#?}");
}

fn peer_frame(event: &str, trait_name: &str) -> ClientIn {
    let frame = serde_json::json!({ "type": "bus", "event": event, "source": { "orbital": "Main", "trait": trait_name } });
    ClientIn::FeedFrame { id: None, data: frame.to_string() }
}

fn answer_of_leg_a() -> LegAnswer {
    let answer: EventResponse = from_json_value(&serde_json::json!({
        "success": true,
        "frames": { "session": "port-test", "epoch": { "boot": 1, "life": 1 }, "from": 0, "to": 1, "ops": [] }
    }))
    .unwrap();
    as_http(Ok(answer))
}

/// EXEC-DIST-9: a push waiting for an earlier answer holds only its own sender's later items.
#[test]
fn a_peer_event_of_another_sender_folds_while_a_push_waits() {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    leg_a_open(&port);
    let push = port.post(pushed_at_version(1));
    let peer = port.post(peer_frame("PAINTS", "Session"));
    port.run(0);
    let outs = taken(&port);
    assert!(done_at(&outs, push).is_none(), "the push still waits for its base: {outs:#?}");
    assert!(done_at(&outs, peer).is_some(), "{outs:#?}");
    assert_eq!(painted_in_order(&outs, peer), ["Stage"], "{outs:#?}");
}

#[test]
fn control_an_event_of_the_waiting_pushs_sender_waits_behind_it() {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let (leg_a, ask) = leg_a_open(&port);
    let push = port.post(pushed_at_version(1));
    let later = port.post(peer_frame("KICK", "Host"));
    port.run(0);
    let early = taken(&port);
    assert!(done_at(&early, push).is_none() && done_at(&early, later).is_none(), "{early:#?}");
    port.post(ClientIn::Answer { ask, answer: answer_of_leg_a() });
    let outs = answered_by(&port, || as_http(Ok(EventResponse { success: true, ..Default::default() })));
    let folded = |input: u64| outs.iter().position(|out| matches!(out, ClientOut::Folded { input: i, .. } | ClientOut::Done { input: i, .. } if *i == input));
    assert!(folded(leg_a) < folded(push), "{outs:#?}");
    assert!(folded(push).is_some() && folded(push) < folded(later), "{outs:#?}");
}

/// The sender of a later event may be a trait the waiting push only moves by its frames.
#[test]
fn an_event_of_a_trait_the_waiting_push_moves_waits_behind_it() {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    leg_a_open(&port);
    let ClientIn::FeedFrame { data, .. } = pushed_at_version(1) else { panic!("a feed frame") };
    let mut frame: serde_json::Value = from_json_str(&data).unwrap();
    frame["response"]["frames"]["ops"] = serde_json::json!([["state", "Session", "idle"]]);
    let push = port.post(ClientIn::FeedFrame { id: None, data: frame.to_string() });
    let later = port.post(peer_frame("PAINTS", "Session"));
    port.run(0);
    let outs = taken(&port);
    assert!(done_at(&outs, push).is_none() && done_at(&outs, later).is_none(), "{outs:#?}");
}

fn one_hop_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "Hop", "typeContractVersion": 1, "orbitals": [{
            "name": "Solo",
            "entity": { "name": "Thing", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Mover", "dispatch": "client", "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }, { "name": "moved" }],
                "transitions": [{ "from": "idle", "to": "moved", "event": "GO" }] } }]
        }]
    }))
    .unwrap()
}

fn dispatch_of(kernel: &ClientKernel, trait_name: &str, event: &str) -> ClientDispatch {
    let orbital = kernel.embedded.owning_orbital(trait_name).unwrap();
    kernel
        .embedded
        .kernel()
        .program_turn()
        .dispatch_with_server_leg(&orbital, trait_name, None, event, Value::Null, None)
        .unwrap()
}

fn planned_json(by: &ByTopology<PlannedDispatch>) -> serde_json::Value {
    serde_json::json!([
        serde_json::to_value(&by.carries).unwrap(),
        serde_json::to_value(&by.holds).unwrap()
    ])
}

#[test]
fn control_a_plan_of_a_dispatch_with_no_legs_equals_the_unflown_wires() {
    let kernel = fan_out_kernel(BEAT_TICK);
    let dispatch = dispatch_of(&kernel, "Ticker", "INIT");
    assert!(dispatch.server_legs.is_empty());
    let orbital = kernel.embedded.owning_orbital("Ticker").unwrap();
    let wire = kernel.embedded.unflown_wire(&orbital, dispatch.clone()).unwrap();
    let plan = kernel.plan(&dispatch).unwrap();
    assert_eq!(planned_json(&plan.by), planned_json(&ByTopology::of_dispatch(&wire)));
}

fn resync_job() -> super::jobs::Job {
    super::jobs::Job::new(None, vec![super::jobs::Unit::Resync { orbital: "Main".into(), resync: crate::kernel::FramesResync { session: "legs-test".into(), since: 0, at: LegResidence::Server } }])
}

#[test]
fn a_leg_with_no_declared_topology_fails_by_name() {
    let kernel = ClientKernel::new(books_schema(), "legs-test".into(), None, crate::config::ProgramHalves::Whole, crate::support::SCHEDULER).unwrap();
    let advance = resync_job().advance(&kernel);
    assert!(
        matches!(&advance, super::jobs::Advance::Done(Err(BridgeError::InvalidRequest(message))) if message.contains("register")),
        "a leg is never shaped for a topology nobody declared"
    );
}

#[test]
fn control_a_leg_with_a_declared_topology_is_posted() {
    let kernel = ClientKernel::new(books_schema(), "legs-test".into(), None, crate::config::ProgramHalves::Whole, crate::support::SCHEDULER).unwrap();
    kernel.registered(HostTopology::CarriesCircuitState);
    assert!(matches!(resync_job().advance(&kernel), super::jobs::Advance::Post(posts) if posts.len() == 1));
}

fn navigate_with_tab(tab: Value) -> ClientIn {
    ClientIn::Navigate {
        path: "/notes".into(),
        params: Some(Value::object([("tab".to_string().into(), tab)].into_iter().collect::<ValueMap>())),
        crumb: None,
        replace: None,
    }
}

#[test]
fn two_param_sets_that_serialize_alike_are_two_mounts() {
    let port = routed_port();
    port.post(navigate_with_tab(Value::Number(f64::NAN)));
    port.run(0);
    assert_eq!(seeds_mounted(&taken(&port)), ["ListTrait"]);
    port.post(navigate_with_tab(Value::Null));
    port.run(0);
    assert_eq!(seeds_mounted(&taken(&port)), ["ListTrait"], "other params are another mount");
}

#[test]
fn control_the_same_params_open_one_mount() {
    let port = routed_port();
    port.post(navigate_with_tab(Value::Null));
    port.run(0);
    assert_eq!(seeds_mounted(&taken(&port)), ["ListTrait"]);
    port.post(navigate_with_tab(Value::Null));
    port.run(0);
    assert!(seeds_mounted(&taken(&port)).is_empty());
}

#[test]
fn a_finished_sign_out_drops_the_held_credential_and_names_where_the_program_starts_again() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::HostAsked { op: "auth/sign-out".into(), succeeded: false });
    port.run(0);
    let outs = taken(&port);
    assert!(viewer_changes(&outs).is_empty(), "control: a failed sign-out keeps the viewer: {outs:?}");
    port.post(ClientIn::HostAsked { op: "auth/sign-out".into(), succeeded: true });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(viewer_changes(&outs), [Some("/notes".to_string())], "{outs:?}");
    assert_eq!(port.kernel().embedded().kernel().host_credential(), Some(HostCredential::Absent));
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert!(viewer_changes(&outs).is_empty(), "the host's own report of the same sign-out is no second change: {outs:?}");
}

fn ends_host_credential(op: &str) -> bool {
    orbital_core_base::language::registry::try_get_operator(op).expect("an installed operator").ends_host_credential
}

#[test]
fn c14_an_operator_without_the_fact_clears_nothing_when_it_succeeds() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    for op in ["auth/sign-in", "auth/consent"] {
        assert!(!ends_host_credential(op), "{op}");
        port.post(ClientIn::HostAsked { op: op.into(), succeeded: true });
        port.run(0);
        let outs = taken(&port);
        assert!(viewer_changes(&outs).is_empty(), "{op}: {outs:?}");
        assert!(!outs.iter().any(|out| matches!(out, ClientOut::KeepIdentity { identity: None })), "{op}: {outs:?}");
        assert_eq!(port.kernel().embedded().kernel().host_credential(), Some(HostCredential::Held), "{op}");
    }
}

#[test]
fn control_c14_sign_out_carries_the_fact_and_clears_the_kept_identity() {
    use crate::kernel::page_circuit::HostCredential;
    assert!(ends_host_credential("auth/sign-out"));
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::HostAsked { op: "auth/sign-out".into(), succeeded: true });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::KeepIdentity { identity: None })), "{outs:?}");
}

#[test]
fn another_viewer_signed_in_before_the_restart_lands_on_the_page_that_was_open() {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Credential { credential: HostCredential::Absent, subject: None });
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
    port.run(0);
    let outs = taken(&port);
    assert_eq!(viewer_changes(&outs), [Some("/notes".to_string()), Some("/notes".to_string())], "{outs:?}");
}

#[test]
fn a_viewer_lost_while_the_host_restores_is_a_change_and_control_the_same_one_restored_is_not() {
    use crate::kernel::page_circuit::HostCredential;
    let through_restoring = |last: HostCredential| {
        let port = gated_port();
        port.post(ClientIn::Credential { credential: HostCredential::Held, subject: None });
        port.post(navigate("/notes"));
        port.post(ClientIn::Credential { credential: HostCredential::Restoring, subject: None });
        port.run(0);
        taken(&port);
        port.post(ClientIn::Credential { credential: last, subject: None });
        port.run(0);
        viewer_changes(&taken(&port))
    };
    assert_eq!(through_restoring(HostCredential::Absent), [Some("/notes".to_string())]);
    assert!(through_restoring(HostCredential::Held).is_empty(), "control");
}

fn outside_opens(outs: &[ClientOut]) -> Vec<String> {
    outs.iter().filter_map(|out| if let ClientOut::Done { external, .. } = out { external.clone() } else { None }).collect()
}

fn page_locales(outs: &[ClientOut]) -> Vec<Option<String>> {
    outs.iter().filter_map(|out| if let ClientOut::Page { locale, .. } = out { Some(locale.clone()) } else { None }).collect()
}

fn gated_viewer(first: &str, second: &str) -> Vec<Option<String>> {
    use crate::kernel::page_circuit::HostCredential;
    let port = gated_port();
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: Some(first.into()) });
    port.post(navigate("/notes"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Credential { credential: HostCredential::Held, subject: Some(second.into()) });
    port.run(0);
    viewer_changes(&taken(&port))
}

#[test]
fn another_subject_under_a_held_credential_is_a_viewer_change() {
    assert_eq!(gated_viewer("alice", "bob"), [Some("/notes".to_string())]);
}

#[test]
fn control_the_same_subject_told_again_changes_no_viewer() {
    assert!(gated_viewer("alice", "alice").is_empty());
}

#[test]
fn a_navigate_to_an_outside_address_is_answered_for_the_host_to_open() {
    let port = routed_port();
    port.post(navigate("https://docs.test/a"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(outside_opens(&outs), ["https://docs.test/a".to_string()]);
    assert!(pages_opened(&outs).is_empty(), "{outs:?}");
}

#[test]
fn control_a_navigate_to_another_scheme_or_a_page_opens_nothing_outside() {
    let port = routed_port();
    port.post(navigate("javascript:alert(1)"));
    port.post(navigate("/notes"));
    port.run(0);
    assert!(outside_opens(&taken(&port)).is_empty());
}

#[test]
fn an_opened_page_names_the_locale_of_its_address() {
    let port = routed_port();
    port.post(navigate("/ar/notes"));
    port.run(0);
    assert_eq!(page_locales(&taken(&port)), [Some("ar".to_string())]);
}

#[test]
fn control_a_program_with_no_locales_names_none() {
    let mut program = serde_json::to_value(routed_program()).unwrap();
    program.as_object_mut().unwrap().remove("locales");
    let port = ClientPort::new(from_json_value(&program).unwrap(), "locale-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.post(navigate("/notes"));
    port.run(0);
    assert_eq!(page_locales(&taken(&port)), [None]);
}

fn painter_trait(name: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name, "dispatch": "client",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT",
                "effects": [["render-ui", "main", { "type": "stat-display", "label": name, "value": 1 }]] }]
        }
    })
}

fn painted_by(trait_name: &str) -> Vec<String> {
    let kernel = Client::new(schema_of(vec![orbital("Main", "Note", vec![painter_trait("Shown"), painter_trait("Gone")])]), None).unwrap();
    kernel.embedded().remount(vec!["Shown".into()]).unwrap();
    let input = kernel.begin(trait_name, "INIT", Value::Null);
    kernel.local(input).into_iter().flat_map(|response| response.client_effects_by_trait.into_iter().flatten()).map(|paint| paint.trait_name).collect()
}

#[test]
fn a_local_dispatch_hands_the_host_no_paint_of_an_unmounted_trait() {
    assert!(painted_by("Gone").is_empty());
}

#[test]
fn control_a_local_dispatch_keeps_a_mounted_traits_paint() {
    assert_eq!(painted_by("Shown"), ["Shown".to_string()]);
}

#[test]
fn a_navigate_to_a_tel_address_answers_done_external() {
    let port = routed_port();
    port.post(navigate("tel:+15551234567"));
    port.run(0);
    let outs = taken(&port);
    assert_eq!(outside_opens(&outs), ["tel:+15551234567".to_string()]);
    assert!(pages_opened(&outs).is_empty(), "{outs:?}");
}

fn pages_rewritten(outs: &[ClientOut]) -> Vec<bool> {
    outs.iter().filter_map(|out| if let ClientOut::Page { rewritten, .. } = out { Some(*rewritten) } else { None }).collect()
}

#[test]
fn a_page_rewritten_in_place_says_so() {
    let port = routed_port();
    port.post(navigate("/notes/42"));
    port.run(0);
    taken(&port);
    port.post(ClientIn::Navigate { path: "?tab=b".into(), params: None, crumb: None, replace: Some(true) });
    port.run(0);
    assert_eq!(pages_rewritten(&taken(&port)), [true]);
}

#[test]
fn control_a_page_opened_or_replaced_by_another_is_not_rewritten() {
    let port = routed_port();
    port.post(navigate("/notes/42"));
    port.run(0);
    assert_eq!(pages_rewritten(&taken(&port)), [false]);
    port.post(ClientIn::Navigate { path: "/notes".into(), params: None, crumb: None, replace: Some(true) });
    port.run(0);
    assert_eq!(pages_rewritten(&taken(&port)), [false]);
}

fn embedded_at_mount(traits: Vec<serde_json::Value>, seeded: &str) -> Vec<Vec<String>> {
    let port = ClientPort::new(schema_of(vec![orbital("Main", "Note", traits)]), "embed-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    port.post(ClientIn::Mount { route: None, crumb: None, seeds: vec![seed(seeded, "INIT")], payload: None });
    port.run(0);
    taken(&port).into_iter().filter_map(|out| if let ClientOut::Mounted { embedded, .. } = out { Some(embedded) } else { None }).collect()
}

#[test]
fn a_mount_with_no_page_names_the_embedded_traits() {
    let host = serde_json::json!({
        "name": "Host", "dispatch": "client",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", "@trait.Child"]] }]
        }
    });
    assert_eq!(embedded_at_mount(vec![host, painter_trait("Child")], "Host"), [vec!["Child".to_string()]]);
}

#[test]
fn control_a_mount_of_a_program_that_embeds_nothing_names_none() {
    assert_eq!(embedded_at_mount(vec![painter_trait("Shown"), painter_trait("Gone")], "Shown"), [Vec::<String>::new()]);
}

/// What each `done` of a start names as embedded.
fn embedded_at_start(schema: OrbitalSchema) -> Vec<Option<Vec<String>>> {
    let port = ClientPort::new(schema, "embed-start-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::NoHost });
    let input = port.post(ClientIn::Start);
    port.run(0);
    taken(&port).into_iter().filter_map(|out| match out {
        ClientOut::Done { input: done, embedded, .. } if done == input => Some(embedded),
        _ => None,
    }).collect()
}

#[test]
fn a_pageless_start_names_the_embedded_traits() {
    let host = serde_json::json!({
        "name": "Host", "dispatch": "client",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [["render-ui", "main", "@trait.Child"]] }]
        }
    });
    let schema = schema_of(vec![orbital("Main", "Note", vec![host, painter_trait("Child")])]);
    assert_eq!(embedded_at_start(schema), [Some(vec!["Child".to_string()])]);
}

#[test]
fn control_a_start_that_opens_a_page_leaves_the_embedded_set_to_its_mount() {
    assert_eq!(embedded_at_start(saving_schema()), [None]);
}

/// One response of everything in `responses`, folded in order.
fn merged(responses: Vec<EventResponse>) -> EventResponse {
    let mut all = EventResponse { success: true, ..Default::default() };
    for response in responses {
        all.append_fold(response);
    }
    all
}

/// What an input painted here and everything its answers added.
fn whole(settled: Settled) -> EventResponse {
    merged(settled.local.into_iter().chain(settled.added).collect())
}

/// `LocalToggle` owes its persist to the host; `Watcher` hears the host's `SAVED` when the answer folds.
fn click_answered_to_a_listener() -> Client {
    let toggle = serde_json::json!({
        "name": "LocalToggle", "linkedEntity": "Note", "dispatch": "client",
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "created" }],
            "transitions": [{ "from": "idle", "to": "created", "event": "CREATE",
                "effects": [["persist", "create", "Note", {}]] }]
        }
    });
    let watcher = serde_json::json!({
        "name": "Watcher", "dispatch": "client",
        "listens": [{ "event": "SAVED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "LocalToggle" } }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
            "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD" }]
        }
    });
    let answer = EventResponse {
        success: true,
        emitted_events: vec![EmittedEvent {
            external: None,
            event: "SAVED".into(),
            payload: None,
            source: Some(BusEventSource { orbital: Some("Main".into()), r#trait: Some("LocalToggle".into()), ..Default::default() }),
        }],
        ..Default::default()
    };
    let bridge: Arc<dyn ServerBridge> = Arc::new(ScriptedBridge::new(vec![Ok(answer)]));
    Client::new(schema_of(vec![orbital("Main", "Note", vec![toggle, watcher])]), Some(bridge)).unwrap()
}

#[test]
fn a_click_and_the_fold_of_its_answer_are_one_operation() {
    let kernel = click_answered_to_a_listener();
    let subscription = kernel.embedded().kernel().hop_feed().subscribe(std::num::NonZeroUsize::new(256).unwrap(), Box::new(|| {}));
    kernel.dispatch("LocalToggle", "CREATE", Value::Null).unwrap();
    let hops = subscription.take_all().expect("hops").hops;
    let stepped = |name: &str| hops.iter().find(|hop| hop.kind == HopKind::Step && hop.trait_name.as_deref() == Some(name));
    let click = stepped("LocalToggle").expect("the click's step");
    assert!(stepped("Watcher").is_some(), "control: the answer folded to its listener: {hops:?}");
    assert!(click.op.is_some(), "{hops:?}");
    assert!(hops.iter().all(|hop| hop.op == click.op), "{hops:?}");
}

#[test]
fn control_a_click_nobody_watches_writes_no_hop() {
    let kernel = click_answered_to_a_listener();
    kernel.dispatch("LocalToggle", "CREATE", Value::Null).unwrap();
    assert_eq!(kernel.snapshot_trait("Watcher", None).state, "heard", "control: the sequence ran");
    let subscription = kernel.embedded().kernel().hop_feed().subscribe(std::num::NonZeroUsize::new(256).unwrap(), Box::new(|| {}));
    assert!(subscription.take_all().is_none());
}

fn traced(mut schema: OrbitalSchema) -> OrbitalSchema {
    schema.trace = Some(orbital_core_base::schema::types::ProgramTrace { capacity: std::num::NonZeroUsize::new(256).unwrap(), every_ms: 100 });
    schema
}

/// One click answered on the port: the outs before the trace is due, the leg's `clientRef`, then the outs once due.
fn clicked_on_the_port(schema: OrbitalSchema) -> (Vec<ClientOut>, Option<String>, Vec<ClientOut>) {
    let port = ClientPort::new(schema, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(add_invoice());
    port.run(0);
    let mut early = taken(&port);
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    let posted = taken(&port);
    let (ask, client_ref) = posted
        .iter()
        .find_map(|out| if let ClientOut::Post { ask, leg, .. } = out { Some((*ask, leg.client_ref.clone())) } else { None })
        .expect("the click posts its leg");
    early.extend(posted);
    port.post(ClientIn::Answer { ask, answer: ok_answer() });
    port.run(0);
    early.extend(taken(&port));
    port.run(100);
    (early, client_ref, taken(&port))
}

fn traced_hops(outs: &[ClientOut]) -> Vec<&crate::kernel::TraceHop> {
    outs.iter().filter_map(|out| if let ClientOut::Traced { batch } = out { Some(&batch.hops) } else { None }).flatten().collect()
}

#[test]
fn a_program_that_asks_for_a_trace_posts_its_hops_when_due() {
    let (early, client_ref, due) = clicked_on_the_port(traced(books_schema()));
    assert!(traced_hops(&early).is_empty(), "{early:?}");
    assert!(early.iter().any(|out| matches!(out, ClientOut::NextWake { in_ms: Some(100), .. })), "{early:?}");
    assert!(client_ref.is_some());
    let hops = traced_hops(&due);
    for kind in [HopKind::Door, HopKind::Ask, HopKind::Answer, HopKind::Applied, HopKind::PaintAsked] {
        assert!(hops.iter().any(|hop| hop.kind == kind), "{kind:?}: {hops:?}");
    }
}

#[test]
fn control_a_program_with_no_trace_posts_no_hops_and_names_no_client_ref() {
    let (early, client_ref, due) = clicked_on_the_port(books_schema());
    assert!(!early.iter().chain(&due).any(|out| matches!(out, ClientOut::Traced { .. })), "{early:?} {due:?}");
    assert_eq!(client_ref, None);
}

/// EXEC-TRACE-4: a firing writes a `tick` hop declared by its `tick`.
#[test]
fn a_traced_clients_tick_is_one_operation_of_its_own() {
    let port = mounted_traced_ticker();
    let outs = woken_and_flushed(&port, 200);
    let hops = traced_hops(&outs);
    let op = hops.iter().find(|hop| hop.kind == HopKind::Effect).expect("the tick's effect hop").op;
    assert!(op.is_some(), "{hops:?}");
    // The firing states itself: one tick hop of that operation, named by the tick's declaration.
    let firing = hops.iter().find(|hop| hop.kind == HopKind::Tick).expect("the firing's tick hop");
    assert_eq!((firing.op, firing.declared_by.kind), (op, crate::kernel::DeclaredKind::Tick), "{hops:?}");
    // Sealing decides nothing.
    assert!(hops.iter().filter(|hop| hop.kind == HopKind::Sealed).all(|hop| hop.declared_by.kind == crate::kernel::DeclaredKind::Mechanics), "{hops:?}");
    // The frame's seal covers every tick of the frame, so it belongs to no one firing.
    assert!(hops.iter().all(|hop| hop.op == op || (hop.kind == HopKind::Sealed && hop.op.is_none())), "{hops:?}");
    let unrooted = Some(crate::kernel::HopReason::Unrooted);
    assert!(hops.iter().all(|hop| hop.reason != unrooted), "{hops:?}");
}

#[test]
fn control_two_ticks_are_two_operations() {
    let port = mounted_traced_ticker();
    let first = woken_and_flushed(&port, 200);
    let second = woken_and_flushed(&port, 400);
    let op = |outs: &[ClientOut]| traced_hops(outs).first().expect("the tick's hops").op.expect("rooted");
    assert_ne!(op(&first), op(&second), "{first:?} {second:?}");
}

/// EXEC-TICK-1: a tick whose states leave out the trait's state posts nothing, so an idle page's frames are no work.
#[test]
fn a_tick_out_of_its_states_posts_no_message() {
    let port = traced_ticker_of(browser_store_ticker_in(serde_json::json!(["saving"]), serde_json::json!([["set", "@entity.saved", 1]])));
    // The first firing makes the instance; from then on its state is held.
    woken_and_flushed(&port, 200);
    let idle = woken_and_flushed(&port, 400);
    assert!(traced_hops(&idle).is_empty(), "{idle:?}");
}

#[test]
fn control_a_tick_in_its_state_still_fires() {
    let port = traced_ticker_of(browser_store_ticker_in(serde_json::json!(["editing"]), serde_json::json!([["set", "@entity.saved", 1]])));
    woken_and_flushed(&port, 200);
    let running = woken_and_flushed(&port, 400);
    assert!(traced_hops(&running).iter().any(|hop| hop.kind == HopKind::Effect), "{running:?}");
}

/// A traced ticker with its mount's hops already flushed.
fn mounted_traced_ticker() -> ClientPort {
    traced_ticker_of(browser_store_ticker(serde_json::json!([["set", "@entity.saved", 1]])))
}

fn traced_ticker_of(schema: OrbitalSchema) -> ClientPort {
    let port = ClientPort::new(traced(schema), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Editor".into()] });
    port.run(0);
    port.run(100);
    taken(&port);
    port
}

/// One woken tick at `now_ms`, and everything posted until its trace is due.
fn woken_and_flushed(port: &ClientPort, now_ms: u64) -> Vec<ClientOut> {
    port.post(ClientIn::Wake { picture: true });
    port.run(now_ms);
    let mut outs = taken(port);
    port.run(now_ms + 100);
    outs.extend(taken(port));
    outs
}

mod settled_1;
mod settled_2;
mod settled_3;
mod settled_4;
mod settled_5;

/// EXEC-DIST-7: a second answer that lands while a fold's run is parked waits for that fold to finish.
#[test]
fn an_answer_waits_while_a_fold_is_parked() {
    let port = ClientPort::new(pushed_cascade_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let (leg_a, ask) = leg_a_open(&port);
    let parked = crate::embed::FoldSlot::default();
    port.kernel().holding(std::sync::Arc::clone(&parked));
    let outs = answer(&port, ask, answer_of_leg_a());
    assert!(done_at(&outs, leg_a).is_none(), "{outs:#?}");
    *parked.lock() = Some(Err("landed".into()));
    port.run(0);
    let outs = taken(&port);
    assert!(done_at(&outs, leg_a).is_some(), "{outs:#?}");
}

/// A host that cannot answer an `os/` ask on the port's thread, so the run that asked parks; asked again off that thread,
/// it answers once the test releases it.
struct SlowGpu {
    port_thread: std::thread::ThreadId,
    asked: Mutex<std::sync::mpsc::Sender<()>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    freed: Mutex<std::sync::mpsc::Sender<()>>,
}

impl crate::resumable::DirectOs for SlowGpu {
    fn ask(&self, _: crate::resumable::IoRequest, _: Option<crate::resumable::CallSite>) -> Option<crate::resumable::IoAnswer> {
        if std::thread::current().id() == self.port_thread {
            return None;
        }
        let _ = self.asked.lock().send(());
        let _ = self.release.lock().recv_timeout(PARK_LIMIT);
        let device = serde_json::json!({ "device": 1, "features": [], "limits": {} });
        let device: orbital_core_base::value::Value = from_json_value(&device).unwrap();
        Some(crate::resumable::IoAnswer::Os(Ok(device.into())))
    }
}

impl Drop for SlowGpu {
    fn drop(&mut self) {
        let _ = self.freed.lock().send(());
    }
}

const PARK_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

fn parking_fold_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1,
        "osGrants": { "gpu": [{ "target": "device:1048576", "kinds": ["open"] }] },
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Run", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Saver", "linkedEntity": "Run", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SAVE", "effects": [["persist", "create", "Run", {}]] }] } },
                { "name": "Host", "linkedEntity": "Run", "dispatch": "client",
                  "listens": [{ "event": "OPENED", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Saver" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "OPEN", "effects": [
                          ["render-ui", "main", { "type": "typography", "content": "opening" }],
                          ["gpu/device-open", {}, { "emit": { "success": "GOT", "failure": "BAD" } }]] },
                      { "from": "idle", "to": "idle", "event": "GOT", "effects": [
                          ["render-ui", "main", { "type": "typography", "content": "got" }], ["emit", "KICK", {}]] },
                      { "from": "idle", "to": "idle", "event": "BAD", "effects": [] }] } },
                { "name": "Logger", "linkedEntity": "Run",
                  "listens": [{ "event": "KICK", "triggers": "LOG", "source": { "kind": "trait", "trait": "Host" } }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "LOG", "effects": [["persist", "create", "Run", {}]] }] } },
                { "name": "Clicker", "linkedEntity": "Run", "dispatch": "client",
                  "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.id", "beaten"]] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "CLICK", "effects": [["render-ui", "side", { "type": "typography", "content": "clicked" }]] }] } }
            ]
        }]
    }))
    .unwrap()
}

struct ParkedFold {
    port: ClientPort,
    first: u64,
    second: u64,
    second_ask: u64,
    /// What the port handed out from the first answer up to the park.
    before: Vec<ClientOut>,
    release: std::sync::mpsc::Sender<()>,
    landed: std::sync::mpsc::Receiver<()>,
    freed: std::sync::mpsc::Receiver<()>,
}

/// Two requests out; the first one's answer folds into a run that waits on the host.
fn parked_fold() -> ParkedFold {
    let port = ClientPort::new(parking_fold_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let (asked, was_asked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let (freed_tx, freed) = std::sync::mpsc::channel();
    let (landed_tx, landed) = std::sync::mpsc::channel();
    let landed_tx = Mutex::new(landed_tx);
    port.kernel().embedded().kernel().set_direct_os(Some(Arc::new(SlowGpu {
        port_thread: std::thread::current().id(),
        asked: Mutex::new(asked),
        release: Mutex::new(released),
        freed: Mutex::new(freed_tx),
    })));
    port.kernel().embedded().on_landed(Arc::new(move || {
        let _ = landed_tx.lock().send(());
    }));
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: ["Saver", "Host", "Logger", "Clicker"].map(String::from).to_vec() });
    port.post(ClientIn::Wake { picture: false });
    port.run(0);
    assert_eq!(wakes(&taken(&port)).last(), Some(&Some(1_000)), "control: the page's beat is named");
    let save = || ClientIn::Dispatch { trait_name: "Saver".into(), entity_id: None, event: "SAVE".into(), payload: None };
    let first = port.post(save());
    let second = port.post(save());
    port.run(0);
    let asks = posted_asks(&taken(&port));
    assert_eq!(asks.len(), 2, "{asks:?}");
    let opened = EventResponse {
        success: true,
        emitted_events: vec![orbital_core_base::bus_event::EmittedEvent {
            external: None,
            event: "OPENED".to_string(),
            payload: None,
            source: Some(orbital_core_base::bus_event::BusEventSource { r#trait: Some("Saver".to_string()), orbital: Some("Main".to_string()), ..Default::default() }),
        }],
        ..Default::default()
    };
    let before = answer(&port, asks[0], as_http(Ok(opened)));
    was_asked.recv_timeout(PARK_LIMIT).expect("control: the fold's run asked the host off the port's thread");
    assert!(port.kernel().fold_parked(), "control: the fold is parked: {before:#?}");
    landed.try_iter().for_each(drop);
    ParkedFold { port, first, second, second_ask: asks[1], before, release, landed, freed }
}

/// Release the host and drain until the parked fold has landed.
fn land(parked: &ParkedFold) -> Vec<ClientOut> {
    parked.release.send(()).unwrap();
    let mut outs = Vec::new();
    while parked.port.kernel().fold_parked() {
        parked.landed.recv_timeout(PARK_LIMIT).expect("the host's answer wakes the port");
        parked.port.run(0);
        outs.extend(taken(&parked.port));
    }
    parked.port.run(0);
    outs.extend(taken(&parked.port));
    outs
}

fn folded_at(outs: &[ClientOut], input: u64) -> Option<usize> {
    outs.iter().position(|out| matches!(out, ClientOut::Folded { input: i, .. } | ClientOut::Done { input: i, .. } if *i == input))
}

/// EXEC-CONC-9a, EXEC-DIST-7: a fold whose run waits on the host keeps what it painted and what it owes the host, and the
/// next answer folds after it.
#[test]
fn a_fold_parked_on_the_host_keeps_its_paints_and_legs_and_the_next_answer_folds_after_it() {
    let parked = parked_fold();
    let during = answer(&parked.port, parked.second_ask, ok_answer());
    assert!(folded_at(&during, parked.second).is_none(), "{during:#?}");
    assert!(parked.port.kernel().fold_parked(), "control: still parked");
    let mut outs = parked.before.clone();
    outs.extend(during);
    outs.extend(land(&parked));
    let painted = format!("{outs:?}");
    assert!(painted.contains("opening") && painted.contains("got"), "both paints of the run reach the host: {outs:#?}");
    let first = folded_at(&outs, parked.first).expect("the first answer folds");
    let second = folded_at(&outs, parked.second).expect("the second answer folds");
    assert!(first < second, "{outs:#?}");
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Failed { .. })), "{outs:#?}");
    let owed = posted_asks(&outs);
    assert_eq!(owed.len(), 1, "the fold's own leg is posted once: {outs:#?}");
    let after = answer(&parked.port, owed[0], ok_answer());
    assert!(done_at(&after, parked.first).is_some(), "{after:#?}");
}

/// A dispatch whose run waits on the host gives the port's thread back; its paint comes when it lands, and what was posted
/// meanwhile runs after it.
#[test]
fn a_dispatch_parked_on_the_host_returns_the_run_and_paints_when_it_lands() {
    let port = ClientPort::new(parking_fold_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    let (asked, was_asked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let (freed, _freed) = std::sync::mpsc::channel();
    let (landed_tx, landed) = std::sync::mpsc::channel();
    let landed_tx = Mutex::new(landed_tx);
    port.kernel().embedded().kernel().set_direct_os(Some(Arc::new(SlowGpu {
        port_thread: std::thread::current().id(),
        asked: Mutex::new(asked),
        release: Mutex::new(released),
        freed: Mutex::new(freed),
    })));
    port.kernel().embedded().on_landed(Arc::new(move || {
        let _ = landed_tx.lock().send(());
    }));
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: ["Saver", "Host", "Logger", "Clicker"].map(String::from).to_vec() });
    port.run(0);
    taken(&port);
    let dispatch = |trait_name: &str, event: &str| ClientIn::Dispatch { trait_name: trait_name.into(), entity_id: None, event: event.into(), payload: None };
    let open = port.post(dispatch("Host", "OPEN"));
    port.run(0);
    let mut outs = taken(&port);
    let local = |outs: &[ClientOut], input: u64| outs.iter().position(|out| matches!(out, ClientOut::Local { input: i, .. } if *i == input));
    assert!(local(&outs, open).is_none(), "the run returned before the host answered: {outs:#?}");
    assert!(port.kernel().fold_parked());
    was_asked.recv_timeout(PARK_LIMIT).expect("control: the run asked the host off the port's thread");
    let click = port.post(dispatch("Clicker", "CLICK"));
    port.run(0);
    outs.extend(taken(&port));
    assert!(local(&outs, click).is_none(), "{outs:#?}");
    release.send(()).unwrap();
    while port.kernel().fold_parked() {
        landed.recv_timeout(PARK_LIMIT).expect("the host's answer wakes the port");
        port.run(0);
        outs.extend(taken(&port));
    }
    port.run(0);
    outs.extend(taken(&port));
    let opened = local(&outs, open).expect("the parked dispatch paints");
    let clicked = local(&outs, click).expect("the click paints");
    assert!(opened < clicked, "{outs:#?}");
    assert!(format!("{:?}", outs[opened]).contains("got"), "{outs:#?}");
}

#[test]
fn control_a_dispatch_that_asks_nothing_is_painted_by_the_run_that_took_it() {
    let port = ClientPort::new(parking_fold_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Enter { route: None, mount_key: "page".into(), traits: vec!["Clicker".into()] });
    port.run(0);
    taken(&port);
    let click = port.post(ClientIn::Dispatch { trait_name: "Clicker".into(), entity_id: None, event: "CLICK".into(), payload: None });
    port.run(0);
    let outs = taken(&port);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Local { input, .. } if *input == click)), "{outs:#?}");
    assert!(!port.kernel().fold_parked());
}

/// ONE PROCESS: the parked run holds its process, so a click on it is handled once the fold has landed.
#[test]
fn a_click_during_a_parked_fold_is_handled_after_it() {
    let parked = parked_fold();
    let click = parked.port.post(ClientIn::Dispatch { trait_name: "Clicker".into(), entity_id: None, event: "CLICK".into(), payload: None });
    parked.port.run(0);
    let during = taken(&parked.port);
    assert!(!format!("{during:?}").contains("clicked"), "{during:#?}");
    assert!(parked.port.kernel().fold_parked(), "control: still parked");
    let mut outs = during;
    outs.extend(land(&parked));
    let got = outs.iter().position(|out| format!("{out:?}").contains("got")).expect("the fold paints");
    let clicked = outs.iter().position(|out| format!("{out:?}").contains("clicked")).expect("the click paints");
    assert!(got < clicked, "{outs:#?}");
    assert!(!outs.iter().any(|out| matches!(out, ClientOut::Failed { input, .. } if *input == click)), "{outs:#?}");
}

/// EXEC-CONC-2: a tick that comes due while a fold is parked asks for no wake (the port could not run it), and is asked for
/// again once the fold has landed.
#[test]
fn a_tick_due_during_a_parked_fold_names_no_wake_until_it_lands() {
    let parked = parked_fold();
    for now in [5_000, 5_001, 9_000] {
        parked.port.post(ClientIn::Wake { picture: false });
        parked.port.run(now);
        assert!(wakes(&taken(&parked.port)).iter().all(Option::is_none), "at {now} ms");
    }
    parked.release.send(()).unwrap();
    let mut outs = Vec::new();
    while parked.port.kernel().fold_parked() {
        parked.landed.recv_timeout(PARK_LIMIT).expect("the host's answer wakes the port");
        parked.port.run(9_001);
        outs.extend(taken(&parked.port));
    }
    parked.port.run(9_001);
    outs.extend(taken(&parked.port));
    assert!(wakes(&outs).iter().any(Option::is_some), "the beat is asked for again: {outs:#?}");
}

/// Dropping a port whose fold is parked frees the kernel once the host has answered: nothing holds it in a cycle.
#[test]
fn dropping_a_port_with_a_parked_fold_frees_its_kernel() {
    let ParkedFold { port, release, freed, .. } = parked_fold();
    let kernel = Arc::downgrade(&port.kernel().embedded().kernel_arc());
    drop(port);
    release.send(()).unwrap();
    freed.recv_timeout(PARK_LIMIT).expect("the kernel drops its host");
    assert!(kernel.upgrade().is_none());
}

/// A page whose `Header` runs in the browser and only passes `OPENED` on, no arm of its own, and whose server-run `Panel`
/// hears it as `SHOW`; `Note`, a browser trait, hears it too.
fn passing_on_schema() -> OrbitalSchema {
    from_json_value(&serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Header", "linkedEntity": "Item", "dispatch": "client",
                "emits": [{ "event": "OPENED", "scope": "external", "payloadSchema": [{ "name": "channel", "type": "string" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] }
            }, {
                "name": "Panel", "linkedEntity": "Item",
                "listens": [{ "event": "OPENED", "triggers": "SHOW", "source": { "kind": "trait", "trait": "Header" } }],
                "stateMachine": {
                    "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }],
                    "transitions": [{ "from": "closed", "to": "open", "event": "SHOW", "effects": [["call-service", "svc", "read", {}]] }]
                }
            }, {
                "name": "Note", "linkedEntity": "Item", "dispatch": "client",
                "listens": [{ "event": "OPENED", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Header" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "told" }], "transitions": [{ "from": "idle", "to": "told", "event": "HEARD" }] }
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Header" }, { "ref": "Panel" }, { "ref": "Note" }] }]
        }]
    }))
    .unwrap()
}

/// What `press` on that page posts for `Panel`, each as its event and payload, and the state `Note` ends in.
fn posted_to_the_panel(press: ClientIn) -> (Vec<(String, serde_json::Value)>, String) {
    posted_in(passing_on_schema(), press)
}

fn posted_in(program: OrbitalSchema, press: ClientIn) -> (Vec<(String, serde_json::Value)>, String) {
    let port = ClientPort::new(program, "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    taken(&port);
    port.post(press);
    port.run(0);
    let posted = taken(&port)
        .into_iter()
        .filter_map(|out| if let ClientOut::Post { leg, .. } = out { Some(leg) } else { None })
        .filter(|leg| leg.target_trait.as_deref() == Some("Panel"))
        .map(|leg| (leg.event.clone(), serde_json::json!({ "channel": serde_json::to_value(&leg.payload).unwrap()["channel"] })))
        .collect();
    (posted, port.kernel().snapshot_trait("Note", None).state)
}

fn opened() -> Value {
    from_json_value(&serde_json::json!({ "channel": "c1" })).unwrap()
}

/// EXEC-DIST-8: a press whose trait only passes the event on reaches a listener the server runs, as one a step emitted does.
#[test]
fn a_press_its_trait_only_passes_on_reaches_a_server_run_listener() {
    let press = ClientIn::Dispatch { trait_name: "Header".into(), entity_id: None, event: "OPENED".into(), payload: Some(opened()) };
    assert_eq!(posted_to_the_panel(press), (vec![("SHOW".to_string(), serde_json::json!({ "channel": "c1" }))], "told".to_string()));
}

#[test]
fn an_event_raised_on_the_page_reaches_a_server_run_listener() {
    let source = BusEventSource { r#trait: Some("Header".into()), ..Default::default() };
    let press = ClientIn::Emit { event: "OPENED".into(), payload: Some(opened()), source: Some(source) };
    assert_eq!(posted_to_the_panel(press), (vec![("SHOW".to_string(), serde_json::json!({ "channel": "c1" }))], "told".to_string()));
}

/// Control: a press whose own arm a guard refuses is no event of its trait: nobody is told.
#[test]
fn control_a_press_its_traits_guard_refuses_reaches_no_server_run_listener() {
    let mut program = serde_json::to_value(passing_on_schema()).unwrap();
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({
        "from": "idle", "to": "idle", "event": "OPENED", "guard": ["=", "@payload.channel", "another"]
    }));
    let press = || ClientIn::Dispatch { trait_name: "Header".into(), entity_id: None, event: "OPENED".into(), payload: Some(opened()) };
    assert_eq!(posted_in(from_json_value(&program).unwrap(), press()).0, []);
    program["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][1]["guard"] = serde_json::json!(["=", "@payload.channel", "c1"]);
    assert_eq!(posted_in(from_json_value(&program).unwrap(), press()).0.len(), 1, "one its arm takes is handed on once");
}

/// A page whose server-run `Catalog` draws a button it has no arm for, heard by the browser-run `Drawer`.
fn server_press_schema() -> serde_json::Value {
    serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Item", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Catalog", "linkedEntity": "Item",
                "emits": [{ "event": "CREATE", "scope": "external" }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }] }
            }, {
                "name": "Drawer", "linkedEntity": "Item", "dispatch": "client",
                "listens": [{ "event": "CREATE", "triggers": "VIEW", "source": { "kind": "trait", "trait": "Catalog" } }],
                "stateMachine": {
                    "states": [{ "name": "closed", "isInitial": true }, { "name": "open" }, { "name": "twice" }],
                    "transitions": [{ "from": "closed", "to": "open", "event": "VIEW" }, { "from": "open", "to": "twice", "event": "VIEW" }]
                }
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Catalog" }, { "ref": "Drawer" }] }]
        }]
    })
}

/// The state `Drawer` ends in after `event` is pressed on `Catalog`; empty when it never stepped.
fn drawer_after(program: serde_json::Value, event: &str) -> String {
    let port = ClientPort::new(from_json_value(&program).unwrap(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    taken(&port);
    port.post(ClientIn::Dispatch { trait_name: "Catalog".into(), entity_id: None, event: event.into(), payload: Some(opened()) });
    port.run(0);
    port.kernel().snapshot_trait("Drawer", None).state
}

/// EXEC-DIST-8: the press of a server-run trait with no arm for it reaches a browser-run listener, once.
#[test]
fn a_press_a_server_run_trait_only_passes_on_reaches_a_browser_run_listener() {
    assert_eq!(drawer_after(server_press_schema(), "CREATE"), "open");
}

#[test]
fn control_a_server_run_press_nobody_hears_or_a_listen_refuses_or_an_arm_takes_steps_no_browser_listener() {
    assert_eq!(drawer_after(server_press_schema(), "UNHEARD"), "");
    let mut refused = server_press_schema();
    refused["orbitals"][0]["traits"][1]["listens"][0]["guard"] = serde_json::json!(["=", "@payload.channel", "another"]);
    assert_eq!(drawer_after(refused, "CREATE"), "");
    let mut armed = server_press_schema();
    armed["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": "idle", "to": "idle", "event": "CREATE" }));
    assert_eq!(drawer_after(armed, "CREATE"), "", "its arm is the server's to run");
}

/// The server hands the press on to its own listeners; what a browser listener's step tells a server trait is posted once.
#[test]
fn a_server_run_press_a_browser_listener_takes_is_posted_once_and_its_follow_on_once() {
    let mut program = serde_json::to_value(passing_on_schema()).unwrap();
    let traits = program["orbitals"][0]["traits"].as_array_mut().unwrap();
    traits[0].as_object_mut().unwrap().remove("dispatch");
    traits[1]["listens"].as_array_mut().unwrap().push(serde_json::json!({ "event": "NOTED", "triggers": "MARK", "source": { "kind": "trait", "trait": "Note" } }));
    traits[1]["stateMachine"]["transitions"].as_array_mut().unwrap().push(serde_json::json!({ "from": ["closed", "open"], "to": "open", "event": "MARK", "effects": [["call-service", "svc", "read", {}]] }));
    traits[2]["emits"] = serde_json::json!([{ "event": "NOTED", "scope": "internal", "payloadSchema": [{ "name": "channel", "type": "string" }] }]);
    traits[2]["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["emit", "NOTED", { "channel": "@payload.channel" }]]);
    let port = ClientPort::new(from_json_value(&program).unwrap(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.run(0);
    taken(&port);
    port.post(ClientIn::Dispatch { trait_name: "Header".into(), entity_id: None, event: "OPENED".into(), payload: Some(opened()) });
    port.run(0);
    let posted: Vec<(String, String)> = taken(&port)
        .into_iter()
        .filter_map(|out| if let ClientOut::Post { leg, .. } = out { Some((leg.target_trait.clone().unwrap_or_default(), leg.event.clone())) } else { None })
        .collect();
    assert_eq!(port.kernel().snapshot_trait("Note", None).state, "told");
    assert_eq!(posted, [("Header".to_string(), "OPENED".to_string()), ("Panel".to_string(), "MARK".to_string())], "Panel hears OPENED from the server, not from here");
}

fn paged_books_schema() -> OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "books", "typeContractVersion": 1, "orbitals": [{
            "name": "Books",
            "entity": { "name": "Invoice", "persistence": "persistent", "read_policy": true, "collection": "invoices",
                "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice",
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }],
                    "transitions": [{ "from": "loading", "to": "loading", "event": "INIT", "effects": [["fetch", "Invoice", {}]] }] } }],
            "pages": [{ "name": "BooksPage", "path": "/", "traits": [{ "ref": "InvoiceList" }] }]
        }]
    })))
    .unwrap()
}

fn noticed(outs: &[ClientOut]) -> bool {
    outs.iter().any(|out| matches!(out, ClientOut::Failed { notice: Some(FailedNotice { message_key: "error.noAnswer" }), .. }))
}

fn cleared(outs: &[ClientOut]) -> bool {
    outs.iter().any(|out| matches!(out, ClientOut::NoticeCleared { .. }))
}

fn posts(outs: &[ClientOut]) -> bool {
    outs.iter().any(|out| matches!(out, ClientOut::Post { .. }))
}

/// Reopen mounts the open page again; `answered_by` drains the Post outs, so the second round counts its own answers.
#[test]
fn an_unanswered_mount_states_the_notice_and_reopen_posts_it_again() {
    let port = ClientPort::new(paged_books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Start);
    let outs = answered_by(&port, || LegAnswer::Unreachable { message: "offline".into() });
    assert!(noticed(&outs), "{outs:?}");
    assert!(!cleared(&outs), "{outs:?}");
    let asked = std::cell::Cell::new(0);
    port.post(ClientIn::Reopen);
    let outs = answered_by(&port, || {
        asked.set(asked.get() + 1);
        ok_answer()
    });
    assert!(asked.get() > 0, "{outs:?}");
    assert!(!noticed(&outs), "{outs:?}");
    assert!(cleared(&outs), "a later request succeeded: {outs:?}");
}

#[test]
fn control_the_open_pages_address_posts_nothing_and_a_local_failure_states_no_notice() {
    let port = ClientPort::new(paged_books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Start);
    answered_by(&port, || LegAnswer::Unreachable { message: "offline".into() });
    port.post(ClientIn::Location { path: "/".into() });
    port.run(0);
    let outs = taken(&port);
    assert!(!posts(&outs), "{outs:?}");
    port.post(ClientIn::Dispatch { trait_name: "Nowhere".into(), entity_id: None, event: "ADD".into(), payload: None });
    let outs = answered_by(&port, ok_answer);
    assert!(outs.iter().any(|out| matches!(out, ClientOut::Failed { notice: None, .. })), "{outs:?}");
}

fn press_init(port: &ClientPort) {
    port.post(ClientIn::Dispatch { trait_name: "InvoiceList".into(), entity_id: None, event: "INIT".into(), payload: None });
}

fn offline() -> LegAnswer {
    LegAnswer::Unreachable { message: "offline".into() }
}

/// A failed mount left the page blank: a later press or timer that succeeds paints none of it, so the notice stays.
#[test]
fn a_failed_mounts_notice_outlives_a_later_successful_request() {
    let port = ClientPort::new(paged_books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Start);
    assert!(noticed(&answered_by(&port, offline)));
    let asked = std::cell::Cell::new(0);
    press_init(&port);
    let outs = answered_by(&port, || {
        asked.set(asked.get() + 1);
        ok_answer()
    });
    assert!(asked.get() > 0, "{outs:?}");
    assert!(!cleared(&outs), "{outs:?}");
}

#[test]
fn control_a_presses_notice_is_cleared_by_a_later_success() {
    let port = ClientPort::new(paged_books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Start);
    answered_by(&port, ok_answer);
    press_init(&port);
    assert!(noticed(&answered_by(&port, offline)));
    press_init(&port);
    let outs = answered_by(&port, ok_answer);
    assert!(cleared(&outs), "{outs:?}");
}

#[test]
fn a_release_legs_success_leaves_the_notice_standing() {
    let port = ClientPort::new(paged_books_schema(), "port-test", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Start);
    answered_by(&port, ok_answer);
    press_init(&port);
    assert!(noticed(&answered_by(&port, offline)));
    let asked = std::cell::Cell::new(0);
    port.post(ClientIn::Leave { mount_key: None });
    let outs = answered_by(&port, || {
        asked.set(asked.get() + 1);
        ok_answer()
    });
    assert!(asked.get() > 0, "the release leg was posted: {outs:?}");
    assert!(!cleared(&outs), "{outs:?}");
}
