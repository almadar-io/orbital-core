//! Builders shared by the runtime integration tests: one way to parse a test schema and one way to stand up a kernel over it.
#![allow(dead_code)]

use orbital_core_base::json_value::from_json_value;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_runtime::config::{HostScheduler, KernelConfig};
use orbital_core_runtime::effects::executor::EffectDelegate;
use orbital_core_runtime::entity_source::{EntitySource, InMemoryEntityCache};
use orbital_core_runtime::kernel::RuntimeKernel;
use orbital_core_runtime::ServerLegCollector;
use serde_json::{json, Value as Json};
use std::sync::Arc;

pub mod client;
pub mod door;
pub mod served;

/// The scheduler every runtime test states: the calling thread, which the test drives.
pub const SCHEDULER: HostScheduler = HostScheduler::CallingThread;

/// A test kernel whose turns run on the scheduler threads.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub const THREADS: HostScheduler = HostScheduler::Threads;

/// A test kernel's config on [`THREADS`].
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub fn threads_config() -> KernelConfig {
    KernelConfig::new(THREADS)
}

/// A test kernel's config on the calling thread or on the scheduler threads.
#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
pub fn config_on(calling_thread: bool) -> KernelConfig {
    if calling_thread {
        config()
    } else {
        threads_config()
    }
}

/// A test kernel's config on [`SCHEDULER`].
pub fn config() -> KernelConfig {
    KernelConfig::new(SCHEDULER)
}

pub fn schema(value: Json) -> OrbitalSchema {
    from_json_value(&value).expect("test schema parses")
}

/// Wait, bounded, for what another process does in a turn of its own.
pub fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "never reached: {what}");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

pub struct Answers<F>(pub F);

impl<F> orbital_core_runtime::os_host::completion::CompletionAnswerer for Answers<F>
where
    F: Fn(&orbital_core_runtime::kernel::Answering, &orbital_core_runtime::resumable::IoRequest) -> orbital_core_runtime::resumable::IoAnswer + Send + Sync,
{
    fn answer(&self, ask: &orbital_core_runtime::kernel::Answering, request: &orbital_core_runtime::resumable::IoRequest) -> orbital_core_runtime::resumable::IoAnswer {
        (self.0)(ask, request)
    }

    fn start_later(&self, _: &RuntimeKernel, ask: &orbital_core_runtime::kernel::Answering, request: &orbital_core_runtime::resumable::IoRequest, done: orbital_core_runtime::resumable::LaterDone) {
        request.start_later_work(ask, done, |request, done| done((self.0)(ask, request)));
    }
}

pub fn answers<F>(answer: F) -> Arc<dyn orbital_core_runtime::os_host::completion::CompletionAnswerer>
where
    F: Fn(&orbital_core_runtime::kernel::Answering, &orbital_core_runtime::resumable::IoRequest) -> orbital_core_runtime::resumable::IoAnswer + Send + Sync + 'static,
{
    Arc::new(Answers(answer))
}

pub struct TestKernel {
    environment: RuntimeEnvironment,
    source: Arc<dyn EntitySource>,
    config: KernelConfig,
}

impl TestKernel {
    pub fn server() -> Self {
        Self {
            environment: RuntimeEnvironment::Server,
            source: Arc::new(InMemoryEntityCache::new()),
            config: KernelConfig::new(crate::support::SCHEDULER),
        }
    }

    /// The client role, with its server legs collected rather than posted.
    pub fn client() -> Self {
        Self {
            environment: RuntimeEnvironment::Client,
            source: Arc::new(InMemoryEntityCache::new()),
            config: {
                let mut c = KernelConfig::new(crate::support::SCHEDULER);
                c.environment = RuntimeEnvironment::Client;
                c.delegate = Some(Arc::new(ServerLegCollector::new()) as Arc<dyn EffectDelegate>);
                c
            },
        }
    }

    pub fn source(mut self, source: Arc<dyn EntitySource>) -> Self {
        self.source = source;
        self
    }

    pub fn config(mut self, config: KernelConfig) -> Self {
        self.config = config;
        self
    }

    pub fn build(self, schema_json: Json) -> std::sync::Arc<RuntimeKernel> {
        self.register(schema(schema_json))
    }

    pub fn register(self, schema: OrbitalSchema) -> std::sync::Arc<RuntimeKernel> {
        let kernel = RuntimeKernel::new(self.environment, self.source, self.config);
        kernel
            .register_schema(schema)
            .expect("test schema registers");
        kernel
    }
}

/// Set `client`'s session up on an embedded server the way a client does before its first request that is no mount
/// (EXEC-DIST-19, G-CROSS-706): an empty mount batch, which runs nothing.
pub fn mount_session(server: &orbital_core_runtime::embed::EmbeddedServer, orbital: &str, client: &str) {
    let request = orbital_core_runtime::effects::response::EventRequest {
        client_id: Some(client.to_string()),
        mount: Some(Vec::new()),
        ..Default::default()
    };
    server.start(orbital, request).expect("an empty mount sets the session up");
}

/// Signing a session in under test: a program fragment holding a `[runtime]` `[identity]` entity and a trait whose
/// `SIGN_IN` runs `jws/verify` over an unsigned emulator token (EXEC-IDENTITY-5) into `identity/sign-in`. The token
/// names any subject, and each claim named by `fields` becomes the identity row's field of that name.
pub mod identity {
    use super::*;
    use orbital_core_base::value::Value;

