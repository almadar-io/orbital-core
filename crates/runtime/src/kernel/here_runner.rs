//! The runner of a kernel no host drives (EXEC-CONC-2, one scheduler): its owners' mailboxes run on the calling-thread
//! scheduler ([`super::scheduler::here`]), one bounded turn at a time, and every ask a step makes is answered by the
//! kernel's own port ([`crate::resumable::IoPort`]'s `answer_here`). A kernel behind the `Arc` of
//! [`RuntimeKernel::shared`] is served when it is made shared, so every entry is a message to its Program mailbox and
//! the caller drains until the reply lands.

use super::owners::{OwnerCompletion, OwnerRunner};
use super::process_drive::{AskScope, AskScopeOf, Held};
use super::scheduler::here::HereQueue;
use super::RuntimeKernel;
use crate::resumable::{CallSite, DispatchContinuation, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, PendingRequest};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// A called unit parked on the host's answers to its asks: its caller is waiting on its reply, and the host answers
/// through the caller's flight.
struct AskedCallee {
    token: u64,
    continuation: DispatchContinuation,
    requests: Vec<PendingRequest>,
    held: Held,
    kernel: Arc<RuntimeKernel>,
    /// The process the callee steps as, resumed as it again.
    acting: Option<super::process::ProcessId>,
}

/// The asks of a dispatch on a kernel no host drives: answered by the kernel's own port.
struct KernelAnswers;

impl AskScope for KernelAnswers {
    fn answer(&self, kernel: &RuntimeKernel, request: &IoRequest) -> IoAnswer {
        kernel.io.answer_here(request)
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
    asked: Mutex<Vec<AskedCallee>>,
    /// The call each pending call's slot (its address) sent, by token.
    calls: Mutex<Vec<(usize, u64)>>,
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

    pub(crate) fn bind(&self, slot: &Arc<super::owners::CalledSlot>, token: u64) {
        self.calls.lock().push((Arc::as_ptr(slot) as usize, token));
    }

    pub(crate) fn token_of(&self, slot: &Arc<super::owners::CalledSlot>) -> Option<u64> {
        let at = Arc::as_ptr(slot) as usize;
        self.calls.lock().iter().find(|(bound, _)| *bound == at).map(|(_, token)| *token)
    }

    pub(crate) fn unbind(&self, slot: &Arc<super::owners::CalledSlot>) {
        let at = Arc::as_ptr(slot) as usize;
        self.calls.lock().retain(|(bound, _)| *bound != at);
    }

    pub(crate) fn is_asking(&self, token: u64) -> bool {
        self.asked.lock().iter().any(|asked| asked.token == token)
    }

    pub(crate) fn requests_of(&self, token: u64) -> Vec<PendingRequest> {
        self.asked.lock().iter().find(|asked| asked.token == token).map(|asked| asked.requests.clone()).unwrap_or_default()
    }

    /// A called unit's host asks: it parks holding them, its caller's flight hands them to the host and the host's answers
    /// come back through [`Self::answer_asked`].
    pub(crate) fn park_asked(&self, kernel: &RuntimeKernel, token: u64, held: Held, continuation: DispatchContinuation, requests: Vec<PendingRequest>) {
        let Some(kernel) = kernel.self_ref.read().clone().and_then(|own| own.upgrade()) else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "a called unit asked the host on a kernel no host holds; its call ends");
            return drop(held);
        };
        let acting = continuation.owner.as_deref().cloned().or_else(|| kernel.acting());
        self.asked.lock().push(AskedCallee { token, continuation, requests, held, kernel, acting });
    }

    /// Give the host's answers to the called unit parked on `token`: it resumes and runs on; false when none is parked on it.
    pub(crate) fn answer_asked(&self, token: u64, replies: Vec<IoReply>) -> bool {
        let taken = {
            let mut asked = self.asked.lock();
            asked.iter().position(|asked| asked.token == token).map(|at| asked.remove(at))
        };
        let Some(AskedCallee { continuation, held, kernel, acting, .. }) = taken else { return false };
        let Some(runner) = held.runner() else { return true };
        let _acting = acting.map(|process| kernel.act_as(process));
        match kernel.resume(continuation, replies) {
            Err(error) => kernel.end_held(&runner, held, Err(error)),
            Ok(progress) => kernel.drive_held(&runner, progress, held),
        }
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
        let Some(token) = runner.token_of(slot) else { return Ok(false) };
        let settled = || slot.ready() || runner.is_asking(token);
        if !settled() && runner.queue().drain_until(&settled) != super::scheduler::here::Drained::Ready {
            return Err(super::KernelError::SelfWait("the call can never be answered: nothing is runnable on the calling-thread scheduler and its callee did not ask the host, so its caller would wait on itself (EXEC-CONC-2)".to_string()));
        }
        if slot.ready() {
            runner.unbind(slot);
            return Ok(false);
        }
        Ok(true)
    }

    /// The requests the unit called on `slot` is parked on, when it asked the host.
    pub(crate) fn callee_requests(&self, slot: &Arc<super::owners::CalledSlot>) -> Vec<PendingRequest> {
        let runner = self.here_runner.read().clone();
        runner.and_then(|runner| runner.token_of(slot).map(|token| runner.requests_of(token))).unwrap_or_default()
    }

    /// The host's `replies` to a dispatch parked on a call whose callee asked the host: the callee resumes with them and
    /// `Ok(None)` says so; `Ok(Some(replies))` hands back the replies of a dispatch that is not.
    pub(crate) fn answer_callee(&self, continuation: &mut DispatchContinuation, replies: Vec<IoReply>) -> Option<Vec<IoReply>> {
        let runner = self.here_runner.read().clone();
        let routed = runner.as_ref().and_then(|runner| {
            let token = runner.token_of(continuation.parked_on_owner_call()?)?;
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

    fn run_completion(&self, _kernel: &RuntimeKernel, completion: OwnerCompletion, _postponed: bool) {
        drop(completion);
    }

    fn completion_waits(&self, _key: &str, _session_waits: &dyn Fn(&str) -> bool) -> bool {
        false
    }
}
