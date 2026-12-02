//! The runner of a kernel no host drives (EXEC-CONC-2, one scheduler): its owners' mailboxes run on the calling-thread
//! scheduler ([`super::scheduler::here`]), one bounded turn at a time, and every ask a step makes is answered by the
//! kernel's own port ([`crate::resumable::IoPort`]'s `answer_here`). A kernel behind the `Arc` of
//! [`RuntimeKernel::shared`] is served when it is made shared, so every entry is a message to its Program mailbox and
//! the caller drains until the reply lands.

use super::owners::{CalledAnswer, HostHandle, OwnerCompletion, OwnerRunner, YieldedTurn};
use super::viewer_dispatch::{ViewerDispatch, ViewerReplyTo, ViewerThread};
use super::scheduler::here::HereQueue;
use super::RuntimeKernel;
use crate::resumable::{Asking, DispatchContinuation, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, PendingRequest, Progress, Turn};
use orbital_core_base::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// What a turn of a cascade reports when its run ends.
enum End {
    /// A delivery's, a tick's or a due tick's cascade: nobody waits on it.
    Owned,
    /// A viewer's dispatch: its caller waits on the reply.
    Viewer { reply: ViewerReplyTo, thread: ViewerThread, _ticket: Option<super::mount_barrier::LineageTicket> },
    /// A unit another owner called: its caller waits on the answer.
    Called(CalledAnswer),
}

/// What a yielded or parked cascade keeps for its next turn.
struct Held {
    end: Option<End>,
    /// The call a unit another owner called is, when its host answers its asks itself.
    token: Option<u64>,
}

