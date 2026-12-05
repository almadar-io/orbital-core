//! EXEC-CONC conformance: what the straight-through dispatch may answer in place.


use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::value::Value;
use serde_json::json;
use crate::support::TestKernel;

fn fetch_errors(store: Option<&str>) -> Vec<String> {
    let mut ticket = json!({ "name": "Ticket", "persistence": "persistent", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" }, "collection": "tickets",
        "fields": [{ "name": "id", "type": "string" }] });
    if let Some(driver) = store {
        ticket["store"] = json!(driver);
    }
    let mut orbitals = vec![json!({ "name": "Tickets", "entity": ticket,
        "traits": [{ "name": "Desk", "linkedEntity": "Ticket",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "LOOK",
                    "effects": [["fetch", "Ticket", { "id": "t1" }]] }] } }] })];
    if let Some(driver) = store {
        orbitals.push(json!({ "name": driver,
            "entity": { "name": "Mirror", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "RowsDriver", "linkedEntity": "Mirror",
                "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
                    "events": [{ "key": "ROW_READ", "name": "ROW_READ" }],
                    "transitions": [{ "from": "ready", "to": "ready", "event": "ROW_READ" }] } }],
            "pages": [{ "name": driver, "path": "", "protocol": "boot", "traits": [{ "ref": "RowsDriver" }] }] }));
    }
    let kernel = TestKernel::server().build(json!({
        "name": "Desk", "typeContractVersion": 1, "orbitals": orbitals
    }));
    let outcomes = kernel.program_turn().dispatch("Desk", None, "LOOK", Value::Null).unwrap();
    outcomes
        .iter()
        .flat_map(|(_, r)| r.effect_results.iter())
        .filter(|e| e.is_failed())
        .filter_map(|e| e.error.clone())
        .collect()
}

#[test]
fn exec_conc_4_a_store_bound_row_ask_of_a_kernel_with_no_owners_runs_its_driver_and_a_silent_driver_fails_the_ask() {
    let errors = fetch_errors(Some("Rows"));
    assert!(errors.iter().any(|e| e.contains("store driver Rows sent no reply")), "{errors:?}");
}

#[test]
fn exec_conc_4_control_an_unbound_entity_is_answered_in_place() {
    let errors = fetch_errors(None);
    assert!(errors.iter().all(|e| !e.contains("store driver")), "answered in place, not refused: {errors:?}");
}

use orbital_core_runtime::config::KernelConfig;
use orbital_core_runtime::entity_source::InMemoryEntityCache;
use orbital_core_runtime::kernel::RuntimeKernel;
use std::sync::Arc;

fn emit_chain(listener_listens: bool) -> (std::sync::Arc<RuntimeKernel>, usize) {
    let mut listener = json!({ "name": "B", "linkedEntity": "Note",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
            "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD", "effects": [] }] } });
    if listener_listens {
        listener["listens"] = json!([{ "event": "PING", "triggers": "HEARD", "source": { "kind": "trait", "trait": "A" } }]);
    }
    let kernel = TestKernel::server().build(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "A", "linkedEntity": "Note",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "PING", {}]] }] } },
                listener
            ]
        }]
    }));
    let outcomes = kernel.program_turn().dispatch("A", None, "GO", Value::Null).unwrap();
    let count = outcomes.len();
    (kernel, count)
}

/// EXEC-CONC-2: a plain emit stays in the current dispatch (the inner cascade worklist), not a new host event.
#[test]
fn exec_conc_2_a_plain_emit_is_delivered_inside_the_same_dispatch() {
    let (kernel, steps) = emit_chain(true);
    assert_eq!(kernel.program_turn().snapshot_trait("B", None).state, "heard", "listener ran within the one dispatch call");
    assert!(steps >= 2, "the one dispatch result carries the emitter's and the listener's step: {steps}");
}

#[test]
fn exec_conc_2_control_without_a_listener_the_emit_reaches_no_other_trait() {
    let (kernel, steps) = emit_chain(false);
    assert_ne!(kernel.program_turn().snapshot_trait("B", None).state, "heard", "no listens, nothing delivered");
    assert_eq!(steps, 1, "only the emitter's step ran");
}

