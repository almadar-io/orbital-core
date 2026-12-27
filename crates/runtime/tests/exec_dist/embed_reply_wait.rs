// EXEC-AGENT-1: `program/dispatch { reply }` on the embedded kernel (the TypeScript hosts). The host is asked for the
// dispatch alone; the route is released by a wake once the answer and the reply are both in, or the wait runs out.

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::config::DispatchClock;
use orbital_core_runtime::effects::response::EventRequest;
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest};
use serde_json::{json, Value as Json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

fn schema() -> OrbitalSchema {
    let call = json!(["program/dispatch", "Main.Worker.START", { "id": "k1" },
        { "orbital": "Main", "targetTrait": "Worker", "event": "START", "reply": { "match": "id", "timeoutMs": 100, "events": ["DONE"] } },
        { "key": "k1", "emit": { "success": "ANSWERED", "failure": "REFUSED" } }]);
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Main",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Caller", "linkedEntity": "Job",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "answered" }, { "name": "refused" }],
                      "transitions": [
                          { "from": "idle", "to": "idle", "event": "GO", "effects": [call] },
                          { "from": "idle", "to": "answered", "event": "ANSWERED" },
                          { "from": "idle", "to": "refused", "event": "REFUSED" }] } },
                { "name": "Worker", "linkedEntity": "Job",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "transitions": [{ "from": "idle", "to": "idle", "event": "FINISH", "effects": [["emit", "DONE", { "id": "k1" }]] }] },
                  "emits": [{ "event": "DONE", "scope": "external" }] }
            ],
            "pages": []
        }]
    }))
    .unwrap()
}

fn event(name: &str, trait_name: &str) -> EventRequest {
    EventRequest { event: name.to_string(), target_trait: Some(trait_name.to_string()), ..Default::default() }
}

/// Run `GO` up to the host's deferral of the dispatch, answering the completion the host would report later.
fn deferred(server: &EmbeddedServer) -> Json {
    let ServerProgress::Await { flight, requests } = server.start("Main", event("GO", "Caller")).unwrap() else { panic!("the dispatch is asked of the host") };
    let [pending] = requests.as_slice() else { panic!("one ask: {requests:?}") };
    let IoRequest::Substrate { op, args, key: Some(key), site: Some(site), .. } = &pending.request else { panic!("a keyed substrate ask: {pending:?}") };
    let site = serde_json::to_value(orbital_core_runtime::embed::wire::CallSiteWire::from(site)).unwrap();
    let args = serde_json::to_value(args).unwrap();
    assert!(args[2].get("reply").is_none(), "the host is asked for the dispatch alone: {args}");
    let completion = json!({
        "kind": "substrate", "key": key, "op": op, "args": args,
        "site": site,
        "outcome": { "ok": { "success": true, "transitioned": true, "states": {}, "emittedEvents": [] } }
    });
    server.resume(flight, vec![IoReply { id: pending.id, answer: IoAnswer::ServiceDeferred }]).unwrap();
    completion
}

fn completed(server: &EmbeddedServer, completion: &Json) -> Json {
    from_json_str(&server.completion_request_json(&completion.to_string()).unwrap()).unwrap()
}

#[test]
fn an_embedded_reply_from_a_later_dispatch_releases_the_call_at_a_wake() {
    let server = EmbeddedServer::new(schema(), crate::support::SCHEDULER).unwrap();
    let completion = deferred(&server);
    assert!(completed(&server, &completion).is_null(), "parked until the reply");
    assert!(server.wake(0).completions.is_empty(), "control: no reply yet");
    server.start("Main", event("FINISH", "Worker")).unwrap();
    assert_eq!(server.next_wake_in_ms(0), Some(0), "a released route is due at once");
    let mut released = server.wake(0).completions;
    assert_eq!(released.len(), 1);
    let made = released.remove(0);
    assert_eq!(made.request.event, "ANSWERED");
    let payload = serde_json::to_value(&made.request.payload).unwrap();
    assert_eq!(payload["value"]["reply"], json!({ "event": "DONE", "payload": { "id": "k1" } }), "{payload}");
    let ServerProgress::Done(response) = server.start(&made.orbital, made.request).unwrap() else { panic!("the route runs in place") };
    assert_eq!(response.states.get("Caller").map(String::as_str), Some("answered"));
    assert!(server.wake(0).completions.is_empty(), "released once");
}

#[test]
fn an_embedded_reply_wait_runs_out_at_a_wake_named_by_the_kernel() {
    let now = Arc::new(AtomicU64::new(1_000));
    let read = Arc::clone(&now);
    let clock: DispatchClock = Arc::new(move || read.load(Ordering::SeqCst) as f64);
    let server = EmbeddedServer::with_clock(schema(), clock, orbital_core_runtime::config::HostScheduler::CallingThread).unwrap();
    let completion = deferred(&server);
    assert!(completed(&server, &completion).is_null());
    assert_eq!(server.next_wake_in_ms(0), Some(100));
    now.store(1_100, Ordering::SeqCst);
    let released = server.wake(0).completions;
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].request.event, "REFUSED");
    let payload = serde_json::to_value(&released[0].request.payload).unwrap();
    assert_eq!(payload["error"], json!("program/dispatch: no DONE for id k1 within 100 ms"), "{payload}");
    assert_eq!(server.next_wake_in_ms(0), None, "nothing left to wait for");
}
