// EXEC-IDENTITY-1, -3, -4 on the embedded server: `identity/sign-in` binds a sealed Verified to the session, `@user` is
// then the program's `[identity]` row of its subject, `identity/sign-out` returns the session to the anonymous viewer, and
// a session that never signed in is the anonymous viewer (no host or request supplies a viewer).
use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoAnswer, IoReply, IoRequest, PendingRequest};
use serde_json::json;

const FIXTURE: &str = include_str!("../../../../tests/fixtures/security/jws-verify.json");

fn fixture() -> serde_json::Value {
    from_json_str(FIXTURE).unwrap()
}

fn schema(persistence: &str) -> OrbitalSchema {
    let sign_in = |extra: serde_json::Value| {
        let mut effects = vec![
            json!(["let", [["v", ["jws/verify", "@payload.token", "@payload.keys", { "issuer": "https://issuer.test", "audience": "app-1" }]]],
            ["identity/sign-in", "@v", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]]),
        ];
        if let serde_json::Value::Array(more) = extra {
            effects.extend(more);
        }
        effects
    };
    let open = json!(true);
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Person", "identity": true, "persistence": persistence, "read_policy": open, "access_waivers": { "create_anyone": true }, "update_policy": open, "delete_policy": open,
                "fields": [{ "name": "id", "type": "string" }, { "name": "email", "type": "string" },
                    { "name": "role", "type": "string", "default": "member" }] },
            "traits": [
                { "name": "Gate", "linkedEntity": "Person",
                    "emits": [
                        { "event": "VERIFIED", "payloadSchema": [
                            { "name": "verified", "type": "Verified", "required": true },
                            { "name": "note", "type": "string", "required": false }] },
                        { "event": "PLAIN_DONE", "payloadSchema": [{ "name": "note", "type": "string", "required": false }] },
                        { "event": "ASK", "payloadSchema": [{ "name": "key", "type": "string", "required": true }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "SIGN_IN", "effects": sign_in(json!([])) },
                            { "from": "idle", "to": "idle", "event": "SIGN_IN_SLOW", "effects": sign_in(json!([["call-service", "svc", "work", {}]])) },
                            { "from": "idle", "to": "idle", "event": "SIGN_IN_FAKE", "effects": [
                                ["identity/sign-in", "@payload.fake", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]] },
                            { "from": "idle", "to": "idle", "event": "RELAY", "effects": [
                                ["let", [["v", ["jws/verify", "@payload.token", "@payload.keys", { "issuer": "https://issuer.test", "audience": "app-1" }]]],
                                    ["emit", "VERIFIED", { "verified": "@v", "note": "kept" }]]] },
                            { "from": "idle", "to": "idle", "event": "PLAIN", "effects": [["emit", "PLAIN_DONE", { "note": "plain" }]] },
                            { "from": "idle", "to": "idle", "event": "ASK_IT", "effects": [["emit", "ASK", { "key": "k" }]] },
                            { "from": "idle", "to": "idle", "event": "SIGN_OUT", "effects": [
                                ["identity/sign-out", { "emit": { "success": "OUT_OK" } }]] },
                            { "from": "idle", "to": "idle", "event": "EDIT_THEN_WAIT", "guard": ["=", "@user.role", "admin"], "effects": [
                                ["persist", "update", "Person", { "id": "@payload.id", "role": "@payload.role" }],
                                ["call-service", "svc", "work", {}],
                                ["set", "@entity.who", ["str/concat", "@user.id", "/", "@user.role"]]] },
                            { "from": "idle", "to": "idle", "event": "WHO", "effects": [
                                ["set", "@entity.who", ["str/concat", "@user.id", "/", "@user.role"]]] },
                            { "from": "idle", "to": "idle", "event": "READ", "effects": [
                                ["set", "@entity.who", "@user.id"], ["set", "@entity.role", "@user.role"], ["set", "@entity.email", "@user.email"]] }
                        ] } },
                { "name": "Worker", "linkedEntity": "Person",
                    "emits": [{ "event": "ASKED", "payloadSchema": [{ "name": "row", "type": "string", "required": true }] }],
                    "listens": [{ "event": "ASK", "triggers": "ASK", "source": { "kind": "trait", "trait": "Gate" },
                        "key": ["str/concat", "@user.id", "|", "@payload.key"] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "ASKED", { "row": "@entity.id" }]] }] } },
                { "name": "Sink", "linkedEntity": "Person",
                    "listens": [
                        { "event": "IN_OK", "triggers": "GOT_OK", "source": { "kind": "trait", "trait": "Gate" } },
                        { "event": "IN_FAIL", "triggers": "GOT_FAIL", "source": { "kind": "trait", "trait": "Gate" } },
                        { "event": "OUT_OK", "triggers": "GOT_OUT", "source": { "kind": "trait", "trait": "Gate" } },
                        { "event": "VERIFIED", "triggers": "RELAYED", "source": { "kind": "trait", "trait": "Gate" }, "payloadMapping": { "verified": "@payload.verified" } }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GOT_OK", "effects": [["set", "@entity.outcome", "@payload.subject"]] },
                            { "from": "idle", "to": "idle", "event": "GOT_FAIL", "effects": [["set", "@entity.outcome", "@payload.kind"]] },
                            { "from": "idle", "to": "idle", "event": "RELAYED", "effects": [
                                ["identity/sign-in", "@payload.verified", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]] },
                            { "from": "idle", "to": "idle", "event": "GOT_OUT", "effects": [["set", "@entity.outcome", "@payload.subject"]] }
                        ] } }
            ]
        }]
    }))
    .unwrap()
}

fn request(event: &str, client: &str, payload: serde_json::Value) -> EventRequest {
    EventRequest {
        event: event.to_string(),
        target_trait: Some("Gate".to_string()),
        client_id: Some(client.to_string()),
        payload: Some(from_json_value(&payload).unwrap()),
        ..Default::default()
    }
}

fn credential(token: &str) -> serde_json::Value {
    json!({ "token": fixture()["tokens"][token].clone(), "keys": fixture()["keys"].clone() })
}

fn answer(pending: Vec<PendingRequest>, store: &[serde_json::Value]) -> Vec<IoReply> {
    pending
        .into_iter()
        .map(|p| {
            let answer = match &p.request {
                IoRequest::ReadRow { id, .. } => IoAnswer::Row(Ok(store
                    .iter()
                    .find(|row| row["id"] == json!(id))
                    .map(|row| from_json_value(&row).unwrap())
                    .unwrap_or(Value::Null))),
                IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                other => panic!("an unexpected ask: {other:?}"),
            };
            IoReply { id: p.id, answer }
        })
        .collect()
}

/// Run `request` to its end, answering the host's reads from `store`.
fn finish(server: &EmbeddedServer, request: EventRequest, store: &[serde_json::Value]) -> EventResponse {
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => progress = server.resume(flight, answer(requests, store)).unwrap(),
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

fn frames(response: &EventResponse) -> serde_json::Value {
    let mut frames = std::collections::BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()
}

struct Rig {
    server: EmbeddedServer,
    store: Vec<serde_json::Value>,
    mounted: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl Rig {
    fn new(persistence: &str, rows: Vec<serde_json::Value>) -> Rig {
        let server = EmbeddedServer::new(schema(persistence), crate::support::SCHEDULER).unwrap();
        Rig { server, store: rows, mounted: Default::default() }
    }

    /// Run `request` to its end; a client's first request is preceded by the mount that sets its session up.
    fn finish(&self, request: EventRequest) -> EventResponse {
        if let Some(client) = request.client_id.as_deref() {
            if self.mounted.lock().unwrap().insert(client.to_string()) {
                crate::support::mount_session(&self.server, "Main", client);
            }
        }
        finish(&self.server, request, &self.store)
    }

    fn send(&self, request: EventRequest) -> serde_json::Value {
        frames(&self.finish(request))
    }

    fn run(&self, event: &str, client: &str, payload: serde_json::Value) -> serde_json::Value {
        self.send(request(event, client, payload))
    }

    fn outcome(&self, event: &str, client: &str, payload: serde_json::Value) -> serde_json::Value {
        self.run(event, client, payload)["Sink"]["outcome"].clone()
    }

    fn viewer(&self, client: &str) -> (serde_json::Value, serde_json::Value) {
        let read = self.run("READ", client, json!({}));
        (read["Gate"]["who"].clone(), read["Gate"]["role"].clone())
    }
}

fn person(id: &str, role: &str) -> serde_json::Value {
    json!({ "id": id, "role": role, "email": "row@example.com" })
}

#[test]
fn exec_identity_3_signing_in_binds_the_session_and_user_is_the_persistent_identity_row() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    assert_eq!(rig.outcome("SIGN_IN", "tab-a", credential("rs256_valid")), json!("user-1"));
    let read = rig.run("READ", "tab-a", json!({}));
    assert_eq!(read["Gate"]["who"], json!("user-1"));
    assert_eq!(read["Gate"]["role"], json!("admin"), "the row's own field");
    assert_eq!(read["Gate"]["email"], json!("row@example.com"));
}

#[test]
fn exec_identity_3_a_persistent_identity_with_no_row_answers_no_identity_and_binds_nothing() {
    let rig = Rig::new("persistent", vec![person("someone-else", "admin")]);
    assert_eq!(rig.outcome("SIGN_IN", "tab-a", credential("rs256_valid")), json!("no-identity"));
    assert_eq!(
        rig.viewer("tab-a").0,
        json!("anonymous"),
        "control: a session that bound nothing is the anonymous viewer"
    );
}

#[test]
fn exec_identity_3_a_runtime_identity_row_is_made_from_the_declared_claims() {
    let rig = Rig::new("runtime", vec![]);
    assert_eq!(rig.outcome("SIGN_IN", "tab-a", credential("rs256_valid")), json!("user-1"));
    let read = rig.run("READ", "tab-a", json!({}));
    assert_eq!(read["Gate"]["who"], json!("user-1"));
    assert_eq!(
        read["Gate"]["email"],
        json!("u@example.com"),
        "the declared field `email` takes the claim of that name"
    );
    assert_eq!(
        read["Gate"]["role"],
        json!("member"),
        "the declared default: no claim is named role (the token carries roles)"
    );
}

#[test]
fn exec_identity_3_a_value_that_is_not_a_sealed_verified_is_refused_as_unsealed() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    let fake = json!({ "fake": { "subject": "user-1", "issuer": "x", "audience": "y", "claims": [], "expiresAt": 1 } });
    assert_eq!(rig.outcome("SIGN_IN_FAKE", "tab-a", fake), json!("unsealed"));
    assert_eq!(rig.viewer("tab-a").0, json!("anonymous"));
    assert_eq!(
        rig.outcome("SIGN_IN", "tab-a", credential("rs256_valid")),
        json!("user-1"),
        "control: the sealed value signs in"
    );
}

#[test]
fn exec_identity_3_signing_out_returns_the_session_to_the_anonymous_viewer() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    rig.run("SIGN_IN", "tab-a", credential("rs256_valid"));
    assert_eq!(rig.viewer("tab-a").0, json!("user-1"));
    rig.run("SIGN_OUT", "tab-a", json!({}));
    assert_eq!(rig.viewer("tab-a"), (json!("anonymous"), json!("anonymous")));
    assert_eq!(
        rig.outcome("SIGN_OUT", "tab-b", json!({})),
        json!("anonymous"),
        "a session never signed in signs out as the anonymous viewer"
    );
    assert_eq!(rig.viewer("tab-b"), (json!("anonymous"), json!("anonymous")));
}

#[test]
fn exec_identity_1_two_sessions_hold_their_own_identity() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    rig.run("SIGN_IN", "tab-a", credential("rs256_valid"));
    assert_eq!(rig.viewer("tab-b").0, json!("anonymous"), "another session is not signed in");
    rig.run("SIGN_IN", "tab-b", credential("rs256_valid"));
    rig.run("SIGN_OUT", "tab-a", json!({}));
    assert_eq!(rig.viewer("tab-a").0, json!("anonymous"));
    assert_eq!(
        rig.viewer("tab-b").0,
        json!("user-1"),
        "signing one session out leaves the other signed in"
    );
}

#[test]
fn exec_identity_1_an_unbound_session_reads_the_anonymous_viewer_and_a_bound_one_its_own_identity() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    assert_eq!(rig.viewer("tab-a"), (json!("anonymous"), json!("anonymous")), "no sign-in, no host viewer: anonymous");
    rig.run("SIGN_IN", "tab-b", credential("rs256_valid"));
    assert_eq!(rig.viewer("tab-b"), (json!("user-1"), json!("admin")), "control: the signed-in session reads its identity row");
    assert_eq!(rig.viewer("tab-c").0, json!("anonymous"), "control: signing in one session leaves another anonymous");
}

