//! The runner of a kernel no host drives (EXEC-CONC-2, one scheduler): its owners' mailboxes run on the calling-thread
//! scheduler ([`super::scheduler::here`]), one bounded turn at a time, and every ask a step makes is answered by the
//! kernel's own port ([`crate::resumable::IoPort`]'s `answer_here`, or `answer_hostless` for a guest with no host). A kernel behind the `Arc` of
//! [`RuntimeKernel::shared`] is served when it is made shared, so every entry is a message to its Program mailbox and
//! the caller drains until the reply lands.

use super::owners::{HostParked, OwnerCompletion, OwnerRunner, YieldedTurn};
use super::process_drive::{AskScope, AskScopeOf};
use super::scheduler::here::HereQueue;
use super::RuntimeKernel;
use crate::resumable::{CallSite, DispatchContinuation, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, PendingRequest};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// A turn parked on the host's answers to its asks, by the token its flight names: it is parked in its process's
/// mailbox record ([`HostParked`]), and the host's answers send it its rest.
struct AskedTurn {
    token: u64,
    requests: Vec<PendingRequest>,
    parked: HostParked,
    /// Weak: the runner is the kernel's own, so a strong hold here is a cycle that outlives a closed program (G-CROSS-632).
    kernel: std::sync::Weak<RuntimeKernel>,
}

/// The asks of a dispatch on a kernel no host drives: answered by the kernel's own port.
struct KernelAnswers;

impl AskScope for KernelAnswers {
    fn answer(&self, kernel: &RuntimeKernel, _ask: &super::Answering, request: &IoRequest) -> IoAnswer {
        match kernel.io.no_port_host() {
            true => kernel.answer_hostless(request),
            false => kernel.io.answer_here(request),
        }
    }
}

/// The runner of one program's kernels served with [`RuntimeKernel::serve_here`]: it owns the program's run queue and
/// drain token, shared by the program kernel and its owner kernels (owner 2026-12-02).
#[derive(Default)]
pub(crate) struct HereRunner {
    queue: HereQueue,
    /// Whether the host answers the asks of a unit another owner called, through its caller's flight.
    by_host: AtomicBool,
    next_token: AtomicU64,
    asked: Mutex<Vec<AskedTurn>>,
}

impl HereRunner {
    pub(crate) fn queue(&self) -> &HereQueue {
        &self.queue
    }

    pub(crate) fn by_host(&self) -> bool {
        self.by_host.load(Ordering::Acquire)
    }

    pub(crate) fn new_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::AcqRel)
    }

    pub(crate) fn is_asking(&self, token: u64) -> bool {
        self.asked.lock().iter().any(|asked| asked.token == token)
    }

    /// The tokens of the turns parked on host asks, in the order they parked.
    pub(crate) fn asking_tokens(&self) -> Vec<u64> {
        self.asked.lock().iter().map(|asked| asked.token).collect()
    }

    /// Whether the turn parked on `token` holds its process while the host answers (an unkeyed ask does, EXEC-CONC-13).
    pub(crate) fn holds_of(&self, token: u64) -> bool {
        self.asked.lock().iter().any(|asked| asked.token == token && asked.parked.turn.continuation.holds_process())
    }

    pub(crate) fn requests_of(&self, token: u64) -> Vec<PendingRequest> {
        self.asked.lock().iter().find(|asked| asked.token == token).map(|asked| asked.requests.clone()).unwrap_or_default()
    }

    /// A turn's host asks: it parks holding them in its process's mailbox record, its flight hands them to the host and
    /// the host's answers come back through [`Self::answer_asked`].
    pub(crate) fn park_asked(&self, kernel: &RuntimeKernel, message: &super::Turn<'_>, token: u64, turn: YieldedTurn, frame: Option<String>, holds: bool, requests: Vec<PendingRequest>) {
        let Some(own) = kernel.self_ref.read().clone().and_then(|own| own.upgrade()) else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "a turn asked the host on a kernel no host holds; its dispatch ends");
            return;
        };
        let parked = kernel.park_for_host(message, turn, frame, holds);
        self.asked.lock().push(AskedTurn { token, requests, parked, kernel: Arc::downgrade(&own) });
    }

    /// End the turn parked on `token` unanswered: its rest is dropped and its reply hears that it ended; false when none is
    /// parked on it.
    pub(crate) fn drop_asked(&self, token: u64) -> bool {
        let taken = {
            let mut asked = self.asked.lock();
            asked.iter().position(|asked| asked.token == token).map(|at| asked.remove(at))
        };
        taken.is_some()
    }

    /// Give the host's answers to the turn parked on `token`: its rest goes to the front of its process's mailbox and
    /// resumes there; false when none is parked on it. A caller parked on a callee's asks hands the replies to the callee.
    pub(crate) fn answer_asked(&self, token: u64, replies: Vec<IoReply>) -> bool {
        let taken = {
            let mut asked = self.asked.lock();
            asked.iter().position(|asked| asked.token == token).map(|at| asked.remove(at))
        };
        let Some(AskedTurn { mut parked, kernel, .. }) = taken else { return false };
        let Some(kernel) = kernel.upgrade() else { return false };
        let replies = kernel.answer_callee(&mut parked.turn.continuation, replies).unwrap_or_default();
        parked.answer(replies);
        true
    }
}