fn session_kernel() -> std::sync::Arc<RuntimeKernel> {
    TestKernel::server().build(json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "T", "linkedEntity": "Note",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
                    "transitions": [{ "from": "idle", "to": "busy", "event": "GO", "effects": [] }] } }]
        }]
    }))
}

/// EXEC-CONC-5: a fork builds a fresh session over the registered program and shares no mutable state.
#[test]
fn exec_conc_5_a_fork_starts_a_fresh_session_and_shares_no_mutable_state() {
    let parent = session_kernel();
    parent.program_turn().dispatch("T", None, "GO", Value::Null).unwrap();
    assert_eq!(parent.program_turn().snapshot_trait("T", None).state, "busy");

    let fork = parent
        .fork_session(Arc::new(InMemoryEntityCache::new()), KernelConfig::default())
        .expect("forks");
    assert_ne!(fork.program_turn().snapshot_trait("T", None).state, "busy", "the fork does not inherit the parent's trait state");
    assert!(fork.program_turn().dispatch("T", None, "GO", Value::Null).is_ok(), "the fork runs the registered program");
}

#[test]
fn exec_conc_5_control_a_dispatch_on_a_fork_leaves_the_parent_session_alone() {
    let parent = session_kernel();
    let fork = parent
        .fork_session(Arc::new(InMemoryEntityCache::new()), KernelConfig::default())
        .expect("forks");
    fork.program_turn().dispatch("T", None, "GO", Value::Null).unwrap();
    assert_eq!(fork.program_turn().snapshot_trait("T", None).state, "busy", "control: the fork's own dispatch moved it");
    assert_ne!(parent.program_turn().snapshot_trait("T", None).state, "busy", "the parent shares no mutable state with the fork");
}

/// Work that waited for its process runs inside the host call that freed it (P-058 W19b-3), so each answer carries the
/// dispatch stream it left: the freeing call's own stream is not overwritten, and each waiting answer reads its own.
#[test]
fn exec_conc_2_each_answer_that_waited_for_its_process_reads_its_own_dispatch_stream() {
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    let mut program = serde_json::to_value(held_schema()).unwrap();
    let traits = &mut program["orbitals"][0]["traits"];
    traits[0]["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["call-service", "svc", "work", {}], ["emit", "ASKED", {}]]);
    traits[1]["stateMachine"]["transitions"][0]["effects"] = serde_json::json!([["emit", "ONE", {}]]);
    traits[1]["stateMachine"]["transitions"][1]["effects"] = serde_json::json!([["emit", "TWO", {}]]);
    let server = EmbeddedServer::new(from_json_value(&program).unwrap()).unwrap();
    let emitted = |server: &EmbeddedServer| -> Vec<String> {
        let items: serde_json::Value = from_json_str(&server.dispatch_stream_json().unwrap()).unwrap();
        items.as_array().unwrap().iter().filter_map(|item| item["data"]["event"].as_str().map(str::to_string)).collect()
    };
    let ServerProgress::Await { flight, requests } = server.start("Main", targeted("ASK", "Asker")).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    let ServerProgress::Queued { ticket: first } = server.start("Main", targeted("TOUCH", "Counter")).unwrap() else {
        panic!("a request for the held process waits");
    };
    let ServerProgress::Queued { ticket: second } = server.start("Main", targeted("TOUCH", "Counter")).unwrap() else {
        panic!("a second request waits behind it");
    };
    let ServerProgress::Done(_) = server.resume(flight, answered(requests)).unwrap() else {
        panic!("the answered dispatch commits");
    };
    assert_eq!(emitted(&server), ["ASKED"], "the freeing call's stream is its own, not a waiting request's");
    assert_eq!(server.next().map(|(ticket, _)| ticket), Some(first));
    assert_eq!(emitted(&server), ["ONE"]);
    assert_eq!(server.next().map(|(ticket, _)| ticket), Some(second));
    assert_eq!(emitted(&server), ["TWO"]);
}

fn held_schema() -> orbital_core_base::schema::types::OrbitalSchema {
    from_json_value(&(serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Job",
                  "stateMachine": {
                      "states": [{ "name": "idle", "isInitial": true }, { "name": "asked" }],
                      "transitions": [{ "from": "idle", "to": "asked", "event": "ASK", "effects": [["call-service", "svc", "work", {}]] }]
                  } },
                { "name": "Counter", "linkedEntity": "Job",
                  "stateMachine": {
                      "states": [{ "name": "zero", "isInitial": true }, { "name": "one" }, { "name": "two" }],
                      "transitions": [
                          { "from": "zero", "to": "one", "event": "TOUCH" },
                          { "from": "one", "to": "two", "event": "TOUCH" }
                      ]
                  } }
            ]
        }]
    })))
    .unwrap()
}

