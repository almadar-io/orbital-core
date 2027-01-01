//! The one native host of a server-role kernel: every ask a dispatch makes, answered in process. Rows come from the
//! entity source, `os/` under the program's declared grants, credentials, random and clock from the secret source and
//! the operating system. Each piece is the existing answerer (`BlockingHost`, `PortHost`,
//! `answer_os`); this owns them so a host can share one answerer across threads and rebuild it when a program registers.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::effects::executor::{ServiceHandler, SubstrateFailure, SubstrateHandler};
use crate::entity_source::EntitySource;
use crate::secret_source::SecretSource;
use crate::os_host::{OsGrantTable, OsHandles, OsHost};
use crate::resumable::{BlockingHost, PortHost, IoAnswer, IoRequest, LaterDone};
use crate::agent_ports::guest_failure;
use crate::kernel::owners::{CallerScope, HostHandle};
use crate::kernel::process_drive::AskScope;
use crate::kernel::{Answering, RuntimeKernel};
use orbital_core_base::os::OsErrorKind;
use orbital_core_base::value::Value;
use std::sync::Arc;

/// The work of one keyed substrate op answered as a dispatch of its own (R-a), built on the asking thread and run off
/// it; a host that serves the op as the asking viewer captures that viewer when it builds the work.
pub type SubstrateWork = Box<dyn FnOnce() -> Result<Value, SubstrateFailure> + Send>;

/// Builds the [`SubstrateWork`] of a deferred op from its name, its arguments and who asked for it (its session, tab and
/// route mount, EXEC-SEED-7): a dispatch the work runs is begun as that asker, in that lineage.
pub type SubstrateLater = dyn Fn(&str, &[Value], &crate::resumable::Asker) -> SubstrateWork + Send + Sync;

/// The source of one substrate stream, polled off the asking thread.
pub type SubstrateSource = Box<dyn FnMut() -> crate::os_host::completion::StreamPoll + Send>;

/// Opens the [`SubstrateSource`] of a streaming op from its name and arguments; `None` for an op that does not stream.
pub type SubstrateStreams = dyn Fn(&str, &[Value], &crate::resumable::Asker) -> Option<SubstrateSource> + Send + Sync;

/// Starts one keyed substrate op, whose answer is told once it is known.
pub type SubstrateStart = Box<dyn FnOnce(crate::kernel::guest_hosting::GuestLegDone) + Send>;

/// The [`SubstrateStart`] of an op whose answer waits for other work of the program, so no thread is held for it; `None`
/// for an op [`SubstrateLater`] runs.
pub type SubstrateAnswers = dyn Fn(&str, &[Value], &crate::resumable::Asker) -> Option<SubstrateStart> + Send + Sync;

/// The credentials a guest kernel holds: none.
struct NoSecrets;

