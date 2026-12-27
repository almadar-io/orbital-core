// A server-run trait's state is the server's: a browser whose copy of it is stale still sends the event that reaches it,
// and the server decides (G-CROSS-862, G-CROSS-851). Each case runs a browser kernel against a host that holds the
// circuit state, posting what the browser posts the way the web host does (`planDispatch`).

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::effects::{LifecycleEvent, MountSeed};
use orbital_core_runtime::embed::wire::DispatchWire;
use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::json;
use std::collections::HashSet;

fn drive(host: &EmbeddedServer, orbital: &str, request: EventRequest) -> EventResponse {
    let mut progress = host.start(orbital, request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|pending| IoReply {
                        id: pending.id,
                        answer: match pending.request {
                            IoRequest::CreateRow { data, .. } => IoAnswer::Row(Ok(data)),
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
                            other => panic!("the fixture asks for {other:?}"),
                        },
                    })
                    .collect();
                progress = host.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

/// What a browser dispatch hands a stateful host: its legs without the carried states, else its stateful leg.
fn post(host: &EmbeddedServer, client: &EmbeddedKernel, wire: &DispatchWire) -> Vec<EventResponse> {
    if !wire.server_legs.is_empty() {
        return wire
            .server_legs
            .iter()
            .map(|routed| drive(host, &routed.orbital, client.stateful_leg(routed.leg.clone())))
            .collect();
    }
    wire.stateful_leg
        .iter()
        .map(|stateful| drive(host, &stateful.orbital, stateful.leg.clone()))
        .collect()
}

fn legs(wire: &DispatchWire) -> Vec<(String, Option<String>)> {
    wire.server_legs.iter().map(|r| (r.leg.event.clone(), r.leg.target_trait.clone())).collect()
}

fn last_state(answers: &[EventResponse], trait_name: &str) -> Option<String> {
    answers.iter().rev().find_map(|answer| answer.states.get(trait_name).cloned())
}

/// orb-course's bench: `Page` (`[client]`) emits BENCH_APPROVE; `Gate` (server, pure) hears it and emits RUN_APPROVE;
/// `Workflow` (server) takes WORKFLOW_APPROVED only in `awaitingApproval`, which a model completion entered, and writes
/// its run row there.
fn bench() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "course",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Bench",
            "entity": { "name": "Run", "persistence": "persistent", "collection": "runs",
                "fields": [{ "name": "id", "type": "string" }, { "name": "decision", "type": "string" }] },
            "traits": [
                { "name": "Page", "dispatch": "client",
                  "emits": [{ "event": "BENCH_APPROVE", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "ready", "isInitial": true }],
                    "transitions": [
                        { "from": "ready", "to": "ready", "event": "INIT" },
                        { "from": "ready", "to": "ready", "event": "APPROVE_CLICK", "effects": [["emit", "BENCH_APPROVE", {}]] }] } },
                { "name": "Gate", "linkedEntity": "Run",
                  "emits": [{ "event": "RUN_APPROVE", "scope": "internal" }],
                  "listens": [{ "event": "BENCH_APPROVE", "triggers": "APPROVE", "source": { "kind": "trait", "trait": "Page" } }],
                  "stateMachine": {
                    "states": [{ "name": "open", "isInitial": true }],
                    "transitions": [
                        { "from": "open", "to": "open", "event": "INIT" },
                        { "from": "open", "to": "open", "event": "APPROVE", "effects": [["emit", "RUN_APPROVE", {}]] }] } },
                { "name": "Workflow", "linkedEntity": "Run",
                  "listens": [{ "event": "RUN_APPROVE", "triggers": "WORKFLOW_APPROVED", "source": { "kind": "trait", "trait": "Gate" } }],
                  "stateMachine": {
                    "states": [{ "name": "running", "isInitial": true }, { "name": "awaitingApproval" }, { "name": "approved" }],
                    "transitions": [
                        { "from": "running", "to": "running", "event": "INIT" },
                        { "from": "running", "to": "awaitingApproval", "event": "MODEL_DONE", "effects": [] },
                        { "from": "awaitingApproval", "to": "approved", "event": "WORKFLOW_APPROVED",
                          "effects": [["persist", "create", "Run", { "decision": "approved" }]] }] } }
            ]
        }]
    }))
    .unwrap()
}

/// What the browser holds of `Workflow` when the user presses Approve.
#[derive(PartialEq)]
enum Held {
    /// The page never mounted, so the browser holds no copy.
    None,
    /// The page mounted (`running`), then the host's completion moved it and the browser has not folded that answer.
    Stale,
    /// The browser folded the completion's answer.
    Current,
}

