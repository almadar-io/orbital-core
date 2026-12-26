// A client executor delegates exactly the `runsOn: server` effects; twin of almadar-runtime `effect-runs-on.test.ts`.

use crate::support::door;
use {orbital_core_base::effect_types::{Effect, PersistOperation, RuntimeEnvironment}, orbital_core_runtime::effects::{EffectDelegate, EffectExecutor}, orbital_core_base::runs_on::{RunsOn, EFFECT_SITES}};
use orbital_core_eval::evaluator::BindingContext;
use orbital_core_base::value::Value;
use parking_lot::Mutex;
use std::sync::Arc;

#[derive(Default)]
struct Recorder(Mutex<Vec<String>>);

impl EffectDelegate for Recorder {
    fn delegate(&self, effect: &Effect, target: RuntimeEnvironment) -> Result<(), String> {
        assert_eq!(target, RuntimeEnvironment::Server);
        self.0.lock().push(effect.operator().to_string());
        Ok(())
    }
}

fn custom(name: &str) -> Effect {
    Effect::Custom {
        name: name.into(),
        args: vec![],
        key: None,
        emit: None,
    }
}

fn run(env: RuntimeEnvironment, effects: &[Effect]) -> Vec<String> {
    let rec = Arc::new(Recorder::default());
    let exec = EffectExecutor::new(env).with_delegate(rec.clone());
    for e in effects {
        exec.execute(e, &BindingContext::new());
    }
    let out = rec.0.lock().clone();
    out
}

fn server_ops() -> Vec<Effect> {
    let mut out = vec![
        Effect::Persist {
            operation: PersistOperation::Create,
            entity_type: "T".into(),
            data: Value::Null,
            id: None,
            emit: None,
            guard: None,
            before: false,
        },
        Effect::Fetch {
            entity_type: "T".into(),
            entity_name: None,
            id: None,
            filter: None,
            limit: None,
            offset: None,
            order_by: None,
            include: None,
            deliver: orbital_core_base::effect_types::FetchDeliver::Rows,
            total: None,
            nearest: None,
            key: None,
            emit: None,
        },
        Effect::CallService {
            service: "s".into(),
            method: "m".into(),
            args: Value::Null,
            key: None,
            emit: None,
        },
        Effect::CancelCall { key: Value::String("k".into()) },
    ];
    out.extend(
        EFFECT_SITES
            .iter()
            .filter(|(n, s)| {
                *s == RunsOn::Server
                    && !["fetch", "call-service", "cancel-call", "persist"].contains(n)
            })
            .map(|(n, _)| custom(n)),
    );
    out
}

#[test]
fn a_client_delegates_every_server_effect_including_the_ones_it_has_no_variant_for() {
    let delegated = run(RuntimeEnvironment::Client, &server_ops());
    let mut expected: Vec<String> = EFFECT_SITES
        .iter()
        .filter(|(_, s)| *s == RunsOn::Server)
        .map(|(n, _)| n.to_string())
        .collect();
    expected.sort();
    let mut got = delegated.clone();
    got.sort();
    assert_eq!(got, expected);
}

#[test]
fn a_client_runs_client_and_any_effects_itself() {
    let local = [
        Effect::Emit {
            event: "E".into(),
            payload: Value::Null,
        },
        Effect::NavigateBack,
        Effect::RenderUi {
            slot: "main".into(),
            content: Value::Null,
        },
        custom("browser/clipboard-read"),
    ];
    assert_eq!(
        run(RuntimeEnvironment::Client, &local),
        Vec::<String>::new()
    );
}

#[test]
fn a_server_never_delegates() {
    let mut all = server_ops();
    all.push(Effect::NavigateBack);
    assert_eq!(run(RuntimeEnvironment::Server, &all), Vec::<String>::new());
}

#[test]
fn without_a_delegate_a_client_skips_a_server_effect_by_name() {
    let exec = EffectExecutor::new(RuntimeEnvironment::Client);
    let result = exec.execute(&custom("random-bytes"), &BindingContext::new());
    assert!(result.is_noop(), "{result:?}");
    assert!(format!("{:?}", result.outcome).contains("random-bytes is server-only"));
}

