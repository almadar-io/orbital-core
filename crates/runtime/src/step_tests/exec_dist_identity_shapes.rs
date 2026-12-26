// G-ORBITAL-CORE-695: other shapes of the request that creates its identity row and signs in. The helpers are copies of
// the ones in exec_dist_server_identity.rs.
use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::value::Value;
use orbital_core_runtime::effects::response::{EventRequest, EventResponse};
use orbital_core_runtime::embed::{EmbeddedServer, ServerProgress};
use orbital_core_runtime::resumable::{IoReply, PendingRequest};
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

fn frames(response: &EventResponse) -> serde_json::Value {
    let mut frames = std::collections::BTreeMap::new();
    if let Some(delta) = &response.frames {
        delta.fold_into(&mut frames);
    }
    serde_json::to_value(frames).unwrap()
}

fn person(id: &str, role: &str) -> serde_json::Value {
    json!({ "id": id, "role": role, "email": "row@example.com" })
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

/// `schema("persistent")` whose `Gate` also has `transitions`.
fn identity_schema_with(transitions: Vec<serde_json::Value>) -> OrbitalSchema {
    let mut app = serde_json::to_value(schema("persistent")).unwrap();
    app["orbitals"][0]["traits"][0]["stateMachine"]["transitions"].as_array_mut().unwrap().extend(transitions);
    from_json_value(&app).unwrap()
}

fn idle_arm(event: &str, effects: Vec<serde_json::Value>) -> serde_json::Value {
    json!({ "from": "idle", "to": "idle", "event": event, "effects": effects })
}

/// Verify the fixture's credential and sign in with it.
fn fixture_sign_in() -> serde_json::Value {
    json!(["let", [["v", ["jws/verify", fixture()["tokens"]["rs256_valid"].clone(), fixture()["keys"].clone(), { "issuer": "https://issuer.test", "audience": "app-1" }]]],
        ["identity/sign-in", "@v", { "emit": { "success": "IN_OK", "failure": "IN_FAIL" } }]])
}

fn sign_up_answers_signed_in(transitions: Vec<serde_json::Value>) {
    let server = EmbeddedServer::new(identity_schema_with(transitions)).unwrap();
    let rows = identity_rows(&[]);
    let mut tab = Client::mounted(&server, &rows, "tab-a");
    let signed_up = tab.post("SIGN_UP", json!({ "id": "user-1" }));
    assert_eq!(signed_up["Sink"]["outcome"], json!("user-1"), "the sign-in succeeded: {signed_up}");
    assert_eq!(tab.user, json!("user-1"), "the sign-up request answers signed in: {signed_up}");
    let next = tab.post("WHO", json!({}));
    assert_eq!(next["Gate"]["who"], json!("user-1/member"), "the next request is still that user: {next}");
    assert_eq!(tab.user, json!("user-1"), "{next}");
}

fn create_own_row(extra: serde_json::Value) -> serde_json::Value {
    json!(["persist", "create", "Person", { "id": "@payload.id", "email": "u@example.com", "role": "member" }, extra])
}

#[test]
fn a_step_that_creates_its_identity_row_and_signs_in_at_once_answers_signed_in() {
    sign_up_answers_signed_in(vec![idle_arm("SIGN_UP", vec![create_own_row(json!({ "emit": { "failure": "IN_FAIL" } })), fixture_sign_in()])]);
}

#[test]
fn a_run_that_creates_then_fetches_its_identity_row_then_signs_in_answers_signed_in() {
    sign_up_answers_signed_in(vec![
        idle_arm("SIGN_UP", vec![create_own_row(json!({ "emit": { "success": "MADE", "failure": "IN_FAIL" } }))]),
        idle_arm("MADE", vec![json!(["fetch", "Person", { "id": "user-1", "emit": { "success": "FETCHED", "failure": "IN_FAIL" } }])]),
        idle_arm("FETCHED", vec![fixture_sign_in()]),
    ]);
}