fn targeted(event: &str, target: &str) -> orbital_core_runtime::effects::response::EventRequest {
    orbital_core_runtime::effects::response::EventRequest {
        event: event.to_string(),
        target_trait: Some(target.to_string()),
        ..Default::default()
    }
}

fn answered(requests: Vec<orbital_core_runtime::resumable::PendingRequest>) -> Vec<orbital_core_runtime::resumable::IoReply> {
    use orbital_core_runtime::resumable::{IoAnswer, IoReply};
    requests
        .into_iter()
        .map(|pending| IoReply {
            id: pending.id,
            answer: IoAnswer::Service(Ok(from_json_value(&(serde_json::json!({ "ok": true }))).unwrap())),
        })
        .collect()
}

#[test]
fn exec_conc_2_the_kernel_queues_a_request_behind_a_dispatch_parked_on_an_unkeyed_ask() {
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    let server = EmbeddedServer::new(held_schema()).unwrap();
    let ServerProgress::Await { flight, requests } = server.start("Main", targeted("ASK", "Asker")).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    assert!(server.holds_process(flight), "an unkeyed ask holds its process");
    let ServerProgress::Queued { ticket: first } = server.start("Main", targeted("TOUCH", "Counter")).unwrap() else {
        panic!("a request for a process whose dispatch is parked waits");
    };
    let ServerProgress::Queued { ticket: second } = server.start("Main", targeted("TOUCH", "Counter")).unwrap() else {
        panic!("a second request queues behind the first");
    };
    assert!(server.next().is_none(), "nothing starts while the parked dispatch holds its process");
    assert_eq!(server.get_state("Counter", None), "zero", "a queued request has not run");
    let ServerProgress::Done(_) = server.resume(flight, answered(requests)).unwrap() else {
        panic!("the answered dispatch commits");
    };
    assert_eq!(server.get_state("Counter", None), "two", "once its process is free the kernel ran both waiting requests (P-058 W19b-3)");
    let (ticket, started) = server.next().expect("the oldest waiting request's answer");
    assert_eq!(ticket, first);
    assert!(matches!(started, Ok(ServerProgress::Done(_))));
    let (ticket, _) = server.next().expect("then the next one's, in arrival order");
    assert_eq!(ticket, second);
    assert!(server.next().is_none(), "no answer is left");
}

#[test]
fn exec_conc_2_control_a_request_with_its_process_free_starts_at_once() {
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    let server = EmbeddedServer::new(held_schema()).unwrap();
    assert!(matches!(server.start("Main", targeted("TOUCH", "Counter")).unwrap(), ServerProgress::Done(_)));
    assert!(server.next().is_none());
}

#[test]
fn exec_conc_2_control_an_abandoned_dispatch_frees_its_process_for_the_queue() {
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    let server = EmbeddedServer::new(held_schema()).unwrap();
    let ServerProgress::Await { flight, .. } = server.start("Main", targeted("ASK", "Asker")).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    let ServerProgress::Queued { ticket } = server.start("Main", targeted("TOUCH", "Counter")).unwrap() else {
        panic!("queued behind the parked dispatch");
    };
    assert!(server.abandon(flight));
    assert!(!server.holds_process(flight));
    let (started, _) = server.next().expect("the abandoned dispatch released its process");
    assert_eq!(started, ticket);
}