fn host_ask_kernel(env_client: bool, effect: serde_json::Value) -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    let schema = serde_json::json!({
        "name": "App",
        "_metadata": { "operatorSites": { "auth/consent": "client" } },
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Shell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Chrome", "linkedEntity": "Shell",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN_OUT", "effects": [effect] }] } }]
        }]
    });
    let t = if env_client { crate::support::TestKernel::client() } else { crate::support::TestKernel::server() };
    t.build(schema)
}

fn host_asks(kernel: &orbital_core_runtime::kernel::RuntimeKernel, payload: Value) -> (Vec<orbital_core_base::client_effect::ClientEffect>, Vec<orbital_core_runtime::EffectRunStatus>) {
    let outcomes = door::run(&kernel.program_turn(), "Chrome", None, "SIGN_OUT", payload).unwrap();
    let response = orbital_core_runtime::effects::response::EventResponse::from_process_results(&outcomes, "Chrome", "SIGN_OUT");
    let statuses = outcomes.iter().flat_map(|(_, r)| r.effect_runs.iter().map(|run| run.status.clone())).collect();
    (response.client_effects().into_iter().cloned().collect(), statuses)
}

// EXEC-DIST-13: a client-site host-port effect is handed to the host as a host-ask.
#[test]
fn a_client_dispatch_hands_a_client_site_host_port_effect_to_its_host_as_a_host_ask() {
    use orbital_core_base::client_effect::ClientEffect;
    let sign_out = host_asks(&host_ask_kernel(true, serde_json::json!(["auth/sign-out"])), Value::Null).0;
    assert_eq!(sign_out, vec![ClientEffect::HostAsk { op: "auth/sign-out".into(), args: vec![], completion: None }]);
    let sound = host_asks(&host_ask_kernel(true, serde_json::json!(["audio/play-sound", "footstep"])), Value::Null).0;
    assert_eq!(sound, vec![ClientEffect::HostAsk { op: "audio/play-sound".into(), args: vec![Value::String("footstep".to_string().into())], completion: None }]);
}

#[test]
fn a_host_ask_carries_its_arguments_resolved_and_the_effect_ran_not_skipped() {
    use orbital_core_base::client_effect::ClientEffect;
    let kernel = host_ask_kernel(true, serde_json::json!(["audio/change-music", "@payload.track"]));
    let payload = Value::object(orbital_core_base::value::ValueMap::from_iter([("track".into(), Value::String("theme".to_string().into()))]));
    let (asks, statuses) = host_asks(&kernel, payload);
    assert_eq!(asks, vec![ClientEffect::HostAsk { op: "audio/change-music".into(), args: vec![Value::String("theme".to_string().into())], completion: None }]);
    assert_eq!(statuses, vec![orbital_core_runtime::EffectRunStatus::Executed]);
}

#[test]
fn control_a_server_kernel_asks_no_client_host_and_a_pure_effect_makes_no_host_ask() {
    assert!(host_asks(&host_ask_kernel(false, serde_json::json!(["auth/sign-out"])), Value::Null).0.is_empty(), "the server role answers the ask itself, or fails by name");
    assert!(host_asks(&host_ask_kernel(true, serde_json::json!(["set", "@entity.x", 1])), Value::Null).0.is_empty());
}

#[test]
fn a_host_ask_that_cannot_return_its_completion_fails_by_name_instead_of_losing_it() {
    let exec = EffectExecutor::new(RuntimeEnvironment::Client);
    let keyed = Effect::Custom { name: "auth/sign-out".into(), args: vec![], key: Some(Value::String("k".to_string().into())), emit: None };
    let result = exec.execute(&keyed, &BindingContext::new());
    assert!(result.is_failed(), "{result:?}");
    assert!(result.error.as_deref().is_some_and(|e| e.contains("auth/sign-out runs on the client host")), "{result:?}");
    let plain = exec.execute(&custom("auth/sign-out"), &BindingContext::new());
    assert!(plain.is_host_asked(), "control: the same ask with no key is handed to the host: {plain:?}");
}