/// Run `request` to its end against a store the host's row writes change, and keep the asks in order.
fn finish_writing(server: &EmbeddedServer, request: EventRequest, store: &mut [serde_json::Value]) -> EventResponse {
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(response) => return response,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| {
                        let answer = match &p.request {
                            IoRequest::ReadRow { id, .. } => IoAnswer::Row(Ok(store
                                .iter()
                                .find(|row| row["id"] == json!(id))
                                .map(|row| from_json_value(row).unwrap())
                                .unwrap_or(Value::Null))),
                            IoRequest::WriteRow { id, data, .. } => {
                                let data = orbital_core_base::json_value::value_to_json(data);
                                let row = store.iter_mut().find(|row| row["id"] == json!(id)).expect("the written row exists");
                                for (k, v) in data.as_object().expect("a row write is an object") {
                                    row[k] = v.clone();
                                }
                                IoAnswer::Row(Ok(from_json_value(row).unwrap()))
                            }
                            IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                            other => panic!("an unexpected ask: {other:?}"),
                        };
                        IoReply { id: p.id, answer }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

/// EXEC-IDENTITY-1 with a resumed step: a step that writes the `[identity]` entity, then waits on the host, replays as the
/// viewer it started as. `who` carries the viewer's id and role; the persisted row refreshes the frame's own fields.
#[test]
fn exec_identity_1_a_step_that_writes_another_identity_row_then_waits_replays_as_its_viewer() {
    let server = EmbeddedServer::new(schema("persistent"), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let mut store = vec![person("user-1", "admin"), person("user-2", "member")];
    frames(&finish_writing(&server, request("SIGN_IN", "tab-a", credential("rs256_valid")), &mut store));
    let edit = request("EDIT_THEN_WAIT", "tab-a", json!({ "id": "user-2", "role": "lead" }));
    let after = frames(&finish_writing(&server, edit, &mut store));
    assert_eq!(after["Gate"]["who"], json!("user-1/admin"), "the step finished as its viewer");
    assert_eq!(store[1]["role"], json!("lead"), "the other person's row was written");
}

#[test]
fn exec_identity_1_control_a_step_that_writes_its_own_identity_row_leaves_the_next_step_reading_the_new_row() {
    let server = EmbeddedServer::new(schema("persistent"), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let mut store = vec![person("user-1", "admin")];
    frames(&finish_writing(&server, request("SIGN_IN", "tab-a", credential("rs256_valid")), &mut store));
    let edit = request("EDIT_THEN_WAIT", "tab-a", json!({ "id": "user-1", "role": "lead" }));
    let during = frames(&finish_writing(&server, edit, &mut store));
    assert_eq!(during["Gate"]["who"], json!("user-1/admin"), "the step itself finished as the viewer it started as");
    let next = frames(&finish_writing(&server, request("WHO", "tab-a", json!({})), &mut store));
    assert_eq!(next["Gate"]["who"], json!("user-1/lead"), "the next step reads the written row");
}

/// EXEC-IDENTITY-1: a sign-in whose row read was in flight across a write of the identity entity keeps no row for the
/// session, so its next run reads the written one.
#[test]
fn exec_identity_1_a_sign_in_read_in_flight_across_a_demotion_is_not_kept_by_the_session() {
    let server = EmbeddedServer::new(schema("persistent"), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    crate::support::mount_session(&server, "Main", "tab-b");
    let mut store = vec![person("user-1", "admin")];
    frames(&finish_writing(&server, request("SIGN_IN", "tab-b", credential("rs256_valid")), &mut store));
    let before = store.clone();
    let ServerProgress::Await { flight, requests } = server.start("Main", request("SIGN_IN", "tab-a", credential("rs256_valid"))).unwrap() else {
        panic!("the sign-in asks for its row");
    };
    assert!(matches!(requests.as_slice(), [PendingRequest { request: IoRequest::ReadRow { .. }, .. }]), "{requests:?}");
    let edit = request("EDIT_THEN_WAIT", "tab-b", json!({ "id": "user-1", "role": "member" }));
    frames(&finish_writing(&server, edit, &mut store));
    assert_eq!(store[0]["role"], json!("member"), "control: the demotion was written");

    let mut progress = server.resume(flight, answer(requests, &before)).unwrap();
    loop {
        match progress {
            ServerProgress::Done(_) => break,
            ServerProgress::Await { flight, requests } => progress = server.resume(flight, answer(requests, &store)).unwrap(),
            ServerProgress::Queued { ticket } => panic!("the sign-in was queued (ticket {ticket})"),
        }
    }
    let next = frames(&finish_writing(&server, request("WHO", "tab-a", json!({})), &mut store));
    assert_eq!(next["Gate"]["who"], json!("user-1/member"), "the next run reads the written row");
}

#[test]
fn exec_identity_1_control_a_sign_in_with_no_write_in_between_is_kept_by_the_session() {
    let server = EmbeddedServer::new(schema("persistent"), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let mut store = vec![person("user-1", "admin")];
    frames(&finish_writing(&server, request("SIGN_IN", "tab-a", credential("rs256_valid")), &mut store));
    store[0]["role"] = json!("member");
    let next = frames(&finish_writing(&server, request("WHO", "tab-a", json!({})), &mut store));
    assert_eq!(next["Gate"]["who"], json!("user-1/admin"), "the held row answers");
}

#[test]
fn exec_identity_3_a_replayed_step_binds_the_same_identity_as_a_straight_one() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    let replayed = rig.run("SIGN_IN_SLOW", "tab-a", credential("rs256_valid"));
    let straight = rig.run("SIGN_IN", "tab-b", credential("rs256_valid"));
    assert_eq!(replayed["Sink"]["outcome"], straight["Sink"]["outcome"]);
    let (a, b) = (rig.viewer("tab-a"), rig.viewer("tab-b"));
    assert_eq!(a, b);
    assert_eq!(a.0, json!("user-1"));
}

#[test]
fn exec_identity_4_a_client_kernel_never_binds_an_identity_it_hands_the_sign_in_to_the_server() {
    let client = crate::support::TestKernel::client().register(schema("persistent"));
    let payload: Value = from_json_value(&credential("rs256_valid")).unwrap();
    let dispatch = client
        .program_turn().dispatch_with_server_leg("Main", "Gate", None, "SIGN_IN", payload, Some("c1"))
        .unwrap();
    assert_eq!(
        dispatch.server_legs.len(),
        1,
        "the sign-in is the server's: {:?}",
        dispatch.server_legs
    );
    assert_eq!(dispatch.server_legs[0].event, "SIGN_IN");
    assert_eq!(client.program_turn().session_identity(), None, "the client kernel holds no identity of its own");
    let read = client
        .program_turn().dispatch_with_server_leg("Main", "Gate", None, "READ", Value::Null, Some("c1"))
        .unwrap();
    assert_eq!(
        read.server_legs.iter().map(|leg| leg.event.as_str()).collect::<Vec<_>>(),
        ["READ"],
        "control: the browser steps no server trait, so a step with no identity effect is the host's too, which alone knows the viewer"
    );
    assert_eq!(client.program_turn().session_identity(), None, "control: reading the viewer binds nothing on the client");
}

#[test]
fn exec_identity_1_a_freed_session_forgets_its_identity() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    let stream = rig.server.open_session_stream("tab-a");
    rig.run("SIGN_IN", "tab-a", credential("rs256_valid"));
    assert_eq!(rig.viewer("tab-a").0, json!("user-1"));
    assert!(rig.server.close_session_stream(stream));
    assert!(rig.server.kernel().session_ended("tab-a"), "the quiet session was freed");
    crate::support::mount_session(&rig.server, "Main", "tab-a");
    assert_eq!(rig.viewer("tab-a").0, json!("anonymous"), "the revived session starts unbound");
}

#[test]
fn exec_identity_3_an_internal_emit_carries_a_verified_to_a_listener_that_signs_in_with_it() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    rig.run("RELAY", "tab-a", credential("rs256_valid"));
    assert_eq!(rig.viewer("tab-a"), (json!("user-1"), json!("admin")));
}

fn emitted(response: &EventResponse, event: &str) -> serde_json::Value {
    let found = response.emitted_events.iter().find(|emitted| emitted.event == event);
    serde_json::to_value(found.unwrap_or_else(|| panic!("{event} is emitted: {:?}", response.emitted_events))).unwrap()["payload"].clone()
}

#[test]
fn exec_identity_2_a_verified_payload_field_reaches_a_host_as_a_sealed_stub_and_the_other_fields_stay() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    let response = rig.finish(request("RELAY", "tab-a", credential("rs256_valid")));
    let payload = emitted(&response, "VERIFIED");
    assert_eq!(payload["verified"], json!({ "sealed": "Verified" }), "no subject, no claims: {payload}");
    assert_eq!(payload["note"], json!("kept"), "control: another field of the same payload is intact");
    assert_eq!(rig.viewer("tab-a"), (json!("user-1"), json!("admin")), "control: the listener inside the kernel still signed in with the real value");
    let plain = rig.finish(request("PLAIN", "tab-b", json!({})));
    assert_eq!(emitted(&plain, "PLAIN_DONE"), json!({ "note": "plain" }), "control: an emit declaring no sealed field is untouched");
}

fn self_cascade_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Person", "identity": true, "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "email", "type": "string" },
                    { "name": "role", "type": "string", "default": "member" }] },
            "traits": [{ "name": "Gate", "linkedEntity": "Person",
                "emits": [
                    { "event": "TOKEN_VERIFIED", "payloadSchema": [{ "name": "verified", "type": "Verified", "required": true }] },
                    { "event": "CHECKED", "payloadSchema": [{ "name": "subject", "type": "string", "required": true }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "CHECK", "effects": [
                            ["let", [["v", ["jws/verify", "@payload.token", "@payload.keys", { "issuer": "https://issuer.test", "audience": "app-1" }]]],
                                ["emit", "TOKEN_VERIFIED", { "verified": "@v" }]]] },
                        { "from": "idle", "to": "idle", "event": "TOKEN_VERIFIED", "effects": [
                            ["emit", "CHECKED", { "subject": "@payload.verified.subject" }]] }
                    ] } }]
        }]
    }))
    .unwrap()
}

#[test]
fn exec_queue_2_a_trait_own_emit_carrying_a_verified_reaches_its_own_arm_with_the_sealed_value() {
    let server = EmbeddedServer::new(self_cascade_schema(), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let response = finish(&server, request("CHECK", "tab-a", credential("rs256_valid")), &[]);
    assert_eq!(emitted(&response, "CHECKED"), json!({ "subject": "user-1" }), "the arm read the real subject, not a redacted stub");
    assert_eq!(emitted(&response, "TOKEN_VERIFIED")["verified"], json!({ "sealed": "Verified" }), "control: a host still sees only the stub");
}

#[test]
fn exec_identity_2_the_dispatch_stream_redacts_a_verified_field_too() {
    let rig = Rig::new("persistent", vec![person("user-1", "admin")]);
    rig.finish(request("RELAY", "tab-a", credential("rs256_valid")));
    let stream = rig.server.dispatch_stream_json().unwrap();
    assert!(stream.contains("\"sealed\":\"Verified\""), "{stream}");
    assert!(!stream.contains("issuer.test") && !stream.contains("expiresAt"), "no claim of the credential is in the stream: {stream}");
}

#[test]
fn exec_identity_1_a_runtime_identity_row_belongs_to_its_session_and_is_freed_with_it() {
    let rig = Rig::new("runtime", vec![]);
    let stream_a = rig.server.open_session_stream("tab-a");
    rig.run("SIGN_IN", "tab-a", credential("rs256_valid"));
    rig.run("SIGN_IN", "tab-b", credential("rs256_valid"));
    assert_eq!(rig.server.kernel().entity_source().list("Person").unwrap().len(), 0, "no kernel-wide row keyed by the subject");
    assert_eq!(rig.viewer("tab-a").0, json!("user-1"));
    assert!(rig.server.close_session_stream(stream_a));
    assert!(rig.server.kernel().session_ended("tab-a"));
    crate::support::mount_session(&rig.server, "Main", "tab-a");
    assert_eq!(rig.viewer("tab-a").0, json!("anonymous"), "the freed session's identity row is gone");
    assert_eq!(rig.viewer("tab-b").0, json!("user-1"), "control: another session of the same subject keeps its own row");
}

// EXEC-STORE-4 + EXEC-IDENTITY-1: a persistent identity bound to a `.lolo` store driver. Every step reads `@user`, and
// that read is a store ask; the driver answering it steps in the program session, so it never asks for the identity
// it is reading (a viewer-session driver re-asked for it without end: the launchpad's stack overflow on std-kflow
// sign-in, 2026-11-10).
fn store_bound_identity_schema(driver_page: Option<&str>) -> OrbitalSchema {
    let mut schema = serde_json::to_value(schema("persistent")).unwrap();
    schema["orbitals"][0]["entity"]["store"] = json!("Rows");
    let row = json!({ "id": "@payload.id", "role": "admin", "email": "row@example.com" });
    let mut rows = json!({ "name": "Rows",
        "entity": { "name": "RowsRun", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
        "traits": [{ "name": "RowsDriver", "linkedEntity": "RowsRun",
            "stateMachine": { "states": [{ "name": "ready", "isInitial": true }, { "name": "busy" }],
                "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "RD_NEXT", "name": "RD_NEXT" }],
                "transitions": [
                    { "from": "ready", "to": "busy", "event": "ROW_READ", "effects": [["emit", "RD_NEXT", { "key": "@payload.key", "id": "@payload.id" }]] },
                    { "from": "busy", "to": "ready", "event": "RD_NEXT", "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": row }]] }
                ] } }] });
    if let Some(protocol) = driver_page {
        rows["pages"] = json!([{ "name": "Bg", "path": "", "protocol": protocol, "traits": [{ "ref": "RowsDriver" }] }]);
    }
    schema["orbitals"].as_array_mut().unwrap().push(rows);
    from_json_value(&schema).unwrap()
}

fn signed_in_read(driver_page: Option<&str>) -> serde_json::Value {
    let server = EmbeddedServer::new(store_bound_identity_schema(driver_page), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    let outcome = frames(&finish(&server, request("SIGN_IN", "tab-a", credential("rs256_valid")), &[]))["Sink"]["outcome"].clone();
    assert_eq!(outcome, json!("user-1"), "the driver answered the sign-in's identity read");
    frames(&finish(&server, request("READ", "tab-a", json!({})), &[]))
}

#[test]
fn a_store_bound_identity_is_read_by_a_driver_that_never_asks_for_it_again() {
    let read = signed_in_read(None);
    assert_eq!(read["Gate"]["who"], json!("user-1"), "{read}");
    assert_eq!(read["Gate"]["role"], json!("admin"), "{read}");
}

#[test]
fn control_a_boot_mounted_driver_answers_the_same_identity_read() {
    let read = signed_in_read(Some("boot"));
    assert_eq!(read["Gate"]["who"], json!("user-1"), "{read}");
}

// A request naming no session is a visit of its own: the identity it signs in is read by the store driver with no
// viewer (the launchpad crash of 07:27) and is gone for the next one.
#[test]
fn a_request_naming_no_session_binds_a_store_identity_for_its_own_visit_alone() {
    let server = EmbeddedServer::new(store_bound_identity_schema(None), crate::support::SCHEDULER).unwrap();
    let unnamed = |event: &str, payload: serde_json::Value| EventRequest { client_id: None, ..request(event, "unused", payload) };
    let outcome = frames(&finish(&server, unnamed("SIGN_IN", credential("rs256_valid")), &[]))["Sink"]["outcome"].clone();
    assert_eq!(outcome, json!("user-1"), "the driver answered the sign-in's identity read");
    let read = frames(&finish(&server, unnamed("READ", json!({})), &[]));
    assert_eq!(read["Gate"]["who"], json!("anonymous"), "{read}");
    let named = signed_in_read(None);
    assert_eq!(named["Gate"]["who"], json!("user-1"), "control: a named session keeps its sign-in: {named}");
}

// EXEC-IDENTITY-1: a persistent identity's row is read once and held in the session's binding, read again only after
// the kernel writes that identity entity (owner ruling 2026-11-10: a store-bound row read per step flooded the store).
// A tick in the program session steps that process: it reads the identity the process signed in itself, else the
// anonymous viewer, and is the program's either way.
fn held_identity_schema() -> OrbitalSchema {
    let mut schema = serde_json::to_value(schema("persistent")).unwrap();
    let gate = &mut schema["orbitals"][0]["traits"][0];
    gate["stateMachine"]["transitions"].as_array_mut().unwrap().push(json!(
        { "from": "idle", "to": "idle", "event": "PROMOTE", "effects": [["persist", "update", "Person", "@user.id", { "role": "owner" }]] }));
    schema["orbitals"].as_array_mut().unwrap().push(json!({ "name": "Probes",
        "entity": { "name": "Seen", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "who", "type": "string" }, { "name": "role", "type": "string" }] },
        "traits": [{ "name": "Probe", "linkedEntity": "Seen",
            "ticks": [{ "name": "beat", "interval": 1000, "effects": [["set", "@entity.who", "@user.id"],
                ["set", "@entity.role", ["if", ["=", "@user.program", true], "program", "viewer"]]] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [
                    { "from": "idle", "to": "idle", "event": "LOOK", "effects": [["set", "@entity.who", "@user.id"], ["set", "@entity.role", "@user.role"]] },
                    { "from": "idle", "to": "idle", "event": "LOOK_THEN_FETCH", "effects": [["set", "@entity.who", "@user.id"], ["fetch", "Person", { "id": "user-2" }]] }] } }] }));
    from_json_value(&schema).unwrap()
}

