// EXEC-DIST-14 + EXEC-ENDPOINT-3a: a `[client]` tracer on a page with server traits opens its browser half as a host ask
// and its server half as a server leg; the host opens that half and never re-runs the browser's own steps.
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse, TransitionRejectionCode};
use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::kernel::ClientDispatch;

fn program(tracer_dispatch: &str) -> serde_json::Value {
    let machine = |name: &str, dispatch: Option<&str>, states: &[&str], transitions: serde_json::Value| {
        let states: Vec<serde_json::Value> = states
            .iter()
            .enumerate()
            .map(|(i, s)| serde_json::json!({ "name": s, "isInitial": i == 0 }))
            .collect();
        let mut t = serde_json::json!({ "name": name, "linkedEntity": "Shell", "stateMachine": { "states": states, "transitions": transitions } });
        if let Some(d) = dispatch {
            t["dispatch"] = serde_json::json!(d);
        }
        t
    };
    let sites = |site: &str| {
        serde_json::json!(["array/map", ["array/filter", "@payload.value.traits", ["fn", "t", ["and", ["==", "@t.stepsIn", site], ["not", "@t.observer"]]]], ["fn", "t", "@t.trait"]])
    };
    let live = |field: &str, key: &str| {
        serde_json::json!(["if", [">", ["array/len", field], 0],
            ["program/live", { "kind": "trace", "traits": field }, { "key": key, "emit": { "onMessage": "ITEM", "failure": "STREAM_FAILED" } }],
            null])
    };
    let mut recorder = machine("Recorder", Some("client"), &["idle", "recording"], serde_json::json!([
        { "from": "idle", "to": "recording", "event": "GO", "effects": [["emit", "OPEN", {}]] },
        { "from": "recording", "to": "idle", "event": "TRACE_FAILED", "effects": [["set", "@entity.error", "@payload.error"]] }
    ]));
    recorder["listens"] = serde_json::json!([{ "event": "FAILED", "triggers": "TRACE_FAILED", "source": { "kind": "trait", "trait": "Tracer" } }]);
    let mut tracer = machine("Tracer", Some(tracer_dispatch), &["closed", "reading", "live"], serde_json::json!([
        { "from": "closed", "to": "reading", "event": "OPEN", "effects": [
            ["cancel-call", "rec-browser"],
            ["cancel-call", "rec-server"],
            ["program/self", { "mounted": true, "emit": { "success": "MOUNTED", "failure": "MOUNT_FAILED" } }]
        ] },
        { "from": "reading", "to": "live", "event": "MOUNTED", "effects": [
            ["set", "@entity.browser", sites("browser")],
            ["set", "@entity.server", sites("server")],
            live("@entity.browser", "rec-browser"),
            live("@entity.server", "rec-server")
        ] },
        { "from": "live", "to": "closed", "event": "STREAM_FAILED", "effects": [["emit", "FAILED", { "error": "@payload.error" }]] }
    ]));
    tracer["listens"] = serde_json::json!([{ "event": "OPEN", "triggers": "OPEN", "source": { "kind": "trait", "trait": "Recorder" } }]);
    serde_json::json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "osGrants": { "proc": [{ "target": "introspect", "kinds": ["read"] }] },
            "entity": { "name": "Shell", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "error", "type": "string" },
                { "name": "browser", "type": "array", "items": { "type": "string" } },
                { "name": "server", "type": "array", "items": { "type": "string" } }
            ] },
            "traits": [
                machine("Board", Some("client"), &["idle"], serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }])),
                machine("Fetcher", None, &["idle"], serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }])),
                machine("Draft", Some("client"), &["idle"], serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }])),
                recorder,
                tracer
            ],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Board" }, { "ref": "Fetcher" }, { "ref": "Draft" }, { "ref": "Recorder" }, { "ref": "Tracer" }] }]
        }]
    })
}