impl SecretSource for NoSecrets {
    fn secret(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// The asks of a guest dispatch, answered by a host holding what the guest was passed.
#[derive(Clone)]
struct GrantedAsks(NativeHost);

impl AskScope for GrantedAsks {
    fn answer(&self, _: &RuntimeKernel, ask: &Answering, request: &IoRequest) -> IoAnswer {
        self.0.answer(ask, request)
    }

    fn start_later(&self, kernel: &RuntimeKernel, ask: &Answering, request: &IoRequest, done: LaterDone) {
        crate::os_host::completion::CompletionAnswerer::start_later(&self.0, kernel, ask, request, done);
    }

    fn handle(&self) -> Option<HostHandle> {
        Some(Arc::new(self.clone()))
    }
}

impl CallerScope for GrantedAsks {
    fn ask_scope(&self) -> Option<Box<dyn AskScope>> {
        Some(Box::new(self.clone()))
    }
}

#[derive(Clone)]
struct HostedAsks;

impl AskScope for HostedAsks {
    fn answer(&self, _: &RuntimeKernel, _: &Answering, _: &IoRequest) -> IoAnswer {
        IoAnswer::Service(Err("a hosted guest's asks are answered by its own host".to_string()))
    }

    fn start_later(&self, kernel: &RuntimeKernel, ask: &Answering, request: &IoRequest, done: LaterDone) {
        request.start_later_work(ask, done, |request, done| done(self.answer(kernel, ask, request)));
    }

    fn handle(&self) -> Option<HostHandle> {
        Some(Arc::new(self.clone()))
    }
}

impl CallerScope for HostedAsks {
    fn ask_scope(&self) -> Option<Box<dyn AskScope>> {
        Some(Box::new(self.clone()))
    }
}

/// One guest session dispatch on this host (EXEC-CONC-7): `event` with `payload` to each of `targets` in the session's
/// kernel, its asks answered by a host over the session's own rows holding exactly `grants`, no credentials and no
/// substrate host, or by the guest's own host when it is hosted. `done` is answered once it lands. A wire-detached
/// session (no live kernel) is refused.
pub(crate) fn run_guest_later(ask: &Answering, request: &IoRequest, done: crate::kernel::guest_hosting::GuestLegDone) {
    let IoRequest::Guest { kernel, targets, event, payload, row, grants, leg, reply, .. } = request else {
        return done(Err(guest_failure(OsErrorKind::Unsupported, "program/dispatch: not a guest dispatch")));
    };
    let (row, leg, reply) = (row.as_deref(), leg.as_ref(), reply.as_ref());
    let Some(session) = kernel.0.as_ref() else {
        return done(Err(guest_failure(OsErrorKind::Unsupported, "program/dispatch: the guest session is not live on this host")));
    };
    let scope: Arc<dyn AskScope> = match &session.source {
        Some(source) => {
            let handles = Arc::new(OsHandles::default());
            Arc::new(GrantedAsks(NativeHost::new(source.clone(), Arc::new(NoSecrets), (**grants).clone(), handles)))
        }
        None => Arc::new(HostedAsks),
    };
    crate::kernel::run_guest_session_later(session, crate::kernel::GuestSessionAsk { targets, event, payload, row, leg, reply }, ask, scope, done);
}

/// A keyed guest events request: its dispatch posted, `done` answered once it lands (G-ORBITAL-CORE-366).
fn serve_guest_leg_later(request: &IoRequest, done: crate::kernel::guest_hosting::GuestLegDone) {
    let IoRequest::Guest { kernel, payload, leg: Some(leg), .. } = request else {
        return done(Err(guest_failure(OsErrorKind::Unsupported, "program/dispatch: not a guest events request")));
    };
    let Some(session) = kernel.0.as_ref() else {
        return done(Err(guest_failure(OsErrorKind::Unsupported, "program/dispatch: the guest session is not live on this host")));
    };
    crate::kernel::serve_guest_leg_later(session, payload, leg, done);
}

#[derive(Clone)]
pub struct NativeHost {
    source: Arc<dyn EntitySource>,
    secrets: Arc<dyn SecretSource>,
    grants: OsGrantTable,
    handles: Arc<OsHandles>,
    substrate: Option<Arc<dyn SubstrateHandler>>,
    service: Option<Arc<dyn ServiceHandler>>,
    substrate_later: Option<Arc<SubstrateLater>>,
    substrate_streams: Option<Arc<SubstrateStreams>>,
    substrate_answers: Option<Arc<SubstrateAnswers>>,
}

impl NativeHost {
    pub fn new(
        source: Arc<dyn EntitySource>,
        secrets: Arc<dyn SecretSource>,
        grants: impl Into<OsGrantTable>,
        handles: Arc<OsHandles>,
    ) -> Self {
        let (grants, problems) = grants.into().resolve_anchors(&handles.anchors);
        for problem in problems {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_EFFECTS, at = %problem.path, message = %problem.message, "os grant anchor");
        }
        Self {
            source,
            secrets,
            grants,
            handles,
            substrate: None,
            service: None,
            substrate_later: None,
            substrate_streams: None,
            substrate_answers: None,
        }
    }

    /// Answer the `gpu/` family through `answerer`; without one every `gpu/` ask is `unsupported`.
    pub fn with_gpu(self, answerer: Arc<dyn orbital_core_base::gpu::GpuAnswerer>) -> Self {
        self.handles.install_gpu(answerer);
        self
    }

    /// Answer the substrate operators (`program/*`, `behavior/*`) through `handler`; without one they fail.
    pub fn with_substrate(mut self, handler: Option<Arc<dyn SubstrateHandler>>) -> Self {
        self.substrate = handler;
        self
    }

    /// Answer `call-service` asks through `handler`; without one every call is refused as an integration not configured.
    pub fn with_service(mut self, handler: Option<Arc<dyn ServiceHandler>>) -> Self {
        self.service = handler;
        self
    }

    /// How a deferred keyed substrate op runs; without it the substrate handler runs the op on the worker thread.
    pub fn with_substrate_later(mut self, later: Option<Arc<SubstrateLater>>) -> Self {
        self.substrate_later = later;
        self
    }

    /// Which substrate ops stream to their `onMessage` route when keyed, and how their items are read.
    pub fn with_substrate_streams(mut self, streams: Option<Arc<SubstrateStreams>>) -> Self {
        self.substrate_streams = streams;
        self
    }

    /// Which keyed substrate ops are answered once their answer is known, with no thread held meanwhile.
    pub fn with_substrate_answers(mut self, answers: Option<Arc<SubstrateAnswers>>) -> Self {
        self.substrate_answers = answers;
        self
    }

    /// A keyed substrate op with a declared route, when a completion sink is installed, runs as a dispatch of its own
    /// (R-a): the ask is answered `ServiceDeferred` and its outcome settles through the sink.
    fn defer_substrate(&self, ask: &crate::kernel::Answering, request: &IoRequest) -> Option<IoAnswer> {
        let IoRequest::Substrate { op, args, key: Some(key), site: Some(site), asker } = request else {
            return None;
        };
        self.handles.completions.sink()?;
        if let (Some(streams), Some(_)) = (&self.substrate_streams, &site.emit.on_message) {
            if let Some(source) = streams(op, args, asker) {
                return Some(crate::os_host::completion::Completions::open_substrate_stream(&self.handles.completions, key, site, source));
            }
        }
        if let Some(start) = self.substrate_answers.as_ref().and_then(|answers| answers(op, args, &asker.clone().answered_by(&ask.unwaited()))) {
            let (op, args) = (op.clone(), args.clone());
            return Some(crate::os_host::completion::Completions::defer_guest_later(&self.handles.completions, key, site, move |done| {
                start(Box::new(move |answer| done(answer.and_then(|value| crate::agent_ports::program_answer(&op, &args, value)))));
            }));
        }
        let work = match (&self.substrate_later, &self.substrate) {
            (Some(later), _) => later(op, args, &asker.clone().answered_by(&ask.unwaited())),
            (None, Some(handler)) => {
                let (handler, op, args, asker) = (handler.clone(), op.clone(), args.clone(), asker.clone().answered_by(&ask.unwaited()));
                Box::new(move || handler.run_as(&asker, &op, &args)) as SubstrateWork
            }
            (None, None) => return None,
        };
        Some(crate::os_host::completion::Completions::defer_substrate(&self.handles.completions, key, site, op, args, work))
    }

    /// A keyed `call-service` with a declared route, when a completion sink is installed, runs as a dispatch of its own
    /// (R-a): the ask is answered `ServiceDeferred` and the handler's outcome settles through the sink.
    fn defer_service(&self, request: &IoRequest) -> Option<IoAnswer> {
        let IoRequest::CallService { service, method, args, key: Some(key), caller, site: Some(site), .. } = request else {
            return None;
        };
        let handler = self.service.clone()?;
        self.handles.completions.sink()?;
        let (service, method, args, call_key, caller) = (service.clone(), method.clone(), args.clone(), key.clone(), caller.clone());
        Some(crate::os_host::completion::Completions::defer_service(&self.handles.completions, key, site, move || {
            handler.call(&service, &method, &args, Some(&call_key), caller.as_ref())
        }))
    }

    /// Keyed guest work or a keyed guest dispatch, when a completion sink is installed, runs off the asking thread and its
    /// outcome settles through the sink. An unkeyed guest dispatch is later work a parked turn starts
    /// ([`IoRequest::is_later_work`]), never answered here.
    fn answer_guest(&self, ask: &crate::kernel::Answering, request: &IoRequest) -> Option<IoAnswer> {
        if let IoRequest::GuestWork { work, key, site, .. } = request {
            let (Some(key), Some(site)) = (key, site) else {
                return Some(IoAnswer::Substrate(work.run()));
            };
            self.handles.completions.sink()?;
            let work = work.clone();
            if work.answers_later() {
                let ask = ask.unwaited();
                return Some(crate::os_host::completion::Completions::defer_guest_later(&self.handles.completions, key, site, move |done| work.start_asked(&ask, done)));
            }
            return Some(crate::os_host::completion::Completions::defer_guest(&self.handles.completions, key, site, move || work.run()));
        }
        let IoRequest::Guest { key: Some(key), site: Some(site), .. } = request else {
            return None;
        };
        self.handles.completions.sink()?;
        let request = request.clone();
        if let IoRequest::Guest { leg: Some(_), reply: None, .. } = &request {
            return Some(crate::os_host::completion::Completions::defer_guest_later(&self.handles.completions, key, site, move |done| serve_guest_leg_later(&request, done)));
        }
        let ask = ask.unwaited();
        Some(crate::os_host::completion::Completions::defer_guest_later(&self.handles.completions, key, site, move |done| run_guest_later(&ask, &request, done)))
    }

    /// What `os/` asks of `orbital` are answered with: its grants, this program's handles and credentials.
    fn os_host(&self, orbital: Option<&str>) -> OsHost<'_> {
        OsHost {
            grants: self.grants.for_orbital(orbital),
            handles: &self.handles,
            secrets: Some(self.secrets.as_ref()),
        }
    }