struct Counted {
    kernel: std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel>,
    rows: std::sync::Arc<orbital_core_runtime::entity_source::InMemoryEntityCache>,
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    _sink: std::sync::Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>,
}

impl Counted {
    fn new() -> Counted {
        Counted::of(held_identity_schema())
    }

    fn of(schema: OrbitalSchema) -> Counted {
        use orbital_core_runtime::entity_source::EntitySource;
        let kernel = orbital_core_runtime::kernel::RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new()) as std::sync::Arc<dyn EntitySource>,
            crate::support::threads_config(),
        );
        kernel.register_schema(schema).unwrap();
        let rows = std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new());
        rows.create("Person", &from_json_value(&person("user-1", "admin")).unwrap()).unwrap();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = crate::support::hosted(&kernel, {
            let rows = std::sync::Arc::clone(&rows);
            let reads = std::sync::Arc::clone(&reads);
            std::sync::Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| {
                if matches!(request, IoRequest::ReadRow { entity_type, .. } if entity_type == "Person") {
                    reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                orbital_core_runtime::resumable::BlockingHost { source: &*rows, service: None, substrate: None }.answer(request)
            }))
        });
        Counted { kernel, rows, reads, _sink: sink }
    }

    fn run(&self, session: Option<&str>, event: &str, payload: serde_json::Value) {
        let target = if event.starts_with("LOOK") { "Probe" } else { "Gate" };
        crate::support::door::run(&self.kernel.host_turn(session), target, None, event, from_json_value(&payload).unwrap()).unwrap();
    }

    fn tick(&self, session: Option<&str>) {
        let progress = self.kernel.host_turn(session).start_dispatch_tick("Probe", None, "beat").unwrap();
        orbital_core_runtime::resumable::drive_blocking(&self.kernel, progress, &|request| {
            orbital_core_runtime::resumable::BlockingHost { source: &*self.rows, service: None, substrate: None }.answer(request)
        })
        .unwrap();
    }

    fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn gate(&self, session: Option<&str>) -> serde_json::Value {
        serde_json::to_value(&self.kernel.host_turn(session).snapshot_trait("Probe", None).entity).unwrap()
    }
}

#[test]
fn a_persistent_identity_row_is_held_after_sign_in_and_not_read_again_per_step() {
    let held = Counted::new();
    held.run(Some("tab-a"), "SIGN_IN", credential("rs256_valid"));
    let after_sign_in = held.reads();
    for _ in 0..3 {
        held.run(Some("tab-a"), "LOOK", json!({}));
    }
    assert_eq!(held.reads(), after_sign_in, "three steps read the held row, not the store");
    assert_eq!(held.gate(Some("tab-a"))["role"], json!("admin"));
}

#[test]
fn control_a_write_to_the_identity_entity_reads_the_row_again() {
    let held = Counted::new();
    held.run(Some("tab-a"), "SIGN_IN", credential("rs256_valid"));
    held.run(Some("tab-a"), "PROMOTE", json!({}));
    let after_write = held.reads();
    held.run(Some("tab-a"), "LOOK", json!({}));
    assert_eq!(held.gate(Some("tab-a"))["role"], json!("owner"), "the step reads the written row");
    assert!(held.reads() > after_write, "the held row was dropped by the write and read once more");
}

// A step that reads a dropped identity row and then waits on the host again replays as it ran: the row it read is
// held only once the step commits.
#[test]
fn a_step_that_reads_a_dropped_identity_row_and_waits_on_the_host_again_replays_as_it_ran() {
    use orbital_core_runtime::entity_source::EntitySource;
    let held = Counted::new();
    held.rows.create("Person", &from_json_value(&person("user-2", "member")).unwrap()).unwrap();
    held.run(Some("tab-a"), "SIGN_IN", credential("rs256_valid"));
    held.run(Some("tab-a"), "PROMOTE", json!({}));
    held.run(Some("tab-a"), "LOOK_THEN_FETCH", json!({}));
    assert_eq!(held.gate(Some("tab-a"))["who"], json!("user-1"));
}

#[test]
fn control_the_row_a_committed_step_read_is_held_for_the_next_steps() {
    use orbital_core_runtime::entity_source::EntitySource;
    let held = Counted::new();
    held.rows.create("Person", &from_json_value(&person("user-2", "member")).unwrap()).unwrap();
    held.run(Some("tab-a"), "SIGN_IN", credential("rs256_valid"));
    held.run(Some("tab-a"), "PROMOTE", json!({}));
    held.run(Some("tab-a"), "LOOK_THEN_FETCH", json!({}));
    let after = held.reads();
    held.run(Some("tab-a"), "LOOK", json!({}));
    held.run(Some("tab-a"), "LOOK", json!({}));
    assert_eq!(held.reads(), after, "the committed step's read is held");
    assert_eq!(held.gate(Some("tab-a"))["role"], json!("owner"));
}

#[test]
fn a_program_session_tick_reads_the_identity_the_program_session_signed_in() {
    let held = Counted::new();
    held.run(None, "SIGN_IN", credential("rs256_valid"));
    held.tick(None);
    assert_eq!(held.gate(None)["who"], json!("user-1"), "the process's own sign-in is its identity");
    assert_eq!(held.gate(None)["role"], json!("program"));
}

#[test]
fn control_a_program_session_that_never_signed_in_ticks_as_the_anonymous_program() {
    let held = Counted::new();
    held.run(Some("tab-a"), "SIGN_IN", credential("rs256_valid"));
    held.tick(None);
    assert_eq!(held.gate(None)["who"], json!("anonymous"), "another session's sign-in is not this process's");
    assert_eq!(held.gate(None)["role"], json!("program"));
}

/// `Probe` answers who `@user.program` says is stepping, from a guard (`LOOK`) and from a tick.
fn program_fact_schema(step_owner: Option<&str>) -> OrbitalSchema {
    let mut schema = serde_json::to_value(held_identity_schema()).unwrap();
    let probe = &mut schema["orbitals"][1]["traits"][0];
    if let Some(owner) = step_owner {
        probe["config"] = json!({ "stepOwner": { "type": "string", "default": owner, "values": ["viewer", "program", "row"] } });
    }
    let is_program = json!(["=", "@user.program", true]);
    probe["ticks"] = json!([{ "name": "beat", "interval": 1000,
        "effects": [["set", "@entity.who", ["if", is_program, "program", "viewer"]]] }]);
    probe["stateMachine"]["transitions"] = json!([
        { "from": "idle", "to": "idle", "event": "LOOK", "guard": is_program, "effects": [["set", "@entity.who", "program"]] },
        { "from": "idle", "to": "idle", "event": "LOOK", "guard": ["not", is_program], "effects": [["set", "@entity.who", "viewer"]] }]);
    from_json_value(&schema).unwrap()
}

#[test]
fn r3_a_step_owner_program_guard_reads_user_program() {
    // `stepOwner: program` also places the trait: one program process, whichever session the delivery came from.
    for (owner, stepped, expected) in [(Some("program"), None, "program"), (None, Some("tab-a"), "viewer")] {
        let held = Counted::of(program_fact_schema(owner));
        held.run(Some("tab-a"), "LOOK", json!({}));
        assert_eq!(held.gate(stepped)["who"], json!(expected), "stepOwner {owner:?}");
        if stepped.is_none() {
            assert_eq!(held.gate(Some("tab-a")), held.gate(None), "control: one instance, whichever session asks for it");
        }
    }
}

#[test]
fn r3_a_step_owner_program_tick_is_the_program() {
    for (owner, expected) in [(Some("program"), "program"), (None, "viewer")] {
        let held = Counted::of(program_fact_schema(owner));
        held.tick(Some("tab-a"));
        assert_eq!(held.gate(Some("tab-a"))["who"], json!(expected), "stepOwner {owner:?}");
    }
}

/// A viewer's `ASK` is delivered to the boot-only `Claimer`, which records who `@user.program` says is stepping.
fn delivered_claim_schema(step_owner: Option<&str>) -> OrbitalSchema {
    let is_program = json!(["=", "@user.program", true]);
    let mut claimer = json!({ "name": "Claimer", "linkedEntity": "Job",
        "listens": [{ "event": "CLAIM", "triggers": "CLAIMED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Viewer" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "CLAIMED", "effects": [["set", "@entity.who", ["if", is_program, "program", "viewer"]]] }] } });
    if let Some(owner) = step_owner {
        claimer["config"] = json!({ "stepOwner": { "type": "string", "default": owner, "values": ["viewer", "program", "row"] } });
    }
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Seen", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Viewer", "linkedEntity": "Seen",
                "emits": [{ "event": "CLAIM", "scope": "external" }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "CLAIM", {}]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Jobs",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "who", "type": "string" }] },
            "traits": [claimer],
            "pages": [{ "name": "Bg", "path": "", "protocol": "boot", "traits": [{ "ref": "Claimer" }] }]
        }]
    }))
    .unwrap()
}

fn claimed_as(step_owner: Option<&str>) -> serde_json::Value {
    let kernel = orbital_core_runtime::kernel::RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new()),
        crate::support::config(),
    );
    kernel.register_schema(delivered_claim_schema(step_owner)).unwrap();
    crate::support::door::run(&kernel.host_turn(Some("tab-1")), "Viewer", None, "ASK", Value::Null).unwrap();
    serde_json::to_value(&kernel.host_turn(None).snapshot_trait("Claimer", None).entity).unwrap()["who"].clone()
}

#[test]
fn r3_a_viewers_delivery_into_a_boot_trait_is_not_a_program_step() {
    assert_eq!(claimed_as(None), json!("viewer"));
}

#[test]
fn control_r3_a_step_owner_program_trait_is_the_program() {
    assert_eq!(claimed_as(Some("program")), json!("program"));
}

#[test]
fn control_a_program_session_event_reads_the_signed_in_identity() {
    let held = Counted::new();
    held.run(None, "SIGN_IN", credential("rs256_valid"));
    held.run(None, "LOOK", json!({}));
    assert_eq!(held.gate(None)["who"], json!("user-1"));
}

// EXEC-IDENTITY-3: `identity/sign-in verified session` and `identity/sign-out session` name the client session they bind; only a
// program-session step may name one. Without a session they bind the session the step runs in.
fn boot_signer_schema() -> OrbitalSchema {
    let routes = || json!({ "emit": { "success": "IN_OK", "failure": "IN_FAIL" } });
    let verify = json!(["jws/verify", "@payload.token", [], { "issuer": "unsigned-issuer@example.com", "audience": "test", "allowUnsigned": true }]);
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Seen", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "who", "type": "string" }, { "name": "kind", "type": "string" }] },
            "traits": [{
                "name": "Viewer", "linkedEntity": "Seen",
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "ASK", "effects": [["emit", "SIGN", { "token": "@payload.token", "session": "@payload.session" }]] },
                    { "from": "idle", "to": "idle", "event": "OUT", "effects": [["emit", "SIGN_OUT", { "session": "@payload.session" }]] },
                    { "from": "idle", "to": "idle", "event": "SELF", "effects": [["let", [["v", verify.clone()]], ["identity/sign-in", "@v", "@payload.session", routes()]]] },
                    { "from": "idle", "to": "idle", "event": "IN_FAIL", "effects": [["set", "@entity.kind", "@payload.kind"]] },
                    { "from": "idle", "to": "idle", "event": "WHO", "effects": [["set", "@entity.who", "@user.id"]] }] },
                "emits": [{ "event": "SIGN", "scope": "external" }, { "event": "SIGN_OUT", "scope": "external" }]
            }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Viewer" }] }]
        }, {
            "name": "Auth",
            "osGrants": { "proc": [{ "target": "mailbox", "kinds": ["post"] }] },
            "entity": { "name": "Person", "identity": true, "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string" }, { "name": "failedFor", "type": "string" }] },
            "traits": [{
                "name": "Signer", "linkedEntity": "Person",
                "listens": [
                    { "event": "SIGN", "triggers": "SIGN_ASKED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Viewer" } },
                    { "event": "SIGN_OUT", "triggers": "OUT_ASKED", "source": { "kind": "orbital", "orbital": "Ui", "trait": "Viewer" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SIGN_ASKED", "guard": ["!=", "@payload.session", ""],
                      "effects": [["let", [["v", verify.clone()]], ["identity/sign-in", "@v", "@payload.session", routes()]]] },
                    { "from": "idle", "to": "idle", "event": "SIGN_ASKED", "guard": ["=", "@payload.session", ""],
                      "effects": [["let", [["v", verify]], ["identity/sign-in", "@v", routes()]]] },
                    { "from": "idle", "to": "idle", "event": "OUT_ASKED", "effects": [["identity/sign-out", "@payload.session", routes()]] },
                    { "from": "idle", "to": "idle", "event": "IN_FAIL", "effects": [["set", "@entity.kind", "@payload.kind"], ["set", "@entity.failedFor", "@payload.session"]] }] }
            }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Signer" }] }]
        }]
    }))
    .unwrap()
}

fn boot_signer() -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    let kernel = orbital_core_runtime::kernel::RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new()),
        crate::support::config(),
    );
    kernel.register_schema(boot_signer_schema()).unwrap();
    kernel
}

fn ask_in(kernel: &orbital_core_runtime::kernel::RuntimeKernel, from: &str, event: &str, session: &str) {
    let turn = kernel.host_turn(Some(from));
    let payload: Value = from_json_value(&json!({ "token": crate::support::identity::token("ada", json!({})), "session": session })).unwrap();
    crate::support::door::run(&turn, "Viewer", None, event, payload).unwrap();
}

fn who(kernel: &orbital_core_runtime::kernel::RuntimeKernel, session: Option<&str>) -> serde_json::Value {
    let turn = kernel.host_turn(session);
    crate::support::door::run(&turn, "Viewer", None, "WHO", Value::Null).unwrap();
    serde_json::to_value(&turn.snapshot_trait("Viewer", None).entity).unwrap()["who"].clone()
}

fn refusal(kernel: &orbital_core_runtime::kernel::RuntimeKernel, trait_name: &str, session: Option<&str>) -> serde_json::Value {
    let turn = kernel.host_turn(session);
    serde_json::to_value(&turn.snapshot_trait(trait_name, None).entity).unwrap()["kind"].clone()
}