fn record(tracer_dispatch: &str) -> ClientDispatch {
    let kernel = crate::support::TestKernel::client().build(program(tracer_dispatch));
    kernel
        .program_turn()
        .dispatch_route_mount(Some("/"), &[MountSeed { r#trait: "Board".to_string(), event: LifecycleEvent::Init }], None, Value::Null)
        .unwrap();
    kernel.program_turn().dispatch_with_server_leg("Main", "Recorder", None, "GO", Value::Null, None).unwrap()
}

fn errors(dispatch: &ClientDispatch) -> Vec<String> {
    dispatch
        .outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_runs.iter().filter_map(|run| run.error.clone()))
        .collect()
}

fn server(tracer_dispatch: &str, page: Option<serde_json::Value>) -> EmbeddedServer {
    let mut json = program(tracer_dispatch);
    if let Some(traits) = page {
        json["orbitals"][0]["pages"][0]["traits"] = traits;
    }
    let schema: OrbitalSchema = from_json_value(&json).unwrap();
    EmbeddedServer::new(schema).unwrap()
}

/// One leg's answer as the host gives it: as text, and typed when the host is done with it.
struct Answer {
    text: String,
    response: Option<EventResponse>,
}

fn answer_of(server: EmbeddedServer, leg: &EventRequest) -> Answer {
    match server.start("Main", leg.clone()).unwrap() {
        ServerProgress::Done(response) => Answer { text: serde_json::to_string(&response).unwrap(), response: Some(response) },
        ServerProgress::Await { requests, .. } => Answer { text: format!("{requests:?}"), response: None },
        ServerProgress::Queued { ticket } => panic!("the leg queued: {ticket}"),
    }
}

/// Each leg as the host answers it, each on a host of its own (a leg carries the states it replays from): its response, or the I/O it awaits (a server trace is a stream the host holds).
fn serve(legs: &[EventRequest], tracer_dispatch: &str) -> Vec<Answer> {
    legs.iter().map(|leg| answer_of(server(tracer_dispatch, None), leg)).collect()
}

/// Whether the host emitted `MOUNTED` or ran a step on it.
fn host_ran_mounted(answer: &Answer) -> bool {
    answer.response.as_ref().is_some_and(|response| {
        response.emitted_events.iter().any(|emitted| emitted.event == "MOUNTED")
            || response.transitions.iter().flatten().any(|hop| hop.event.as_deref() == Some("MOUNTED"))
    })
}

#[test]
fn a_client_tracer_splits_its_page_and_the_host_opens_only_the_server_half() {
    let dispatch = record("client");
    assert!(errors(&dispatch).is_empty(), "{:?}", errors(&dispatch));
    let mounted = dispatch.server_legs.iter().find(|leg| leg.event == "MOUNTED").expect("the step that opens the server half is a leg");
    assert_eq!(
        (mounted.target_trait.as_deref(), mounted.traits.is_none()),
        (Some("Tracer"), true),
        "the leg replays the client tracer's own step and carries no states"
    );
    let answers = serve(&dispatch.server_legs, "client");
    let texts: Vec<&str> = answers.iter().map(|a| a.text.as_str()).collect();
    assert!(texts.iter().all(|a| !a.contains("program/live trace:") || a.contains("runs in the browser, which answered this")), "the host refused a trace: {texts:?}");
    assert!(answers.iter().all(|a| !host_ran_mounted(a)), "the host answered the page reflection itself: {texts:?}");
    // EXEC-DIST-17: the host's own state has no arm for the browser's step.
    let at = dispatch.server_legs.iter().position(|leg| leg.event == "MOUNTED").expect("the MOUNTED leg");
    let rejections: Vec<_> = answers[at]
        .response
        .as_ref()
        .and_then(|response| response.rejections.as_ref())
        .into_iter()
        .flatten()
        .map(|r| (r.code, r.trait_name.as_deref(), r.event.as_deref()))
        .collect();
    assert_eq!(rejections, [(TransitionRejectionCode::NoMatchingTransition, Some("Tracer"), Some("MOUNTED"))], "{texts:?}");
    let asks: Vec<&&str> = texts.iter().filter(|a| a.contains("PendingRequest")).collect();
    assert!(asks.iter().all(|a| !a.contains("Draft") && !a.contains("Board")), "the host opened a browser trait's trace: {texts:?}");
}

#[test]
fn control_a_client_tracer_on_a_page_of_browser_traits_only_opens_no_server_trace() {
    let page = serde_json::json!([{ "ref": "Board" }, { "ref": "Draft" }, { "ref": "Recorder" }, { "ref": "Tracer" }]);
    let kernel = crate::support::TestKernel::client().build({
        let mut p = program("client");
        p["orbitals"][0]["pages"][0]["traits"] = page.clone();
        p
    });
    kernel
        .program_turn()
        .dispatch_route_mount(Some("/"), &[MountSeed { r#trait: "Board".to_string(), event: LifecycleEvent::Init }], None, Value::Null)
        .unwrap();
    let dispatch = kernel.program_turn().dispatch_with_server_leg("Main", "Recorder", None, "GO", Value::Null, None).unwrap();
    let errors = errors(&dispatch);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(dispatch.server_legs.iter().all(|leg| leg.event != "MOUNTED"), "no server half to open: {:?}", dispatch.server_legs);
    for leg in &dispatch.server_legs {
        let answer = answer_of(server("client", Some(page.clone())), leg);
        assert!(!answer.text.contains("program/live") && !host_ran_mounted(&answer), "{}", answer.text);
    }
}

fn asker(dispatch: Option<&str>, options: serde_json::Value) -> serde_json::Value {
    let mut tracer = serde_json::json!({ "name": "Tracer", "linkedEntity": "Shell", "stateMachine": {
        "states": [{ "name": "idle", "isInitial": true }],
        "transitions": [
            { "from": "idle", "to": "idle", "event": "INIT" },
            { "from": "idle", "to": "idle", "event": "OPEN", "effects": [["program/live", options, { "key": "live", "emit": { "onMessage": "ITEM", "failure": "STREAM_FAILED" } }]] }
        ] } });
    if let Some(dispatch) = dispatch {
        tracer["dispatch"] = serde_json::json!(dispatch);
    }
    let mut json = program("client");
    json["orbitals"][0]["traits"] = serde_json::json!([tracer]);
    json["orbitals"][0]["pages"][0]["traits"] = serde_json::json!([{ "ref": "Tracer" }]);
    json
}

/// What the host of a server-run asker, then of a `[client]` asker's server leg, is asked for.
fn host_asks(options: serde_json::Value) -> [String; 2] {
    let schema: OrbitalSchema = from_json_value(&asker(None, options.clone())).unwrap();
    let open = EventRequest {
        event: "OPEN".to_string(),
        target_trait: Some("Tracer".to_string()),
        client_id: Some("tab-a".to_string()),
        ..Default::default()
    };
    let held = EmbeddedServer::new(schema).unwrap();
    crate::support::mount_session(&held, "Main", "tab-a");
    let direct = answer_of(held, &open).text;

    let kernel = crate::support::TestKernel::client().build(asker(Some("client"), options.clone()));
    kernel
        .program_turn()
        .dispatch_route_mount(Some("/"), &[MountSeed { r#trait: "Tracer".to_string(), event: LifecycleEvent::Init }], None, Value::Null)
        .unwrap();
    let dispatch = kernel.program_turn().dispatch_with_server_leg("Main", "Tracer", None, "OPEN", Value::Null, None).unwrap();
    assert!(errors(&dispatch).is_empty(), "{:?}", errors(&dispatch));
    let leg = dispatch.server_legs.iter().find(|leg| leg.event == "OPEN").expect("the ask is a server leg");
    let legged = answer_of(EmbeddedServer::new(from_json_value(&asker(Some("client"), options)).unwrap()).unwrap(), leg).text;
    [direct, legged]
}

#[test]
fn a_hops_only_trace_reaches_the_host() {
    for ask in host_asks(serde_json::json!({ "kind": "trace", "hops": true, "capacity": 64 })) {
        assert!(ask.contains("PendingRequest") && ask.contains("program/live") && ask.contains("hops"), "{ask}");
    }
}

#[test]
fn a_guest_hops_trace_reaches_the_host() {
    for ask in host_asks(serde_json::json!({ "kind": "trace", "hops": true, "guest": "guest-handle" })) {
        assert!(ask.contains("PendingRequest") && ask.contains("program/live") && ask.contains("guest-handle"), "{ask}");
    }
}

#[test]
fn control_a_trace_with_neither_traits_nor_hops_is_refused() {
    let kernel = crate::support::TestKernel::client().build(asker(Some("client"), serde_json::json!({ "kind": "trace", "capacity": 64 })));
    kernel
        .program_turn()
        .dispatch_route_mount(Some("/"), &[MountSeed { r#trait: "Tracer".to_string(), event: LifecycleEvent::Init }], None, Value::Null)
        .unwrap();
    let dispatch = kernel.program_turn().dispatch_with_server_leg("Main", "Tracer", None, "OPEN", Value::Null, None).unwrap();
    assert!(errors(&dispatch).iter().any(|error| error.contains("name the traits it observes")), "{:?}", errors(&dispatch));
}