#[test]
fn exec_conc_2_a_request_made_under_the_dispatch_that_holds_its_process_is_refused_as_a_wait_on_itself() {
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    let server = EmbeddedServer::new(held_schema()).unwrap();
    let ServerProgress::Await { flight, requests } = server.start("Main", targeted("ASK", "Asker")).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    let reentry = orbital_core_runtime::effects::response::EventRequest { asked_under: Some(flight), ..targeted("TOUCH", "Counter") };
    let refused = server.start("Main", reentry).expect_err("the parked dispatch waits on this request's answer");
    assert_eq!((refused.code, refused.status), ("DISPATCH_NO_REPLY", 500), "{refused}");
    assert_eq!(refused.message, format!("a dispatch made while answering dispatch #{flight}'s host asks runs in the process that dispatch holds until this answer: it would wait on itself (EXEC-CONC-2)"));
    assert!(server.next().is_none(), "the refused request was not queued");
    assert_eq!(server.get_state("Counter", None), "zero");
    assert!(matches!(server.resume(flight, answered(requests)).unwrap(), ServerProgress::Done(_)), "the asking dispatch goes on");
}

#[test]
fn exec_conc_2_control_the_same_request_with_no_asking_dispatch_queues_and_once_it_ended_starts() {
    use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
    let server = EmbeddedServer::new(held_schema()).unwrap();
    let ServerProgress::Await { flight, requests } = server.start("Main", targeted("ASK", "Asker")).unwrap() else {
        panic!("the unkeyed call parks its dispatch");
    };
    assert!(matches!(server.start("Main", targeted("TOUCH", "Counter")).unwrap(), ServerProgress::Queued { .. }), "an outside request waits");
    assert!(matches!(server.resume(flight, answered(requests)).unwrap(), ServerProgress::Done(_)));
    assert!(server.next().is_some());
    let after = orbital_core_runtime::effects::response::EventRequest { asked_under: Some(flight), ..targeted("TOUCH", "Counter") };
    assert!(matches!(server.start("Main", after).unwrap(), ServerProgress::Done(_)), "an ended dispatch holds nothing");
    assert_eq!(server.get_state("Counter", None), "two");
}

mod host_port {
    use super::{answered, held_schema, targeted};
    use orbital_core_runtime::embed::host_port::{HostPort, Origin, PortIn, PortOut};
    use orbital_core_runtime::embed::EmbeddedServer;
    use orbital_core_runtime::kernel::request::RequestCaller;

    fn request(event: &str, target: &str) -> PortIn {
        PortIn::Request { orbital: "Main".to_string(), request: Box::new(targeted(event, target)), caller: RequestCaller::default() }
    }

    fn drain(port: &HostPort) -> Vec<PortOut> {
        std::iter::from_fn(|| port.take()).collect()
    }

    // P-058 step 11 W8: the host posts a request and an answer and takes asks and replies; the request queued behind the
    // parked dispatch comes out replied after the answer, with no host call to start it.
    #[test]
    fn a_host_on_the_port_answers_asks_and_takes_queued_replies_without_sequencing_anything() {
        let port = HostPort::new(EmbeddedServer::new(held_schema()).unwrap());
        let asker = port.post(request("ASK", "Asker"), 0);
        let touch = port.post(request("TOUCH", "Counter"), 0);
        let out = drain(&port);
        let [PortOut::Asks { ticket, flight, .. }, PortOut::NextWake { .. }, PortOut::NextWake { .. }] = out.as_slice() else {
            panic!("the ask comes out, the queued request does not: {out:?}");
        };
        assert_eq!(*ticket, asker);
        let flight = *flight;
        let Some(PortOut::Asks { requests, .. }) = out.into_iter().next() else { unreachable!() };
        assert_eq!(port.post(PortIn::Answer { flight, replies: answered(requests) }, 0), asker);
        let replies: Vec<(u64, bool)> = drain(&port)
            .into_iter()
            .filter_map(|out| match out {
                PortOut::Reply { ticket, origin: Origin::Request, result } => Some((ticket, result.is_ok())),
                _ => None,
            })
            .collect();
        assert_eq!(replies, [(asker, true), (touch, true)]);
        assert_eq!(port.server().get_state("Counter", None), "one");
    }