impl RuntimeKernel {
    /// Have the host answer the asks of a unit another owner called, handed to it as the requests of the caller's flight.
    /// Only a kernel [`Self::serve_here`] serves has the runner for it.
    pub fn answer_calls_by_host(&self) {
        if let Some(runner) = self.here_runner.read().as_ref() {
            runner.by_host.store(true, Ordering::Release);
        }
    }

    /// The runner of this kernel when the host answers the asks of a unit another owner called.
    pub(crate) fn host_runner(&self) -> Option<Arc<HereRunner>> {
        self.here_runner.read().clone().filter(|runner| runner.by_host())
    }

    /// Wait on the call `pending` while the host answers its callee's asks: the queue runs until the callee replies or parks
    /// on host asks. True when it parked, the caller's flight then hands the host its requests; a call this runner
    /// does not track, or a callee that replied, is false.
    pub(crate) fn callee_asks_host(&self, pending: &super::owners::PendingCall) -> Result<bool, super::KernelError> {
        let Some(runner) = self.host_runner() else { return Ok(false) };
        let slot = pending.slot();
        let Some(token) = slot.token() else { return Ok(false) };
        let settled = || slot.ready() || runner.is_asking(token);
        if super::scheduler::serve::serve_queue_until(Some(runner.queue()), &settled, super::scheduler::serve::OnIdle::Return)? == super::scheduler::serve::Served::Idle {
            return Err(super::KernelError::SelfWait("the call can never be answered: nothing is runnable on the calling-thread scheduler and its callee did not ask the host, so its caller would wait on itself (EXEC-CONC-2)".to_string()));
        }
        if slot.ready() {
            return Ok(false);
        }
        Ok(true)
    }

    /// A fresh token a dispatch posted for this host-answered kernel parks its host asks under; `None` when the host does
    /// not answer through this kernel's runner.
    pub(crate) fn host_token(&self) -> Option<u64> {
        self.host_runner().map(|runner| runner.new_token())
    }

    /// Run the calling-thread queue until `reply` lands or the dispatch posted under `token` parks on host asks.
    /// A turn parked on host asks whose token no flight names yet (`claimed`): the dispatch's own, else a unit it called.
    pub(crate) fn wait_posted(&self, token: u64, reply: &super::viewer_dispatch::ViewerReply, claimed: &[u64]) -> super::viewer_dispatch::HostWait {
        use super::viewer_dispatch::HostWait;
        let Some(runner) = self.host_runner() else { return HostWait::Idle };
        let asking = || if runner.is_asking(token) { Some(token) } else { runner.asking_tokens().into_iter().find(|asked| !claimed.contains(asked)) };
        match super::scheduler::serve::serve_queue_until(Some(runner.queue()), &|| reply.ready() || asking().is_some(), super::scheduler::serve::OnIdle::Return) {
            Ok(super::scheduler::serve::Served::Ready) if reply.ready() => HostWait::Replied,
            Ok(super::scheduler::serve::Served::Ready) => asking().map_or(HostWait::Idle, HostWait::Asking),
            _ => HostWait::Idle,
        }
    }

    /// The host asks the dispatch parked under `token` waits on.
    pub(crate) fn posted_requests(&self, token: u64) -> Vec<PendingRequest> {
        self.host_runner().map(|runner| runner.requests_of(token)).unwrap_or_default()
    }