// A viewer relays a guest's client host ask (program/host-ask): its own host answers it, routed to the relay's emit.
fn guest_ask(op: &str) -> String {
    let completion = orbital_core_base::client_effect::HostAskCompletion { trait_name: "Clock".into(), success: Some("TICKED".into()), ..Default::default() };
    orbital_core_base::host_ask::write(op, &[], Some(&completion))
}

#[test]
fn a_relayed_ask_is_handed_to_the_host_with_the_guests_ask_text_and_the_relays_completion() {
    use orbital_core_base::client_effect::{ClientEffect, HostAskCompletion};
    let text = guest_ask("audio/clock");
    let relay = serde_json::json!(["program/host-ask", text, { "emit": { "success": "ANSWERED", "failure": "REFUSED" } }]);
    let (asks, statuses) = host_asks(&host_ask_kernel(true, relay), Value::Null);
    assert_eq!(asks, vec![ClientEffect::HostAsk {
        op: "program/host-ask".into(),
        args: vec![Value::String(text.into())],
        completion: Some(HostAskCompletion { trait_name: "Chrome".into(), success: Some("ANSWERED".into()), failure: Some("REFUSED".into()), ..HostAskCompletion::default() }),
    }]);
    assert_eq!(statuses, vec![orbital_core_runtime::EffectRunStatus::Executed]);
}

#[test]
fn a_relay_of_an_identity_ask_a_non_client_op_or_foreign_text_is_refused_by_name() {
    let exec = EffectExecutor::new(RuntimeEnvironment::Client);
    let relay = |text: String| Effect::Custom { name: "program/host-ask".into(), args: vec![Value::String(text.into())], key: None, emit: None };
    let identity = exec.execute(&relay(guest_ask("auth/sign-out")), &BindingContext::new());
    assert!(identity.is_failed() && identity.error.as_deref().is_some_and(|e| e.contains("auth/sign-out is not an ask a viewer answers")), "{identity:?}");
    let server = exec.execute(&relay(guest_ask("os/read-file")), &BindingContext::new());
    assert!(server.is_failed() && server.error.as_deref().is_some_and(|e| e.contains("not a client host ask")), "{server:?}");
    let foreign = exec.execute(&relay("not an ask".to_string()), &BindingContext::new());
    assert!(foreign.is_failed() && foreign.error.as_deref().is_some_and(|e| e.contains("not one a guest wrote")), "{foreign:?}");
    let control = exec.execute(&relay(guest_ask("audio/stop-music")), &BindingContext::new());
    assert!(control.is_host_asked(), "control: a guest's client ask relays: {control:?}");
}

// EXEC-ENDPOINT-3a: a guest kernel stands in for its browser, so it lists its client asks for the viewer.
#[test]
fn a_guest_kernel_lists_its_client_asks_for_the_viewer_but_never_its_identity_asks() {
    use orbital_core_base::client_effect::ClientEffect;
    let guest = host_ask_kernel(false, serde_json::json!(["audio/play-sound", "footstep"]));
    guest.set_runs_client_traits(true);
    assert_eq!(host_asks(&guest, Value::Null).0, vec![ClientEffect::HostAsk { op: "audio/play-sound".into(), args: vec![Value::String("footstep".to_string().into())], completion: None }]);
    let identity = host_ask_kernel(false, serde_json::json!(["auth/sign-out"]));
    identity.set_runs_client_traits(true);
    assert!(host_asks(&identity, Value::Null).0.is_empty(), "the guest's sign-out is its own, never the viewer's");
    let plain = host_ask_kernel(false, serde_json::json!(["audio/play-sound", "footstep"]));
    assert!(host_asks(&plain, Value::Null).0.is_empty(), "control: a server kernel that is no guest lists no ask");
}

