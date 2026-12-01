// A `[client]` page asks; a `[client]` store answers at once from the copy the device keeps; the host's answer to the same
// ask is folded after. The page must take the host's answer too (KFlow path page, G-BEHAVIORS-221: kept copy painted,
// host answer with the new level dropped).

use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
use orbital_core_base::json_value::from_json_value;
use orbital_core_runtime::effects::response::{EventResponse, TransitionHop};
use orbital_core_runtime::kernel::{already_delivered_from, RuntimeKernel};
use {orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value};
use serde_json::json;
use std::collections::HashMap;

fn schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "_metadata": { "serverListens": [{ "orbital": "Paths", "listen": {
            "event": "ASK", "triggers": "ASK", "source": { "kind": "any" }
        } }] },
        "orbitals": [{
            "name": "PathPage",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [{
                "name": "Body", "linkedEntity": "View", "dispatch": "client",
                "listens": [{ "event": "ANSWER", "triggers": "LOADED", "source": { "kind": "any" } }],
                "emits": [{ "event": "ASK", "scope": "external" }, { "event": "LOADED", "scope": "internal", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": [["emit", "ASK", { "key": "k1" }]] },
                        { "from": "loading", "to": "ready", "event": "LOADED", "effects": [["set", "@entity.n", "@payload.n"]] },
                        { "from": "ready", "to": "loading", "event": "LOADED", "effects": [["emit", "LOADED", { "n": "@payload.n" }]] }
                    ]
                }
            }],
            "pages": [{ "name": "Path", "path": "/path", "traits": [{ "ref": "Body" }, { "ref": "Bridge" }] }]
        }, {
            "name": "Store",
            "entity": { "name": "StoreRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Bridge", "linkedEntity": "StoreRun", "dispatch": "client",
                "emits": [{ "event": "ANSWER", "scope": "external" }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "KEPT_READ", "effects": [["emit", "ANSWER", { "key": "k1", "n": 1 }]] }
                    ]
                }
            }]
        }]
    }))
    .unwrap()
}

fn client() -> RuntimeKernel {
    crate::support::TestKernel::client().register(schema())
}

fn hop(t: &str, from: &str, to: &str, event: &str) -> TransitionHop {
    TransitionHop {
        trait_name: t.to_string(), from: from.to_string(), to: to.to_string(), event: event.to_string(),
        fired_arm: None, guard_result: None, effects: Vec::new(), observed: None,
    }
}

