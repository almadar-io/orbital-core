// EXEC-TICK-9: an armed event of a session trait is a message to the session that armed it.

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply};
use serde_json::json;

const TABS: [&str; 2] = ["tab-1", "tab-2"];

fn schema(work: serde_json::Value) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "osGrants": { "clock": [{ "target": "deadline", "kinds": ["arm"] }] },
        "orbitals": [{
            "name": "Source",
            "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{
                "name": "Waker", "linkedEntity": "E",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "once" }, { "name": "twice" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "ARM", "effects": [["clock/submit",
                            [{ "arm": { "key": "nudge", "at": 1, "trait": "Waker", "event": "WORK" } }],
                            { "emit": { "success": "ARMED", "failure": "REFUSED" } }]] },
                        { "from": "idle", "to": "idle", "event": "ARMED" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" },
                        { "from": "idle", "to": "once", "event": "WORK", "effects": work },
                        { "from": "once", "to": "twice", "event": "WORK" }
                    ]
                }
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Waker" }] }]
        }]
    }))
    .unwrap()
}

/// Both tabs arm the same key, and the host starts the one due request the kernel mints for it.
fn fired(work: serde_json::Value) -> EmbeddedServer {
    let server = EmbeddedServer::new(schema(work), crate::support::SCHEDULER).unwrap();
    for tab in TABS {
        server.mount_client(tab, "Source", vec!["Waker".to_string()]);
        crate::support::door::run(&server.kernel().host_turn(Some(tab)), "Waker", None, "ARM", Value::Null).unwrap();
    }
    let request = server.drive_due(10).requests.remove("Source").and_then(|mut ticks| ticks.pop()).expect("the kernel mints the due event");
    assert!(matches!(server.start("Source", request).unwrap(), ServerProgress::Done(_)), "the program's run asks nothing");
    server
}

fn state_in(server: &EmbeddedServer, tab: &str) -> String {
    server.kernel().host_turn(Some(tab)).snapshot_trait("Waker", None).state
}

#[test]
fn one_sessions_parked_armed_event_does_not_delay_anothers() {
    let server = fired(json!([["call-service", "svc", "work", {}]]));
    let parked: Vec<_> = std::iter::from_fn(|| server.next())
        .map(|(_, progress)| match progress.unwrap() {
            ServerProgress::Await { flight, requests } => (flight, requests),
            _ => panic!("each session's armed event asks the host"),
        })
        .collect();
    assert_eq!(parked.len(), 2, "neither session's ask holds back the other's event");
    for (flight, requests) in parked.into_iter().rev() {
        let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
        assert!(matches!(server.resume(flight, replies).unwrap(), ServerProgress::Done(_)));
    }
    for tab in TABS {
        assert_eq!(state_in(&server, tab), "once");
    }
}

#[test]
fn control_each_holding_session_receives_its_armed_event_once() {
    let server = fired(json!([]));
    while let Some((_, progress)) = server.next() {
        assert!(matches!(progress.unwrap(), ServerProgress::Done(_)));
    }
    for tab in TABS {
        assert_eq!(state_in(&server, tab), "once");
    }
}