#[test]
fn exec_identity_3_a_program_session_step_naming_a_session_binds_that_session() {
    let kernel = boot_signer();
    ask_in(&kernel, "tab-1", "ASK", "tab-1");
    assert_eq!(who(&kernel, Some("tab-1")), json!("ada"), "the named session is signed in");
    assert_eq!(who(&kernel, Some("tab-2")), json!("anonymous"), "control: another session is not");
    assert_eq!(who(&kernel, None), json!("anonymous"), "control: the program session is not");
}

#[test]
fn exec_identity_3_a_program_session_step_may_bind_a_session_other_than_the_one_that_asked() {
    let kernel = boot_signer();
    ask_in(&kernel, "tab-1", "ASK", "tab-2");
    assert_eq!(who(&kernel, Some("tab-2")), json!("ada"));
    assert_eq!(who(&kernel, Some("tab-1")), json!("anonymous"));
}

#[test]
fn control_a_sign_in_naming_no_session_binds_the_session_the_step_runs_in_never_the_asker() {
    let kernel = boot_signer();
    ask_in(&kernel, "tab-1", "ASK", "");
    assert_eq!(who(&kernel, Some("tab-1")), json!("anonymous"), "nothing implicit: the asker is not bound");
    assert_eq!(who(&kernel, None), json!("ada"), "the program session the step ran in is");
}

#[test]
fn exec_identity_3_a_viewers_own_step_naming_a_session_is_refused() {
    let kernel = boot_signer();
    ask_in(&kernel, "tab-1", "SELF", "tab-2");
    assert_eq!(refusal(&kernel, "Viewer", Some("tab-1")), json!("denied"));
    assert_eq!(who(&kernel, Some("tab-2")), json!("anonymous"));
    assert_eq!(who(&kernel, Some("tab-1")), json!("anonymous"));
}

#[test]
fn exec_identity_3_a_sign_in_naming_an_ended_session_binds_the_session_its_reviving_mount_runs_in() {
    let kernel = boot_signer();
    ask_in(&kernel, "tab-2", "ASK", "tab-2");
    kernel.free_session("tab-2");
    ask_in(&kernel, "tab-1", "ASK", "tab-2");
    assert_eq!(refusal(&kernel, "Signer", None), serde_json::Value::Null, "nothing is refused");
    assert!(kernel.session_ended("tab-2"), "a sign-in revives nothing: the session stays ended until a mount");
    kernel.revive_session("tab-2");
    assert_eq!(who(&kernel, Some("tab-2")), json!("ada"), "the revived session runs as the credential that request carried");
}

#[test]
fn edge_a_sign_out_naming_an_ended_session_leaves_its_revival_anonymous() {
    let kernel = boot_signer();
    ask_in(&kernel, "tab-2", "ASK", "tab-2");
    kernel.free_session("tab-2");
    ask_in(&kernel, "tab-1", "OUT", "tab-2");
    assert!(kernel.session_ended("tab-2"));
    kernel.revive_session("tab-2");
    assert_eq!(who(&kernel, Some("tab-2")), json!("anonymous"));
}

#[test]
fn exec_identity_3_a_sign_out_naming_a_session_signs_that_session_out() {
    let kernel = boot_signer();
    ask_in(&kernel, "tab-1", "ASK", "tab-1");
    ask_in(&kernel, "tab-3", "ASK", "tab-3");
    ask_in(&kernel, "tab-3", "OUT", "tab-1");
    assert_eq!(who(&kernel, Some("tab-1")), json!("anonymous"));
    assert_eq!(who(&kernel, Some("tab-3")), json!("ada"), "control: the session that asked stays signed in");
}

// EXEC-IDENTITY-4 on the wasm path: an embedded client paints before the server's first identity frame; folding the
// response that carries it repaints the renders that read `@user` (owner ruling 2026-11-16, G-CROSS-639).
fn header_schema() -> OrbitalSchema {
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Chrome", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Header", "linkedEntity": "Chrome", "dispatch": "client",
                "config": { "viewer": { "type": "string", "default": ["default", "@user.name", ""] } },
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "INIT",
                      "effects": [["render-ui", "main", { "type": "typography", "content": "@config.viewer" }]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Header" }] }]
        }, {
            "name": "People",
            "entity": { "name": "Person", "identity": true, "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }, { "name": "name", "type": "string" }] },
            "traits": []
        }]
    }))
    .unwrap()
}

#[test]
fn exec_identity_4_folding_the_first_identity_frame_repaints_what_read_the_anonymous_viewer() {
    let client = orbital_core_runtime::embed::EmbeddedKernel::new(header_schema(), "tab", crate::support::SCHEDULER).unwrap();
    client.dispatch("Header", None, "INIT", Value::Null).unwrap();
    let identity: orbital_core_runtime::effects::frame_delta::FrameIdentity =
        from_json_value(&json!({ "user": { "id": "u1", "name": "Ada" } })).unwrap();
    let reply = EventResponse {
        success: true,
        frames: Some(orbital_core_runtime::effects::frame_delta::FrameDelta {
            session: Some("tab".into()), epoch: None, from: 0, to: 1, ops: vec![], identity: Some(identity), theme: None, locale: None,
        }),
        ..Default::default()
    };
    let applied = client.apply_server_response(&reply, &std::collections::HashSet::new()).unwrap();
    let painted = serde_json::to_value(&applied.response.client_effects_by_trait).unwrap().to_string();
    assert!(painted.contains("Ada") && painted.contains("Header"), "{painted}");
}

fn identity_frame(user: serde_json::Value) -> orbital_core_runtime::effects::frame_delta::FrameIdentity {
    from_json_value(&json!({ "user": user })).unwrap()
}

fn reply_with_identity(identity: orbital_core_runtime::effects::frame_delta::FrameIdentity, to: u64) -> EventResponse {
    EventResponse {
        success: true,
        frames: Some(orbital_core_runtime::effects::frame_delta::FrameDelta {
            session: Some("tab".into()), epoch: None, from: to - 1, to, ops: vec![], identity: Some(identity), theme: None, locale: None,
        }),
        ..Default::default()
    }
}

#[test]
fn exec_identity_4_a_cached_identity_paints_the_first_render_and_the_first_server_frame_replaces_it() {
    let client = orbital_core_runtime::embed::EmbeddedKernel::new(header_schema(), "tab", crate::support::SCHEDULER).unwrap();
    assert!(client.seed_cached_identity(&identity_frame(json!({ "id": "u1", "name": "Ada" }))), "a pending client takes the cached identity");
    let first = client.dispatch("Header", None, "INIT", Value::Null).unwrap();
    let painted = serde_json::to_value(&first.response.client_effects_by_trait).unwrap().to_string();
    assert!(painted.contains("Ada"), "the first render reads the cached viewer: {painted}");
    let anonymous: orbital_core_runtime::effects::frame_delta::FrameIdentity = from_json_value(&json!({})).unwrap();
    let applied = client.apply_server_response(&reply_with_identity(anonymous, 1), &std::collections::HashSet::new()).unwrap();
    let repainted = serde_json::to_value(&applied.response.client_effects_by_trait).unwrap().to_string();
    assert!(repainted.contains("Header") && !repainted.contains("Ada"), "the server's identity replaces the cached one: {repainted}");
    assert_eq!(client.session_identity_frame().map(|f| f.user.is_none()), Some(true));
}

#[test]
fn control_a_cached_identity_never_replaces_one_a_server_frame_already_set() {
    let client = orbital_core_runtime::embed::EmbeddedKernel::new(header_schema(), "tab", crate::support::SCHEDULER).unwrap();
    assert_eq!(client.session_identity_frame(), None, "pending before any frame");
    client.apply_server_response(&reply_with_identity(identity_frame(json!({ "id": "u2", "name": "Grace" })), 1), &std::collections::HashSet::new()).unwrap();
    assert!(!client.seed_cached_identity(&identity_frame(json!({ "id": "u1", "name": "Ada" }))), "a held server identity stands");
    let user = client.session_identity_frame().and_then(|f| f.user).expect("the server's identity");
    assert_eq!(serde_json::to_value(&user).unwrap()["name"], json!("Grace"));
}

fn asked_row(rig: &Rig, client: &str) -> serde_json::Value {
    let response = rig.finish(request("ASK_IT", client, json!({})));
    let asked = response.emitted_events.iter().find(|e| e.event == "ASKED").expect("the worker answered");
    serde_json::to_value(&asked.payload).unwrap()["row"].clone()
}

// EXEC-STEP-1a + EXEC-IDENTITY-1: a `per` key is evaluated as a `when` guard is, so it reads the dispatching session's
// `@user`; two viewers asking with one call key step their own rows.
#[test]
fn a_per_key_reads_the_dispatching_viewer_so_two_viewers_with_one_call_key_step_their_own_rows() {
    let rig = Rig::new("runtime", vec![]);
    assert_eq!(rig.outcome("SIGN_IN", "tab-a", credential("rs256_valid")), json!("user-1"));
    assert_eq!(asked_row(&rig, "tab-a"), json!("user-1|k"));
    assert_eq!(asked_row(&rig, "tab-b"), json!("anonymous|k"));
}

#[test]
fn control_one_viewer_asking_twice_with_one_call_key_steps_one_row() {
    let rig = Rig::new("runtime", vec![]);
    assert_eq!(rig.outcome("SIGN_IN", "tab-a", credential("rs256_valid")), json!("user-1"));
    assert_eq!(asked_row(&rig, "tab-a"), asked_row(&rig, "tab-a"));
}

/// P-058 W12: the client port tells its host to keep the session's identity when it changes, and to drop the kept one
/// when the session is anonymous; an unchanged identity asks nothing (the web's `identityKeeper`, now the kernel's).
#[test]
fn a_ported_client_asks_its_host_to_keep_the_identity_only_when_it_changes() {
    use orbital_core_runtime::client::{ClientIn, ClientOut, ClientPort, LegAnswer};
    let port = ClientPort::new(header_schema(), "tab", crate::support::SCHEDULER).unwrap();
    let kept = |port: &ClientPort| -> Vec<Option<serde_json::Value>> {
        port.run(0);
        std::iter::from_fn(|| port.take())
            .filter_map(|out| match out {
                ClientOut::KeepIdentity { identity } => Some(identity.and_then(|i| i.user).map(|u| serde_json::to_value(u).unwrap())),
                _ => None,
            })
            .collect()
    };
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    assert!(kept(&port).is_empty(), "a pending identity is not kept");
    port.post(ClientIn::Kept { identity: Some(identity_frame(json!({ "id": "u1", "name": "Ada" }))), locale: None, trails: None, unread: None });
    let ada = kept(&port);
    assert_eq!(ada.len(), 1);
    assert_eq!(ada[0].as_ref().map(|u| u["name"].clone()), Some(json!("Ada")));
    assert!(kept(&port).is_empty(), "control: an unchanged identity asks nothing");
    let anonymous: orbital_core_runtime::effects::frame_delta::FrameIdentity = from_json_value(&json!({})).unwrap();
    let frame = json!({ "type": "dispatch", "orbitalName": "Ui", "request": { "event": "INIT", "targetTrait": "Header" },
        "response": reply_with_identity(anonymous, 1) });
    port.post(ClientIn::FeedFrame { id: None, data: frame.to_string() });
    assert_eq!(kept(&port), vec![None], "the anonymous session drops the kept identity");
}

fn kept_identities(port: &orbital_core_runtime::client::ClientPort) -> Vec<Option<serde_json::Value>> {
    use orbital_core_runtime::client::ClientOut;
    port.run(0);
    std::iter::from_fn(|| port.take())
        .filter_map(|out| match out {
            ClientOut::KeepIdentity { identity } => Some(identity.and_then(|i| i.user).map(|u| serde_json::to_value(u).unwrap())),
            _ => None,
        })
        .collect()
}

fn port_keeping_ada() -> orbital_core_runtime::client::ClientPort {
    use orbital_core_runtime::client::{ClientIn, ClientPort, LegAnswer};
    let port = ClientPort::new(header_schema(), "tab", crate::support::SCHEDULER).unwrap();
    port.post(ClientIn::Registered { answer: LegAnswer::Answered { status: 404, body: String::new() } });
    port.post(ClientIn::Kept { identity: Some(identity_frame(json!({ "id": "u1", "name": "Ada" }))), locale: None, trails: None, unread: None });
    assert_eq!(kept_identities(&port).len(), 1, "the identity is kept before the sign-out");
    port
}

#[test]
fn a_ported_client_drops_the_kept_identity_when_the_hosts_sign_out_ask_completes() {
    use orbital_core_runtime::client::ClientIn;
    let port = port_keeping_ada();
    port.post(ClientIn::HostAsked { op: "auth/sign-out".to_string(), succeeded: true });
    assert_eq!(kept_identities(&port), vec![None], "the completed sign-out drops the kept identity");
    assert!(kept_identities(&port).is_empty(), "the held identity is not kept again before a frame changes it");
}

#[test]
fn control_a_failed_sign_out_ask_or_another_hosts_ask_keeps_the_identity() {
    use orbital_core_runtime::client::ClientIn;
    let port = port_keeping_ada();
    port.post(ClientIn::HostAsked { op: "auth/sign-out".to_string(), succeeded: false });
    port.post(ClientIn::HostAsked { op: "audio/play-sound".to_string(), succeeded: true });
    assert!(kept_identities(&port).is_empty(), "nothing drops the kept identity");
}

// EXEC-FIELD-1: a program-session tick's fetch follow-up is still a program step, so it may stamp a `server` field on a
// row whose `@update` names its holder and the program (std-reminder-scheduler marks the row it alerted on).
fn sweep_schema() -> OrbitalSchema {
    let program = json!(["=", "@user.program", true]);
    from_json_value(&json!({
        "name": "App", "typeContractVersion": 1,
        "orbitals": [{
            "name": "Budgets",
            "entity": { "name": "Budget", "persistence": "persistent", "collection": "budgets",
                "fields": [{ "name": "id", "type": "string" }, { "name": "holder", "type": "string" },
                           { "name": "markedAt", "type": "string", "update": { "server": "stamped by the alert sweep" } }],
                "read_policy": program,
                "update_policy": ["or", program, ["=", ["object/get", "@entity", "holder"], "@user.id"]] },
            "traits": [{ "name": "Sweep", "linkedEntity": "Budget",
                "ticks": [{ "name": "scan", "interval": 1000, "effects": [["fetch", "Budget", { "emit": { "success": "SCANNED" } }]] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "SCANNED",
                      "effects": [["persist", "update", "Budget", { "id": "b1", "markedAt": "swept" }]] },
                    { "from": "idle", "to": "idle", "event": "STAMP",
                      "effects": [["persist", "update", "Budget", { "id": "b1", "markedAt": "viewer" }]] }] } }]
        }]
    }))
    .unwrap()
}