fn sign_in(options: serde_json::Value) -> serde_json::Value {
    serde_json::json!(["auth/sign-in", { "method": "email", "email": "@payload.email", "password": "pw" }, options])
}

fn the_email() -> Value {
    Value::object(orbital_core_base::value::ValueMap::from_iter([("email".into(), Value::String("ada@example.com".to_string().into()))]))
}

#[test]
fn a_host_ask_that_declares_emit_routes_carries_its_return_address() {
    use orbital_core_base::client_effect::{ClientEffect, HostAskCompletion};
    let routes = serde_json::json!({ "key": "login-1", "emit": { "success": "SIGNED_IN", "failure": "SIGN_IN_FAILED" } });
    let (asks, statuses) = host_asks(&host_ask_kernel(true, sign_in(routes)), the_email());
    let ClientEffect::HostAsk { op, args, completion } = &asks[0] else { panic!("a host ask: {asks:?}") };
    assert_eq!(op, "auth/sign-in");
    assert_eq!(args.len(), 1, "the request is the one argument, the options are the routes: {args:?}");
    assert_eq!(
        completion,
        &Some(HostAskCompletion {
            trait_name: "Chrome".into(),
            entity_id: None,
            key: Some("login-1".into()),
            success: Some("SIGNED_IN".into()),
            failure: Some("SIGN_IN_FAILED".into()),
            on_message: None,
            cancelled: None,
            reply: None,
            os_answer: None,
        })
    );
    assert_eq!(statuses, vec![orbital_core_runtime::EffectRunStatus::Executed]);
    let wire = serde_json::to_value(&asks[0]).unwrap();
    assert_eq!(wire[0], "host-ask");
    assert_eq!(wire[3], serde_json::json!({ "trait": "Chrome", "key": "login-1", "success": "SIGNED_IN", "failure": "SIGN_IN_FAILED" }));
}

#[test]
fn a_host_ask_with_one_declared_route_returns_on_that_route_only() {
    use orbital_core_base::client_effect::ClientEffect;
    let (asks, _) = host_asks(&host_ask_kernel(true, sign_in(serde_json::json!({ "emit": { "success": "SIGNED_IN" } }))), the_email());
    let ClientEffect::HostAsk { completion: Some(completion), .. } = &asks[0] else { panic!("{asks:?}") };
    assert_eq!((completion.success.as_deref(), completion.failure.as_deref(), completion.key.as_deref()), (Some("SIGNED_IN"), None, None));
}

#[test]
fn control_a_host_ask_with_no_routes_has_no_return_address() {
    use orbital_core_base::client_effect::ClientEffect;
    let (asks, _) = host_asks(&host_ask_kernel(true, serde_json::json!(["auth/sign-out"])), Value::Null);
    assert!(matches!(&asks[0], ClientEffect::HostAsk { completion: None, .. }), "{asks:?}");
}

#[test]
fn a_host_ask_cannot_declare_a_cancelled_or_streaming_route() {
    let exec = EffectExecutor::new(RuntimeEnvironment::Client);
    for emit in [
        orbital_core_base::effect_types::FetchEmit { success: Some("OK".into()), cancelled: Some("STOPPED".into()), ..Default::default() },
        orbital_core_base::effect_types::FetchEmit { success: Some("OK".into()), on_message: Some("MSG".into()), ..Default::default() },
    ] {
        let ask = Effect::Custom { name: "auth/sign-in".into(), args: vec![], key: None, emit: Some(emit) };
        let result = exec.execute(&ask, &BindingContext::new());
        assert!(result.error.as_deref().is_some_and(|e| e.contains("cannot cancel or stream")), "{result:?}");
    }
    let empty_key = Effect::Custom {
        name: "auth/sign-in".into(),
        args: vec![],
        key: Some(Value::String(String::new().into())),
        emit: Some(orbital_core_base::effect_types::FetchEmit { success: Some("OK".into()), ..Default::default() }),
    };
    assert!(exec.execute(&empty_key, &BindingContext::new()).error.as_deref().is_some_and(|e| e.contains("non-empty")));
}