fn host_answer() -> EventResponse {
    EventResponse {
        success: true,
        transitioned: true,
        states: HashMap::from([("Body".to_string(), "loading".to_string()), ("Viewer".to_string(), "idle".to_string())]),
        transitions: Some(vec![hop("Body", "loading", "loading", "INIT"), hop("Viewer", "idle", "idle", "ASK")]),
        emitted_events: vec![EmittedEvent {
            event: "ANSWER".to_string(),
            payload: Some(from_json_value(&json!({ "key": "k1", "n": 11 })).unwrap()),
            source: Some(BusEventSource { r#trait: Some("Viewer".to_string()), orbital: Some("Paths".to_string()), ..Default::default() }),
        }],
        ..EventResponse::default()
    }
}

fn n(k: &RuntimeKernel) -> Value {
    let row = k.snapshot_trait("Body", None).entity;
    row.as_object().and_then(|o| o.get("n").cloned()).unwrap_or(Value::Null)
}

fn state(k: &RuntimeKernel) -> String {
    k.get_state("Body", None).map(|s| s.current_state).unwrap_or_default()
}

#[test]
fn the_hosts_answer_folded_after_a_kept_answer_painted_reaches_the_client_page() {
    let k = client();
    let d = k.dispatch_with_server_leg("PathPage", "Body", None, "INIT", Value::Null, Some("c1")).unwrap();
    assert_eq!(d.server_legs.len(), 1, "{:?}", d.server_legs);
    k.dispatch_with_server_leg("Store", "Bridge", None, "KEPT_READ", Value::Null, Some("c1")).unwrap();
    assert_eq!((state(&k), n(&k)), ("ready".to_string(), Value::from(1.0)), "the kept answer paints first");
    k.apply_server_response(&host_answer(), &already_delivered_from(&d)).unwrap();
    assert_eq!((state(&k), n(&k)), ("ready".to_string(), Value::from(11.0)));
}

#[test]
fn control_the_hosts_answer_alone_reaches_the_client_page() {
    let k = client();
    let d = k.dispatch_with_server_leg("PathPage", "Body", None, "INIT", Value::Null, Some("c1")).unwrap();
    k.apply_server_response(&host_answer(), &already_delivered_from(&d)).unwrap();
    assert_eq!((state(&k), n(&k)), ("ready".to_string(), Value::from(11.0)));
}

// The browser's own path: the page is entered by a route mount, the store's kept read is a `kv/get` host ask answered by
// its own dispatch, and the mount leg's answer comes from a host that replays the page's INIT and answers the ask.
fn browser_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1,
        "orbitals": [{
            "name": "PathPage",
            "entity": { "name": "View", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number", "default": 0 }] },
            "traits": [{
                "name": "Body", "linkedEntity": "View", "dispatch": "client",
                "listens": [{ "event": "ANSWER", "triggers": "LOADED", "source": { "kind": "any" } }],
                "emits": [{ "event": "ASK", "scope": "external" }, { "event": "CONTEXT", "scope": "external" }, { "event": "LOADED", "scope": "internal", "payloadSchema": [{ "name": "n", "type": "number" }] }],
                "stateMachine": {
                    "states": [{ "name": "loading", "isInitial": true }, { "name": "ready" }],
                    "transitions": [
                        { "from": "loading", "to": "loading", "event": "INIT", "effects": [["emit", "ASK", { "key": "k1" }]] },
                        { "from": "ready", "to": "loading", "event": "INIT", "effects": [["emit", "ASK", { "key": "k1" }]] },
                        { "from": "loading", "to": "ready", "event": "LOADED", "effects": [["set", "@entity.n", "@payload.n"], ["emit", "CONTEXT", { "n": "@payload.n" }]] },
                        { "from": "ready", "to": "loading", "event": "LOADED", "effects": [["emit", "LOADED", { "n": "@payload.n" }]] }
                    ]
                }
            }],
            "pages": [{ "name": "Path", "path": "/path", "traits": [{ "ref": "Body" }, { "ref": "Bridge" }] }]
        }, {
            "name": "Store",
            "osGrants": { "kv": { "answers": ["read", "write"] } },
            "entity": { "name": "StoreRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Bridge", "linkedEntity": "StoreRun", "dispatch": "client",
                "listens": [{ "event": "ASK", "triggers": "ASKED", "source": { "kind": "any" } }],
                "emits": [{ "event": "ANSWER", "scope": "external" }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ASKED", "effects": [["kv/get", "answers", "k1", { "emit": { "success": "READ", "failure": "MISSED", "key": "k1" } }]] },
                        { "from": "idle", "to": "idle", "event": "READ", "effects": [["emit", "ANSWER", { "key": "k1", "n": 1 }]] },
                        { "from": "idle", "to": "idle", "event": "MISSED" }
                    ]
                }
            }]
        }, {
            "name": "Paths",
            "entity": { "name": "PathRun", "persistence": "persistent", "collection": "path_runs", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Viewer", "linkedEntity": "PathRun", "dispatch": "server",
                "listens": [{ "event": "ASK", "triggers": "ASK", "source": { "kind": "any" } }],
                "emits": [{ "event": "ANSWER", "scope": "external" }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [["fetch", "PathRun", { "emit": { "success": "ROWS", "failure": "ROWS_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "ROWS", "effects": [["emit", "ANSWER", { "key": "k1", "n": 11 }]] },
                        { "from": "idle", "to": "idle", "event": "ROWS_FAILED", "effects": [["emit", "ANSWER", { "key": "k1", "n": 11 }]] }
                    ]
                }
            }],
            "pages": [{ "name": "Work", "path": "", "protocol": "boot", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Assistant",
            "entity": { "name": "AskRun", "persistence": "persistent", "collection": "ask_runs", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Dock", "linkedEntity": "AskRun", "dispatch": "server",
                "listens": [{ "event": "CONTEXT", "triggers": "HEARD", "source": { "kind": "any" } }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "HEARD", "effects": [["fetch", "AskRun", { "emit": { "success": "KEPT", "failure": "KEPT_FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "KEPT" },
                        { "from": "idle", "to": "idle", "event": "KEPT_FAILED" }
                    ]
                }
            }],
            "pages": [{ "name": "Help", "path": "", "protocol": "boot", "traits": [{ "ref": "Dock" }] }]
        }]
    }))
    .unwrap()
}

fn embedded_n(k: &orbital_core_runtime::embed::EmbeddedKernel) -> Value {
    let row = k.kernel().snapshot_trait("Body", None).entity;
    row.as_object().and_then(|o| o.get("n").cloned()).unwrap_or(Value::Null)
}

fn host(server: &orbital_core_runtime::embed::EmbeddedServer, orbital: &str, leg: orbital_core_runtime::effects::response::EventRequest) -> EventResponse {
    use orbital_core_runtime::embed::ServerProgress;
    use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
    let mut progress = server.start(orbital, leg).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| {
                        let answer = match &p.request {
                            IoRequest::QueryRows { .. } => IoAnswer::Page(Err("no store".into())),
                            IoRequest::ListRows { .. } => IoAnswer::Rows(Err("no store".into())),
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Err("no row".into())),
                            other => panic!("the host was asked {other:?}"),
                        };
                        IoReply { id: p.id, answer }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { .. } => panic!("the host lane is free"),
        }
    }
}

// As the browser host does: the kept read's own leg (the page's step that paints it owes the host a context) answers
// first and queues behind the mount's flight; the mount's answer folds, its flight ends, then the queued answer folds.
fn enter_and_answer(kept_first: bool) -> orbital_core_runtime::embed::EmbeddedKernel {
    use orbital_core_runtime::embed::{EmbeddedKernel, EmbeddedServer, FoldProgress};
    let browser = EmbeddedKernel::new(browser_schema(), "c1").unwrap();
    let server = EmbeddedServer::new(browser_schema()).unwrap();
    let seeds = browser.route_mounts("/path");
    let mount = browser.dispatch_route_mount(Some("/path"), &seeds, None, Value::Null).unwrap();
    let groups = if mount.legs.is_empty() { &mount.stateful_legs } else { &mount.legs };
    assert!(!groups.is_empty(), "the mount posts a leg");
    let mount_flight = mount.seeds.iter().filter_map(|w| w.flight).min().expect("the mount opened a flight");
    // The host answers the mount, posted first, before the kept read's leg: it refuses a session never mounted (G-CROSS-706).
    let mount_answers: Vec<EventResponse> = groups.iter().map(|group| host(&server, &group.orbital, group.leg.clone())).collect();
    let mut kept_flight = None;
    if kept_first {
        let kept = browser.dispatch("Bridge", None, "READ", from_json_value(&json!({ "found": true, "value": { "n": 1 }, "key": "k1" })).unwrap()).unwrap();
        assert_eq!((browser.get_state("Body", None), embedded_n(&browser)), ("ready".to_string(), Value::from(1.0)), "the kept answer paints first");
        assert_eq!(kept.server_legs.len(), 1, "the painted page's context leaves as a leg");
        let flight = kept.flight.expect("the kept read's leg opened a flight");
        let response = host(&server, &kept.server_legs[0].orbital, kept.server_legs[0].leg.clone());
        let delivered = kept.already_delivered.iter().cloned().collect();
        let base = browser.fold_base(kept.server_legs[0].leg.entity_by_trait.as_ref(), &kept.fold_seeded, None);
        assert!(matches!(browser.fold_in_order(flight, response, delivered, base).unwrap(), FoldProgress::Queued { .. }), "it waits for the mount");
        kept_flight = Some(flight);
    }
    for (group, response) in groups.iter().zip(mount_answers) {
        let base = browser.fold_base(group.leg.entity_by_trait.as_ref(), &group.fold_seeded, None);
        let delivered = group.already_delivered.iter().cloned().collect();
        assert!(matches!(browser.fold_in_order(mount_flight, response, delivered, base).unwrap(), FoldProgress::Applied(_)));
    }
    for w in &mount.seeds {
        if let Some(f) = w.flight { browser.end_flight(f); }
    }
    while let Some(next) = browser.next_fold() {
        next.outcome.unwrap();
    }
    if let Some(f) = kept_flight {
        browser.end_flight(f);
        while let Some(next) = browser.next_fold() {
            next.outcome.unwrap();
        }
    }
    browser
}

#[test]
fn browser_the_hosts_answer_to_a_mount_folded_after_a_kept_answer_painted_reaches_the_page() {
    let browser = enter_and_answer(true);
    assert_eq!((browser.get_state("Body", None), embedded_n(&browser)), ("ready".to_string(), Value::from(11.0)));
}

#[test]
fn control_browser_the_hosts_answer_to_a_mount_alone_reaches_the_page() {
    let browser = enter_and_answer(false);
    assert_eq!((browser.get_state("Body", None), embedded_n(&browser)), ("ready".to_string(), Value::from(11.0)));
}