fn sweep_kernel(config: orbital_core_runtime::config::KernelConfig) -> (std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel>, std::sync::Arc<orbital_core_runtime::entity_source::InMemoryEntityCache>) {
    use orbital_core_runtime::entity_source::EntitySource;
    let rows = std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new());
    let kernel = orbital_core_runtime::kernel::RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        rows.clone() as std::sync::Arc<dyn EntitySource>,
        config,
    );
    kernel.register_schema(sweep_schema()).unwrap();
    rows.create("Budget", &from_json_value(&json!({ "id": "b1", "holder": "someone", "markedAt": "" })).unwrap()).unwrap();
    (kernel, rows)
}

fn marked(rows: &orbital_core_runtime::entity_source::InMemoryEntityCache) -> Value {
    use orbital_core_runtime::entity_source::EntitySource;
    rows.read("Budget", "b1").unwrap().get_path("markedAt").map(std::borrow::Cow::into_owned).unwrap_or(Value::Null)
}

#[test]
fn a_program_session_ticks_fetch_follow_up_stamps_a_server_field_on_a_row_only_its_holder_may_update() {
    let (kernel, rows) = sweep_kernel(crate::support::config());
    let progress = kernel.program_turn().start_dispatch_tick("Sweep", None, "scan").unwrap();
    orbital_core_runtime::resumable::drive_blocking(&kernel, progress, &|request| {
        orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)
    })
    .unwrap();
    assert_eq!(marked(&rows), Value::string("swept"), "the sweep's follow-up step is the program acting");
}

#[test]
fn control_a_viewers_step_cannot_stamp_the_server_field() {
    let (kernel, rows) = sweep_kernel(crate::support::threads_config());
    let _sink = crate::support::hosted(&kernel, {
        let rows = std::sync::Arc::clone(&rows);
        std::sync::Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)))
    });
    crate::support::door::run(&kernel.host_turn(Some("tab-a")), "Sweep", None, "STAMP", Value::Null).unwrap();
    assert_eq!(marked(&rows), Value::string(""), "a viewer's write of a server field is refused");
}

/// A row the store kept before its `@derived` field existed: the kernel recomputes the field on the stamp's write.
fn derived_sweep_kernel(config: orbital_core_runtime::config::KernelConfig) -> (std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel>, std::sync::Arc<orbital_core_runtime::entity_source::InMemoryEntityCache>) {
    use orbital_core_runtime::entity_source::EntitySource;
    let mut schema = serde_json::to_value(sweep_schema()).unwrap();
    schema["orbitals"][0]["entity"]["fields"].as_array_mut().unwrap().extend([
        json!({ "name": "used", "type": "number" }),
        json!({ "name": "usedPercent", "type": "number", "derived": ["*", ["object/get", "@entity", "used"], 10] }),
    ]);
    let rows = std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new());
    let kernel = orbital_core_runtime::kernel::RuntimeKernel::new(
        orbital_core_base::effect_types::RuntimeEnvironment::Server,
        rows.clone() as std::sync::Arc<dyn EntitySource>,
        config,
    );
    kernel.register_schema(from_json_value(&schema).unwrap()).unwrap();
    rows.create("Budget", &from_json_value(&json!({ "id": "b1", "holder": "someone", "markedAt": "", "used": 9 })).unwrap()).unwrap();
    (kernel, rows)
}

#[test]
fn a_program_steps_server_stamp_is_admitted_when_the_kernel_recomputes_a_stale_derived_field() {
    let (kernel, rows) = derived_sweep_kernel(crate::support::config());
    let progress = kernel.program_turn().start_dispatch_tick("Sweep", None, "scan").unwrap();
    orbital_core_runtime::resumable::drive_blocking(&kernel, progress, &|request| {
        orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)
    })
    .unwrap();
    assert_eq!(marked(&rows), Value::string("swept"), "the recomputed derived field is the kernel's, not a change the step made");
}

#[test]
fn control_a_viewers_server_stamp_stays_refused_when_a_derived_field_is_recomputed() {
    let (kernel, rows) = derived_sweep_kernel(crate::support::threads_config());
    let _sink = crate::support::hosted(&kernel, {
        let rows = std::sync::Arc::clone(&rows);
        std::sync::Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)))
    });
    crate::support::door::run(&kernel.host_turn(Some("tab-a")), "Sweep", None, "STAMP", Value::Null).unwrap();
    assert_eq!(marked(&rows), Value::string(""), "a viewer still may not write a server field");
}

// G-ORB-737: std-identity-binding's first sign-in with createIdentity on. `Gate` (a route page) asks; `Binder` (a boot page,
// one row per ask) signs in, and on `no-identity` has `Writer` (a boot page, one row per ask, `stepOwner: program`) create
// the identity row, then verifies and signs in once more. The verdict is a persisted row the host holds.
#[derive(Clone, Copy)]
struct FirstSignIn {
    writer_writes: bool,
    store_bound: bool,
}

fn open_entity(name: &str, persistence: &str, fields: &[&str]) -> serde_json::Value {
    let fields: Vec<serde_json::Value> = fields.iter().map(|field| json!({ "name": field, "type": "string" })).collect();
    json!({ "name": name, "persistence": persistence, "read_policy": true, "access_waivers": { "create_anyone": true },
        "update_policy": true, "delete_policy": true, "fields": fields })
}

fn boot_orbital(name: &str, entity: serde_json::Value, trait_def: serde_json::Value) -> serde_json::Value {
    let page = json!([{ "name": format!("{name}Boot"), "path": "", "protocol": "boot", "traits": [{ "ref": trait_def["name"].clone() }] }]);
    json!({ "name": name, "entity": entity, "traits": [trait_def], "pages": page })
}

fn hears(orbital: &str, from: &str, event: &str, triggers: &str) -> serde_json::Value {
    json!({ "event": event, "triggers": triggers, "key": "@payload.key", "source": { "kind": "orbital", "orbital": orbital, "trait": from } })
}

fn verdict(id: serde_json::Value, kind: serde_json::Value) -> serde_json::Value {
    json!(["persist", "create", "Verdict", { "id": id, "kind": kind }])
}

/// `Gate`: the route page's trait, which a client request reaches.
fn gate_orbital() -> serde_json::Value {
    json!({ "name": "Ui", "entity": open_entity("Seen", "runtime", &["id"]),
        "traits": [{ "name": "Gate", "linkedEntity": "Seen",
            "emits": [{ "event": "ASK", "scope": "external", "payloadSchema": [
                { "name": "key", "type": "string", "required": true }, { "name": "session", "type": "string", "required": true }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "SIGN_UP", "effects": [["emit", "ASK", { "key": "@payload.key", "session": "@payload.session" }]] },
                { "from": "idle", "to": "idle", "event": "WHO", "effects": [verdict(json!("who"), json!("@user.id"))] }] } }],
        "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Gate" }] }] })
}

fn first_sign_in_schema(case: FirstSignIn) -> OrbitalSchema {
    let routes = json!({ "emit": { "success": "IN_OK", "failure": "IN_FAIL" } });
    let binder = json!({ "name": "Binder", "linkedEntity": "IdentityAsk",
        "emits": [
            { "event": "VERIFY", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string", "required": true }] },
            { "event": "CREATE", "scope": "external", "payloadSchema": [
                { "name": "key", "type": "string", "required": true }, { "name": "subject", "type": "string", "required": true }] }],
        "listens": [hears("Ui", "Gate", "ASK", "ASK"), hears("Verification", "Verifier", "VERIFIED", "VERIFIED"), hears("Writing", "Writer", "CREATED", "CREATED")],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "ASK", "effects": [
                ["set", "@entity.session", "@payload.session"], ["emit", "VERIFY", { "key": "@entity.id" }]] },
            { "from": "idle", "to": "idle", "event": "VERIFIED", "effects": [
                ["set", "@entity.subject", "@payload.verified.subject"],
                ["identity/sign-in", "@payload.verified", "@entity.session", routes]] },
            { "from": "idle", "to": "idle", "event": "IN_OK", "effects": [verdict(json!("binder"), json!("signed-in"))] },
            { "from": "idle", "to": "idle", "event": "IN_FAIL",
              "guard": ["and", ["=", "@payload.kind", "no-identity"], ["=", "@entity.created", ""]],
              "effects": [["emit", "CREATE", { "key": "@entity.id", "subject": "@entity.subject" }]] },
            { "from": "idle", "to": "idle", "event": "IN_FAIL",
              "guard": ["not", ["and", ["=", "@payload.kind", "no-identity"], ["=", "@entity.created", ""]]],
              "effects": [verdict(json!("binder"), json!("@payload.kind"))] },
            { "from": "idle", "to": "idle", "event": "CREATED", "effects": [
                ["set", "@entity.created", "yes"], ["emit", "VERIFY", { "key": "@entity.id" }]] }] } });
    let mut ask = open_entity("IdentityAsk", "runtime", &["id", "session", "subject", "created"]);
    ask["fields"][3]["default"] = json!("");
    let verifier = json!({ "name": "Verifier", "linkedEntity": "Check",
        "emits": [{ "event": "VERIFIED", "scope": "external", "payloadSchema": [
            { "name": "key", "type": "string", "required": true }, { "name": "verified", "type": "Verified", "required": true }] }],
        "listens": [{ "event": "VERIFY", "triggers": "VERIFY", "source": { "kind": "orbital", "orbital": "Binding", "trait": "Binder" } }],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "VERIFY", "effects": [
                ["let", [["v", ["jws/verify", fixture()["tokens"]["rs256_valid"].clone(), fixture()["keys"].clone(), { "issuer": "https://issuer.test", "audience": "app-1" }]]],
                    ["emit", "VERIFIED", { "key": "@payload.key", "verified": "@v" }]]] }] } });
    let create = if case.writer_writes {
        json!(["persist", "create", "Person", { "id": "@payload.subject", "email": "u@example.com" },
            { "emit": { "success": "WRITTEN", "failure": "WRITE_FAILED" } }])
    } else {
        json!(["emit", "CREATED", { "key": "@entity.id" }])
    };
    let writer = json!({ "name": "Writer", "linkedEntity": "IdentityRowWrite",
        "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
        "emits": [{ "event": "CREATED", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string", "required": true }] }],
        "listens": [hears("Binding", "Binder", "CREATE", "CREATE")],
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [
            { "from": "ready", "to": "ready", "event": "CREATE", "effects": [create] },
            { "from": "ready", "to": "ready", "event": "WRITTEN", "effects": [["emit", "CREATED", { "key": "@entity.id" }]] },
            { "from": "ready", "to": "ready", "event": "WRITE_FAILED", "effects": [verdict(json!("writer"), json!("@payload.error"))] }] } });
    let mut person = open_entity("Person", "persistent", &["id", "email", "role"]);
    person["identity"] = json!(true);
    if case.store_bound {
        person["store"] = json!("Rows");
    }
    let mut binding = boot_orbital("Binding", ask, binder);
    // The atom's `proc: { "mailbox": [post] }`: without it a sign-in naming another session is refused `denied`.
    binding["osGrants"] = json!({ "proc": [{ "target": "mailbox", "kinds": ["post"] }] });
    let mut orbitals = vec![
        gate_orbital(),
        binding,
        boot_orbital("Verification", open_entity("Check", "runtime", &["id"]), verifier),
        boot_orbital("Writing", open_entity("IdentityRowWrite", "runtime", &["id"]), writer),
        json!({ "name": "People", "entity": person, "traits": [], "pages": [] }),
        json!({ "name": "Verdicts", "entity": open_entity("Verdict", "persistent", &["id", "kind"]), "traits": [], "pages": [] }),
    ];
    if case.store_bound {
        orbitals.push(rows_driver_orbital());
    }
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": orbitals })).unwrap()
}

/// A `.lolo` store driver for the identity entity. A driver ask keeps nothing between asks (EXEC-STORE-4), so it keeps
/// each written row's id as a row of the default-store `Verdict` entity and reads it back from there.
fn rows_driver_orbital() -> serde_json::Value {
    let written_id = json!(["object/get", ["object/get", ["array/nth", "@payload.batch.ops", 0], "data"], "id"]);
    let found = json!({ "id": "@entity.asked", "email": "u@example.com", "role": "member" });
    let driver = json!({ "name": "RowsDriver", "linkedEntity": "Mirror",
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
            "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "ROWS_WRITE", "name": "ROWS_WRITE" },
                { "key": "KEPT", "name": "KEPT" }, { "key": "NOT_KEPT", "name": "NOT_KEPT" }],
            "transitions": [
                { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [
                    ["set", "@entity.key", "@payload.key"],
                    ["set", "@entity.asked", "@payload.id"],
                    ["fetch", "Verdict", { "id": "@payload.id", "emit": { "success": "KEPT", "failure": "NOT_KEPT" } }]] },
                { "from": "ready", "to": "ready", "event": "KEPT",
                  "effects": [["emit", "ROW_FOUND", { "key": "@entity.key", "row": found }]] },
                { "from": "ready", "to": "ready", "event": "NOT_KEPT",
                  "effects": [["emit", "ROW_FOUND", { "key": "@entity.key" }]] },
                { "from": "ready", "to": "ready", "event": "ROWS_WRITE", "effects": [
                    ["persist", "create", "Verdict", { "id": written_id.clone(), "kind": "kept" }],
                    ["emit", "ROWS_WRITTEN", { "key": "@payload.key", "outcomes": [
                        { "kind": "created", "row": { "id": written_id, "email": "u@example.com" } }] }]] }] } });
    boot_orbital("Rows", open_entity("Mirror", "runtime", &["id", "key", "asked"]), driver)
}

/// `schema("persistent")` whose `Gate` also has `SIGN_UP`: create the identity row, then, on the write's success, verify
/// and sign in, all in one request. The store-bound variant keeps `Person` in the `Rows` driver above.
fn sign_up_in_one_request_schema(store_bound: bool) -> OrbitalSchema {
    let mut app = serde_json::to_value(schema("persistent")).unwrap();
    let transitions = app["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap();
    transitions.push(json!({ "from": "idle", "to": "idle", "event": "SIGN_UP", "effects": [
        ["persist", "create", "Person", { "id": "@payload.id", "email": "u@example.com", "role": "member" },
            { "emit": { "success": "MADE", "failure": "IN_FAIL" } }]] }));
    transitions.push(json!({ "from": "idle", "to": "idle", "event": "MADE", "effects": [
        ["let", [["v", ["jws/verify", fixture()["tokens"]["rs256_valid"].clone(), fixture()["keys"].clone(), { "issuer": "https://issuer.test", "audience": "app-1" }]]],
            ["identity/sign-in", "@v", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]]] }));
    let parts = serde_json::to_value(first_sign_in_schema(FirstSignIn { writer_writes: true, store_bound: true })).unwrap();
    let parts = parts["orbitals"].as_array().unwrap().iter().filter(|o| o["name"] == "Verdicts" || o["name"] == "Rows").cloned();
    if store_bound {
        app["orbitals"][0]["entity"]["store"] = json!("Rows");
        app["orbitals"].as_array_mut().unwrap().extend(parts);
    }
    from_json_value(&app).unwrap()
}

/// A client of the public door: it folds each response's identity as a browser does (a response with none leaves it).
struct Client<'a> {
    server: &'a EmbeddedServer,
    rows: &'a orbital_core_runtime::entity_source::InMemoryEntityCache,
    id: &'static str,
    user: serde_json::Value,
}