fn mic_kernel(effects: serde_json::Value) -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    let schema = serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "entity": { "name": "Shell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Chrome", "linkedEntity": "Shell",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN_OUT", "effects": effects }] } }]
        }]
    });
    crate::support::TestKernel::client().build(schema)
}

// EXEC-DIST-13: an ask whose operator declares stream events streams to its onMessage route.
#[test]
fn a_client_ask_whose_operator_declares_stream_events_streams_from_its_host_and_its_cancel_reaches_the_host() {
    use orbital_core_base::client_effect::ClientEffect;
    let listen = serde_json::json!(["os/audio-in", { "sampleRate": 16000, "channels": 1 }, { "key": "mic", "emit": { "success": "MIC_OPEN", "failure": "MIC_FAILED", "onMessage": "PCM" } }]);
    let (asks, statuses) = host_asks(&mic_kernel(serde_json::json!([listen, ["cancel-call", "mic"]])), Value::Null);
    assert_eq!(statuses, vec![orbital_core_runtime::EffectRunStatus::Executed, orbital_core_runtime::EffectRunStatus::Executed], "{asks:?}");
    let ClientEffect::HostAsk { op, completion: Some(completion), .. } = &asks[0] else { panic!("a streamed host ask: {asks:?}") };
    assert_eq!(op, "os/audio-in");
    assert_eq!(
        (completion.key.as_deref(), completion.success.as_deref(), completion.failure.as_deref(), completion.on_message.as_deref()),
        (Some("mic"), Some("MIC_OPEN"), Some("MIC_FAILED"), Some("PCM"))
    );
    let ClientEffect::HostAsk { op, args, completion: None } = &asks[1] else { panic!("a host-asked cancel: {asks:?}") };
    assert_eq!((op.as_str(), args.clone()), ("cancel-call", vec![Value::String("mic".to_string().into())]));
}

#[test]
fn control_a_streamed_client_ask_without_a_key_or_with_a_cancelled_route_is_refused_by_name() {
    for emit in [
        serde_json::json!({ "emit": { "onMessage": "PCM", "failure": "MIC_FAILED" } }),
        serde_json::json!({ "key": "mic", "emit": { "onMessage": "PCM", "cancelled": "STOPPED" } }),
    ] {
        let listen = serde_json::json!(["os/audio-in", {}, emit]);
        let kernel = mic_kernel(serde_json::json!([listen]));
        let outcomes = door::run(&kernel.program_turn(), "Chrome", None, "SIGN_OUT", Value::Null).unwrap();
        let errors: Vec<String> = outcomes.iter().flat_map(|(_, r)| r.effect_runs.iter().filter_map(|run| run.error.clone())).collect();
        assert!(errors.iter().any(|e| e.contains("os/audio-in")), "{errors:?}");
    }
}

#[test]
fn control_a_server_kernel_lists_no_host_ask_for_a_routed_sign_in() {
    let routes = serde_json::json!({ "emit": { "success": "SIGNED_IN", "failure": "SIGN_IN_FAILED" } });
    assert!(host_asks(&host_ask_kernel(false, sign_in(routes)), the_email()).0.is_empty());
}

fn consent(options: serde_json::Value) -> serde_json::Value {
    serde_json::json!(["auth/consent", { "authorizeUrl": "@payload.url" }, options])
}

fn the_authorize_url() -> Value {
    Value::object(orbital_core_base::value::ValueMap::from_iter([("url".into(), Value::String("https://idp.example/authorize?state=s1".to_string().into()))]))
}