thread_local! {
    static CALLING: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Run `body`, which hands a called unit to its runner, with that call's `token` for the runner to read.
pub(super) fn calling<R>(token: Option<u64>, body: impl FnOnce() -> R) -> R {
    CALLING.with(|slot| slot.set(token));
    let out = body();
    CALLING.with(|slot| slot.set(None));
    out
}

/// A called unit parked on the host's answers to its asks: its caller is waiting on its reply, and the host answers
/// through the caller's flight.
struct AskedCallee {
    token: u64,
    continuation: DispatchContinuation,
    requests: Vec<PendingRequest>,
    held: Held,
    kernel: Arc<RuntimeKernel>,
}

impl Held {
    fn what(&self) -> String {
        match &self.end {
            Some(End::Called(called)) => called.what().to_string(),
            _ => String::new(),
        }
    }

    fn finish(mut self, result: Result<DispatchOutcomes, DispatchError>) {
        match self.end.take() {
            Some(End::Viewer { reply, .. }) => reply.send(result),
            Some(End::Called(called)) => called.finish(result),
            Some(End::Owned) | None => {
                if let Err(error) = result {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, error = %error, "a message of a kernel no host drives ended in error");
                }
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let down = if std::thread::panicking() {
            crate::kernel::call::Down::Crashed("a turn of the cascade panicked; the rest of it was dropped".to_string())
        } else {
            crate::kernel::call::Down::Ended("the rest of the cascade was dropped before it ran: its owner's mailbox, its session or its kernel ended".to_string())
        };
        match self.end.take() {
            Some(End::Viewer { reply, .. }) => reply.send(Err(DispatchError::Down(down))),
            Some(End::Called(called)) => called.finish(Err(DispatchError::Down(down))),
            Some(End::Owned) | None => {}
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

    /// Give the host's answers to the called unit parked on `token`: it resumes and runs on; false when none is parked on it.
    pub(crate) fn answer_asked(&self, token: u64, replies: Vec<IoReply>) -> bool {
        let taken = {
            let mut asked = self.asked.lock();
            asked.iter().position(|asked| asked.token == token).map(|at| asked.remove(at))
        };
        let Some(AskedCallee { continuation, held, kernel, .. }) = taken else { return false };
        match kernel.resume(continuation, replies) {
            Err(error) => held.finish(Err(error)),
            Ok(progress) => self.turn(&kernel, progress, held),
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

fn answer(kernel: &RuntimeKernel) -> impl Fn(&IoRequest) -> IoAnswer + Sync + '_ {
    move |request| kernel.io.answer_here(request)
}

impl HereRunner {
    /// Drive `progress` for the rest of this turn: ended, `held` reports; yielded or parked at a unit boundary or a call,
    /// the rest goes to the front of its mailbox.
    fn turn(&self, kernel: &RuntimeKernel, progress: Progress<DispatchOutcomes>, held: Held) {
        let _now = kernel.answer_kernel_now();
        let driven = if held.token.is_some() && self.by_host() {
            crate::resumable::drive_turn_asking(kernel, progress)
        } else {
            Asking::Turn(crate::resumable::drive_turn(kernel, progress, &answer(kernel)))
        };
        let (continuation, parked) = match driven {
            Asking::Turn(Turn::Ended(result)) => return held.finish(result),
            Asking::Turn(Turn::Yielded(continuation)) => (continuation, false),
            Asking::Turn(Turn::Parked(continuation)) => (continuation, true),
            Asking::Asked(continuation, requests) => return self.park_asked(held, continuation, requests),
        };
        let what = held.what();
        let viewer = matches!(held.end, Some(End::Viewer { .. }));
        let turn = YieldedTurn { continuation, held: Box::new(held), what, viewer, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0 };
        let sent = if parked { kernel.park_turn(turn) } else { kernel.continue_owner_turn(turn) };
        if let Err(turn) = sent {
            let _whole = super::scheduler::TurnBudget::off();
            self.continue_turn(kernel, turn);
        }
    }
}

impl HereRunner {
    /// A called unit's host asks: it parks holding them, its caller's flight hands them to the host and the host's answers
    /// come back through [`Self::answer_asked`].
    fn park_asked(&self, held: Held, continuation: DispatchContinuation, requests: Vec<PendingRequest>) {
        let (Some(token), Some(kernel)) = (held.token, continuation.owner.clone()) else {
            return held.finish(Err(DispatchError::Kernel(super::KernelError::Internal("a called unit asked the host with no owner kernel to resume on".to_string()))));
        };
        self.asked.lock().push(AskedCallee { token, continuation, requests, held, kernel });
    }
}

impl OwnerRunner for HereRunner {
    fn threads(&self) -> bool {
        false
    }

    fn here_queue(&self) -> Option<&HereQueue> {
        Some(&self.queue)
    }

    fn run_owned(&self, kernel: &RuntimeKernel, _first: (&str, &str, &str), progress: Progress<DispatchOutcomes>) {
        self.turn(kernel, progress, Held { end: Some(End::Owned), token: None });
    }

    fn run_completion(&self, _kernel: &RuntimeKernel, completion: OwnerCompletion, _postponed: bool) {
        drop(completion);
    }

    fn completion_waits(&self, _key: &str, _session_waits: &dyn Fn(&str) -> bool) -> bool {
        false
    }

    fn run_store_pass(&self, kernel: &RuntimeKernel, progress: Progress<DispatchOutcomes>) -> Result<DispatchOutcomes, DispatchError> {
        let _now = kernel.answer_kernel_now();
        crate::resumable::drive_blocking(kernel, progress, &|request| kernel.io.answer_here(request))
    }

    fn run_called(&self, kernel: &RuntimeKernel, progress: Progress<DispatchOutcomes>, _caller: Option<&HostHandle>) -> Result<DispatchOutcomes, DispatchError> {
        let _now = kernel.answer_kernel_now();
        crate::resumable::drive_blocking(kernel, progress, &|request| kernel.io.answer_here(request))
    }

    fn drive_called(&self, kernel: &RuntimeKernel, progress: Progress<DispatchOutcomes>, _caller: Option<&HostHandle>, called: CalledAnswer) {
        let token = CALLING.with(|slot| slot.take());
        self.turn(kernel, progress, Held { end: Some(End::Called(called)), token });
    }

    fn continue_turn(&self, kernel: &RuntimeKernel, turn: YieldedTurn) {
        let YieldedTurn { continuation, held, .. } = turn;
        let Ok(held) = held.downcast::<Held>() else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "a yielded cascade the runner of a kernel no host drives did not drive was dropped");
            return;
        };
        let held = *held;
        let _viewer = match &held.end {
            Some(End::Viewer { thread, .. }) => Some(kernel.enter_viewer_thread(thread)),
            _ => None,
        };
        match kernel.resume(continuation, Vec::new()) {
            Err(error) => held.finish(Err(error)),
            Ok(progress) => self.turn(kernel, progress, held),
        }
    }

    fn run_viewer_dispatch(&self, kernel: &RuntimeKernel, dispatch: ViewerDispatch, thread: ViewerThread, reply: ViewerReplyTo) {
        let _viewer = kernel.enter_viewer_thread(&thread);
        let ViewerDispatch { start, _ticket, .. } = dispatch;
        let held = Held { end: Some(End::Viewer { reply, thread, _ticket }), token: None };
        let started = {
            let _now = kernel.answer_kernel_now();
            start()
        };
        match started {
            Err(error) => held.finish(Err(error)),
            Ok(progress) => self.turn(kernel, progress, held),
        }
    }
}