    // Control: with nothing parked, a request is replied at once and nothing else comes out but the wake.
    #[test]
    fn control_a_request_with_its_process_free_is_replied_at_once() {
        let port = HostPort::new(EmbeddedServer::new(held_schema()).unwrap());
        let touch = port.post(request("TOUCH", "Counter"), 0);
        let out = drain(&port);
        assert!(matches!(out.as_slice(), [PortOut::Reply { ticket, result: Ok(_), .. }, PortOut::NextWake { in_ms: None }] if *ticket == touch), "{out:?}");
    }

    fn booted_schema() -> orbital_core_base::schema::types::OrbitalSchema {
        orbital_core_base::json_value::from_json_value(&serde_json::json!({
            "name": "device", "typeContractVersion": 1,
            "orbitals": [
                { "name": "Main", "entity": { "name": "Line", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [{ "name": "Waiter", "linkedEntity": "Line",
                    "stateMachine": { "states": [{ "name": "off", "isInitial": true }, { "name": "on" }, { "name": "fired" }],
                      "events": [{ "key": "INIT", "name": "INIT" }, { "key": "FIRED", "name": "FIRED" }],
                      "transitions": [{ "from": "off", "to": "on", "event": "INIT" }, { "from": "on", "to": "fired", "event": "FIRED" }] } }],
                  "pages": [{ "name": "Device", "path": "", "protocol": "boot", "traits": [{ "ref": "Waiter" }] }] },
                { "name": "Side", "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                  "traits": [{ "name": "Other", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "off", "isInitial": true }, { "name": "on" }], "events": [{ "key": "INIT", "name": "INIT" }],
                      "transitions": [{ "from": "off", "to": "on", "event": "INIT" }] } }],
                  "pages": [{ "name": "Aside", "path": "", "protocol": "boot", "traits": [{ "ref": "Other" }] }] }
            ]
        }))
        .unwrap()
    }

    // P-058 step 11 W13: a host's start is one post; the kernel mounts its boot traits, one batch per owning orbital, and
    // the host groups nothing.
    #[test]
    fn a_boot_posted_on_the_port_mounts_every_boot_trait_one_batch_per_orbital() {
        let port = HostPort::new(EmbeddedServer::new(booted_schema()).unwrap());
        port.post(PortIn::Boot { side: orbital_core_base::protocols::ProtocolSide::Start, entity_id: None }, 0);
        let booted: Vec<String> = drain(&port)
            .into_iter()
            .filter_map(|out| match out {
                PortOut::Reply { origin: Origin::Boot { orbital }, result: Ok(_), .. } => Some(orbital),
                _ => None,
            })
            .collect();
        assert_eq!(booted, ["Main", "Side"]);
        assert_eq!((port.server().get_state("Waiter", None), port.server().get_state("Other", None)), ("on".to_string(), "on".to_string()));
    }

    // P-058 step 11 W13: a deferred keyed ask's outcome is posted as it is; the kernel starts the event its site routes.
    #[test]
    fn a_completion_posted_on_the_port_starts_the_event_its_call_site_routes() {
        use orbital_core_runtime::resumable::{CallRoutes, CallSite};
        let port = HostPort::new(EmbeddedServer::new(booted_schema()).unwrap());
        port.post(PortIn::Boot { side: orbital_core_base::protocols::ProtocolSide::Start, entity_id: None }, 0);
        drain(&port);
        let site = CallSite {
            orbital: None,
            trait_name: "Waiter".to_string(),
            follow_on: false,
            entity_id: orbital_core_runtime::process_result::RUNTIME_SINGLETON.to_string(),
            emit: CallRoutes { success: Some("FIRED".to_string()), ..CallRoutes::default() },
        };
        port.post(PortIn::Completion { site, key: "irq".to_string(), outcome: Ok(orbital_core_base::value::Value::Null) }, 0);
        let out = drain(&port);
        assert!(out.iter().any(|out| matches!(out, PortOut::Reply { origin: Origin::Completion { key }, result: Ok(_), .. } if key == "irq")), "{out:?}");
        assert_eq!(port.server().get_state("Waiter", None), "fired");
    }

    // Control: an outcome its site routes no event for starts nothing and replies nothing.
    #[test]
    fn control_a_completion_whose_site_routes_no_event_for_its_outcome_starts_nothing() {
        use orbital_core_runtime::resumable::{CallRoutes, CallSite};
        let port = HostPort::new(EmbeddedServer::new(booted_schema()).unwrap());
        port.post(PortIn::Boot { side: orbital_core_base::protocols::ProtocolSide::Start, entity_id: None }, 0);
        drain(&port);
        let site = CallSite { orbital: None, trait_name: "Waiter".to_string(), follow_on: false, entity_id: orbital_core_runtime::process_result::RUNTIME_SINGLETON.to_string(), emit: CallRoutes::default() };
        port.post(PortIn::Completion { site, key: "irq".to_string(), outcome: Ok(orbital_core_base::value::Value::Null) }, 0);
        assert!(matches!(drain(&port).as_slice(), [PortOut::NextWake { .. }]));
        assert_eq!(port.server().get_state("Waiter", None), "on");
    }
}