    /// Start an unkeyed `os/` read that is later work: the same grants and resolution as [`Self::answer`], the read
    /// itself off the calling thread.
    pub(crate) fn start_os_later(&self, request: &IoRequest, done: LaterDone) {
        self.handles.note_ask(request, |_| false);
        let orbital = match request {
            IoRequest::Os { orbital, .. } => orbital.as_deref(),
            _ => None,
        };
        crate::os_host::answer_os_later(Some(&self.os_host(orbital)), request, done);
    }

    pub fn answer(&self, ask: &crate::kernel::Answering, request: &IoRequest) -> IoAnswer {
        self.handles.note_ask(request, |op| self.substrate.as_ref().is_some_and(|handler| handler.follows_reads(op)));
        if let Some(deferred) = self.defer_substrate(ask, request).or_else(|| self.defer_service(request)).or_else(|| self.answer_guest(ask, request)) {
            return deferred;
        }
        if let (IoRequest::CancelCall { key }, Some(service)) = (request, &self.service) {
            if let Err(message) = service.cancel(key) {
                return IoAnswer::Cancelled(Err(message));
            }
        }
        let asking = match request {
            IoRequest::Os { orbital, .. } => orbital.as_deref(),
            _ => None,
        };
        let os = self.os_host(asking);
        let ports = PortHost {
            secrets: self.secrets.as_ref(),
            os: Some(&os),
        };
        let host = BlockingHost {
            source: self.source.as_ref(),
            service: self.service.clone(),
            substrate: self.substrate.as_deref(),
        };
        match request {
            IoRequest::Substrate { op, args, key, site, asker } => {
                let answered = IoRequest::Substrate { op: op.clone(), args: args.clone(), key: key.clone(), site: site.clone(), asker: asker.clone().answered_by(ask) };
                host.answer_with_ports(&ports, &answered)
            }
            _ => host.answer_with_ports(&ports, request),
        }
    }
}

impl crate::os_host::completion::CompletionAnswerer for NativeHost {
    fn answer(&self, ask: &Answering, request: &IoRequest) -> IoAnswer {
        NativeHost::answer(self, ask, request)
    }