#[test]
fn an_auth_consent_ask_hands_the_authorize_url_to_the_host_with_its_return_address() {
    use orbital_core_base::client_effect::{ClientEffect, HostAskCompletion};
    let routes = serde_json::json!({ "key": "consent-1", "emit": { "success": "CONSENT_GRANTED", "failure": "CONSENT_FAILED" } });
    let (asks, statuses) = host_asks(&host_ask_kernel(true, consent(routes)), the_authorize_url());
    let ClientEffect::HostAsk { op, args, completion } = &asks[0] else { panic!("a host ask: {asks:?}") };
    assert_eq!(op, "auth/consent");
    assert_eq!(args.len(), 1, "the request is the one argument, the options are the routes: {args:?}");
    assert_eq!(
        completion,
        &Some(HostAskCompletion {
            trait_name: "Chrome".into(),
            entity_id: None,
            key: Some("consent-1".into()),
            success: Some("CONSENT_GRANTED".into()),
            failure: Some("CONSENT_FAILED".into()),
            on_message: None,
            cancelled: None,
            reply: None,
            os_answer: None,
        })
    );
    assert_eq!(statuses, vec![orbital_core_runtime::EffectRunStatus::Executed]);
    let wire = serde_json::to_value(&asks[0]).unwrap();
    assert_eq!(wire[1], "auth/consent");
    assert_eq!(wire[2], serde_json::json!([{ "authorizeUrl": "https://idp.example/authorize?state=s1" }]));
}

#[test]
fn control_a_server_kernel_lists_no_host_ask_for_a_routed_auth_consent() {
    let routes = serde_json::json!({ "emit": { "success": "CONSENT_GRANTED", "failure": "CONSENT_FAILED" } });
    assert!(host_asks(&host_ask_kernel(false, consent(routes)), the_authorize_url()).0.is_empty());
}

// EXEC-DIST-14: a trace subscription runs on the site of the traits it observes.
fn trace_grant() -> serde_json::Value {
    serde_json::json!({ "proc": [{ "target": "introspect", "kinds": ["read"] }] })
}

fn trace_kernel(env_client: bool, watched: serde_json::Value) -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    trace_kernel_granting(env_client, watched, trace_grant())
}

fn trace_kernel_granting(env_client: bool, watched: serde_json::Value, grants: serde_json::Value) -> std::sync::Arc<orbital_core_runtime::kernel::RuntimeKernel> {
    let subscribe = serde_json::json!(["program/live", { "kind": "trace", "traits": watched }, { "key": "watch", "emit": { "onMessage": "MOVED", "failure": "WATCH_FAILED" } }]);
    let machine = |name: &str, dispatch: Option<&str>, effects: serde_json::Value| {
        let mut t = serde_json::json!({ "name": name, "linkedEntity": "Shell",
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": effects }] } });
        if let Some(d) = dispatch { t["dispatch"] = serde_json::json!(d); }
        t
    };
    let schema = serde_json::json!({
        "name": "App",
        "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "osGrants": grants,
            "entity": { "name": "Shell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                machine("Watcher", env_client.then_some("client"), serde_json::json!([subscribe, ["cancel-call", "watch"]])),
                machine("Board", Some("client"), serde_json::json!([])),
                machine("Fetcher", None, serde_json::json!([]))
            ]
        }]
    });
    let t = if env_client { crate::support::TestKernel::client() } else { crate::support::TestKernel::server() };
    t.build(schema)
}

fn watch(kernel: &orbital_core_runtime::kernel::RuntimeKernel) -> (Vec<orbital_core_base::client_effect::ClientEffect>, Vec<Option<String>>) {
    let outcomes = door::run(&kernel.program_turn(), "Watcher", None, "GO", Value::Null).unwrap();
    let response = orbital_core_runtime::effects::response::EventResponse::from_process_results(&outcomes, "Watcher", "GO");
    let errors = outcomes.iter().flat_map(|(_, r)| r.effect_runs.iter().map(|run| run.error.clone())).collect();
    (response.client_effects().into_iter().cloned().collect(), errors)
}

