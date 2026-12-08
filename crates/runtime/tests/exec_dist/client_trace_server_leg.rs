// EXEC-DIST-14 + EXEC-ENDPOINT-3a: a `[client]` tracer on a page with server traits opens its browser half as a host ask
// and its server half as a server leg; the host opens that half and never re-runs the browser's own steps.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::EventRequest;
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
            "entity": { "name": "Shell", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string" }, { "name": "error", "type": "string" },
                { "name": "browser", "type": "array", "items": { "type": "string" } },
                { "name": "server", "type": "array", "items": { "type": "string" } }
            ] },
            "traits": [
                machine("Board", Some("client"), &["idle"], serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }])),
                machine("Fetcher", None, &["idle"], serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }])),
                machine("Draft", Some("optimistic"), &["idle"], serde_json::json!([{ "from": "idle", "to": "idle", "event": "INIT" }])),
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

/// Each leg as the host answers it, each on a host of its own (a leg carries the states it replays from): its response, or the I/O it awaits (a server trace is a stream the host holds).
fn serve(legs: &[EventRequest], tracer_dispatch: &str) -> Vec<String> {
    legs.iter()
        .map(|leg| match server(tracer_dispatch, None).start("Main", leg.clone()).unwrap() {
            ServerProgress::Done(response) => serde_json::to_string(&response).unwrap(),
            ServerProgress::Await { requests, .. } => format!("{requests:?}"),
            ServerProgress::Queued { ticket } => panic!("the leg queued: {ticket}"),
        })
        .collect()
}

#[test]
fn a_client_tracer_splits_its_page_and_the_host_opens_only_the_server_half() {
    let dispatch = record("client");
    assert!(errors(&dispatch).is_empty(), "{:?}", errors(&dispatch));
    let mounted = dispatch.server_legs.iter().find(|leg| leg.event == "MOUNTED").expect("the step that opens the server half is a leg");
    let tracer = mounted.traits.iter().flatten().find(|c| c.r#trait == "Tracer").expect("the tracer is carried");
    assert_eq!(
        (mounted.target_trait.as_deref(), tracer.from.as_str(), tracer.event.as_deref()),
        (Some("Tracer"), "reading", Some("MOUNTED")),
        "the host replays that step from the state it began in"
    );
    let answers = serve(&dispatch.server_legs, "client");
    eprintln!("host: {answers:?}");
    assert!(answers.iter().all(|a| !a.contains("program/live trace:") || a.contains("runs in the browser, which answered this")), "the host refused a trace: {answers:?}");
    assert!(answers.iter().all(|a| !a.contains("guardFailed")), "the host could not replay a step: {answers:?}");
    assert!(answers.iter().all(|a| !a.contains("\"MOUNTED\"")), "the host answered the page reflection itself: {answers:?}");
    let opened: Vec<&String> = answers.iter().filter(|a| a.contains("program/live")).collect();
    assert_eq!(opened.len(), 1, "one server trace: {answers:?}");
    assert!(opened[0].contains("Array([String(\"Fetcher\")])"), "the server half names only the server trait: {opened:?}");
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
        let answer = match server("client", Some(page.clone())).start("Main", leg.clone()).unwrap() {
            ServerProgress::Done(response) => serde_json::to_string(&response).unwrap(),
            ServerProgress::Await { requests, .. } => format!("{requests:?}"),
            ServerProgress::Queued { ticket } => panic!("the leg queued: {ticket}"),
        };
        assert!(!answer.contains("program/live") && !answer.contains("\"MOUNTED\""), "{answer}");
    }
}