impl<'a> Client<'a> {
    fn mounted(server: &'a EmbeddedServer, rows: &'a orbital_core_runtime::entity_source::InMemoryEntityCache, id: &'static str) -> Client<'a> {
        crate::support::mount_session(server, "Main", id);
        Client { server, rows, id, user: serde_json::Value::Null }
    }

    /// One request, all of its host asks answered from `rows`; returns its folded frames.
    fn post(&mut self, event: &str, payload: serde_json::Value) -> serde_json::Value {
        let host = orbital_core_runtime::resumable::BlockingHost { source: self.rows, service: None, substrate: None };
        let resume = |flight, requests: Vec<PendingRequest>| {
            let replies = requests.into_iter().map(|p| IoReply { id: p.id, answer: host.answer(&p.request) }).collect();
            self.server.resume(flight, replies).unwrap()
        };
        let mut progress = self.server.start("Main", request(event, self.id, payload)).unwrap();
        let response = loop {
            match progress {
                ServerProgress::Done(response) => break response,
                ServerProgress::Await { flight, requests } => progress = resume(flight, requests),
                // A driver-bound entity's request can finish behind the driver's own work, which `next` hands out.
                ServerProgress::Queued { ticket } => {
                    progress = loop {
                        let (answered, next) = self.server.next().expect("the queued request is answered");
                        let mut next = next.unwrap();
                        if answered == ticket {
                            break next;
                        }
                        while let ServerProgress::Await { flight, requests } = next {
                            next = resume(flight, requests);
                        }
                    };
                }
            }
        };
        if let Some(identity) = response.frames.as_ref().and_then(|delta| delta.identity.as_ref()) {
            self.user = identity.user.as_ref().map_or(serde_json::Value::Null, |user| serde_json::to_value(user).unwrap()["id"].clone());
        }
        frames(&response)
    }
}

fn identity_rows(ids: &[&str]) -> orbital_core_runtime::entity_source::InMemoryEntityCache {
    use orbital_core_runtime::entity_source::EntitySource;
    let rows = orbital_core_runtime::entity_source::InMemoryEntityCache::new();
    for id in ids {
        rows.create("Person", &from_json_value(&person(id, "member")).unwrap()).unwrap();
    }
    rows
}

fn signs_up_and_stays_signed_in(store_bound: bool) {
    let server = EmbeddedServer::new(sign_up_in_one_request_schema(store_bound), crate::support::SCHEDULER).unwrap();
    let rows = identity_rows(&[]);
    let mut tab = Client::mounted(&server, &rows, "tab-a");
    let signed_up = tab.post("SIGN_UP", json!({ "id": "user-1" }));
    assert_eq!(signed_up["Sink"]["outcome"], json!("user-1"), "the sign-in succeeded: {signed_up}");
    assert_eq!(tab.user, json!("user-1"), "the sign-up request answers signed in: {signed_up}");
    let next = tab.post("WHO", json!({}));
    assert_eq!(next["Gate"]["who"], json!("user-1/member"), "the next request is still that user: {next}");
    assert_eq!(tab.user, json!("user-1"), "{next}");
}

#[test]
fn the_request_that_created_its_identity_row_answers_signed_in() {
    signs_up_and_stays_signed_in(false);
}

#[test]
fn the_request_that_created_its_identity_row_answers_signed_in_with_a_store_driver_bound_identity_entity() {
    signs_up_and_stays_signed_in(true);
}

#[test]
fn control_a_sign_in_with_an_existing_row_is_kept_across_requests() {
    let server = EmbeddedServer::new(sign_up_in_one_request_schema(false), crate::support::SCHEDULER).unwrap();
    let rows = identity_rows(&["user-1"]);
    let mut tab = Client::mounted(&server, &rows, "tab-a");
    tab.post("SIGN_IN", credential("rs256_valid"));
    assert_eq!(tab.user, json!("user-1"));
    let next = tab.post("WHO", json!({}));
    assert_eq!(next["Gate"]["who"], json!("user-1/member"), "{next}");
    assert_eq!(tab.user, json!("user-1"), "{next}");
}

#[test]
fn another_sessions_identity_survives_an_unrelated_identity_write() {
    let server = EmbeddedServer::new(sign_up_in_one_request_schema(false), crate::support::SCHEDULER).unwrap();
    let rows = identity_rows(&["user-1"]);
    let mut a = Client::mounted(&server, &rows, "tab-a");
    a.post("SIGN_IN", credential("rs256_valid"));
    assert_eq!(a.user, json!("user-1"));
    let mut b = Client::mounted(&server, &rows, "tab-b");
    b.post("SIGN_UP", json!({ "id": "user-2" }));
    let next = a.post("WHO", json!({}));
    assert_eq!(next["Gate"]["who"], json!("user-1/member"), "{next}");
    assert_eq!(a.user, json!("user-1"), "{next}");
}

type HostRows = std::sync::Arc<orbital_core_runtime::entity_source::InMemoryEntityCache>;

/// A server kernel on `schema` whose host answers every ask from its own rows; `reads` counts its `Note` row reads.
struct Hosted {
    kernel: std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel>,
    rows: HostRows,
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    _sink: std::sync::Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink>,
}

impl Hosted {
    fn new(schema: OrbitalSchema) -> Hosted {
        use orbital_core_runtime::entity_source::EntitySource;
        let rows: HostRows = std::sync::Arc::new(orbital_core_runtime::entity_source::InMemoryEntityCache::new());
        let kernel = orbital_core_runtime::kernel::RuntimeKernel::new(
            orbital_core_base::effect_types::RuntimeEnvironment::Server,
            std::sync::Arc::clone(&rows) as std::sync::Arc<dyn EntitySource>,
            // A `call-service` parks the step on the host; with no handler it fails the step instead.
            orbital_core_runtime::config::KernelConfig {
                service_handler: Some(std::sync::Arc::new(orbital_core_runtime::resumable::HostAnswered) as std::sync::Arc<dyn orbital_core_runtime::effects::ServiceHandler>),
                ..crate::support::threads_config()
            },
        );
        kernel.register_schema(schema).unwrap();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = crate::support::hosted(&kernel, {
            let rows = std::sync::Arc::clone(&rows);
            let reads = std::sync::Arc::clone(&reads);
            std::sync::Arc::new(crate::support::Answers(move |_: &_, request: &IoRequest| {
                if matches!(request, IoRequest::CallService { .. }) {
                    return IoAnswer::Service(Ok(Value::Null));
                }
                if matches!(request, IoRequest::ReadRow { entity_type, .. } if entity_type == "Note") {
                    reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                orbital_core_runtime::resumable::BlockingHost { source: rows.as_ref(), service: None, substrate: None }.answer(request)
            }))
        });
        Hosted { kernel, rows, reads, _sink: sink }
    }

    /// One client request from `tab-a`, ended within ten seconds.
    fn post(&self, event: &str, payload: serde_json::Value) {
        let kernel = std::sync::Arc::clone(&self.kernel);
        let (event, payload) = (event.to_string(), from_json_value::<Value>(&payload).unwrap());
        let (done, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(crate::support::door::run(&kernel.host_turn(Some("tab-a")), "Gate", None, &event, payload).map(|_| ())));
        answer.recv_timeout(std::time::Duration::from_secs(10)).expect("the request ends").expect("the request runs");
    }

    /// The `kind` of the persisted verdict `id`, waited for up to ten seconds.
    fn verdict(&self, id: &str) -> serde_json::Value {
        use orbital_core_runtime::entity_source::EntitySource;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let written: Vec<serde_json::Value> = self.rows.list("Verdict").unwrap_or_default().iter().map(|row| serde_json::to_value(row.as_ref()).unwrap()).collect();
            if let Some(row) = written.iter().find(|row| row["id"] == json!(id)) {
                return row["kind"].clone();
            }
            assert!(std::time::Instant::now() < deadline, "no verdict `{id}`; written: {written:?}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// The binder's verdict on `tab-a`'s sign-up, and who `tab-a` is afterwards; `seeded` is a row the subject already has.
fn sign_up(case: FirstSignIn, seeded: bool) -> (serde_json::Value, serde_json::Value) {
    use orbital_core_runtime::entity_source::EntitySource;
    let server = Hosted::new(first_sign_in_schema(case));
    if seeded {
        server.rows.create("Person", &from_json_value(&person("user-1", "member")).unwrap()).unwrap();
    }
    server.post("SIGN_UP", json!({ "key": "bind-1", "session": "tab-a" }));
    let outcome = server.verdict("binder");
    server.post("WHO", json!({}));
    (outcome, server.verdict("who"))
}

#[test]
fn a_first_sign_in_after_another_trait_wrote_the_identity_row_signs_in() {
    let got = sign_up(FirstSignIn { writer_writes: true, store_bound: false }, false);
    assert_eq!(got, (json!("signed-in"), json!("user-1")));
}

#[test]
fn a_first_sign_in_after_another_trait_wrote_the_identity_row_signs_in_with_a_store_driver_bound_identity_entity() {
    let got = sign_up(FirstSignIn { writer_writes: true, store_bound: true }, false);
    assert_eq!(got, (json!("signed-in"), json!("user-1")));
}

#[test]
fn control_a_subject_with_a_row_signs_in_at_once() {
    // The writer writes nothing here: a sign-in that needed it would be refused.
    let got = sign_up(FirstSignIn { writer_writes: false, store_bound: false }, true);
    assert_eq!(got, (json!("signed-in"), json!("user-1")));
}

#[test]
fn control_a_subject_whose_row_nobody_writes_is_refused_no_identity() {
    let got = sign_up(FirstSignIn { writer_writes: false, store_bound: false }, false);
    assert_eq!(got, (json!("no-identity"), json!("anonymous")));
}

/// `Reader` (a boot page, one row per ask) reads `Note` `x`, and, finding none, has `Maker` (the same shape) create it and
/// reads it again. With `awaits` false it parks on the host after the first read and ends there.
fn read_after_write_schema(awaits: bool) -> OrbitalSchema {
    // A by-id miss completes on `failure` (effects/executor/fetch.rs), so each read's outcome is the event it completes on.
    let read = |found: &str, missed: &str| json!(["fetch", "Note", { "id": "x", "emit": { "success": found, "failure": missed } }]);
    let first = if awaits {
        vec![read("HIT", "MISS")]
    } else {
        vec![read("HIT", "ONLY_MISS"), json!(["call-service", "svc", "work", {}])]
    };
    let reader = json!({ "name": "Reader", "linkedEntity": "Reading",
        "emits": [{ "event": "MAKE", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string", "required": true }] }],
        "listens": [hears("Ui", "Gate", "ASK", "ASK"), hears("Making", "Maker", "MADE", "MADE")],
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
            { "from": "idle", "to": "idle", "event": "ASK", "effects": first },
            { "from": "idle", "to": "idle", "event": "HIT", "effects": [verdict(json!("reader"), json!("there-at-first"))] },
            { "from": "idle", "to": "idle", "event": "ONLY_MISS", "effects": [verdict(json!("reader"), json!("missing"))] },
            { "from": "idle", "to": "idle", "event": "MISS", "effects": [["emit", "MAKE", { "key": "@entity.id" }]] },
            { "from": "idle", "to": "idle", "event": "MADE", "effects": [read("FOUND", "GONE")] },
            { "from": "idle", "to": "idle", "event": "FOUND", "effects": [verdict(json!("reader"), json!("found"))] },
            { "from": "idle", "to": "idle", "event": "GONE", "effects": [verdict(json!("reader"), json!("missing"))] }] } });
    let maker = json!({ "name": "Maker", "linkedEntity": "NoteWrite",
        "config": { "stepOwner": { "type": "string", "default": "program", "values": ["viewer", "program", "row"] } },
        "emits": [{ "event": "MADE", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string", "required": true }] }],
        "listens": [hears("Reading", "Reader", "MAKE", "MAKE")],
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "transitions": [
            { "from": "ready", "to": "ready", "event": "MAKE", "effects": [["persist", "create", "Note", { "id": "x" }, { "emit": { "success": "WRITTEN" } }]] },
            { "from": "ready", "to": "ready", "event": "WRITTEN", "effects": [["emit", "MADE", { "key": "@entity.id" }]] }] } });
    let orbitals = vec![
        gate_orbital(),
        boot_orbital("Reading", open_entity("Reading", "runtime", &["id"]), reader),
        boot_orbital("Making", open_entity("NoteWrite", "runtime", &["id"]), maker),
        json!({ "name": "Notes", "entity": open_entity("Note", "persistent", &["id"]), "traits": [], "pages": [] }),
        json!({ "name": "Verdicts", "entity": open_entity("Verdict", "persistent", &["id", "kind"]), "traits": [], "pages": [] }),
    ];
    from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": orbitals })).unwrap()
}

#[test]
fn a_read_after_an_awaited_write_by_another_process_sees_the_row() {
    let server = Hosted::new(read_after_write_schema(true));
    server.post("SIGN_UP", json!({ "key": "k1", "session": "tab-a" }));
    assert_eq!(server.verdict("reader"), json!("found"));
}

#[test]
fn control_a_step_that_parks_after_reading_a_missing_row_replays_the_miss_without_asking_again() {
    let server = Hosted::new(read_after_write_schema(false));
    server.post("SIGN_UP", json!({ "key": "k1", "session": "tab-a" }));
    assert_eq!(server.verdict("reader"), json!("missing"));
    assert_eq!(server.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// `schema("persistent")` whose `Gate` also has `transitions`.
fn identity_schema_with(transitions: Vec<serde_json::Value>) -> OrbitalSchema {
    let mut app = serde_json::to_value(schema("persistent")).unwrap();
    app["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().extend(transitions);
    from_json_value(&app).unwrap()
}

fn idle_arm(event: &str, effects: Vec<serde_json::Value>) -> serde_json::Value {
    json!({ "from": "idle", "to": "idle", "event": event, "effects": effects })
}

/// `identity_schema_with(transitions)` whose identity rows the anonymous viewer may update (`@update anyone`,
/// EXEC-FIELD-4), so a session that never signed in can be the other writer.
fn anyone_updates_schema(transitions: Vec<serde_json::Value>) -> OrbitalSchema {
    let mut app = serde_json::to_value(identity_schema_with(transitions)).unwrap();
    app["orbitals"][0]["entity"]["access_waivers"]["update_anyone"] = json!(true);
    from_json_value(&app).unwrap()
}

/// Write the role of the identity row `@payload.id`, whoever asks.
fn set_role_arm() -> serde_json::Value {
    idle_arm("SET_ROLE", vec![json!(["persist", "update", "Person", { "id": "@payload.id", "role": "@payload.role" }])])
}

/// Verify the fixture's credential and sign in with it.
fn fixture_sign_in() -> serde_json::Value {
    json!(["let", [["v", ["jws/verify", fixture()["tokens"]["rs256_valid"].clone(), fixture()["keys"].clone(), { "issuer": "https://issuer.test", "audience": "app-1" }]]],
        ["identity/sign-in", "@v", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]])
}

#[test]
fn another_sessions_write_to_the_held_identity_row_is_what_the_next_request_sees() {
    let server = EmbeddedServer::new(anyone_updates_schema(vec![set_role_arm()]), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    crate::support::mount_session(&server, "Main", "tab-b");
    let mut store = vec![person("user-1", "admin")];
    frames(&finish_writing(&server, request("SIGN_IN", "tab-a", credential("rs256_valid")), &mut store));
    let held = frames(&finish_writing(&server, request("WHO", "tab-a", json!({})), &mut store));
    assert_eq!(held["Gate"]["who"], json!("user-1/admin"), "control: the session holds its row");
    let write = request("SET_ROLE", "tab-b", json!({ "id": "user-1", "role": "member" }));
    frames(&finish_writing(&server, write, &mut store));
    assert_eq!(store[0]["role"], json!("member"), "control: the other session wrote the row");
    let next = frames(&finish_writing(&server, request("WHO", "tab-a", json!({})), &mut store));
    assert_eq!(next["Gate"]["who"], json!("user-1/member"), "the row kept at sign-in is stale: {next}");
}

#[test]
fn a_sign_in_after_a_park_does_not_hold_the_row_read_before_another_sessions_write() {
    let read = json!(["fetch", "Person", { "id": "user-1", "emit": { "success": "ROW_SEEN" } }]);
    let wait = json!(["call-service", "svc", "wait", {}, { "emit": { "success": "WAITED" } }]);
    let server = EmbeddedServer::new(anyone_updates_schema(vec![
        set_role_arm(),
        idle_arm("READ_THEN_SIGN_IN", vec![read]),
        idle_arm("ROW_SEEN", vec![wait]),
        // The sign-in's step parks too, so it first runs while its ledger is blocked.
        idle_arm("WAITED", vec![json!(["call-service", "svc", "work", {}]), fixture_sign_in()]),
    ]), crate::support::SCHEDULER)
    .unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    crate::support::mount_session(&server, "Main", "tab-b");
    let mut store = vec![person("user-1", "admin")];
    let mut progress = server.start("Main", request("READ_THEN_SIGN_IN", "tab-a", json!({}))).unwrap();
    let mut written = false;
    loop {
        match progress {
            ServerProgress::Done(_) => break,
            ServerProgress::Await { flight, requests } => {
                if !written && requests.iter().any(|p| matches!(p.request, IoRequest::CallService { .. })) {
                    let write = request("SET_ROLE", "tab-b", json!({ "id": "user-1", "role": "member" }));
                    frames(&finish_writing(&server, write, &mut store));
                    written = true;
                }
                progress = server.resume(flight, answer(requests, &store)).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("the request was queued (ticket {ticket})"),
        }
    }
    assert!(written, "control: the request parked after its read");
    assert_eq!(store[0]["role"], json!("member"), "control: the other session wrote the row");
    let next = frames(&finish_writing(&server, request("WHO", "tab-a", json!({})), &mut store));
    assert_eq!(next["Gate"]["who"], json!("user-1/member"), "{next}");
}

// Several requests of one new subject arrive before its identity row exists. std-identity-binding's shape: sign in, on a
// refusal create the row, and whether the create succeeded or was refused, sign in again.
fn racing_first_sign_in_arms() -> Vec<serde_json::Value> {
    let fixture_sign_in_or = |failure: &str| {
        json!(["let", [["v", ["jws/verify", fixture()["tokens"]["rs256_valid"].clone(), fixture()["keys"].clone(), { "issuer": "https://issuer.test", "audience": "app-1" }]]],
            ["identity/sign-in", "@v", { "emit": { "success": "IN_OK", "failure": failure } }]])
    };
    let create = |id: &str, routes: serde_json::Value| json!(["persist", "create", "Person", { "id": id, "email": "u@example.com", "role": "member" }, routes]);
    vec![
        idle_arm("FIRST", vec![fixture_sign_in_or("NO_ROW")]),
        idle_arm("NO_ROW", vec![create("user-1", json!({ "emit": { "success": "AGAIN", "failure": "AGAIN" } }))]),
        idle_arm("AGAIN", vec![fixture_sign_in_or("IN_FAIL")]),
        idle_arm("MAKE_OTHER", vec![create("user-2", json!({ "emit": { "success": "MADE_OTHER" } }))]),
    ]
}

/// `Person` is kept by a driver that waits on the host before each write lands, and refuses a second row of one id. With
/// `misses_park` a read that found no row also waits, so its answer is as old as the moment it looked.
fn parking_rows_driver_schema(misses_park: bool) -> OrbitalSchema {
    let on_miss = if misses_park {
        json!(["call-service", "svc", "look", {}, { "emit": { "success": "LOOKED_MISS" } }])
    } else {
        json!(["emit", "ROW_FOUND", { "key": "@entity.key" }])
    };
    let mut app = serde_json::to_value(identity_schema_with(racing_first_sign_in_arms())).unwrap();
    app["orbitals"][0]["entity"]["store"] = json!("Rows");
    let written_id = json!(["object/get", ["object/get", ["array/nth", "@payload.batch.ops", 0], "data"], "id"]);
    let found = json!({ "id": "@entity.asked", "email": "u@example.com", "role": "member" });
    let kept = json!({ "id": "@entity.asked", "email": "u@example.com" });
    let driver = json!({ "name": "RowsDriver", "linkedEntity": "Mirror",
        "stateMachine": { "states": [{ "name": "ready", "isInitial": true }],
            "events": [{ "key": "ROW_READ", "name": "ROW_READ" }, { "key": "ROWS_WRITE", "name": "ROWS_WRITE" },
                { "key": "KEPT", "name": "KEPT" }, { "key": "NOT_KEPT", "name": "NOT_KEPT" }, { "key": "WAITED", "name": "WAITED" },
                { "key": "THERE", "name": "THERE" }, { "key": "ABSENT", "name": "ABSENT" }, { "key": "LOOKED_MISS", "name": "LOOKED_MISS" }],
            "transitions": [
                { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [
                    ["set", "@entity.key", "@payload.key"],
                    ["set", "@entity.asked", "@payload.id"],
                    ["fetch", "Verdict", { "id": "@payload.id", "emit": { "success": "KEPT", "failure": "NOT_KEPT" } }]] },
                { "from": "ready", "to": "ready", "event": "KEPT",
                  "effects": [["emit", "ROW_FOUND", { "key": "@entity.key", "row": found }]] },
                { "from": "ready", "to": "ready", "event": "NOT_KEPT", "effects": [on_miss] },
                { "from": "ready", "to": "ready", "event": "LOOKED_MISS",
                  "effects": [["emit", "ROW_FOUND", { "key": "@entity.key" }]] },
                { "from": "ready", "to": "ready", "event": "ROWS_WRITE", "effects": [
                    ["set", "@entity.key", "@payload.key"],
                    ["set", "@entity.asked", written_id],
                    ["call-service", "svc", "keep", {}, { "emit": { "success": "WAITED" } }]] },
                { "from": "ready", "to": "ready", "event": "WAITED", "effects": [
                    ["fetch", "Verdict", { "id": "@entity.asked", "emit": { "success": "THERE", "failure": "ABSENT" } }]] },
                { "from": "ready", "to": "ready", "event": "THERE",
                  "effects": [["emit", "ROWS_WRITTEN", { "key": "@entity.key", "outcomes": [{ "kind": "duplicate-id" }] }]] },
                { "from": "ready", "to": "ready", "event": "ABSENT", "effects": [
                    ["persist", "create", "Verdict", { "id": "@entity.asked", "kind": "kept" }],
                    ["emit", "ROWS_WRITTEN", { "key": "@entity.key", "outcomes": [{ "kind": "created", "row": kept }] }]] }] } });
    let verdicts = json!({ "name": "Verdicts", "entity": open_entity("Verdict", "persistent", &["id", "kind"]), "traits": [], "pages": [] });
    let rows = boot_orbital("Rows", open_entity("Mirror", "runtime", &["id", "key", "asked"]), driver);
    app["orbitals"].as_array_mut().unwrap().extend([verdicts, rows]);
    from_json_value(&app).unwrap()
}

/// Requests driven by hand, so that one can be left waiting on the host while another runs.
struct Race {
    server: EmbeddedServer,
    rows: orbital_core_runtime::entity_source::InMemoryEntityCache,
    held: Vec<(&'static str, ServerProgress)>,
    queued: std::collections::HashMap<u64, &'static str>,
    outcomes: std::collections::HashMap<&'static str, serde_json::Value>,
    who: Option<serde_json::Value>,
}

/// A request's own final answer, from the events it emitted: the subject it signed in as, the kind it was refused with, or
/// what it emitted when it reported neither. Frames cannot say this: a value the session already holds is not sent again.
fn sign_in_answer(response: &EventResponse) -> serde_json::Value {
    let payload_of = |event: &str| {
        let found = response.emitted_events.iter().find(|emitted| emitted.event == event)?;
        Some(serde_json::to_value(found).unwrap()["payload"].clone())
    };
    if let Some(payload) = payload_of("IN_OK") {
        return payload["subject"].clone();
    }
    if let Some(payload) = payload_of("IN_FAIL") {
        return payload["kind"].clone();
    }
    json!({ "nothing_reported": response.emitted_events.iter().map(|emitted| emitted.event.to_string()).collect::<Vec<_>>() })
}

/// The host ask a racing request is left waiting on: `write` is the default store's row create or the driver's wait before
/// a write; `look` is the driver's wait after a read that found no row.
fn is_ask(request: &IoRequest, hold: &str) -> bool {
    match request {
        IoRequest::CreateRow { entity_type, .. } => hold == "write" && entity_type == "Person",
        IoRequest::CallService { method, .. } => method == if hold == "write" { "keep" } else { hold },
        _ => false,
    }
}

impl Race {
    fn new(schema: OrbitalSchema, sessions: &[&str]) -> Race {
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        let mut mounted = std::collections::HashSet::new();
        for session in sessions.iter().filter(|session| mounted.insert(**session)) {
            crate::support::mount_session(&server, "Main", session);
        }
        Race { server, rows: identity_rows(&[]), held: Vec::new(), queued: Default::default(), outcomes: Default::default(), who: None }
    }

    /// Send `name`'s request and run it, and the work the server then hands out, until each is done, waits on other work,
    /// or makes the ask `hold` names.
    fn start(&mut self, name: &'static str, session: &str, event: &str, hold: Option<&str>) {
        let progress = self.server.start("Main", request(event, session, json!({}))).unwrap();
        self.run(name, progress, hold);
    }

    fn run(&mut self, name: &'static str, mut progress: ServerProgress, hold: Option<&str>) {
        loop {
            progress = match progress {
                ServerProgress::Done(response) => {
                    if name == "who" {
                        self.who = Some(frames(&response)["Gate"]["who"].clone());
                    } else {
                        self.outcomes.insert(name, sign_in_answer(&response));
                    }
                    return;
                }
                ServerProgress::Queued { ticket } => {
                    // A driver-bound entity's request finishes behind the driver's own work, which `next` hands out.
                    self.queued.insert(ticket, name);
                    self.pump(hold);
                    return;
                }
                ServerProgress::Await { flight, requests } => {
                    if hold.is_some_and(|hold| requests.iter().any(|p| is_ask(&p.request, hold))) {
                        self.held.push((name, ServerProgress::Await { flight, requests }));
                        return;
                    }
                    let host = orbital_core_runtime::resumable::BlockingHost { source: &self.rows, service: None, substrate: None };
                    let replies = requests
                        .into_iter()
                        .map(|p| {
                            let answer = match &p.request {
                                IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                                other => host.answer(other),
                            };
                            IoReply { id: p.id, answer }
                        })
                        .collect();
                    self.server.resume(flight, replies).unwrap()
                }
            };
        }
    }

    /// Run what the server hands out, under `name` when it is a queued request's ticket.
    fn pump(&mut self, hold: Option<&str>) {
        while let Some((ticket, progress)) = self.server.next() {
            let name = self.queued.get(&ticket).copied().unwrap_or("other");
            self.run(name, progress.unwrap(), hold);
        }
    }

    /// Answer the held asks in the order they were asked, and run everything queued behind them.
    fn release(&mut self) {
        loop {
            self.pump(None);
            if self.held.is_empty() {
                return;
            }
            let (name, progress) = self.held.remove(0);
            self.run(name, progress, None);
        }
    }

    fn who(&mut self, session: &str) -> serde_json::Value {
        self.start("who", session, "WHO", None);
        self.release();
        self.who.take().expect("WHO is answered")
    }
}

/// `a` and `b` (a session each) both miss the row and both set out to create it; then both writes are answered.
fn two_first_requests_race(schema: OrbitalSchema, a: &str, b: &str) {
    let mut race = Race::new(schema, &[a, b]);
    race.start("a", a, "FIRST", Some("write"));
    race.start("b", b, "FIRST", Some("write"));
    assert!(!race.held.is_empty(), "control: a request is waiting on its write");
    race.release();
    assert_eq!(race.outcomes.get("a"), Some(&json!("user-1")), "the request that created the row: {:?}", race.outcomes);
    assert_eq!(race.outcomes.get("b"), Some(&json!("user-1")), "the request whose create was refused: {:?}", race.outcomes);
    assert_eq!(race.who(a), json!("user-1/member"));
    // One session's second identical read sends no frame, so it is asked once.
    if b != a {
        assert_eq!(race.who(b), json!("user-1/member"));
    }
}

#[test]
fn two_first_requests_of_one_session_for_a_new_subject_both_answer_signed_in() {
    two_first_requests_race(identity_schema_with(racing_first_sign_in_arms()), "tab-a", "tab-a");
}

#[test]
fn two_first_requests_of_two_sessions_for_a_new_subject_both_answer_signed_in() {
    two_first_requests_race(identity_schema_with(racing_first_sign_in_arms()), "tab-a", "tab-b");
}

#[test]
fn two_first_requests_of_one_session_for_a_new_subject_both_answer_signed_in_with_a_parking_store_driver() {
    two_first_requests_race(parking_rows_driver_schema(false), "tab-a", "tab-a");
}

#[test]
fn a_request_arriving_while_the_first_rows_write_is_parked_on_the_store_answers_signed_in_once_it_lands() {
    two_first_requests_race(parking_rows_driver_schema(false), "tab-a", "tab-b");
}

// `c` looks before `a`'s row lands and is still waiting on that look when `a` signs in again.
#[test]
fn a_sign_in_after_a_refusal_is_not_answered_by_another_requests_look_from_before_the_row_landed() {
    let mut race = Race::new(parking_rows_driver_schema(true), &["tab-a", "tab-c"]);
    race.start("a", "tab-a", "FIRST", Some("write"));
    race.start("c", "tab-c", "FIRST", Some("look"));
    assert_eq!(race.held.len(), 2, "control: one request waits on its write and one on its look: {:?}", race.outcomes);
    race.release();
    assert_eq!(race.outcomes.get("a"), Some(&json!("user-1")), "the request that created the row: {:?}", race.outcomes);
    assert_eq!(race.outcomes.get("c"), Some(&json!("user-1")), "the request that looked too early: {:?}", race.outcomes);
}

#[test]
fn control_another_subjects_row_being_created_signs_nobody_else_in() {
    let mut race = Race::new(identity_schema_with(racing_first_sign_in_arms()), &["tab-a", "tab-b"]);
    race.start("a", "tab-a", "MAKE_OTHER", Some("write"));
    assert!(!race.held.is_empty(), "control: the other row's create is waiting");
    // `AGAIN` signs in with the fixture's credential and reports a refusal as `IN_FAIL`.
    race.start("b", "tab-b", "AGAIN", None);
    race.release();
    assert_eq!(race.outcomes.get("b"), Some(&json!("no-identity")), "{:?}", race.outcomes);
    assert_ne!(race.who("tab-b"), json!("user-1/member"));
}

#[test]
fn control_a_deleted_identity_row_still_signs_its_session_out() {
    let drop_row = idle_arm("DROP", vec![json!(["persist", "delete", "Person", "@payload.id"])]);
    let mut app = serde_json::to_value(identity_schema_with(vec![drop_row])).unwrap();
    app["orbitals"][0]["entity"]["access_waivers"]["delete_anyone"] = json!(true);
    let server = EmbeddedServer::new(from_json_value(&app).unwrap(), crate::support::SCHEDULER).unwrap();
    let rows = identity_rows(&["user-1"]);
    let mut a = Client::mounted(&server, &rows, "tab-a");
    a.post("SIGN_IN", credential("rs256_valid"));
    assert_eq!(a.user, json!("user-1"), "control: signed in");
    let mut b = Client::mounted(&server, &rows, "tab-b");
    b.post("DROP", json!({ "id": "user-1" }));
    let next = a.post("WHO", json!({}));
    assert_ne!(next["Gate"]["who"], json!("user-1/member"), "the deleted row is not held: {next}");
}

/// The file driver's shape: each driver pass ends waiting on booked work (`os/wait` here, `os/open` there), so its read
/// is one other askers may follow. The parking driver above waits on a `call-service`, which suspends its pass without
/// ending it, so its reads are never followed.
mod a_read_still_in_flight_from_before_the_rows_write_landed {
    use super::*;
    use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
    use orbital_core_runtime::kernel::viewer_dispatch::{event_start, DispatchStart, PostTo, ViewerDispatch};
    use orbital_core_runtime::kernel::RuntimeKernel;
    use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
    use orbital_core_runtime::resumable::{CallSite, DispatchError, DispatchOutcomes};
    use std::sync::mpsc::Receiver;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const BOUND: Duration = Duration::from_secs(10);

    fn program() -> OrbitalSchema {
        let said = |kind: serde_json::Value| json!(["emit", "SAID", { "outcome": kind }]);
        let wait = |then: &str| json!(["os/wait", 7, { "key": "@payload.key", "emit": { "success": then, "failure": then } }]);
        let gate = json!({ "name": "Gate", "linkedEntity": "Asking",
            "emits": [{ "event": "SAID", "scope": "external", "payloadSchema": [{ "name": "outcome", "type": "string" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                { "from": "idle", "to": "idle", "event": "LOOK", "effects": [fixture_sign_in()] },
                { "from": "idle", "to": "idle", "event": "SIGN_UP", "effects": [
                    ["persist", "create", "Person", { "id": "user-1", "email": "u@example.com", "role": "member" },
                        { "emit": { "success": "MADE", "failure": "MADE" } }]] },
                { "from": "idle", "to": "idle", "event": "MADE", "effects": [fixture_sign_in()] },
                { "from": "idle", "to": "idle", "event": "IN_OK", "effects": [said(json!("@payload.subject"))] },
                { "from": "idle", "to": "idle", "event": "IN_FAIL", "effects": [said(json!("@payload.kind"))] }] } });
        let row = json!({ "id": "user-1", "email": "u@example.com", "role": "member" });
        let events: Vec<serde_json::Value> = ["ROW_READ", "ROWS_WRITE", "KEPT", "NOT_KEPT", "SAW_ROW", "SAW_NONE", "WRITE_DUE"]
            .iter().map(|key| json!({ "key": key, "name": key })).collect();
        // A read looks first and answers later, with what it saw when it looked.
        let driver = json!({ "name": "RowsDriver", "linkedEntity": "Mirror",
            "stateMachine": { "states": [{ "name": "ready", "isInitial": true }], "events": events, "transitions": [
                { "from": "ready", "to": "ready", "event": "ROW_READ", "effects": [
                    ["set", "@entity.key", "@payload.key"],
                    ["fetch", "Verdict", { "id": "user-1", "emit": { "success": "KEPT", "failure": "NOT_KEPT" } }]] },
                { "from": "ready", "to": "ready", "event": "KEPT", "effects": [
                    ["os/wait", 7, { "key": "@entity.key", "emit": { "success": "SAW_ROW", "failure": "SAW_ROW" } }]] },
                { "from": "ready", "to": "ready", "event": "NOT_KEPT", "effects": [
                    ["os/wait", 7, { "key": "@entity.key", "emit": { "success": "SAW_NONE", "failure": "SAW_NONE" } }]] },
                { "from": "ready", "to": "ready", "event": "SAW_ROW",
                  "effects": [["emit", "ROW_FOUND", { "key": "@payload.key", "row": row }]] },
                { "from": "ready", "to": "ready", "event": "SAW_NONE",
                  "effects": [["emit", "ROW_FOUND", { "key": "@payload.key" }]] },
                { "from": "ready", "to": "ready", "event": "ROWS_WRITE", "effects": [wait("WRITE_DUE")] },
                { "from": "ready", "to": "ready", "event": "WRITE_DUE", "effects": [
                    ["persist", "create", "Verdict", { "id": "user-1", "kind": "kept" }],
                    ["emit", "ROWS_WRITTEN", { "key": "@payload.key", "outcomes": [{ "kind": "created", "row": row }] }]] }] } });
        let mut person = open_entity("Person", "persistent", &["id", "email", "role"]);
        person["identity"] = json!(true);
        person["store"] = json!("Rows");
        from_json_value(&json!({ "name": "App", "typeContractVersion": 1, "orbitals": [
            { "name": "Ui", "entity": open_entity("Asking", "runtime", &["id"]), "traits": [gate], "pages": [] },
            { "name": "People", "entity": person, "traits": [], "pages": [] },
            { "name": "Verdicts", "entity": open_entity("Verdict", "persistent", &["id", "kind"]), "traits": [], "pages": [] },
            boot_orbital("Rows", open_entity("Mirror", "runtime", &["id", "key"]), driver),
        ] }))
        .unwrap()
    }

    struct Served {
        kernel: Arc<RuntimeKernel>,
        sink: Arc<KernelCompletionSink>,
        asked: Arc<Mutex<Vec<(String, CallSite)>>>,
        _handles: Arc<orbital_core_runtime::os_host::OsHandles>,
    }

    fn served() -> Served {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(orbital_core_base::effect_types::RuntimeEnvironment::Server, store.clone(), crate::support::threads_config());
        kernel.register_schema(program()).unwrap();
        let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
        let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let asked: Arc<Mutex<Vec<(String, CallSite)>>> = Arc::default();
        let answer: Arc<dyn CompletionAnswerer> = {
            let asked = Arc::clone(&asked);
            crate::support::answers(move |ask: &_, request: &IoRequest| match request {
                IoRequest::Os { key: Some(key), site: Some(site), .. } => {
                    asked.lock().unwrap().push((key.clone(), site.clone()));
                    IoAnswer::ServiceDeferred
                }
                other => native.answer(ask, other),
            })
        };
        let done: Arc<CompletionDone> = Arc::new(|_: &CallSite, _: &str, _: &Value, _: Option<&str>, _: Result<DispatchOutcomes, DispatchError>| {});
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer, done));
        handles.completions.set_sink(sink.clone());
        Served { kernel, sink, asked, _handles: handles }
    }

    /// `event` in `session` on a thread of its own; answers what its sign-in said.
    fn send(served: &Served, session: &'static str, event: &'static str) -> Receiver<Option<serde_json::Value>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let kernel = Arc::clone(&served.kernel);
        std::thread::spawn(move || {
            let turn = kernel.host_turn(Some(session));
            let start: DispatchStart = event_start("Gate".into(), None, event.into(), Value::Null, None, None, None);
            let result = turn.post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Viewer).wait();
            let said = result.map_err(|error| error.to_string()).expect("the dispatch ends").iter()
                .flat_map(|(_, r)| r.effect_results.iter())
                .find_map(|er| match &er.effect {
                    orbital_core_base::effect_types::Effect::Emit { event, payload } if event == "SAID" => serde_json::to_value(payload).ok().map(|p| p["outcome"].clone()),
                    _ => None,
                });
            let _ = tx.send(said);
        });
        rx
    }

    fn asks(served: &Served, count: usize, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while served.asked.lock().unwrap().len() < count {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }

    /// Complete the driver's `n`th deferred wait.
    fn complete(served: &Served, n: usize) {
        let (key, site) = served.asked.lock().unwrap()[n].clone();
        served.sink.complete(&site, &key, Ok(from_json_value(&json!({ "code": 0 })).unwrap()));
    }

    #[test]
    fn a_sign_in_after_its_own_rows_write_landed_is_not_answered_by_a_read_that_looked_before_it() {
        let served = served();
        let signing_up = send(&served, "tab-a", "SIGN_UP");
        assert!(asks(&served, 1, BOUND), "control: the write waits in the driver");
        let other = send(&served, "tab-c", "LOOK");
        assert!(asks(&served, 2, BOUND), "control: a read opened after the write was issued looked and waits");
        complete(&served, 0);
        // A fixed kernel asks the driver again here; today the sign-in follows the waiting read and asks nothing.
        let asked_again = asks(&served, 3, Duration::from_secs(1));
        complete(&served, 1);
        if asked_again || asks(&served, 3, Duration::from_secs(1)) {
            complete(&served, 2);
        }
        assert_eq!(signing_up.recv_timeout(BOUND).expect("the sign-up ends"), Some(json!("user-1")));
        other.recv_timeout(BOUND).expect("the other request ends");
    }

    #[test]
    fn control_a_read_opened_before_the_write_was_issued_is_not_followed_by_the_sign_in_after_it() {
        let served = served();
        let other = send(&served, "tab-c", "LOOK");
        assert!(asks(&served, 1, BOUND), "control: the early read looked and waits");
        let signing_up = send(&served, "tab-a", "SIGN_UP");
        assert!(asks(&served, 2, BOUND), "control: the write waits in the driver");
        complete(&served, 1);
        assert!(asks(&served, 3, BOUND), "the sign-in after the write asks the driver itself");
        complete(&served, 0);
        complete(&served, 2);
        assert_eq!(signing_up.recv_timeout(BOUND).expect("the sign-up ends"), Some(json!("user-1")));
        other.recv_timeout(BOUND).expect("the other request ends");
    }
}

// G-ORBITAL-CORE-600 (b): a demotion that landed but answered an error must still demote the held identity.
/// Run `request`; every row write lands in `store` and is then answered as failed.
fn finish_writes_that_land_then_fail(server: &EmbeddedServer, request: EventRequest, store: &mut [serde_json::Value]) {
    let mut progress = server.start("Main", request).unwrap();
    loop {
        match progress {
            ServerProgress::Done(_) => return,
            ServerProgress::Await { flight, requests } => {
                let replies = requests
                    .into_iter()
                    .map(|p| {
                        let answer = match &p.request {
                            IoRequest::ReadRow { id, .. } => IoAnswer::Row(Ok(store
                                .iter()
                                .find(|row| row["id"] == json!(id))
                                .map(|row| from_json_value(row).unwrap())
                                .unwrap_or(Value::Null))),
                            IoRequest::WriteRow { id, data, .. } => {
                                let data = orbital_core_base::json_value::value_to_json(data);
                                let row = store.iter_mut().find(|row| row["id"] == json!(id)).expect("the written row exists");
                                for (k, v) in data.as_object().expect("a row write is an object") {
                                    row[k] = v.clone();
                                }
                                IoAnswer::Row(Err("the connection dropped after the write".to_string()))
                            }
                            IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                            other => panic!("an unexpected ask: {other:?}"),
                        };
                        IoReply { id: p.id, answer }
                    })
                    .collect();
                progress = server.resume(flight, replies).unwrap();
            }
            ServerProgress::Queued { ticket } => panic!("a lone request is never queued (ticket {ticket})"),
        }
    }
}

/// `user-1` is signed in twice; `tab-b` demotes them with `write`, then `tab-a` edits `user-2`, which only an admin may.
fn edit_after_a_demotion(write: fn(&EmbeddedServer, EventRequest, &mut [serde_json::Value])) -> serde_json::Value {
    let server = EmbeddedServer::new(schema("persistent"), crate::support::SCHEDULER).unwrap();
    crate::support::mount_session(&server, "Main", "tab-a");
    crate::support::mount_session(&server, "Main", "tab-b");
    let mut store = vec![person("user-1", "admin"), person("user-2", "member")];
    finish_writing(&server, request("SIGN_IN", "tab-a", credential("rs256_valid")), &mut store);
    finish_writing(&server, request("SIGN_IN", "tab-b", credential("rs256_valid")), &mut store);
    write(&server, request("EDIT_THEN_WAIT", "tab-b", json!({ "id": "user-1", "role": "member" })), &mut store);
    assert_eq!(store[0]["role"], json!("member"), "control: the demotion was written");
    finish_writing(&server, request("EDIT_THEN_WAIT", "tab-a", json!({ "id": "user-2", "role": "owner" })), &mut store);
    store[1]["role"].clone()
}

#[test]
fn a_demotion_that_landed_but_answered_an_error_still_demotes_the_held_identity() {
    assert_eq!(edit_after_a_demotion(finish_writes_that_land_then_fail), json!("member"), "the demoted user acted as admin");
}

#[test]
fn control_a_demotion_that_answered_ok_demotes_the_held_identity() {
    fn answered_ok(server: &EmbeddedServer, request: EventRequest, store: &mut [serde_json::Value]) {
        finish_writing(server, request, store);
    }
    assert_eq!(edit_after_a_demotion(answered_ok), json!("member"));
}