    pub const SIGNER: &str = "TestSigner";
    const UNSIGNED_ISSUER: &str = "unsigned-issuer@example.com";

    pub fn program(fields: &[&str]) -> OrbitalSchema {
        let mut declared = vec![json!({ "name": "id", "type": "string" })];
        declared.extend(
            fields
                .iter()
                .map(|name| json!({ "name": name, "type": if *name == "profile" { "object" } else { "string" } })),
        );
        schema(json!({
            "name": "TestIdentity",
            "typeContractVersion": 1,
            "orbitals": [{
                "name": "TestIdentityOrbital",
                "entity": { "name": "TestPrincipal", "identity": true, "persistence": "runtime", "fields": declared },
                "traits": [{
                    "name": SIGNER, "linkedEntity": "TestPrincipal",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SIGN_IN", "effects": [
                            ["let", [["v", ["jws/verify", "@payload.token", [],
                                { "issuer": UNSIGNED_ISSUER, "audience": "test", "allowUnsigned": true }]]],
                                ["identity/sign-in", "@v"]]] },
                            { "from": "idle", "to": "idle", "event": "SIGN_OUT", "effects": [["identity/sign-out"]] }] }
                }]
            }]
        }))
    }

    pub fn token(subject: &str, claims: Json) -> String {
        let header = orbital_core_base::codec::base64url_encode(br#"{"alg":"none","typ":"JWT"}"#);
        let mut payload = json!({
            "iss": UNSIGNED_ISSUER, "aud": "test", "sub": subject, "exp": 4_000_000_000u64,
        });
        if let (Some(base), Json::Object(extra)) = (payload.as_object_mut(), claims) {
            base.extend(extra);
        }
        format!(
            "{header}.{}.",
            orbital_core_base::codec::base64url_encode(payload.to_string().as_bytes())
        )
    }

    /// Register the sign-in program on `kernel`.
    pub fn enable(kernel: &RuntimeKernel, fields: &[&str]) {
        if kernel.trait_dispatch_mode(SIGNER).is_some() {
            return;
        }
        kernel
            .register_schema(program(fields))
            .expect("the sign-in program registers");
    }

    /// Sign the session `turn` steps in as `subject`, its claims carrying the identity row's fields.
    pub fn sign_in(turn: &orbital_core_runtime::kernel::Turn<'_>, subject: &str, claims: Json) {
        let payload: Value =
            from_json_value(&json!({ "token": token(subject, claims) })).expect("payload");
        super::door::run(turn, SIGNER, None, "SIGN_IN", payload).expect("the sign-in dispatches");
    }

    /// [`sign_in`] in the session `client`.
    pub fn sign_in_as(kernel: &RuntimeKernel, client: &str, subject: &str, claims: Json) {
        let turn = kernel.host_turn(Some(client));
        sign_in(&turn, subject, claims);
    }

    /// Sign the client session `client` of an embedded server in as `subject`, once a mount set the session up; the
    /// server must have run [`enable`] on its kernel. Answers the sign-in's response.
    pub fn sign_in_server(
        server: &orbital_core_runtime::embed::EmbeddedServer,
        client: &str,
        subject: &str,
        claims: Json,
    ) -> orbital_core_runtime::effects::response::EventResponse {
        super::mount_session(server, "TestIdentityOrbital", client);
        signer_request(
            server,
            client,
            "SIGN_IN",
            Some(json!({ "token": token(subject, claims) })),
        )
    }

    /// Sign the client session `client` of an embedded server out; answers the response.
    pub fn sign_out_server(
        server: &orbital_core_runtime::embed::EmbeddedServer,
        client: &str,
    ) -> orbital_core_runtime::effects::response::EventResponse {
        signer_request(server, client, "SIGN_OUT", None)
    }

    fn signer_request(
        server: &orbital_core_runtime::embed::EmbeddedServer,
        client: &str,
        event: &str,
        payload: Option<Json>,
    ) -> orbital_core_runtime::effects::response::EventResponse {
        use orbital_core_runtime::effects::response::EventRequest;
        use orbital_core_runtime::embed::ServerProgress;
        let request = EventRequest {
            event: event.to_string(),
            target_trait: Some(SIGNER.to_string()),
            client_id: Some(client.to_string()),
            payload: payload.map(|payload| from_json_value(&payload).expect("payload")),
            ..Default::default()
        };
        match server
            .start("TestIdentityOrbital", request)
            .expect("the identity request starts")
        {
            ServerProgress::Done(response) => response,
            _ => panic!("the identity request never asks the host"),
        }
    }
}

/// `kernel` served by a host whose `answer` answers every ask its dispatches make: the host's runner is the kernel's, as a
/// served host's is (P-058 W19b, P4). Hold the sink for as long as the kernel is driven.
pub fn hosted(
    kernel: &Arc<RuntimeKernel>,
    answer: Arc<dyn orbital_core_runtime::os_host::completion::CompletionAnswerer>,
) -> Arc<orbital_core_runtime::os_host::completion::KernelCompletionSink> {
    use orbital_core_runtime::os_host::completion::{KernelCompletionSink, OsCompletionSink};
    let done = Arc::new(|_: &orbital_core_runtime::resumable::CallSite, _: &str, _: &orbital_core_base::value::Value, _: Option<&str>, _: Result<orbital_core_runtime::resumable::DispatchOutcomes, orbital_core_runtime::resumable::DispatchError>| {});
    let sink = Arc::new(KernelCompletionSink::new(Arc::clone(kernel), answer, done));
    Arc::clone(&sink).attached();
    sink
}
