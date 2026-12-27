// A `call-service` or substrate op's declared `emit` completes it (drift D20): `success` carries the
// service result (call-service) or `{ result }` (substrate), `failure` carries `{ error }`, as JS
// `EffectExecutor.ts` does. Twin of the JS runtime's call-service / program-effect emit tests.

use orbital_core_base::json_value::{from_json_str, from_json_value};
use orbital_core_base::value::ValueMap;
use orbital_core_runtime::effects::{
    ServiceCaller, ServiceHandler, SubstrateFailure, SubstrateHandler,
};
use serde_json::json;
use std::sync::Arc;
use {
    orbital_core_base::effect_types::RuntimeEnvironment,
    orbital_core_base::schema::types::OrbitalSchema, orbital_core_base::value::Value,
};
use {
    orbital_core_runtime::config::KernelConfig,
    orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache},
    orbital_core_runtime::kernel::RuntimeKernel,
};

struct Llm {
    fail: bool,
}

impl ServiceHandler for Llm {
    fn call(
        &self,
        _service: &str,
        _method: &str,
        _args: &Value,
        _key: Option<&str>,
        _caller: Option<&ServiceCaller>,
    ) -> Result<Value, String> {
        if self.fail {
            return Err("rate limited".to_string());
        }
        let mut out = ValueMap::new();
        out.insert("embeddings".into(), Value::array(vec![Value::Number(1.0)]));
        Ok(Value::object(out))
    }
    fn cancel(&self, _key: &str) -> Result<(), String> {
        Ok(())
    }
}

struct Host {
    fail: bool,
}

impl SubstrateHandler for Host {
    fn run(&self, op: &str, _args: &[Value]) -> Result<Value, SubstrateFailure> {
        if self.fail {
            return Err(SubstrateFailure {
                message: format!("{op} refused"),
                errors: vec![Value::string("ORB_X")],
            });
        }
        Ok(Value::string("ok"))
    }
}

fn kernel(effect: serde_json::Value, config: KernelConfig) -> Arc<RuntimeKernel> {
    kernel_over(effect, config, Arc::new(InMemoryEntityCache::new()))
}

fn kernel_over(
    effect: serde_json::Value,
    config: KernelConfig,
    source: Arc<dyn EntitySource>,
) -> Arc<RuntimeKernel> {
    kernel_with_policies(effect, config, source, json!({}))
}

fn kernel_with_policies(
    effect: serde_json::Value,
    config: KernelConfig,
    source: Arc<dyn EntitySource>,
    policies: serde_json::Value,
) -> Arc<RuntimeKernel> {
    let mut entity = json!({ "name": "Run", "fields": [{ "name": "id", "type": "string" }] });
    for (key, value) in policies.as_object().expect("policies are an object") {
        entity[key] = value.clone();
    }
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": entity,
            "traits": [{
                "name": "Runner",
                "linkedEntity": "Run",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                        { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                        { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }
                    ]
                }
            }]
        }]
    }))
    .unwrap();
    let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, source, config);
    kernel.register_schema(schema).unwrap();
    kernel
}

fn after_go(kernel: &RuntimeKernel) -> (String, serde_json::Value) {
    crate::support::door::run(&kernel.program_turn(), "Runner", None, "GO", Value::Null).unwrap();
    let snapshot = kernel.program_turn().snapshot_trait("Runner", None);
    let entity = serde_json::to_value(&snapshot.entity).unwrap();
    (snapshot.state, entity["got"].clone())
}

const EMIT: &str = r#"{"emit": {"success": "DONE", "failure": "FAILED"}}"#;

fn options() -> serde_json::Value {
    from_json_str(EMIT).unwrap()
}

fn with_service(fail: bool) -> KernelConfig {
    let mut c = KernelConfig::new(crate::support::SCHEDULER);
    c.service_handler = Some(Arc::new(Llm { fail }));
    c
}

fn with_host(fail: bool) -> KernelConfig {
    let mut c = KernelConfig::new(crate::support::SCHEDULER);
    c.substrate_handler = Some(Arc::new(Host { fail }));
    c
}

#[test]
fn a_call_service_success_fires_its_success_event_with_the_result() {
    let k = kernel(
        json!(["call-service", "test-svc", "run", { "texts": ["a"] }, options()]),
        with_service(false),
    );
    let (state, got) = after_go(&k);
    assert_eq!(state, "done");
    assert_eq!(got, json!({ "value": { "embeddings": [1.0] } }));
}

#[test]
fn a_call_service_failure_fires_its_failure_event_with_the_error() {
    let k = kernel(
        json!(["call-service", "test-svc", "run", {}, options()]),
        with_service(true),
    );
    let (state, got) = after_go(&k);
    assert_eq!(state, "failed");
    assert_eq!(got, json!({ "error": "rate limited" }));
}

#[test]
fn control_a_call_service_without_emit_fires_nothing() {
    let k = kernel(
        json!(["call-service", "test-svc", "run", {}]),
        with_service(false),
    );
    assert_eq!(after_go(&k).0, "idle");
}

#[test]
fn a_substrate_op_success_fires_its_success_event_with_the_result() {
    let k = kernel(
        json!(["program/eval", { "name": "P", "typeContractVersion": 1, "orbitals": [] }, { "final": true }, options()]),
        with_host(false),
    );
    let (state, got) = after_go(&k);
    assert_eq!(state, "done");
    assert_eq!(got, json!({ "value": "ok" }));
}

#[test]
fn a_substrate_op_failure_carries_the_error_and_its_issues() {
    let k = kernel(
        json!(["program/eval", { "name": "P", "typeContractVersion": 1, "orbitals": [] }, options()]),
        with_host(true),
    );
    let (state, got) = after_go(&k);
    assert_eq!(state, "failed");
    assert_eq!(
        got,
        json!({ "error": "program/eval refused", "errors": ["ORB_X"] })
    );
}

#[test]
fn edge_a_substrate_op_on_a_server_with_no_host_fails_loudly() {
    let k = kernel(
        json!(["program/eval", { "name": "P", "typeContractVersion": 1, "orbitals": [] }, options()]),
        KernelConfig::new(crate::support::SCHEDULER),
    );
    let (state, got) = after_go(&k);
    assert_eq!(state, "failed");
    assert_eq!(
        got,
        json!({ "error": "no substrate host configured for program/eval", "errors": [{ "kind": "unavailable", "message": "no substrate host configured for program/eval" }], "kind": "unavailable" })
    );
}

// program/inputs, program/dispatch and persist/read-named (EXEC-AGENT-1): the shared vectors
// (`crates/runtime/tests/fixtures/agent-ports/vectors.json`) through the kernel. A dispatched vector's input is run
// by the kernel: the fixture's own transitions produce its answer (G-ORBITAL-CORE-478).
mod agent_ports {
    use super::*;
    use orbital_core_runtime::effects::response::EventResponse;
    use orbital_core_runtime::kernel::schedule::{RecordedMessage, Schedule};
    use parking_lot::Mutex;
    use serde_json::Value as Json;

    const VECTORS: &str = include_str!("../fixtures/agent-ports/vectors.json");