    /// The host's `replies` to the dispatch parked under `token`: it resumes with them; false when none is parked on it.
    pub(crate) fn answer_posted(&self, token: u64, replies: Vec<IoReply>) -> bool {
        self.host_runner().is_some_and(|runner| runner.answer_asked(token, replies))
    }

    /// Whether the dispatch parked under `token` holds its process until the host answers it.
    pub(crate) fn posted_holds(&self, token: u64) -> bool {
        self.host_runner().is_some_and(|runner| runner.holds_of(token))
    }

    /// End the dispatch parked under `token` unanswered.
    pub(crate) fn drop_posted(&self, token: u64) {
        if let Some(runner) = self.host_runner() {
            runner.drop_asked(token);
        }
    }

    /// The requests the unit called on `slot` is parked on, when it asked the host.
    pub(crate) fn callee_requests(&self, slot: &Arc<super::owners::CalledSlot>) -> Vec<PendingRequest> {
        let runner = self.here_runner.read().clone();
        runner.and_then(|runner| slot.token().map(|token| runner.requests_of(token))).unwrap_or_default()
    }

    /// The host's `replies` to a dispatch parked on a call whose callee asked the host: the callee resumes with them and
    /// `Ok(None)` says so; `Ok(Some(replies))` hands back the replies of a dispatch that is not.
    pub(crate) fn answer_callee(&self, continuation: &mut DispatchContinuation, replies: Vec<IoReply>) -> Option<Vec<IoReply>> {
        let runner = self.here_runner.read().clone();
        let routed = runner.as_ref().and_then(|runner| {
            let token = continuation.parked_on_owner_call()?.token()?;
            runner.is_asking(token).then_some((runner, token))
        });
        match routed {
            Some((runner, token)) => {
                drop(continuation.held.take());
                runner.answer_asked(token, replies);
                None
            }
            None => Some(replies),
        }
    }
}

impl OwnerRunner for HereRunner {
    fn threads(&self) -> bool {
        false
    }

    fn here_queue(&self) -> Option<&HereQueue> {
        Some(&self.queue)
    }

    fn kernel_answers(&self) -> bool {
        true
    }

    fn scope(&self, _of: AskScopeOf<'_>) -> Box<dyn AskScope> {
        Box::new(KernelAnswers)
    }

    fn report(&self, site: &CallSite, event: &str, _payload: &Value, _client_id: Option<&str>, result: Result<DispatchOutcomes, DispatchError>) {
        if let Err(error) = result {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, event, error = %error, "a message of a kernel no host drives ended in error");
        }
    }

    fn run_completion(&self, _kernel: &RuntimeKernel, _message: &super::Turn<'_>, completion: OwnerCompletion, _postponed: bool) {
        drop(completion);
    }

    fn completion_waits(&self, _key: &str, _session_waits: &dyn Fn(&str) -> bool) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KernelConfig;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use crate::effects::executor::{SubstrateFailure, SubstrateHandler};
    use crate::entity_source::InMemoryEntityCache;

    struct Answered;

    impl SubstrateHandler for Answered {
        fn run(&self, _: &str, _: &[Value]) -> Result<Value, SubstrateFailure> {
            Ok(Value::Bool(true))
        }
    }

    fn kernel() -> Arc<RuntimeKernel> {
        let config = KernelConfig { substrate_handler: Some(Arc::new(Answered)), ..KernelConfig::default() };
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config)
    }

    fn scoped_answer(kernel: &RuntimeKernel) -> IoAnswer {
        let runner = kernel.here_runner.read().clone().expect("a kernel no host drives has a runner");
        let ask = super::super::Answering::of(super::super::AskId::mint(), 0, None, false);
        let request = IoRequest::Substrate { op: "audio/clock".to_string(), args: Vec::new(), key: None, site: None, asker: Default::default() };
        runner.scope(AskScopeOf::Program).answer(kernel, &ask, &request)
    }

    #[test]
    fn a_hostless_guests_ask_is_answered_by_its_own_scope() {
        let guest = kernel();
        guest.io.set_no_port_host();
        assert!(matches!(scoped_answer(&guest), IoAnswer::Substrate(Err(_))));
    }

    #[test]
    fn control_a_kernel_that_is_no_hostless_guest_answers_from_its_own_port() {
        assert!(matches!(scoped_answer(&kernel()), IoAnswer::Substrate(Ok(Value::Bool(true)))));
    }
}