mod client_fold_order {
    use orbital_core_base::bus_event::{BusEventSource, EmittedEvent};
    use orbital_core_base::schema::types::OrbitalSchema;
    use orbital_core_base::value::Value;
    use orbital_core_runtime::effects::response::EventResponse;
    use orbital_core_runtime::embed::{EmbeddedKernel, FoldProgress};
    use serde_json::json;
    use std::collections::HashSet;

    fn client() -> EmbeddedKernel {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "books", "typeContractVersion": 1, "orbitals": [{
                "name": "Books",
                "entity": { "name": "Invoice", "persistence": "persistent", "access_waivers": { "read": "test fixture: access is not under test", "create": "test fixture: access is not under test", "update": "test fixture: access is not under test", "delete": "test fixture: access is not under test" }, "collection": "invoices",
                    "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "InvoiceList", "linkedEntity": "Invoice",
                    "emits": [{ "event": "ADDED", "scope": "external" }],
                    "stateMachine": {
                        "states": [{ "name": "browsing", "isInitial": true }],
                        "transitions": [
                            { "from": "browsing", "to": "browsing", "event": "ADD",
                              "effects": [["persist", "create", "Invoice", {}, { "emit": { "success": "ADDED" } }]] },
                            { "from": "browsing", "to": "browsing", "event": "LOOK", "effects": [] }] } }]
            }, {
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Badge", "linkedEntity": "Note", "dispatch": "client",
                    "stateMachine": {
                        "states": [{ "name": "off", "isInitial": true }, { "name": "on" }],
                        "transitions": [{ "from": "off", "to": "on", "event": "FLIP", "effects": [] }] } }]
            }]
        }))
        .unwrap();
        EmbeddedKernel::new(schema, "c1").unwrap()
    }

    fn answer() -> EventResponse {
        EventResponse {
            success: true,
            transitioned: true,
            emitted_events: vec![EmittedEvent {
                event: "ADDED".to_string(),
                payload: None,
                source: Some(BusEventSource { r#trait: Some("InvoiceList".to_string()), ..Default::default() }),
            }],
            ..Default::default()
        }
    }

    fn flight(kernel: &EmbeddedKernel, event: &str) -> u64 {
        kernel.dispatch("InvoiceList", None, event, Value::Null).unwrap().flight.expect("the dispatch owes a leg")
    }

    fn fold(kernel: &EmbeddedKernel, flight: u64) -> FoldProgress {
        kernel.fold_in_order(flight, answer(), HashSet::new()).unwrap()
    }

    #[test]
    fn exec_conc_8_a_later_dispatch_whose_post_resolves_first_folds_after_the_earlier_one() {
        let kernel = client();
        let first = flight(&kernel, "ADD");
        let second = flight(&kernel, "ADD");
        assert!(first < second, "flights are numbered in dispatch order");
        let FoldProgress::Queued { ticket } = fold(&kernel, second) else { panic!("the later answer folded ahead of the earlier dispatch") };
        assert!(kernel.next_fold().is_none(), "nothing folds while the earlier flight is open");
        assert!(matches!(fold(&kernel, first), FoldProgress::Applied(_)));
        assert!(kernel.next_fold().is_none(), "the earlier flight is open until the host ends it");
        assert!(kernel.end_flight(first));
        let next = kernel.next_fold().expect("the queued answer folds once the earlier flight ends");
        assert_eq!(next.ticket, ticket);
        next.outcome.unwrap();
        assert!(kernel.next_fold().is_none());
    }

    #[test]
    fn exec_conc_8_control_answers_arriving_in_dispatch_order_fold_at_once() {
        let kernel = client();
        let first = flight(&kernel, "ADD");
        let second = flight(&kernel, "ADD");
        assert!(matches!(fold(&kernel, first), FoldProgress::Applied(_)));
        assert!(kernel.end_flight(first));
        assert!(matches!(fold(&kernel, second), FoldProgress::Applied(_)));
        assert!(kernel.next_fold().is_none());
    }

    #[test]
    fn exec_conc_8_a_second_answer_of_one_flight_waits_behind_its_own_queued_answer() {
        let kernel = client();
        let first = flight(&kernel, "ADD");
        let second = flight(&kernel, "ADD");
        assert!(matches!(fold(&kernel, second), FoldProgress::Queued { .. }));
        assert!(kernel.end_flight(first));
        assert!(matches!(fold(&kernel, second), FoldProgress::Queued { .. }), "the flight's earlier answer folds first");
        assert!(kernel.next_fold().is_some());
        assert!(kernel.next_fold().is_some());
        assert!(kernel.next_fold().is_none());
    }

    #[test]
    fn exec_conc_8_a_flight_the_host_gave_up_on_frees_the_ones_behind_it() {
        let kernel = client();
        let first = flight(&kernel, "ADD");
        let second = flight(&kernel, "ADD");
        assert!(matches!(fold(&kernel, second), FoldProgress::Queued { .. }));
        assert!(kernel.end_flight(first), "a failed post ends its flight without folding");
        assert!(kernel.next_fold().is_some());
    }

    #[test]
    fn exec_conc_8_a_synchronous_host_s_fold_ends_the_flights_it_answered() {
        let kernel = client();
        let first = flight(&kernel, "ADD");
        let second = flight(&kernel, "ADD");
        kernel.apply_server_response(&answer(), &HashSet::new()).unwrap();
        assert!(!kernel.end_flight(first) && !kernel.end_flight(second), "the synchronous fold already ended both");
        let third = flight(&kernel, "ADD");
        assert!(matches!(fold(&kernel, third), FoldProgress::Applied(_)), "no stale flight blocks the next dispatch");
    }

    #[test]
    fn exec_conc_8_a_dispatch_that_owes_no_leg_opens_no_flight_and_an_unknown_flight_is_refused() {
        let kernel = client();
        let looked = kernel.dispatch("Badge", None, "FLIP", Value::Null).unwrap();
        assert!(looked.flight.is_none());
        assert!(kernel.fold_in_order(99, answer(), HashSet::new()).is_err());
        assert!(!kernel.end_flight(99));
    }

    #[test]
    fn exec_conc_8_an_opened_flight_orders_work_the_kernel_did_not_wire() {
        let kernel = client();
        let dispatched = flight(&kernel, "ADD");
        let host = kernel.open_flight();
        assert!(matches!(fold(&kernel, host), FoldProgress::Queued { .. }));
        assert!(kernel.end_flight(dispatched));
        assert!(kernel.next_fold().is_some());
    }
}

fn tick_pair(rival_first: bool, surge: serde_json::Value) -> orbital_core_base::schema::types::OrbitalSchema {
    let driver = json!({ "name": "Driver", "linkedEntity": "Board", "dispatch": "client",
        "listens": [{ "event": "SURGE", "source": { "kind": "any" }, "triggers": "SURGE_IN" }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [
            { "from": "idle", "to": "idle", "event": "INIT", "effects": [] },
            { "from": "idle", "to": "idle", "event": "SURGE_IN", "effects": [surge] }] },
        "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.score", ["+", "@entity.score", 1]]] }] });
    let rival = json!({ "name": "Rival", "linkedEntity": "Board", "dispatch": "client", "emits": [{ "event": "SURGE", "scope": "external" }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [], "transitions": [] },
        "ticks": [{ "name": "surge", "interval": 1000, "effects": [["emit", "SURGE", {}]] }] });
    let traits = if rival_first { json!([rival, driver]) } else { json!([driver, rival]) };
    from_json_value(&json!({
        "name": "x", "typeContractVersion": 1, "orbitals": [{
            "name": "M", "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "score", "type": "number", "default": 0 }] },
            "traits": traits }]})).unwrap()
}