#[test]
fn a_client_trace_of_client_traits_streams_from_its_host_and_its_cancel_reaches_the_host() {
    use orbital_core_base::client_effect::ClientEffect;
    let (asks, errors) = watch(&trace_kernel(true, serde_json::json!(["Board"])));
    assert!(errors.iter().all(Option::is_none), "{errors:?}");
    let ClientEffect::HostAsk { op, completion: Some(completion), .. } = &asks[0] else { panic!("a streamed host ask: {asks:?}") };
    assert_eq!(op, "program/live");
    assert_eq!((completion.key.as_deref(), completion.on_message.as_deref()), (Some("watch"), Some("MOVED")));
    let wire = serde_json::to_value(&asks[0]).unwrap();
    assert_eq!(wire[3]["onMessage"], "MOVED");
    let ClientEffect::HostAsk { op, args, completion: None } = &asks[1] else { panic!("a host-asked cancel: {asks:?}") };
    assert_eq!((op.as_str(), args.clone()), ("cancel-call", vec![Value::String("watch".to_string().into())]));
}

#[test]
fn control_a_client_trace_of_server_traits_goes_to_the_server_as_a_leg() {
    let (asks, errors) = watch(&trace_kernel(true, serde_json::json!(["Fetcher"])));
    assert!(asks.is_empty(), "no host ask: {asks:?}");
    assert!(errors.iter().all(Option::is_none), "{errors:?}");
}

#[test]
fn a_trace_of_traits_on_both_sites_or_of_no_trait_is_refused_by_name() {
    let (_, mixed) = watch(&trace_kernel(true, serde_json::json!(["Board", "Fetcher"])));
    assert!(mixed.iter().flatten().any(|e| e.contains("Board run in the browser and Fetcher on the server")), "{mixed:?}");
    let (_, unknown) = watch(&trace_kernel(true, serde_json::json!(["Nope"])));
    assert!(unknown.iter().flatten().any(|e| e.contains("`Nope` is not a registered trait")), "{unknown:?}");
    let (_, empty) = watch(&trace_kernel(true, serde_json::json!([])));
    assert!(empty.iter().flatten().any(|e| e.contains("name the traits")), "{empty:?}");
}

#[test]
fn a_server_trace_of_browser_traits_is_refused_and_lists_no_host_ask() {
    let (asks, errors) = watch(&trace_kernel(false, serde_json::json!(["Board"])));
    assert!(asks.is_empty(), "{asks:?}");
    assert!(errors.iter().flatten().any(|e| e.contains("run in the browser")), "{errors:?}");
}

#[test]
fn control_a_trace_by_an_orbital_without_the_introspect_grant_is_refused_by_name() {
    let (asks, errors) = watch(&trace_kernel_granting(true, serde_json::json!(["Board"]), serde_json::json!({})));
    assert!(asks.iter().all(|ask| !matches!(ask, orbital_core_base::client_effect::ClientEffect::HostAsk { op, .. } if op == "program/live")), "{asks:?}");
    assert!(errors.iter().flatten().any(|e| e.contains("reading a trace needs the grant proc")), "{errors:?}");
}

#[test]
fn a_client_trace_opened_inside_an_if_still_streams_to_its_on_message_route() {
    use orbital_core_base::client_effect::ClientEffect;
    let subscribe = serde_json::json!(["program/live", { "kind": "trace", "traits": ["Board"] }, { "key": "watch", "emit": { "onMessage": "MOVED", "failure": "WATCH_FAILED" } }]);
    let schema = serde_json::json!({
        "name": "App", "typeContractVersion": 1, "orbitals": [{
            "name": "Main",
            "osGrants": trace_grant(),
            "entity": { "name": "Shell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Watcher", "linkedEntity": "Shell", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["if", [">", 1, 0], subscribe, null]] }] } },
                { "name": "Board", "linkedEntity": "Shell", "dispatch": "client",
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [] }] } }
            ]
        }]
    });
    let kernel = crate::support::TestKernel::client().build(schema);
    let (asks, errors) = watch(&kernel);
    assert!(errors.iter().all(Option::is_none), "{errors:?}");
    let Some(ClientEffect::HostAsk { op, completion: Some(completion), .. }) = asks.first() else { panic!("a streamed host ask: {asks:?}") };
    assert_eq!(op, "program/live");
    assert_eq!((completion.key.as_deref(), completion.on_message.as_deref()), (Some("watch"), Some("MOVED")));
}