/// The page mounts as the web host mounts it (its stateful legs posted and their answers folded), the host's completion
/// moves `Workflow` to `awaitingApproval`, then the user presses Approve.
fn approve(copy: Held) -> (Vec<(String, Option<String>)>, Option<String>) {
    let host = EmbeddedServer::new(bench(), crate::support::SCHEDULER).unwrap();
    host.set_stateful(true);
    crate::support::mount_session(&host, "Bench", "tab");
    let client = EmbeddedKernel::new(bench(), "tab", crate::support::SCHEDULER).unwrap();
    if copy != Held::None {
        let traits = ["Page", "Gate", "Workflow"];
        client.mount(traits.iter().map(|t| t.to_string()).collect()).unwrap();
        let seeds: Vec<MountSeed> =
            traits.iter().map(|t| MountSeed { r#trait: t.to_string(), event: LifecycleEvent::Init }).collect();
        let mount = client.dispatch_mount(&seeds, None, Value::Null).unwrap();
        assert!(mount.failed.is_none(), "{:?}", mount.failed);
        for posted in &mount.stateful_legs {
            let answer = drive(&host, &posted.orbital, posted.leg.clone());
            client.apply_server_response(&answer, &HashSet::new()).unwrap();
        }
        assert_eq!(client.get_state("Workflow", None), "running");
    }
    let completed = drive(&host, "Bench", EventRequest {
        event: "MODEL_DONE".to_string(),
        target_trait: Some("Workflow".to_string()),
        client_id: Some("tab".to_string()),
        ..Default::default()
    });
    assert_eq!(completed.states.get("Workflow").map(String::as_str), Some("awaitingApproval"), "{:?}", completed.states);
    match copy {
        Held::Current => {
            client.apply_server_response(&completed, &HashSet::new()).unwrap();
            assert_eq!(client.get_state("Workflow", None), "awaitingApproval");
        }
        Held::Stale => assert_eq!(client.get_state("Workflow", None), "running"),
        Held::None => assert!(client.kernel().program_turn().get_state("Workflow", None).is_none(), "the browser holds no copy"),
    }
    let pressed = client.dispatch("Page", None, "APPROVE_CLICK", Value::Null).unwrap();
    let answers = post(&host, &client, &pressed);
    (legs(&pressed), last_state(&answers, "Workflow"))
}

#[test]
fn a_browser_whose_copy_of_a_server_trait_is_stale_still_sends_the_event_and_the_server_decides() {
    let (posted, workflow) = approve(Held::Stale);
    assert_eq!(posted, vec![("APPROVE".to_string(), Some("Gate".to_string()))], "the press reaches the host");
    assert_eq!(workflow.as_deref(), Some("approved"), "the host steps its own state");
}

#[test]
fn a_browser_holding_no_copy_of_a_server_trait_still_sends_the_event_and_the_server_decides() {
    let (posted, workflow) = approve(Held::None);
    assert_eq!(posted, vec![("APPROVE".to_string(), Some("Gate".to_string()))], "the press reaches the host");
    assert_eq!(workflow.as_deref(), Some("approved"));
}

#[test]
fn control_a_browser_whose_copy_is_current_sends_the_same_leg() {
    let (posted, workflow) = approve(Held::Current);
    assert_eq!(posted, vec![("APPROVE".to_string(), Some("Gate".to_string()))]);
    assert_eq!(workflow.as_deref(), Some("approved"));
}

/// The Orb's `/setup`: a button on `Page` emits MODEL_FIT; `Fit` (server, pure) starts measuring; `Stats` (server) reads
/// the machine and hands STATS_READ to `Fit`, which decides only while measuring. `page_dispatch` is `Page`'s mode.
fn setup(page_dispatch: Option<&str>) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "orb",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Setup",
            "entity": { "name": "Probe", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Page", "dispatch": page_dispatch,
                  "emits": [{ "event": "MODEL_FIT", "scope": "external" }],
                  "stateMachine": {
                    "states": [{ "name": "resting", "isInitial": true }],
                    "transitions": [{ "from": "resting", "to": "resting", "event": "CHECK", "effects": [["emit", "MODEL_FIT", {}]] }] } },
                { "name": "Fit",
                  "listens": [
                    { "event": "MODEL_FIT", "triggers": "MEASURE", "source": { "kind": "trait", "trait": "Page" } },
                    { "event": "STATS_READ", "triggers": "STATS_READ", "source": { "kind": "trait", "trait": "Stats" } }],
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "measuring" }, { "name": "decided" }],
                    "transitions": [
                        { "from": "idle", "to": "measuring", "event": "MEASURE", "effects": [] },
                        { "from": "measuring", "to": "decided", "event": "STATS_READ", "effects": [] }] } },
                { "name": "Stats",
                  "emits": [{ "event": "STATS_READ", "scope": "internal" }],
                  "stateMachine": {
                    "states": [{ "name": "reading", "isInitial": true }],
                    "transitions": [{ "from": "reading", "to": "reading", "event": "READ", "effects": [["emit", "STATS_READ", {}]] }] } }
            ]
        }]
    }))
    .unwrap()
}

/// The button, then one stats reading, each posted as the browser posts it; the host's `Fit` after the reading.
fn measure(page_dispatch: Option<&str>) -> (Vec<(String, Option<String>)>, Option<String>) {
    let host = EmbeddedServer::new(setup(page_dispatch), crate::support::SCHEDULER).unwrap();
    host.set_stateful(true);
    crate::support::mount_session(&host, "Setup", "tab");
    let client = EmbeddedKernel::new(setup(page_dispatch), "tab", crate::support::SCHEDULER).unwrap();
    let checked = client.dispatch("Page", None, "CHECK", Value::Null).unwrap();
    assert_eq!(client.get_state("Fit", None), "idle", "the browser steps no server trait: Fit moves only on the host");
    post(&host, &client, &checked);
    let read = client.dispatch("Stats", None, "READ", Value::Null).unwrap();
    let answers = post(&host, &client, &read);
    (legs(&checked), last_state(&answers, "Fit"))
}

#[test]
fn a_server_trait_a_browser_run_button_starts_moves_on_the_server_so_the_next_reading_lands() {
    let (posted, fit) = measure(Some("client"));
    assert_eq!(posted, vec![("MEASURE".to_string(), Some("Fit".to_string()))], "the step of a server trait is the server's");
    assert_eq!(fit.as_deref(), Some("decided"), "the host's Fit was measuring when the reading arrived");
}

#[test]
fn control_a_server_run_button_moves_the_hosts_copy_through_its_own_cascade() {
    let (_, fit) = measure(None);
    assert_eq!(fit.as_deref(), Some("decided"));
}