fn driver_score(k: &orbital_core_runtime::embed::EmbeddedKernel) -> Option<Value> {
    k.frames_since(0).unwrap().ops.iter().find_map(|op| match op {
        orbital_core_runtime::effects::FrameOp::Put { frame, fields } if frame == "Driver" => fields.get("score").cloned(),
        _ => None,
    })
}

#[test]
fn exec_tick_a_frame_seals_every_tick_s_own_writes_before_the_cascades_that_read_them() {
    let k = orbital_core_runtime::embed::EmbeddedKernel::new(tick_pair(false, json!(["set", "@entity.score", ["+", "@entity.score", 100]])), "c").unwrap();
    k.kernel().program_turn().remount_traits(["Driver", "Rival"]);
    k.dispatch("Driver", None, "INIT", Value::Null).unwrap();
    assert!(k.frame(0).unwrap().is_none());
    let frame = k.frame(1000).unwrap().expect("both ticks fire");
    let frames = frame.response.frames.expect("the frame's writes");
    let cascade = frame.dispatches[0].dispatch.response.frames.clone().expect("the surge cascade's write");
    assert!(frames.from <= cascade.from && cascade.to <= frames.to, "the response's delta spans the cascade's");
    assert_eq!(driver_score(&k), Some(Value::from(101.0)), "the beat's +1 then the surge's +100, not the beat's stale 1");
}