    fn norm(json: Json) -> Json {
        match json {
            Json::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => Json::from(f as i64),
                _ => Json::Number(n),
            },
            Json::Array(items) => Json::Array(items.into_iter().map(norm).collect()),
            Json::Object(map) => Json::Object(map.into_iter().map(|(k, v)| (k, norm(v))).collect()),
            other => other,
        }
    }

    fn as_value(json: &Json) -> Value {
        from_json_value::<Value>(&json).expect("a value")
    }

    /// Plays the host of a `program/dispatch`: a scripted response per event, answered raw as the host answers (the kernel shapes it).
    struct Dispatching {
        asked: Mutex<Vec<Vec<Value>>>,
        scripted: Json,
    }

    impl SubstrateHandler for Dispatching {
        fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
            assert_eq!(
                op, "program/dispatch",
                "the kernel asks its host for a dispatch and nothing else"
            );
            self.asked.lock().push(args.to_vec());
            let address = args[0].as_str().expect("a qualified address");
            let event = address.rsplit('.').next().expect("an event");
            let response: EventResponse =
                from_json_value(&self.scripted[event]).expect("a scripted response");
            Ok(as_value(
                &serde_json::to_value(&response).expect("serializes"),
            ))
        }
    }

    fn schema_with(fixture: &Json, effect: Json) -> OrbitalSchema {
        let mut fixture = fixture.clone();
        let chat = &mut fixture["schema"]["orbitals"][0]["traits"][0]["stateMachine"];
        chat["states"]
            .as_array_mut()
            .unwrap()
            .extend([json!({ "name": "done" }), json!({ "name": "failed" })]);
        chat["events"].as_array_mut().unwrap().extend([
            json!({ "key": "GO", "name": "Go" }),
            json!({ "key": "DONE", "name": "Done" }),
            json!({ "key": "FAILED", "name": "Failed" }),
        ]);
        chat["transitions"].as_array_mut().unwrap().extend([
            json!({ "from": "idle", "to": "idle", "event": "GO", "effects": [effect] }),
            json!({ "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] }),
            json!({ "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }),
        ]);
        from_json_value(&fixture["schema"]).expect("the vectors' schema")
    }

    fn play(fixture: &Json, case: &Json, host: Option<Arc<Dispatching>>) -> (String, Json) {
        play_with(fixture, case, host, options())
    }

    fn play_with(fixture: &Json, case: &Json, host: Option<Arc<Dispatching>>, call: Json) -> (String, Json) {
        let (kernel, _) = play_followed(fixture, case, host, call);
        let snapshot = kernel.program_turn().snapshot_trait("Chat", None);
        let entity = serde_json::to_value(&snapshot.entity).unwrap();
        (snapshot.state, norm(entity["got"].clone()))
    }

    /// `GO` run over the case's effect, on a kernel whose schedule is followed from before it.
    fn play_followed(fixture: &Json, case: &Json, host: Option<Arc<Dispatching>>, call: Json) -> (Arc<RuntimeKernel>, Arc<Schedule>) {
        let mut effect = vec![json!(case["op"])];
        effect.extend(case["args"].as_array().unwrap().iter().cloned());
        effect.push(call);
        let cache = Arc::new(InMemoryEntityCache::new());
        for row in fixture["rows"]["Note"].as_array().unwrap() {
            cache.create("Note", &as_value(row)).unwrap();
        }
        // Report: the shared corpus holds malformed calls whose run-time refusal is the vector's subject.
        let mut config = KernelConfig::new(crate::support::SCHEDULER);
        config.substrate_handler = host.map(|h| h as Arc<dyn SubstrateHandler>);
        config.load_check = orbital_core_runtime::config::LoadCheck::Report;
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            cache as Arc<dyn EntitySource>,
            config,
        );
        kernel
            .register_schema(schema_with(fixture, Json::Array(effect)))
            .unwrap();
        let schedule = Schedule::new();
        kernel.follow_schedule(schedule.clone(), "program");
        schedule.run_free();
        crate::support::door::run(&kernel.program_turn(), "Chat", None, "GO", Value::Null).unwrap();
        (kernel, schedule)
    }

    /// The addresses of the inputs the kernel ran besides `GO` and its completion. A message is recorded once its turn
    /// ends, so an expected one is waited for.
    fn ran_inputs(fixture: &Json, schedule: &Schedule, expected: bool) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ran: Vec<String> = schedule
                .recorded()
                .into_iter()
                .filter(|entry| entry.message() == RecordedMessage::Dispatch && !matches!(entry.event(), Some("GO" | "DONE" | "FAILED")))
                .map(|entry| {
                    let (trait_name, event) = (entry.trait_name().expect("a trait").to_string(), entry.event().expect("an event").to_string());
                    let orbital = fixture["schema"]["orbitals"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|o| o["traits"].as_array().unwrap().iter().any(|t| t["name"] == trait_name.as_str()))
                        .and_then(|o| o["name"].as_str())
                        .expect("the trait's orbital");
                    format!("{orbital}.{trait_name}.{event}")
                })
                .collect();
            if !expected || !ran.is_empty() {
                return ran;
            }
            assert!(std::time::Instant::now() < deadline, "the input was never run");
            std::thread::yield_now();
        }
    }

    #[test]
    fn every_shared_vector_emits_the_same_trace_through_the_kernel() {
        let fixture: Json = from_json_str(VECTORS).expect("the shared vectors parse");
        let cases = fixture["cases"].as_array().unwrap();
        assert!(
            cases.len() > 30,
            "the corpus carries the three operators with their controls"
        );
        for case in cases {
            let name = case["name"].as_str().unwrap_or_default();
            let host = Arc::new(Dispatching {
                asked: Mutex::new(Vec::new()),
                scripted: fixture["scripted"].clone(),
            });
            let dispatched = &case["dispatched"];
            // A dispatch that runs nothing is keyed here, so its key echo is checked too.
            let keyed_dispatch = case["op"] == "program/dispatch" && dispatched.is_null();
            let call = if keyed_dispatch { keyed(json!("v1")) } else { options() };
            let (kernel, schedule) = play_followed(&fixture, case, Some(host.clone()), call);
            let snapshot = kernel.program_turn().snapshot_trait("Chat", None);
            let entity = serde_json::to_value(&snapshot.entity).unwrap();
            let (state, mut got) = (snapshot.state, norm(entity["got"].clone()));
            if keyed_dispatch {
                let echoed = got.as_object_mut().and_then(|fields| fields.remove("key"));
                assert_eq!(echoed, Some(json!("v1")), "{name}: a keyed completion echoes its key");
            }
            let expect = &case["expect"];
            if expect["ok"] == true {
                assert_eq!(state, "done", "{name}");
                assert_eq!(got["value"], norm(expect["result"].clone()), "{name}");
                assert!(got.get("text").is_none(), "{name}: the answer carries the result once, no text copy: {got}");
                assert_eq!(got.as_object().map(|o| o.len()), Some(1), "{name}: the result only");
            } else {
                assert_eq!(state, "failed", "{name}");
                let mut failure = expect.clone();
                failure.as_object_mut().unwrap().remove("ok");
                assert_eq!(got, norm(failure), "{name}");
            }
            let wanted: Vec<String> = dispatched["address"].as_str().map(str::to_string).into_iter().collect();
            assert_eq!(ran_inputs(&fixture, &schedule, !wanted.is_empty()), wanted, "{name}: what the kernel ran");
            // `ADD_NOTE` records the payload it ran with and `CLEAR` is guarded on its own; `RUN` has no arm in `idle`.
            let added = if dispatched["address"] == "Desk.Chat.ADD_NOTE" { dispatched["payload"].clone() } else { Json::Null };
            assert_eq!(norm(entity["ran"].clone()), norm(added), "{name}: the payload the input ran with");
            assert!(host.asked.lock().is_empty(), "{name}: the host is never asked");
        }
    }

    #[test]
    fn every_dispatched_vector_is_run_by_the_kernel_when_unkeyed() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        for case in fixture["cases"].as_array().unwrap().iter().filter(|case| !case["dispatched"].is_null()) {
            let name = case["name"].as_str().unwrap_or_default();
            let host = Arc::new(Dispatching { asked: Mutex::new(Vec::new()), scripted: fixture["scripted"].clone() });
            let (state, got) = play(&fixture, case, Some(host.clone()));
            assert_eq!(state, "done", "{name}: {got}");
            assert_eq!(got["value"], norm(case["expect"]["result"].clone()), "{name}: the fixture's own input ran");
            assert!(host.asked.lock().is_empty(), "{name}: the host is never asked");
        }
    }

    #[test]
    fn edge_a_programs_own_dispatch_needs_no_host() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let case =
            json!({ "op": "program/dispatch", "args": ["Desk.Chat.ADD_NOTE", { "title": "x" }] });
        let (state, got) = play(&fixture, &case, None);
        assert_eq!(state, "done", "{got}");
        assert_eq!(
            got["value"],
            json!({ "ok": true, "emitted": [{ "event": "NOTE_ADDED", "payload": { "id": "n9" }, "external": true }, { "event": "TICK", "external": true }] })
        );
    }

    #[test]
    fn control_a_refused_dispatch_never_reaches_a_missing_host() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let case = json!({ "op": "program/dispatch", "args": ["Desk.Chat.SECRET", {}] });
        let (state, got) = play(&fixture, &case, None);
        assert_eq!(state, "done");
        assert_eq!(
            got["value"],
            json!({ "ok": false, "error": "'Desk.Chat.SECRET' is not a declared external input" })
        );
    }

    fn placed_as_client(fixture: &Json) -> Json {
        let mut fixture = fixture.clone();
        let orbital = &mut fixture["schema"]["orbitals"][0];
        orbital["traits"][0]["dispatch"] = json!("client");
        orbital["pages"] = json!([{ "name": "Desk", "path": "/desk", "traits": [{ "ref": "Chat" }] }]);
        fixture
    }

    // G-ORBITAL-CORE-188: a server's copy of a [client] trait a browser runs is never the one the viewer sees.
    #[test]
    fn a_server_dispatch_to_an_input_of_a_client_trait_a_browser_runs_is_refused_naming_why() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let case = json!({ "op": "program/dispatch", "args": ["Desk.Chat.ADD_NOTE", { "title": "x" }] });
        let host = Arc::new(Dispatching { asked: Mutex::new(Vec::new()), scripted: fixture["scripted"].clone() });
        let (state, got) = play(&placed_as_client(&fixture), &case, Some(host.clone()));
        assert_eq!(state, "done", "a refused dispatch answers the model, it does not fail the run: {got}");
        assert_eq!(got["value"]["ok"], json!(false), "{got}");
        assert!(got["value"]["error"].as_str().is_some_and(|e| e.contains("[client] trait") && e.contains("EXEC-DIST-1")), "{got}");
        assert!(host.asked.lock().is_empty(), "the host was never asked");
    }

    #[test]
    fn control_a_server_dispatch_to_an_input_of_a_server_trait_is_run() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let case = json!({ "op": "program/dispatch", "args": ["Desk.Chat.ADD_NOTE", { "title": "x" }] });
        let mut served = placed_as_client(&fixture);
        served["schema"]["orbitals"][0]["traits"][0]["dispatch"] = json!("server");
        let host = Arc::new(Dispatching { asked: Mutex::new(Vec::new()), scripted: fixture["scripted"].clone() });
        let (state, got) = play(&served, &case, Some(host.clone()));
        assert_eq!(state, "done", "{got}");
        assert_eq!(got["value"]["ok"], json!(true), "{got}");
        assert!(host.asked.lock().is_empty(), "the kernel runs it itself");
    }

    fn run_effect(fixture: &Json, effect: Json, payload: Json) -> (String, Json) {
        let cache = Arc::new(InMemoryEntityCache::new());
        for row in fixture["rows"]["Note"].as_array().unwrap() {
            cache.create("Note", &as_value(row)).unwrap();
        }
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            cache as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        kernel
            .register_schema(schema_with(fixture, effect))
            .unwrap();
        crate::support::door::run(&kernel.program_turn(), "Chat", None, "GO", as_value(&payload))
            .unwrap();
        let snapshot = kernel.program_turn().snapshot_trait("Chat", None);
        let entity = serde_json::to_value(&snapshot.entity).unwrap();
        (snapshot.state, norm(entity["got"].clone()))
    }

    // A binding that holds no value is null in an effect's data, whether or not its root is populated (EXEC-EVAL-9,
    // G-ORBITAL-CORE-207), so the call is judged by its own argument check.
    #[test]
    fn an_unresolved_binding_is_null_and_the_call_fails_its_own_argument_check() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        for (op, args, error) in [
            (
                "persist/read-named",
                json!(["@entity.unset"]),
                "persist/read-named: the entity name must be text",
            ),
            (
                "program/dispatch",
                json!(["@payload.address", {}]),
                "program/dispatch: the address must be text",
            ),
            (
                "program/inputs",
                json!([{ "select": [{ "event": "@payload.event" }] }]),
                "program/inputs: select must be a list of { event, payload? }",
            ),
        ] {
            let mut effect = vec![json!(op)];
            effect.extend(args.as_array().unwrap().iter().cloned());
            effect.push(options());
            let (state, got) = run_effect(&fixture, Json::Array(effect), json!({}));
            assert_eq!(state, "failed", "{op}");
            assert_eq!(got, json!({ "error": error }), "{op}");
        }
    }

    #[test]
    fn control_a_binding_the_payload_resolves_is_used() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let effect = json!(["persist/read-named", "@payload.entity", options()]);
        let (state, got) = run_effect(&fixture, effect, json!({ "entity": "Tag" }));
        assert_eq!(state, "done");
        assert_eq!(
            got["value"],
            json!({ "entity": "Tag", "count": 0, "rows": [] })
        );
    }

    fn keyed(key: Json) -> Json {
        let mut options = options();
        options["key"] = key;
        options
    }

    #[test]
    fn a_keyed_ops_completion_echoes_its_key_on_success() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let effect = json!(["persist/read-named", "Tag", keyed(json!("k1"))]);
        let (state, got) = run_effect(&fixture, effect, json!({}));
        assert_eq!(state, "done");
        assert_eq!(got["key"], json!("k1"));
        assert_eq!(
            got["value"],
            json!({ "entity": "Tag", "count": 0, "rows": [] })
        );
    }

    /// The request form of `program/dispatch`: a dispatch the host still runs, unlike a program's own plain one.
    fn keyed_request_dispatch() -> Json {
        let request = json!({ "orbital": "Desk", "targetTrait": "Chat", "event": "SECRET" });
        json!(["program/dispatch", "Desk.Chat.SECRET", { "title": "x" }, request, keyed(json!("k1"))])
    }

    #[test]
    fn a_keyed_ops_completion_echoes_its_key_on_failure() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let (state, got) = run_effect(&fixture, keyed_request_dispatch(), json!({}));
        assert_eq!(state, "failed");
        assert_eq!(
            got,
            json!({ "error": "no substrate host configured for program/dispatch", "errors": [{ "kind": "unavailable", "message": "no substrate host configured for program/dispatch" }], "kind": "unavailable", "key": "k1" })
        );
    }

    #[test]
    fn control_an_unkeyed_ops_completion_carries_no_key() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let effect = json!(["persist/read-named", "Tag", options()]);
        let (state, got) = run_effect(&fixture, effect, json!({}));
        assert_eq!(state, "done");
        assert_eq!(got.as_object().map(|o| o.contains_key("key")), Some(false));
    }

    #[test]
    fn edge_a_bound_key_is_echoed_resolved() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let effect = json!(["persist/read-named", "Tag", keyed(json!("@payload.k"))]);
        let (state, got) = run_effect(&fixture, effect, json!({ "k": "from-payload" }));
        assert_eq!(state, "done");
        assert_eq!(got["key"], json!("from-payload"));
    }

    /// `GO` runs a keyed request-form `program/dispatch` against a host answering through `Progress::Await`; `answer` settles its ask.
    fn keyed_dispatch_answered(
        answer: orbital_core_runtime::resumable::IoAnswer,
    ) -> (Option<String>, bool, String, Json) {
        keyed_op_answered(keyed_request_dispatch(), answer)
    }

    /// `GO` runs `effect` against a host answering through `Progress::Await`: the key and route its substrate ask
    /// carried, and the trait's state and `got` once `answer` settled the ask.
    fn keyed_op_answered(
        effect: Json,
        answer: orbital_core_runtime::resumable::IoAnswer,
    ) -> (Option<String>, bool, String, Json) {
        use orbital_core_runtime::resumable::{BlockingHost, IoRequest};
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let mut config = KernelConfig::new(crate::support::THREADS);
        config.substrate_handler = Some(Arc::new(orbital_core_runtime::resumable::HostAnswered)
            as Arc<dyn SubstrateHandler>);
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel
            .register_schema(schema_with(&fixture, effect))
            .unwrap();
        let asked = Arc::new(Mutex::new(None));
        let _sink = crate::support::hosted(&kernel, {
            let (asked, store) = (asked.clone(), store.clone());
            crate::support::answers(move |_: &_, request: &IoRequest| match request {
                IoRequest::Substrate { key, site, .. } => {
                    *asked.lock() = Some((
                        key.clone(),
                        site.as_ref()
                            .is_some_and(|s| s.emit.success.as_deref() == Some("DONE")),
                    ));
                    answer.clone()
                }
                other => BlockingHost {
                    source: store.as_ref(),
                    service: None,
                    substrate: None,
                }
                .answer(other),
            })
        });
        crate::support::door::run(&kernel.program_turn(), "Chat", None, "GO", Value::Null).unwrap();
        let (key, routed) = asked.lock().take().expect("GO asked its host for the op");
        let snapshot = kernel.program_turn().snapshot_trait("Chat", None);
        let entity = serde_json::to_value(&snapshot.entity).unwrap();
        (key, routed, snapshot.state, norm(entity["got"].clone()))
    }

    /// `GO` runs `effect` against a host answering through `Progress::Await`: the op and arguments of the substrate ask it made.
    fn substrate_ask_of(effect: Json) -> Option<(String, Vec<Value>)> {
        use orbital_core_runtime::resumable::{BlockingHost, IoAnswer, IoRequest};
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let mut config = KernelConfig::new(crate::support::THREADS);
        config.substrate_handler = Some(Arc::new(orbital_core_runtime::resumable::HostAnswered)
            as Arc<dyn SubstrateHandler>);
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel
            .register_schema(schema_with(&fixture, effect))
            .unwrap();
        let asked = Arc::new(Mutex::new(None));
        let _sink = crate::support::hosted(&kernel, {
            let (asked, store) = (asked.clone(), store.clone());
            crate::support::answers(move |_: &_, request: &IoRequest| match request {
                IoRequest::Substrate { op, args, .. } => {
                    *asked.lock() = Some((op.clone(), args.clone()));
                    IoAnswer::Substrate(Ok(Value::Null))
                }
                other => BlockingHost {
                    source: store.as_ref(),
                    service: None,
                    substrate: None,
                }
                .answer(other),
            })
        });
        crate::support::door::run(&kernel.program_turn(), "Chat", None, "GO", Value::Null).unwrap();
        let taken = asked.lock().take();
        taken
    }

    #[test]
    fn each_audio_and_sign_out_effect_is_one_substrate_ask_carrying_its_arguments() {
        let cases = [
            (
                json!(["audio/play-sound", "footstep"]),
                "audio/play-sound",
                vec![as_value(&json!("footstep"))],
            ),
            (
                json!(["audio/stop-sound", "footstep"]),
                "audio/stop-sound",
                vec![as_value(&json!("footstep"))],
            ),
            (json!(["audio/stop-sound"]), "audio/stop-sound", vec![]),
            (
                json!(["audio/change-music", "theme"]),
                "audio/change-music",
                vec![as_value(&json!("theme"))],
            ),
            (
                json!(["audio/stop-music", 250]),
                "audio/stop-music",
                vec![as_value(&json!(250))],
            ),
            (json!(["auth/sign-out"]), "auth/sign-out", vec![]),
        ];
        for (effect, op, args) in cases {
            assert_eq!(
                substrate_ask_of(effect.clone()),
                Some((op.to_string(), args)),
                "{effect}"
            );
        }
    }

    #[test]
    fn edge_an_audio_effect_missing_its_declared_operand_is_refused_at_load() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        for op in ["audio/change-music", "audio/stop-music"] {
            let kernel = RuntimeKernel::new(
                RuntimeEnvironment::Server,
                Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
                KernelConfig::new(crate::support::SCHEDULER),
            );
            let refusal = kernel
                .register_schema(schema_with(&fixture, json!([op])))
                .expect_err(op);
            assert!(format!("{refusal:?}").contains("ORB_LOAD_ARITY"), "{op}: {refusal:?}");
        }
    }

    #[test]
    fn control_a_pure_effect_makes_no_substrate_ask() {
        assert_eq!(substrate_ask_of(json!(["set", "@entity.got", 1])), None);
    }

    #[test]
    fn a_keyed_ask_the_host_defers_commits_without_its_completion() {
        let (key, routed, state, got) =
            keyed_dispatch_answered(orbital_core_runtime::resumable::IoAnswer::ServiceDeferred);
        assert_eq!(
            key.as_deref()
                .map(orbital_core_runtime::resumable::program_call_key),
            Some("k1"),
            "the ask carries its key"
        );
        assert!(
            routed,
            "the ask carries the call site its completion dispatches to"
        );
        assert_eq!(
            state, "idle",
            "the completion arrives as a dispatch of its own, not in this one"
        );
        assert_eq!(got, Json::Null);
    }

    #[test]
    fn control_a_keyed_ask_answered_in_place_completes_inside_the_dispatch() {
        let mut response = EventResponse::from_process_results(&[], "Notes", "ADD_NOTE");
        response.transitioned = true;
        let answer = orbital_core_runtime::resumable::IoAnswer::Substrate(Ok(as_value(
            &serde_json::to_value(&response).unwrap(),
        )));
        let (_, _, state, got) = keyed_dispatch_answered(answer);
        assert_eq!(state, "done");
        assert_eq!(got["key"], json!("k1"));
        assert_eq!(got["value"], json!({ "ok": true, "emitted": [] }));
    }

    #[test]
    fn a_keyed_substrate_op_the_host_defers_commits_without_its_completion() {
        let effect = json!(["program/eval", { "name": "App", "typeContractVersion": 1, "orbitals": [] }, keyed(json!("k1"))]);
        let (key, routed, state, got) = keyed_op_answered(
            effect,
            orbital_core_runtime::resumable::IoAnswer::ServiceDeferred,
        );
        assert_eq!(
            key.as_deref()
                .map(orbital_core_runtime::resumable::program_call_key),
            Some("k1"),
            "the substrate ask carries its key"
        );
        assert!(routed, "and the call site its completion dispatches to");
        assert_eq!(
            state, "idle",
            "the answer arrives later as a dispatch of its own"
        );
        assert_eq!(got, Json::Null);
    }

    #[test]
    fn control_an_unkeyed_substrate_op_is_answered_inline() {
        let effect = json!(["program/eval", { "name": "App", "typeContractVersion": 1, "orbitals": [] }, options()]);
        let answer = orbital_core_runtime::resumable::IoAnswer::Substrate(Ok(as_value(
            &json!({ "valid": true }),
        )));
        let (key, routed, state, got) = keyed_op_answered(effect, answer);
        assert_eq!(
            (key, routed),
            (None, false),
            "an unkeyed ask carries neither key nor site"
        );
        assert_eq!(
            state, "done",
            "its completion fires inside the asking dispatch"
        );
        assert_eq!(
            got,
            json!({ "value": { "valid": true } }),
            "with no key beside the result"
        );
    }

    fn read_as(user: Json) -> Json {
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "Policy",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": {
                    "name": "Ticket", "persistence": "persistent",
                    "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }],
                    "read_policy": ["=", ["object/get", "@entity", "owner"], "@user.id"]
                },
                "traits": [{
                    "name": "Reader", "linkedEntity": "Ticket",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["persist/read-named", "Ticket", options()]] },
                            { "from": "idle", "to": "done", "event": "DONE", "effects": [["set", "@entity.got", "@payload"]] },
                            { "from": "idle", "to": "failed", "event": "FAILED", "effects": [["set", "@entity.got", "@payload"]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        let cache = Arc::new(InMemoryEntityCache::new());
        for row in [
            json!({ "id": "t1", "owner": "u1" }),
            json!({ "id": "t2", "owner": "u2" }),
            json!({ "id": "t3", "owner": "u1" }),
        ] {
            cache
                .write("Ticket", row["id"].as_str().unwrap(), &as_value(&row))
                .unwrap();
        }
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            cache as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        kernel.register_schema(schema).unwrap();
        crate::support::identity::enable(&kernel, &[]);
        crate::support::identity::sign_in(&kernel.program_turn(), user["id"].as_str().unwrap(), json!({}));
        crate::support::door::run(&kernel.program_turn(), "Reader", None, "GO", Value::Null).unwrap();
        let entity = serde_json::to_value(&kernel.program_turn().snapshot_trait("Reader", None).entity).unwrap();
        norm(entity["got"].clone())
    }

    #[test]
    fn a_named_read_returns_only_the_rows_the_viewer_may_read() {
        assert_eq!(
            read_as(json!({ "id": "u1" }))["value"],
            json!({ "entity": "Ticket", "count": 2, "rows": [{ "id": "t1", "owner": "u1" }, { "id": "t3", "owner": "u1" }] })
        );
        assert_eq!(
            read_as(json!({ "id": "u2" }))["value"],
            json!({ "entity": "Ticket", "count": 1, "rows": [{ "id": "t2", "owner": "u2" }] })
        );
    }

    #[test]
    fn control_a_viewer_who_owns_nothing_reads_no_rows() {
        let read = read_as(json!({ "id": "u3" }));
        assert_eq!(
            read["value"],
            json!({ "entity": "Ticket", "count": 0, "rows": [] })
        );
        assert!(read.get("text").is_none(), "no text copy of the result: {read}");
    }

    /// A host that records every ask and answers each with what `answer` gives.
    struct Recording {
        asked: Mutex<Vec<(String, Json)>>,
        answer: fn(&str, &Json) -> Json,
    }

    impl SubstrateHandler for Recording {
        fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
            let args = norm(serde_json::to_value(args).unwrap());
            self.asked.lock().push((op.to_string(), args.clone()));
            Ok(as_value(&(self.answer)(op, &args)))
        }
    }

    fn run_hosted(fixture: &Json, effect: Json, host: Option<Arc<Recording>>) -> (String, Json) {
        let mut config = KernelConfig::new(crate::support::SCHEDULER);
        config.substrate_handler = host.map(|h| h as Arc<dyn SubstrateHandler>);
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            config,
        );
        kernel
            .register_schema(schema_with(fixture, effect))
            .unwrap();
        crate::support::door::run(&kernel.program_turn(), "Chat", None, "GO", Value::Null).unwrap();
        let snapshot = kernel.program_turn().snapshot_trait("Chat", None);
        (
            snapshot.state,
            norm(serde_json::to_value(&snapshot.entity).unwrap()["got"].clone()),
        )
    }

    #[test]
    fn an_inbound_dispatch_is_answered_by_the_kernel_and_asks_the_host_nothing() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let host = Arc::new(Recording {
            asked: Mutex::new(Vec::new()),
            answer: |_, _| json!({ "status": 202, "body": "queued" }),
        });
        let effect = json!(["program/dispatch", { "inbound": "github", "body": "{}", "headers": { "x-sig": "s" } }, options()]);
        let (state, got) = run_hosted(&fixture, effect, Some(host.clone()));
        assert_eq!(state, "done", "{got}");
        assert_eq!(got["value"], json!({ "status": 404, "body": "{\"error\":\"Unknown hook provider: github\"}" }));
        assert!(host.asked.lock().is_empty(), "no host is asked to deliver");
        let refused =
            json!(["program/dispatch", { "inbound": "github", "verb": "POST" }, options()]);
        let host = Arc::new(Recording {
            asked: Mutex::new(Vec::new()),
            answer: |_, _| json!(null),
        });
        let (state, _) = run_hosted(&fixture, refused, Some(host.clone()));
        assert_eq!(
            state, "failed",
            "control: a malformed delivery fails before the host is asked"
        );
        assert!(host.asked.lock().is_empty());
    }

    fn naming_a_session() -> [(Json, &'static str); 2] {
        [
            (json!(["program/dispatch", { "inbound": "github", "body": "{}", "headers": {}, "clientId": "tab-1" }, options()]), "mailbox"),
            (json!(["program/inputs", { "state": "Desk", "session": "tab-1" }, options()]), "introspect"),
        ]
    }

    /// EXEC-BOUND-7: only a grant line lets a step name another session, a program step included.
    #[test]
    fn q4_a_program_step_naming_a_session_without_the_grant_is_denied() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        for (effect, key) in naming_a_session() {
            let (state, got) = run_hosted(&fixture, effect, None);
            assert_eq!(state, "failed", "{got}");
            assert!(got["error"].as_str().is_some_and(|error| error.contains(key)), "{got}");
        }
    }

    #[test]
    fn control_q4_the_granted_program_step_names_the_session() {
        let mut fixture: Json = from_json_str(VECTORS).unwrap();
        fixture["schema"]["orbitals"][0]["osGrants"] = json!({ "proc": [
            { "target": "mailbox", "kinds": ["post"] },
            { "target": "introspect", "kinds": ["read"] }
        ] });
        for (effect, _) in naming_a_session() {
            let (state, got) = run_hosted(&fixture, effect, None);
            assert_eq!(state, "done", "{got}");
        }
    }

    #[test]
    fn a_dispatch_event_request_asks_the_host_with_its_options_and_answers_what_it_answers() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let host = Arc::new(Recording {
            asked: Mutex::new(Vec::new()),
            answer: |_, _| json!({ "success": true, "transitioned": false }),
        });
        let request = json!({ "wire": true, "orbital": "Desk", "targetTrait": "Chat", "event": "SECRET", "viewer": { "id": "u1" } });
        let effect = json!(["program/dispatch", "Desk.Chat.SECRET", { "title": "x" }, request.clone(), options()]);
        let (state, got) = run_hosted(&fixture, effect, Some(host.clone()));
        assert_eq!(state, "done", "{got}");
        assert_eq!(
            got["value"],
            json!({ "success": true, "transitioned": false, "failure": "no transition" })
        );
        assert_eq!(
            host.asked.lock().clone(),
            [(
                "program/dispatch".to_string(),
                json!(["Desk.Chat.SECRET", { "title": "x" }, request])
            )],
            "an event request is not restricted to declared inputs: the host routes its options"
        );
        let host = Arc::new(Recording {
            asked: Mutex::new(Vec::new()),
            answer: |_, _| json!(null),
        });
        let (state, refused) = run_hosted(
            &fixture,
            json!(["program/dispatch", "Desk.Chat.SECRET", {}, { "verb": "POST", "orbital": "Desk", "event": "SECRET" }, options()]),
            Some(host.clone()),
        );
        assert_eq!(
            (state.as_str(), refused["error"].clone()),
            (
                "failed",
                json!("program/dispatch: unsupported option \"verb\"")
            )
        );
        assert!(
            host.asked.lock().is_empty(),
            "control: a refused option asks nothing"
        );
    }

    #[test]
    fn program_inputs_answers_the_hosts_last_trace_steps() {
        let ungranted: Json = from_json_str(VECTORS).unwrap();
        let mut fixture = ungranted.clone();
        fixture["schema"]["orbitals"][0]["osGrants"] = json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] });
        let host = Arc::new(Recording {
            asked: Mutex::new(Vec::new()),
            answer: |_, _| json!([{ "seq": 1 }]),
        });
        let (state, got) = run_hosted(
            &fixture,
            json!(["program/inputs", { "trace": 2 }, options()]),
            Some(host.clone()),
        );
        assert_eq!(state, "done", "{got}");
        assert_eq!(got["value"]["trace"], json!([{ "seq": 1 }]));
        assert_eq!(
            host.asked.lock().clone(),
            [("program/inputs".to_string(), json!([{ "trace": 2 }]))],
            "only the trace is asked of the host"
        );
        let (_, plain) = run_hosted(&fixture, json!(["program/inputs", options()]), None);
        for key in ["state", "stats", "trace"] {
            assert!(
                plain["value"].get(key).is_none(),
                "control: no option, no {key}: {plain}"
            );
        }
        let (state, hostless) = run_hosted(
            &fixture,
            json!(["program/inputs", { "trace": 1 }, options()]),
            None,
        );
        assert_eq!(
            (state.as_str(), hostless["error"].clone()),
            (
                "failed",
                json!("no substrate host configured for program/inputs")
            )
        );
        let unasked = Arc::new(Recording {
            asked: Mutex::new(Vec::new()),
            answer: |_, _| json!([{ "seq": 1 }]),
        });
        let (state, refused) = run_hosted(&ungranted, json!(["program/inputs", { "trace": 1 }, options()]), Some(unasked.clone()));
        assert_eq!((state.as_str(), refused["kind"].clone()), ("failed", json!("denied")), "control: no introspect grant reads no trace: {refused}");
        assert!(unasked.asked.lock().is_empty(), "a refused trace asks the host nothing");
    }

    /// `Desk.Chat` moves idle -> busy on `GO`, whose effect reads the running states; `STAY` fires nothing.
    fn state_reading_kernel() -> Arc<RuntimeKernel> {
        let schema: OrbitalSchema = from_json_value(&json!({
            "name": "Desk",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "got", "type": "string" }] },
                "traits": [{
                    "name": "Chat", "linkedEntity": "Note",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "busy" }],
                        "transitions": [
                            { "from": "idle", "to": "busy", "event": "GO", "effects": [["program/inputs", { "state": "Desk" }, { "emit": { "success": "READ" } }]] },
                            { "from": "busy", "to": "busy", "event": "STAY", "effects": [["program/inputs", { "state": "Desk" }, { "emit": { "success": "READ" } }]] },
                            { "from": "busy", "to": "busy", "event": "READ", "effects": [["set", "@entity.got", ["json/stringify", "@payload.value"]]] }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        kernel.register_schema(schema).unwrap();
        kernel
    }

    #[test]
    fn an_effect_reading_the_states_sees_the_transition_it_belongs_to_committed() {
        let kernel = state_reading_kernel();
        crate::support::door::run(&kernel.program_turn(), "Chat", None, "GO", Value::Null).unwrap();
        let snapshot = kernel.program_turn().snapshot_trait("Chat", None);
        let got: Json = from_json_str(
            serde_json::to_value(&snapshot.entity).unwrap()["got"]
                .as_str()
                .unwrap_or("null"),
        )
        .unwrap();
        let chat = got["state"]["traits"]
            .as_array()
            .and_then(|t| t.iter().find(|t| t["trait"] == "Chat").cloned())
            .unwrap_or(Json::Null);
        assert_eq!(
            chat["state"],
            json!("busy"),
            "the effect ran after its transition committed: {got}"
        );
    }

    #[test]
    fn control_an_event_that_fires_nothing_reads_nothing() {
        let kernel = state_reading_kernel();
        crate::support::door::run(&kernel.program_turn(), "Chat", None, "STAY", Value::Null).unwrap();
        let snapshot = kernel.program_turn().snapshot_trait("Chat", None);
        assert_eq!(snapshot.state, "idle");
        assert!(
            serde_json::to_value(&snapshot.entity).unwrap()["got"].is_null(),
            "no effect ran"
        );
    }

    #[test]
    fn a_forked_session_reads_the_registered_traits_and_its_own_running_instances() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let parent = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>,
            KernelConfig::new(crate::support::SCHEDULER),
        );
        parent
            .register_schema(schema_with(&fixture, json!(["program/inputs", { "stats": true }, options()])))
            .unwrap();
        crate::support::door::run(&parent.program_turn(), "Chat", None, "GO", Value::Null).unwrap();
        let fork = parent
            .fork_session(Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>, KernelConfig::new(crate::support::SCHEDULER))
            .unwrap();
        crate::support::door::run(&fork.program_turn(), "Chat", None, "GO", Value::Null).unwrap();
        let read = |kernel: &RuntimeKernel| {
            norm(serde_json::to_value(&kernel.program_turn().snapshot_trait("Chat", None).entity).unwrap()["got"].clone())["value"]["stats"].clone()
        };
        let (parent_stats, fork_stats) = (read(&parent), read(&fork));
        assert!(parent_stats["registeredTraits"].as_f64().unwrap() > 0.0, "{parent_stats}");
        assert_eq!(fork_stats["registeredTraits"], parent_stats["registeredTraits"]);
        assert_eq!(fork_stats["registeredSchemas"], parent_stats["registeredSchemas"]);
        assert!(fork_stats["activeInstances"].as_f64().unwrap() > 0.0, "{fork_stats}");
    }

    #[test]
    fn program_inputs_answers_the_orbitals_running_states_and_the_counters() {
        let fixture: Json = from_json_str(VECTORS).unwrap();
        let (state, got) = run_hosted(
            &fixture,
            json!(["program/inputs", { "state": "Desk", "stats": true }, options()]),
            None,
        );
        assert_eq!(state, "done", "{got}");
        let result = &got["value"];
        assert_eq!(result["state"]["orbital"], "Desk");
        let chat = result["state"]["traits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["trait"] == "Chat")
            .cloned()
            .unwrap_or(Json::Null);
        assert_eq!(
            (chat["entityId"].clone(), chat["state"].clone()),
            (json!("singleton"), json!("idle")),
            "{result}"
        );
        assert_eq!(result["stats"]["registeredSchemas"], 1);
        assert!(result["stats"]["registeredTraits"].as_f64().unwrap() > 0.0, "{result}");
        assert!(result["stats"]["activeInstances"].as_f64().unwrap() > 0.0, "{result}");
        let (state, unknown) = run_hosted(
            &fixture,
            json!(["program/inputs", { "state": "Nowhere" }, options()]),
            None,
        );
        assert_eq!(
            (state.as_str(), unknown["error"].clone()),
            (
                "failed",
                json!("program/inputs: 'Nowhere' is not a registered orbital")
            )
        );
    }
}