    fn start_later(&self, _: &RuntimeKernel, ask: &Answering, request: &IoRequest, done: LaterDone) {
        request.start_later_work(ask, done, |request, done| self.start_os_later(request, done));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::resumable::CallSite;
    use orbital_core_base::json_value::from_json_value;
    use crate::effects::executor::SubstrateFailure;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::RuntimeKernel;
    use crate::kernel::process::Sender;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::schema::types::OrbitalSchema;

    struct Echo;

    impl SubstrateHandler for Echo {
        fn run(&self, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
            Ok(Value::string(format!("{op}/{}", args.len())))
        }
    }

    fn host() -> NativeHost {
        NativeHost::new(
            Arc::new(InMemoryEntityCache::new()),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            OsGrantTable::default(),
            Arc::new(OsHandles::default()),
        )
    }

    fn ask(host: &NativeHost) -> IoAnswer {
        host.answer(&crate::kernel::Answering::outside(), &IoRequest::Substrate { op: "program/read".to_string(), args: vec![Value::Null], key: None, site: None, asker: Default::default() })
    }

    #[test]
    fn a_substrate_ask_reaches_the_handler_the_host_was_given() {
        match ask(&host().with_substrate(Some(Arc::new(Echo)))) {
            IoAnswer::Substrate(Ok(Value::String(answer))) => assert_eq!(answer, "program/read/1"),
            other => panic!("expected the handler's answer, got {other:?}"),
        }
    }

    #[test]
    fn a_program_prove_ask_reaches_the_handler_and_a_host_without_one_names_it() {
        let prove = || IoRequest::Substrate { op: "program/prove".to_string(), args: vec![Value::Null, Value::Null], key: None, site: None, asker: Default::default() };
        match host().with_substrate(Some(Arc::new(Echo))).answer(&crate::kernel::Answering::outside(), &prove()) {
            IoAnswer::Substrate(Ok(Value::String(answer))) => assert_eq!(answer, "program/prove/2"),
            other => panic!("expected the handler's answer, got {other:?}"),
        }
        match host().answer(&crate::kernel::Answering::outside(), &prove()) {
            IoAnswer::Substrate(Err(failure)) => assert_eq!(failure.message, "no substrate host configured for program/prove"),
            other => panic!("control: expected the refusal, got {other:?}"),
        }
    }

    #[test]
    fn control_a_host_without_a_handler_names_the_op_it_cannot_answer() {
        match ask(&host()) {
            IoAnswer::Substrate(Err(failure)) => assert_eq!(failure.message, "no substrate host configured for program/read"),
            other => panic!("expected the refusal, got {other:?}"),
        }
    }

    struct Settled(orbital_core_base::sync::Mutex<std::sync::mpsc::Sender<(String, Result<Value, Value>)>>);

    impl crate::os_host::completion::OsCompletionSink for Settled {
        fn complete(&self, _: &CallSite, _: &str, _: Result<Value, orbital_core_base::os::OsError>) {}

        fn settle(&self, _: &CallSite, key: &str, outcome: Result<Value, Value>) {
            self.0.lock().send((key.to_string(), outcome)).unwrap();
        }
    }

    type Settlements = std::sync::mpsc::Receiver<(String, Result<Value, Value>)>;

    fn sinking_host(sink: bool) -> (NativeHost, Settlements) {
        let handles = Arc::new(OsHandles::default());
        let (tx, rx) = std::sync::mpsc::channel();
        if sink {
            handles.completions.set_sink(Arc::new(Settled(orbital_core_base::sync::Mutex::new(tx))));
        }
        let host = NativeHost::new(
            Arc::new(InMemoryEntityCache::new()),
            Arc::new(crate::credentials::Credentials::from_env(Default::default())),
            OsGrantTable::default(),
            handles,
        )
        .with_substrate(Some(Arc::new(Echo)));
        (host, rx)
    }

    fn keyed(op: &str, key: Option<&str>) -> IoRequest {
        IoRequest::Substrate {
            op: op.to_string(),
            args: vec![Value::Null],
            key: key.map(str::to_string),
            site: Some(CallSite {
                orbital: None,
                trait_name: "Agent".to_string(),
                follow_on: false,
                entity_id: "singleton".to_string(),
                emit: crate::resumable::CallRoutes { success: Some("DONE".to_string()), ..Default::default() },
            }),
            asker: Default::default(),
        }
    }

    fn object(pairs: &[(&str, Value)]) -> Value {
        Value::Object(pairs.iter().map(|(k, v)| (k.to_string().into(), v.clone())).collect())
    }

    #[test]
    fn a_keyed_routed_substrate_ask_is_answered_later_through_the_sink() {
        let (host, settled) = sinking_host(true);
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &keyed("program/read", Some("k1"))), IoAnswer::ServiceDeferred));
        let (key, outcome) = settled.recv_timeout(std::time::Duration::from_secs(2)).expect("the deferred op settles");
        assert_eq!(key, "k1");
        assert_eq!(outcome, Ok(Value::string("program/read/1")));
    }

    #[test]
    fn control_an_unkeyed_substrate_ask_is_answered_in_place() {
        let (host, settled) = sinking_host(true);
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &keyed("program/read", None)), IoAnswer::Substrate(Ok(_))));
        assert!(settled.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "nothing settles later");
    }

    struct Gated {
        entered: std::sync::mpsc::Sender<()>,
        release: orbital_core_base::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl SubstrateHandler for Gated {
        fn run(&self, op: &str, _: &[Value]) -> Result<Value, SubstrateFailure> {
            if op == "behavior/dependencies" {
                self.entered.send(()).unwrap();
                self.release.lock().recv().unwrap();
            }
            Ok(Value::string(op))
        }
    }

    fn gated_host() -> (NativeHost, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>, Settlements) {
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        let (host, settled) = sinking_host(true);
        let host = host.with_substrate(Some(Arc::new(Gated { entered, release: orbital_core_base::sync::Mutex::new(release) })));
        (host, entered_rx, release_tx, settled)
    }

    #[test]
    fn an_unkeyed_substrate_ask_is_answered_while_a_keyed_dependencies_read_is_in_flight() {
        let (host, entered, release, settled) = gated_host();
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &keyed("behavior/dependencies", Some("deps"))), IoAnswer::ServiceDeferred));
        entered.recv_timeout(std::time::Duration::from_secs(2)).expect("the keyed read is in flight");
        for op in ["behavior/source", "behavior/resolve", "behavior/describe", "program/validate"] {
            match host.answer(&crate::kernel::Answering::outside(), &keyed(op, None)) {
                IoAnswer::Substrate(Ok(Value::String(answer))) => assert_eq!(answer, op),
                other => panic!("{op} was not answered while the keyed read was in flight: {other:?}"),
            }
        }
        assert!(settled.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "the keyed read is still in flight");
        release.send(()).unwrap();
        let (key, outcome) = settled.recv_timeout(std::time::Duration::from_secs(2)).expect("the keyed read settles");
        assert_eq!(key, "deps");
        assert_eq!(outcome, Ok(Value::string("behavior/dependencies")));
    }

    #[test]
    fn control_two_keyed_substrate_asks_in_flight_both_settle() {
        let (host, entered, release, settled) = gated_host();
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &keyed("behavior/dependencies", Some("deps"))), IoAnswer::ServiceDeferred));
        entered.recv_timeout(std::time::Duration::from_secs(2)).expect("the keyed read is in flight");
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &keyed("behavior/source", Some("src"))), IoAnswer::ServiceDeferred));
        let (key, _) = settled.recv_timeout(std::time::Duration::from_secs(2)).expect("the second settles");
        assert_eq!(key, "src");
        release.send(()).unwrap();
        let (key, _) = settled.recv_timeout(std::time::Duration::from_secs(2)).expect("the first settles");
        assert_eq!(key, "deps");
    }

    struct Senders(orbital_core_base::sync::Mutex<std::sync::mpsc::Sender<Sender>>);

    impl SubstrateHandler for Senders {
        fn run(&self, _: &str, _: &[Value]) -> Result<Value, SubstrateFailure> {
            Ok(Value::Null)
        }

        fn run_as(&self, asker: &crate::resumable::Asker, op: &str, args: &[Value]) -> Result<Value, SubstrateFailure> {
            self.0.lock().send(asker.answering().expect("the host names its answer").ask().sender()).unwrap();
            self.run(op, args)
        }
    }

    /// The sender the handler or the guest work is told, for the ask `request`.
    fn asked_sender(request: impl FnOnce(std::sync::mpsc::Sender<Sender>) -> IoRequest) -> Sender {
        let (tx, senders) = std::sync::mpsc::channel();
        let (host, _settled) = sinking_host(true);
        let host = host.with_substrate(Some(Arc::new(Senders(orbital_core_base::sync::Mutex::new(tx.clone())))));
        let ask = Answering::of(crate::kernel::process_drive::AskId::mint(), 1, None, false);
        host.answer(&ask, &request(tx));
        senders.recv_timeout(std::time::Duration::from_secs(2)).expect("the work ran")
    }

    fn guest_work(told: std::sync::mpsc::Sender<Sender>) -> IoRequest {
        let IoRequest::Substrate { site, .. } = keyed("program/dispatch", Some("k1")) else { unreachable!() };
        let work = crate::resumable::GuestWorkOnce::asked(Box::new(move |answering, done| {
            told.send(answering.ask().sender()).unwrap();
            done(Ok(Value::Null));
        }));
        IoRequest::GuestWork { op: "program/dispatch", work, key: Some("k1".to_string()), site, reply: None }
    }

    #[test]
    fn a_keyed_deferrals_ask_is_one_nobody_waits_on() {
        assert_eq!(asked_sender(|_| keyed("program/read", Some("k1"))), Sender::DoesNotWait);
        assert_eq!(asked_sender(guest_work), Sender::DoesNotWait);
    }

    #[test]
    fn control_an_unkeyed_asks_sender_waits() {
        assert_eq!(asked_sender(|_| keyed("program/read", None)), Sender::Waits);
    }

    #[test]
    fn edge_a_keyed_ask_with_no_sink_is_answered_in_place() {
        let (host, _settled) = sinking_host(false);
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &keyed("program/read", Some("k1"))), IoAnswer::Substrate(Ok(_))));
    }

    #[test]
    fn edge_a_deferred_agent_port_op_settles_the_payload_an_in_place_completion_carries() {
        let (host, settled) = sinking_host(true);
        let mut ask = keyed("program/dispatch", Some("k1"));
        if let IoRequest::Substrate { args, .. } = &mut ask {
            *args = vec![object(&[("inbound", Value::string("hook")), ("body", Value::string(String::new())), ("headers", object(&[]))])];
        }
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &ask), IoAnswer::ServiceDeferred));
        let (_, outcome) = settled.recv_timeout(std::time::Duration::from_secs(2)).expect("the deferred op settles");
        let answer = Value::string("program/dispatch/1");
        assert_eq!(outcome, Ok(answer), "the result once, with no text copy");
    }


    use crate::effects::executor::{ServiceCaller, ServiceHandler};

    struct GatedService {
        entered: std::sync::mpsc::Sender<Option<ServiceCaller>>,
        release: orbital_core_base::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        cancelled: std::sync::mpsc::Sender<String>,
        fail: bool,
    }

    impl ServiceHandler for GatedService {
        fn call(&self, service: &str, method: &str, _: &Value, _: Option<&str>, caller: Option<&ServiceCaller>) -> Result<Value, String> {
            self.entered.send(caller.cloned()).unwrap();
            self.release.lock().recv().unwrap();
            if self.fail {
                return Err(format!("{service}.{method} refused"));
            }
            Ok(Value::string(format!("{service}.{method}")))
        }

        fn cancel(&self, key: &str) -> Result<(), String> {
            self.cancelled.send(key.to_string()).unwrap();
            Ok(())
        }
    }

    type ServiceRig = (
        NativeHost,
        std::sync::mpsc::Receiver<Option<ServiceCaller>>,
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<(String, Result<Value, Value>)>,
        std::sync::mpsc::Receiver<String>,
    );

    fn service_host(sink: bool, fail: bool) -> ServiceRig {
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        let (cancelled, cancelled_rx) = std::sync::mpsc::channel();
        let (host, settled) = sinking_host(sink);
        let service = GatedService { entered, release: orbital_core_base::sync::Mutex::new(release), cancelled, fail };
        (host.with_service(Some(Arc::new(service))), entered_rx, release_tx, settled, cancelled_rx)
    }

    fn service_ask(key: Option<&str>) -> IoRequest {
        let IoRequest::Substrate { site, .. } = keyed("program/read", key) else { unreachable!() };
        IoRequest::CallService {
            service: "mail".to_string(),
            method: "send".to_string(),
            args: Value::Null,
            key: key.map(str::to_string),
            caller: Some(ServiceCaller { principal: "u1".to_string(), role: None }),
            record: None,
            site: key.and(site),
        }
    }

    #[test]
    fn a_keyed_routed_service_ask_is_answered_later_through_the_sink_and_does_not_hold_the_asker() {
        let (host, entered, release, settled, _) = service_host(true, false);
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &service_ask(Some("k1"))), IoAnswer::ServiceDeferred), "the asking dispatch is released before the service answers");
        let caller = entered.recv_timeout(std::time::Duration::from_secs(2)).expect("the service call is in flight");
        assert_eq!(caller, Some(ServiceCaller { principal: "u1".to_string(), role: None }), "the call runs as the asking user");
        assert!(settled.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "nothing settles before the service answers");
        release.send(()).unwrap();
        let (key, outcome) = settled.recv_timeout(std::time::Duration::from_secs(2)).expect("the deferred call settles");
        assert_eq!(key, "k1");
        assert_eq!(outcome, Ok(Value::string("mail.send")));
    }

    #[test]
    fn a_keyed_routed_service_failure_settles_as_an_error_payload() {
        let (host, _entered, release, settled, _) = service_host(true, true);
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &service_ask(Some("k1"))), IoAnswer::ServiceDeferred));
        release.send(()).unwrap();
        let (_, outcome) = settled.recv_timeout(std::time::Duration::from_secs(2)).expect("the failure settles");
        assert_eq!(outcome, Err(object(&[("error", Value::string("mail.send refused"))])));
    }

    #[test]
    fn control_an_unkeyed_service_ask_and_a_keyed_one_with_no_sink_are_answered_in_place() {
        let (host, _entered, release, settled, _) = service_host(true, false);
        release.send(()).unwrap();
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &service_ask(None)), IoAnswer::Service(Ok(_))));
        assert!(settled.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "nothing settles later");
        let (host, _entered, release, _settled, _) = service_host(false, false);
        release.send(()).unwrap();
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &service_ask(Some("k1"))), IoAnswer::Service(Ok(_))));
    }

    #[test]
    fn cancel_call_of_a_service_ask_in_flight_reaches_the_handler_and_drops_its_outcome() {
        let (host, entered, release, settled, cancelled) = service_host(true, false);
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &service_ask(Some("k1"))), IoAnswer::ServiceDeferred));
        entered.recv_timeout(std::time::Duration::from_secs(2)).expect("the service call is in flight");
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &IoRequest::CancelCall { key: "k1".to_string() }), IoAnswer::Cancelled(Ok(()))));
        assert_eq!(cancelled.recv_timeout(std::time::Duration::from_secs(2)).expect("the handler hears the cancel"), "k1");
        release.send(()).unwrap();
        assert!(settled.recv_timeout(std::time::Duration::from_millis(200)).is_err(), "a cancelled call's outcome is never delivered");
    }

    use crate::resumable::GuestKernel;

    fn guest_session(program: serde_json::Value) -> GuestKernel {
        let schema: OrbitalSchema = from_json_value(&program).unwrap();
        let source = Arc::new(InMemoryEntityCache::new());
        let kernel = RuntimeKernel::new(
            RuntimeEnvironment::Server,
            source.clone(),
            crate::config::KernelConfig { environment: RuntimeEnvironment::Server, runtime_rows_in_kernel: true, ..crate::support::config() },
        );
        kernel.register_schema(schema).unwrap();
        GuestKernel(Some(crate::kernel::GuestSession::fresh(kernel, source, None)))
    }

    fn guest_ask(kernel: GuestKernel, target: &str, key: Option<&str>) -> IoRequest {
        let site = key.map(|key| {
            let IoRequest::Substrate { site: Some(site), .. } = keyed("program/dispatch", Some(key)) else { unreachable!() };
            site
        });
        IoRequest::Guest {
            guest: "guest-1".to_string(),
            kernel: Box::new(kernel),
            targets: vec![target.to_string()],
            event: "GO".to_string(),
            payload: object(&[("n", Value::Int(1))]),
            row: None,
            grants: Default::default(),
            leg: None,
            key: key.map(str::to_string),
            site,
            reply: None,
        }
    }

    fn guest_program() -> serde_json::Value {
        serde_json::json!({
            "name": "Guest", "typeContractVersion": 1, "orbitals": [{
                "name": "G",
                "entity": { "name": "Cell", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Work", "linkedEntity": "Cell",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                        "transitions": [{ "from": "idle", "to": "done", "event": "GO" }]
                    } }]
            }]
        })
    }

    fn moved_to(answer: &Value) -> Option<Value> {
        let Some(Value::Array(outcomes)) = answer.get("outcomes") else { return None };
        outcomes.as_boxed().and_then(<[Value]>::first).and_then(|o| o.get("to")).cloned()
    }

    #[test]
    fn a_keyed_guest_dispatch_runs_the_session_on_its_own_lane_and_settles_its_answer_later() {
        let (host, settled) = sinking_host(true);
        let session = guest_session(guest_program());
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &guest_ask(session.clone(), "Work", Some("g1"))), IoAnswer::ServiceDeferred));
        // The test hosts this guest: its turns run on this thread's drain.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let (key, outcome) = loop {
            if let Some(live) = session.0.as_ref() {
                live.kernel.settle_host_work();
            }
            if let Ok(settled) = settled.recv_timeout(std::time::Duration::from_millis(5)) {
                break settled;
            }
            assert!(std::time::Instant::now() < deadline, "the guest never settles");
        };
        assert_eq!(key, "g1");
        let outcome = outcome.expect("the guest dispatch succeeded");
        assert_eq!(moved_to(&outcome), Some(Value::string("done")));
        assert!(outcome.get("text").is_none(), "the result arrives once, with no text copy");
        let Some(live) = session.0.as_ref() else { unreachable!() };
        assert_eq!(live.kernel.program_turn().get_state("Work", None).map(|state| state.current_state), Some("done".to_string()), "the session kept the move");
    }

    /// The unkeyed guest ask answered as a parked turn's later work, the guest's calling-thread mailbox served here.
    fn answered_later(request: IoRequest) -> Result<Value, SubstrateFailure> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let guest = match &request {
                IoRequest::Guest { kernel, .. } => kernel.0.as_ref().map(|session| session.kernel.clone()),
                _ => None,
            };
            run_guest_later(&crate::kernel::Answering::outside(), &request, Box::new(move |answered| {
                let _ = tx.send(answered);
            }));
            if let Some(guest) = guest {
                guest.settle_host_work();
            }
        });
        rx.recv_timeout(std::time::Duration::from_secs(10)).expect("the guest ask is answered through its done")
    }

    #[test]
    fn an_unkeyed_guest_dispatch_is_answered_through_its_done() {
        match answered_later(guest_ask(guest_session(guest_program()), "Work", None)) {
            Ok(answer) => assert_eq!(moved_to(&answer), Some(Value::string("done"))),
            other => panic!("expected the answer, got {other:?}"),
        }
    }

    #[test]
    fn host_answer_refuses_an_unkeyed_guest_ask_as_unprovided() {
        let (host, _settled) = sinking_host(true);
        let session = guest_session(guest_program());
        match host.answer(&crate::kernel::Answering::outside(), &guest_ask(session.clone(), "Work", None)) {
            IoAnswer::Substrate(Err(failure)) => {
                assert_eq!(crate::agent_ports::guest_failure_kind(&failure.errors), Some(Value::string("unsupported")), "{failure:?}");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        let Some(live) = session.0.as_ref() else { unreachable!() };
        live.kernel.settle_host_work();
        assert_ne!(live.kernel.program_turn().get_state("Work", None).map(|state| state.current_state), Some("done".to_string()), "a refused ask moves nothing");
    }

    #[test]
    fn a_detached_session_is_refused_and_a_trait_the_guest_lacks_moves_nothing() {
        match answered_later(guest_ask(GuestKernel(None), "Work", None)) {
            Err(failure) => {
                assert_eq!(crate::agent_ports::guest_failure_kind(&failure.errors), Some(Value::string("unsupported")), "{failure:?}");
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
        match answered_later(guest_ask(guest_session(guest_program()), "Missing", None)) {
            Ok(answer) => assert_eq!(moved_to(&answer), None, "as an in-kernel guest dispatch answers it"),
            other => panic!("expected an empty answer, got {other:?}"),
        }
    }

    /// A split guest's host that answers every request leg as an ended session, as a served host does (EXEC-DIST-19).
    struct EndedSessionHost(Arc<RuntimeKernel>);

    impl crate::kernel::guest_hosting::GuestHost for EndedSessionHost {
        fn begin_leg_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<crate::kernel::OpId>, done: crate::kernel::guest_hosting::GuestLegDone) {
            done(Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host opens no .lolo leg")))
        }
        fn kernel(&self) -> Arc<RuntimeKernel> {
            self.0.clone()
        }
        fn environment_of(&self, _name: &str) -> Option<String> {
            None
        }
        fn credential_of(&self, _name: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn deferred_denials(&self) -> Vec<(String, u64)> {
            Vec::new()
        }
        fn register(&self, _schema: OrbitalSchema) -> Result<(), String> {
            Ok(())
        }
        fn mount_later(&self, _: crate::kernel::guest_hosting::GuestMount<'_>, done: crate::kernel::guest_hosting::MountDone) {
            done(Ok(Vec::new()))
        }
        fn dispatch_later(&self, ask: crate::kernel::guest_hosting::GuestDispatch<'_>) {
            (ask.done)(Ok(Vec::new()))
        }
        fn request_later(&self, _: &Value, _: &orbital_core_base::value::ValueMap, _op: Option<crate::kernel::OpId>, done: crate::kernel::guest_hosting::GuestLegDone) {
            done(Err(SubstrateFailure {
                message: "session tab-a ended: mount again with the frames the client holds".to_string(),
                errors: vec![object(&[("code", Value::string("SESSION_ENDED")), ("status", Value::Int(409))])],
            }))
        }
        fn inbound_later(&self, _: &orbital_core_base::value::ValueMap, _op: Option<crate::kernel::OpId>, done: crate::kernel::guest_hosting::GuestLegDone) {
            done(Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Unsupported, "program/dispatch: this guest's host delivers no inbound hook")))
        }
        fn settle_leg_later(&self, _: &str, done: crate::kernel::guest_hosting::SettleDone) {
            done(Err("this guest's host opens no .lolo leg".to_string()))
        }
        fn step_later(&self, ask: crate::kernel::guest_hosting::GuestStepLater<'_>) {
            (ask.done)(Err("this guest's host runs no single step".to_string()))
        }
        fn tick_pass(&self) -> Result<crate::resumable::DispatchOutcomes, String> {
            Ok(Vec::new())
        }
    }

    fn ended_split_guest() -> GuestKernel {
        let GuestKernel(Some(mut session)) = guest_session(guest_program()) else { unreachable!() };
        session.host = Some(Arc::new(EndedSessionHost(session.kernel.clone())));
        session.split = true;
        GuestKernel(Some(session))
    }

    fn leg_ask(kernel: GuestKernel, key: Option<&str>) -> IoRequest {
        let mut ask = guest_ask(kernel, "Work", key);
        if let IoRequest::Guest { leg, .. } = &mut ask {
            *leg = Some(object(&[("orbital", Value::string("G")), ("event", Value::string("GO")), ("clientId", Value::string("tab-a"))]));
        }
        ask
    }

    fn first_code(errors: &[Value]) -> Option<Value> {
        errors.first().and_then(|e| e.get("code")).cloned()
    }

    #[test]
    fn g_cross_729_a_keyed_leg_to_an_ended_session_settles_with_its_session_ended_code() {
        let (host, settled) = sinking_host(true);
        assert!(matches!(host.answer(&crate::kernel::Answering::outside(), &leg_ask(ended_split_guest(), Some("g1"))), IoAnswer::ServiceDeferred));
        let (_, outcome) = settled.recv_timeout(std::time::Duration::from_secs(10)).expect("the guest settles");
        let failure = outcome.expect_err("an ended session refuses the leg");
        let Some(Value::Array(errors)) = failure.get("errors") else { panic!("the settled failure carries no errors: {failure:?}") };
        assert_eq!(first_code(errors.as_boxed().expect("boxed errors")), Some(Value::string("SESSION_ENDED")), "{failure:?}");
        assert_eq!(errors.as_boxed().and_then(<[Value]>::first).and_then(|e| e.get("status")).cloned(), Some(Value::Int(409)), "{failure:?}");
    }

    #[test]
    fn control_an_unkeyed_leg_to_an_ended_session_keeps_its_code_too() {
        match answered_later(leg_ask(ended_split_guest(), None)) {
            Err(failure) => assert_eq!(first_code(&failure.errors), Some(Value::string("SESSION_ENDED")), "{failure:?}"),
            other => panic!("expected the refusal, got {other:?}"),
        }
    }

    #[test]
    fn edge_a_host_with_no_sink_starts_no_keyed_guest_and_names_why() {
        let (host, _settled) = sinking_host(false);
        match host.answer(&crate::kernel::Answering::outside(), &guest_ask(guest_session(guest_program()), "Work", Some("g1"))) {
            IoAnswer::Substrate(Err(failure)) => {
                assert_eq!(crate::agent_ports::guest_failure_kind(&failure.errors), Some(Value::string("unsupported")));
            }
            other => panic!("expected the refusal, got {other:?}"),
        }
    }
}