/// The client embed frame runs each tick as the server-role tick path does: own effects, then its cascade, then the
/// next tick. Here Rival's cascade writes Driver's row and Driver's own tick reads it after.
#[test]
fn exec_tick_a_frame_orders_two_ticks_as_the_server_role_tick_path_does() {
    let surge = json!(["set", "@entity.score", 10]);
    let frame_kernel = orbital_core_runtime::embed::EmbeddedKernel::new(tick_pair(true, surge.clone()), "c").unwrap();
    frame_kernel.kernel().program_turn().remount_traits(["Driver", "Rival"]);
    frame_kernel.dispatch("Driver", None, "INIT", Value::Null).unwrap();
    frame_kernel.frame(0).unwrap();
    frame_kernel.frame(1000).unwrap().expect("both ticks fire");

    let server = orbital_core_runtime::embed::EmbeddedKernel::new(tick_pair(true, surge), "c").unwrap();
    server.kernel().program_turn().remount_traits(["Driver", "Rival"]);
    server.dispatch("Driver", None, "INIT", Value::Null).unwrap();
    for (trait_name, tick) in [("Rival", "surge"), ("Driver", "beat")] {
        server.kernel().program_turn().dispatch_tick_unrepainted("M", trait_name, None, tick, Some("c")).unwrap();
    }
    let held = |k: &orbital_core_runtime::embed::EmbeddedKernel| k.kernel().program_turn().snapshot_trait("Driver", None).entity.as_object().and_then(|row| row.get("score").cloned());
    assert_eq!(held(&server), Some(Value::from(11.0)), "Rival's cascade sets 10, then Driver's beat adds 1");
    assert_eq!(held(&frame_kernel), held(&server));
    assert_eq!(driver_score(&frame_kernel), Some(Value::from(11.0)), "and the view record the client paints from agrees");
}