// A substrate operator's arguments reach its host with their bindings resolved, as the JS executor resolves them
// (`resolveEffectArgs`). Pins the `Effect::Custom` path of `exec_leaf_effect`, which passes `do_custom` the raw args.
mod substrate_arguments {
    use super::*;
    use parking_lot::Mutex;

    struct Recording {
        seen: Mutex<Vec<Vec<Value>>>,
    }

    impl SubstrateHandler for Recording {
        fn run(&self, _op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
            self.seen.lock().push(args.to_vec());
            Ok(Value::string("ok"))
        }
    }

    #[test]
    fn a_binding_in_a_substrate_operator_argument_is_resolved_before_the_host_sees_it() {
        let host = Arc::new(Recording {
            seen: Mutex::new(Vec::new()),
        });
        let mut config = KernelConfig::new(crate::support::SCHEDULER);
        config.substrate_handler = Some(host.clone() as Arc<dyn SubstrateHandler>);
        let k = kernel(
            json!(["program/eval", "@payload.program", { "nested": "@payload.program" }, options()]),
            config,
        );
        crate::support::door::run(&k.program_turn(), "Runner", None, "GO", as_value_of(json!({ "program": "p" })))
            .unwrap();
        assert_eq!(
            *host.seen.lock(),
            vec![vec![
                Value::string("p"),
                from_json_value::<Value>(&json!({ "nested": "p" })).unwrap()
            ]]
        );
    }

    fn as_value_of(json: serde_json::Value) -> Value {
        from_json_value::<Value>(&json).unwrap()
    }
}

struct DownStore(&'static str);

impl EntitySource for DownStore {
    fn read(&self, _: &str, _: &str) -> Result<std::sync::Arc<Value>, String> {
        Err(self.0.to_string())
    }
    fn write(&self, _: &str, _: &str, _: &Value) -> Result<Value, String> {
        Err(self.0.to_string())
    }
    fn create(&self, _: &str, _: &Value) -> Result<Value, String> {
        Err(self.0.to_string())
    }
    fn delete(&self, _: &str, _: &str) -> Result<(), String> {
        Err(self.0.to_string())
    }
    fn clear(&self) -> Result<(), String> { Ok(()) }
    fn count(&self) -> Result<usize, String> {
        Ok(0)
    }
    fn list(&self, _: &str) -> Result<Vec<std::sync::Arc<Value>>, String> {
        Err(self.0.to_string())
    }
}

fn fetch_failure(effect: serde_json::Value, store: Arc<dyn EntitySource>) -> serde_json::Value {
    let k = kernel_over(effect, KernelConfig::new(crate::support::SCHEDULER), store);
    let (state, got) = after_go(&k);
    assert_eq!(state, "failed", "{got}");
    got
}

#[test]
fn a_fetch_store_error_carries_the_message_and_no_code() {
    let got = fetch_failure(
        json!(["fetch", "Run", options()]),
        Arc::new(DownStore("store is down")),
    );
    assert_eq!(got, json!({ "error": "store is down" }));
}

#[test]
fn a_fetch_by_id_miss_carries_the_not_found_code() {
    let effect = json!(["fetch", "Run", { "id": "missing", "emit": { "success": "DONE", "failure": "FAILED" } }]);
    let got = fetch_failure(effect, Arc::new(InMemoryEntityCache::new()));
    assert_eq!(
        got,
        json!({ "error": "Run missing not found", "code": "not-found" })
    );
}

#[test]
fn control_a_fetch_error_that_merely_reads_like_a_denial_carries_no_code() {
    let words = "@Read denied: the declared access policy for `Run` rejected this row";
    let got = fetch_failure(
        json!(["fetch", "Run", options()]),
        Arc::new(DownStore(words)),
    );
    assert_eq!(got, json!({ "error": words }));
}

// G-ORB-334 / EXEC-FETCH-3: a fetch the entity's read policy refuses completes `denied`, not as a bare store error.
fn fetch_as_viewer(policies: serde_json::Value) -> orbital_core_base::effect_types::EffectResult {
    use orbital_core_base::effect_types::Effect;
    let k = kernel_with_policies(
        json!(["fetch", "Run", options()]),
        KernelConfig::new(crate::support::SCHEDULER),
        Arc::new(InMemoryEntityCache::new()),
        policies,
    );
    let start = orbital_core_runtime::kernel::viewer_dispatch::isolated_step_start("Runner".into(), None, "GO".into(), Value::Null, None, None);
    let outcomes = crate::support::door::run_start(&k.host_turn(Some("viewer")), None, start).unwrap();
    outcomes
        .into_iter()
        .find(|(name, _)| name == "Runner")
        .expect("the step is reported")
        .1
        .effect_results
        .into_iter()
        .find(|r| matches!(r.effect, Effect::Fetch { .. }))
        .expect("the fetch is reported")
}

#[test]
fn a_fetch_the_read_policy_refuses_completes_denied() {
    use orbital_core_base::bus_event::ServerEffectCode;
    use orbital_core_base::effect_types::EffectOutcome;
    let fetch = fetch_as_viewer(json!({ "persistence": "persistent", "create_policy": true }));
    assert!(matches!(fetch.outcome, EffectOutcome::Failed), "{fetch:?}");
    assert_eq!(fetch.code, Some(ServerEffectCode::Denied), "{fetch:?}");
}

#[test]
fn control_a_fetch_the_read_policy_admits_is_executed() {
    use orbital_core_base::effect_types::EffectOutcome;
    let fetch = fetch_as_viewer(json!({ "persistence": "persistent", "read_policy": true }));
    assert!(matches!(fetch.outcome, EffectOutcome::Executed), "{fetch:?}");
}

// G-CROSS-935: an inbound whose handler asks a keyed `program/dispatch` is answered by the dispatch run for it.
mod inbound_wait_over_a_keyed_dispatch {
    use super::*;
    use orbital_core_runtime::os_host::completion::{CompletionAnswerer, CompletionDone, KernelCompletionSink, OsCompletionSink};
    use orbital_core_runtime::resumable::{BlockingHost, IoAnswer, IoRequest};
    use std::sync::{mpsc, OnceLock};

    /// The handler's keyed `program/dispatch`: the request form is run by the host, the plain form by the kernel.
    fn asks_host() -> serde_json::Value {
        json!(["program/dispatch", "Hooks.Hook.LATER", {}, { "orbital": "Hooks", "targetTrait": "Hook", "event": "LATER" }, { "key": "up-1", "emit": { "success": "DONE" } }])
    }

    fn program(ask: serde_json::Value) -> OrbitalSchema {
        from_json_value(&json!({
            "name": "HookApp", "inbound": ["h"], "typeContractVersion": 1,
            "orbitals": [{
                "name": "Hooks",
                "entity": { "name": "Req", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Hook", "linkedEntity": "Req",
                    "emits": [{ "event": "ANSWERED" }, { "event": "ASKED" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HOOK", "inbound": { "name": "h", "answers": "ANSWERED" } }, { "key": "LATER", "input": true }, { "key": "DONE" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "HOOK", "effects": [ask] },
                            { "from": "idle", "to": "idle", "event": "DONE", "effects": [["emit", "ASKED", {}]] },
                            { "from": "idle", "to": "idle", "event": "LATER", "effects": [["emit", "ANSWERED", { "status": 200, "body": "{\"later\":true}" }]] }] } }] }]
        }))
        .expect("a program")
    }

    /// The hook delivered while its handler's keyed `program/dispatch` runs on a host thread: `dispatching` is whether
    /// that thread runs `Hook.LATER` (which answers) before it settles the ask.
    fn delivered(dispatching: bool) -> orbital_core_base::inbound::InboundAnswer {
        let mut config = KernelConfig::new(crate::support::THREADS);
        config.substrate_handler = Some(Arc::new(orbital_core_runtime::resumable::HostAnswered) as Arc<dyn SubstrateHandler>);
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), config);
        kernel.register_schema(program(asks_host())).expect("registered");
        let (gate, opened) = mpsc::channel::<()>();
        let opened = std::sync::Mutex::new(Some(opened));
        let sink_cell: Arc<OnceLock<Arc<KernelCompletionSink>>> = Arc::default();
        let answer: Arc<dyn CompletionAnswerer> = {
            let (kernel, sink_cell, store) = (kernel.clone(), sink_cell.clone(), store.clone());
            crate::support::answers(move |_: &_, request: &IoRequest| match request {
                IoRequest::Substrate { key: Some(key), site: Some(site), asker, .. } => {
                    let (kernel, sink_cell, key, site, lineage) = (kernel.clone(), sink_cell.clone(), key.clone(), site.clone(), asker.lineage().cloned());
                    let opened = opened.lock().unwrap().take().expect("one ask");
                    std::thread::spawn(move || {
                        let _ = opened.recv();
                        if dispatching {
                            // As a host answering the ask posts it: in the asker's lineage (EXEC-INBOUND-1).
                            let start = orbital_core_runtime::kernel::viewer_dispatch::event_start("Hook".into(), None, "LATER".into(), Value::Null, None, None, None);
                            let posted = orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch::new(None, lineage, start);
                            let reply = kernel.program_turn().send_program_dispatch(posted).ok().expect("the program's mailbox took it");
                            reply.wait().expect("the host's dispatch ran");
                        }
                        let sink = sink_cell.get().expect("the sink is installed");
                        sink.settle(&site, &key, Ok(from_json_value(&json!({ "ok": true })).unwrap()));
                    });
                    IoAnswer::ServiceDeferred
                }
                other => BlockingHost { source: store.as_ref(), service: None, substrate: None }.answer(other),
            })
        };
        let done: Arc<CompletionDone> = Arc::new(|_, _, _, _, _| {});
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), answer.clone(), done));
        sink_cell.set(sink.clone()).ok().expect("set once");
        sink.clone().attached();

        let route = kernel.inbound_route("h").expect("served");
        let wait = kernel.await_inbound(&route);
        let start = orbital_core_runtime::kernel::inbound::inbound_start(kernel.clone(), route.clone(), Vec::new(), String::new(), None, None);
        let delivering = orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch::new(None, Some(wait.lineage()), start);
        let outcomes = kernel
            .program_turn()
            .post_dispatch(delivering, orbital_core_runtime::kernel::viewer_dispatch::PostTo::Program)
            .wait()
            .expect("the delivering dispatch ran");
        assert!(!RuntimeKernel::inbound_answered(&route, &outcomes), "the handler asked and did not answer: {outcomes:?}");
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(10))));
            gate.send(()).expect("the host thread waits on its gate");
            waiting.join().expect("the wait ended")
        })
    }

    #[test]
    fn an_inbound_whose_handler_asks_a_keyed_program_dispatch_that_answers_is_answered() {
        let answer = delivered(true);
        assert_eq!((answer.status, answer.body.as_str()), (200, r#"{"later":true}"#));
    }

    #[test]
    fn an_inbound_whose_handler_asks_a_plain_keyed_self_dispatch_is_answered_by_the_kernel() {
        let store = Arc::new(InMemoryEntityCache::new()) as Arc<dyn EntitySource>;
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, store.clone(), KernelConfig::new(crate::support::THREADS));
        let plain = json!(["program/dispatch", "Hooks.Hook.LATER", {}, { "key": "up-1", "emit": { "success": "DONE" } }]);
        kernel.register_schema(program(plain)).expect("registered");
        let handles = Arc::new(orbital_core_runtime::os_host::OsHandles::default());
        let native = Arc::new(orbital_core_runtime::native_host::NativeHost::new(
            store,
            Arc::new(orbital_core_runtime::credentials::Credentials::from_env(Default::default())),
            orbital_core_runtime::os_host::OsGrants::default(),
            handles.clone(),
        ));
        let done: Arc<CompletionDone> = Arc::new(|_, _, _, _, _| {});
        let sink = Arc::new(KernelCompletionSink::new(kernel.clone(), native, done));
        handles.completions.set_sink(sink.clone());

        let route = kernel.inbound_route("h").expect("served");
        let wait = kernel.await_inbound(&route);
        let start = orbital_core_runtime::kernel::inbound::inbound_start(kernel.clone(), route.clone(), Vec::new(), String::new(), None, None);
        let delivering = orbital_core_runtime::kernel::viewer_dispatch::ViewerDispatch::new(None, Some(wait.lineage()), start);
        let outcomes = kernel
            .program_turn()
            .post_dispatch(delivering, orbital_core_runtime::kernel::viewer_dispatch::PostTo::Program)
            .wait()
            .expect("the delivering dispatch ran");
        assert!(!RuntimeKernel::inbound_answered(&route, &outcomes), "the handler asked and did not answer: {outcomes:?}");
        let answer = wait.answer(&outcomes, || false, Some(std::time::Duration::from_secs(10)));
        assert_eq!((answer.status, answer.body.as_str()), (200, r#"{"later":true}"#));
    }

    #[test]
    fn control_an_inbound_whose_handler_queues_nothing_is_unanswered() {
        let answer = delivered(false);
        let body: serde_json::Value = from_json_str(&answer.body).unwrap();
        assert_eq!(answer.status, 500);
        assert_eq!(
            (body["code"].as_str(), body["trait"].as_str(), body["event"].as_str()),
            (Some("inbound-unanswered"), Some("Hook"), Some("HOOK"))
        );
    }
}
