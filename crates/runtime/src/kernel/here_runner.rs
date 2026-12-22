//! The runner of a kernel no host drives (EXEC-CONC-2, one scheduler): its owners' mailboxes run on the calling-thread
//! scheduler ([`super::scheduler::here`]), one bounded turn at a time, and every ask a step makes is answered by the
//! kernel's own port ([`crate::resumable::IoPort`]'s `answer_here`, or `answer_hostless` for a guest with no host). A kernel behind the `Arc` of
//! [`RuntimeKernel::shared`] is served when it is made shared, so every entry is a message to its Program mailbox and
//! the caller drains until the reply lands.

use super::owners::{HostParked, OwnerCompletion, OwnerRunner, YieldedTurn};
use super::process_drive::{AskScope, AskScopeOf, OsReads};
use super::scheduler::here::HereQueue;
use super::viewer_dispatch::Notice;
use super::{HostRan, RuntimeKernel};
use crate::effects::response::EventResponse;
use crate::effects::LiveBroadcastItem;
use crate::resumable::{ask_runs, AskRun, CallSite, DispatchContinuation, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, LaterDone, PendingRequest};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// A turn parked on the host's answers to its asks, by the token its flight names: it is parked in its process's
/// mailbox record ([`HostParked`]), and the host's answers send it its rest.
struct AskedTurn {
    token: u64,
    requests: Vec<PendingRequest>,
    /// Whether the turn holds its process until the host answers it (an unkeyed ask does, EXEC-CONC-13).
    holds: bool,
    stage: AskStage,
}

enum AskStage {
    /// The turn's later work runs first and has the turn: the host is not asked yet.
    Starting(u64),
    Askable(Box<Askable>),
}

/// One host ask of a batch with the later work started before it, in ask order.
struct Stage {
    later: Vec<PendingRequest>,
    host: Vec<PendingRequest>,
}

fn stages(requests: Vec<PendingRequest>) -> VecDeque<Stage> {
    let mut stages = VecDeque::new();
    let mut later = Vec::new();
    for run in ask_runs(requests, OsReads::AnswererReads) {
        match run {
            AskRun::Later(run) => later = run,
            AskRun::Answered(host) => stages.push_back(Stage { later: std::mem::take(&mut later), host }),
        }
    }
    if !later.is_empty() || stages.is_empty() {
        stages.push_back(Stage { later, host: Vec::new() });
    }
    stages
}

struct Askable {
    parked: HostParked,
    /// The answers so far: the turn's earlier host asks and its later work.
    collected: Vec<IoReply>,
    /// What is started and asked once the host has answered this ask.
    after: VecDeque<Stage>,
    /// Weak: the runner is the kernel's own, so a strong hold here is a cycle that outlives a closed program (G-CROSS-632).
    kernel: std::sync::Weak<RuntimeKernel>,
}

impl AskedTurn {
    fn askable(&self) -> bool {
        matches!(self.stage, AskStage::Askable(_))
    }
}

/// Held by the rest a later work returns to: dropped with that rest, it removes the turn it registered if that one is still
/// [`AskStage::Starting`], never a later park of the same token.
struct Starting {
    runner: std::sync::Weak<HereRunner>,
    token: u64,
    id: u64,
}

impl Starting {
    fn owns(&self, asked: &AskedTurn) -> bool {
        asked.token == self.token && matches!(asked.stage, AskStage::Starting(id) if id == self.id)
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let Some(runner) = self.runner.upgrade() else { return };
        drop(runner.take_asked(self.token, |asked| self.owns(asked)));
    }
}

type Watch = Box<dyn FnOnce(Notice) + Send>;

/// The asks of a dispatch on a kernel no host drives: answered by the kernel's own port.
struct KernelAnswers;

impl AskScope for KernelAnswers {
    fn answer(&self, kernel: &RuntimeKernel, _ask: &super::Answering, request: &IoRequest) -> IoAnswer {
        if kernel.io.no_port_host() {
            kernel.answer_hostless(request)
        } else {
            kernel.io.answer_here(request)
        }
    }

    fn start_later(&self, kernel: &RuntimeKernel, ask: &super::Answering, request: &IoRequest, done: LaterDone) {
        // The port's own `os/` answers, a host-less refusal included, wait on nothing.
        request.start_later_work(ask, done, |request, done| done(self.answer(kernel, ask, request)));
    }
}

/// The runner of one program's kernels served with [`RuntimeKernel::serve_here`]: it owns the program's run queue and
/// drain token, shared by the program kernel and its owner kernels (owner 2026-12-02).
pub(crate) struct HereRunner {
    /// A host-less guest's is its opener's (EXEC-CONC-7); `None` when scheduler threads run the mailboxes.
    queue: Option<Arc<HereQueue>>,
    /// Whether the host answers the asks of a unit another owner called, through its caller's flight.
    by_host: AtomicBool,
    next_token: AtomicU64,
    asked: Mutex<Vec<AskedTurn>>,
    /// Who is told of the next park or reply of the dispatch posted under a token.
    watches: Mutex<HashMap<u64, Vec<Watch>>>,
    /// A called unit's token to its caller's, while the caller is parked on the call.
    reports_to: Mutex<HashMap<u64, u64>>,
    /// The live items not yet taken; `None` until the host says it sends them.
    published: Mutex<Option<Vec<LiveBroadcastItem>>>,
}

impl HereRunner {
    pub(crate) fn on(queue: Option<Arc<HereQueue>>) -> Self {
        HereRunner { queue, by_host: AtomicBool::default(), next_token: AtomicU64::default(), asked: Mutex::default(), watches: Mutex::default(), reports_to: Mutex::default(), published: Mutex::default() }
    }

    pub(crate) fn link(&self, callee: u64, caller: u64) {
        self.reports_to.lock().insert(callee, caller);
        if let Some(asked) = self.asking_under(callee) {
            self.tell_asking(asked);
        }
    }

    pub(crate) fn unlink(&self, callee: u64) {
        self.reports_to.lock().remove(&callee);
    }

    /// `token` when its turn asks the host, else the first asking unit whose callers lead to it.
    fn asking_under(&self, token: u64) -> Option<u64> {
        let asking = self.asking_tokens();
        if asking.contains(&token) {
            return Some(token);
        }
        let up = self.reports_to.lock();
        asking.into_iter().find(|asked| std::iter::successors(up.get(asked).copied(), |at| up.get(at).copied()).any(|at| at == token))
    }

    /// Tell the nearest watcher on `asked`'s chain of callers that it asks the host.
    fn tell_asking(&self, asked: u64) {
        if let Some(queue) = self.queue() {
            queue.wake();
        }
        let mut token = asked;
        while !self.fire(token, Notice::Asking(asked)) {
            let caller = self.reports_to.lock().get(&token).copied();
            let Some(caller) = caller else { return };
            token = caller;
        }
    }

    /// Run `token`'s watches with `notice`, outside every lock; false when it has none.
    fn fire(&self, token: u64, notice: Notice) -> bool {
        let watching = self.watches.lock().remove(&token);
        let Some(watching) = watching else { return false };
        for then in watching {
            then(notice);
        }
        true
    }

    pub(crate) fn queue(&self) -> Option<&HereQueue> {
        self.queue.as_deref()
    }

    pub(crate) fn shared_queue(&self) -> Option<Arc<HereQueue>> {
        self.queue.clone()
    }

    pub(crate) fn by_host(&self) -> bool {
        self.by_host.load(Ordering::Acquire)
    }

    pub(crate) fn new_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::AcqRel)
    }

    pub(crate) fn is_asking(&self, token: u64) -> bool {
        self.asked.lock().iter().any(|asked| asked.token == token && asked.askable())
    }

    /// The tokens of the turns parked on host asks, in the order they parked.
    pub(crate) fn asking_tokens(&self) -> Vec<u64> {
        self.asked.lock().iter().filter(|asked| asked.askable()).map(|asked| asked.token).collect()
    }

    /// Whether the turn parked on `token` holds its process while the host answers (an unkeyed ask does, EXEC-CONC-13).
    pub(crate) fn holds_of(&self, token: u64) -> bool {
        self.asked.lock().iter().any(|asked| asked.token == token && asked.holds)
    }

    pub(crate) fn requests_of(&self, token: u64) -> Vec<PendingRequest> {
        self.asked.lock().iter().find(|asked| asked.token == token && asked.askable()).map(|asked| asked.requests.clone()).unwrap_or_default()
    }

    /// A turn's host asks: it parks holding them in its process's mailbox record, its flight hands them to the host and
    /// the host's answers come back through [`Self::answer_asked`]. Guest work that answers later is never handed to the
    /// host: it is started here in ask order, and an ask after it is handed over once it has landed.
    pub(crate) fn park_asked(self: &Arc<Self>, kernel: &RuntimeKernel, message: &super::Turn<'_>, token: u64, turn: YieldedTurn, frame: Option<String>, holds: bool, requests: Vec<PendingRequest>) {
        let Some(own) = kernel.self_ref.read().as_ref().and_then(std::sync::Weak::upgrade) else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "a turn asked the host on a kernel no host holds; its dispatch ends");
            return;
        };
        let parked = kernel.park_for_host(message, turn, frame, holds);
        let holds = parked.turn.continuation.holds_process();
        self.advance(token, holds, parked, stages(requests), Vec::new(), &own);
    }

    /// Start the next stage's later work, then ask the host its asks; a turn with no stage left resumes.
    fn advance(self: &Arc<Self>, token: u64, holds: bool, parked: HostParked, mut after: VecDeque<Stage>, mut collected: Vec<IoReply>, kernel: &Arc<RuntimeKernel>) {
        let Some(Stage { later, host }) = after.pop_front() else { return parked.answer(collected) };
        let program = Arc::downgrade(kernel);
        if later.is_empty() {
            self.asked.lock().push(AskedTurn { token, requests: host, holds, stage: AskStage::Askable(Box::new(Askable { parked, collected, after, kernel: program })) });
            self.tell_asking(token);
            return;
        }
        let starting = self.register_starting(token, host, holds);
        parked.start_later(kernel, &later, move |parked, landed| {
            // With the runner gone, dropping `parked` ends the cascade, which its reply hears.
            let Some(runner) = starting.runner.upgrade() else { return drop(parked) };
            collected.extend(landed);
            runner.later_landed(&starting, parked, collected, after, program);
            drop(starting);
        });
    }

    fn register_starting(self: &Arc<Self>, token: u64, requests: Vec<PendingRequest>, holds: bool) -> Starting {
        let id = self.new_token();
        self.asked.lock().push(AskedTurn { token, requests, holds, stage: AskStage::Starting(id) });
        Starting { runner: Arc::downgrade(self), token, id }
    }

    /// The later work of the turn `starting` registered landed: the host is asked, or the turn resumes when it has
    /// nothing to ask. A turn dropped meanwhile ends here.
    fn later_landed(&self, starting: &Starting, parked: HostParked, collected: Vec<IoReply>, after: VecDeque<Stage>, kernel: std::sync::Weak<RuntimeKernel>) {
        let token = starting.token;
        if self.take_asked(token, |asked| starting.owns(asked) && asked.requests.is_empty()).is_some() {
            return parked.answer(collected);
        }
        let mut asked = self.asked.lock();
        let Some(entry) = asked.iter_mut().find(|asked| starting.owns(asked)) else {
            drop(asked);
            return drop(parked);
        };
        entry.stage = AskStage::Askable(Box::new(Askable { parked, collected, after, kernel }));
        drop(asked);
        self.tell_asking(token);
    }

    /// Remove the turn registered under `token` that `which` accepts. It is handed out so it drops with the lock
    /// released (EXEC-CONC-15).
    fn take_asked(&self, token: u64, which: impl Fn(&AskedTurn) -> bool) -> Option<AskedTurn> {
        let mut asked = self.asked.lock();
        let at = asked.iter().position(|asked| asked.token == token && which(asked))?;
        Some(asked.remove(at))
    }

    /// End every turn parked on `token` unanswered (the asker's and the one it posted share it): each rest is dropped and
    /// its reply hears that it ended; false when none is parked on it.
    pub(crate) fn drop_asked(&self, token: u64) -> bool {
        let mut found = false;
        loop {
            // All leave in one sweep, so a dropped turn's reply finds its asker's entry already gone; they drop unlocked.
            let swept: Vec<AskedTurn> = {
                let mut asked = self.asked.lock();
                let (swept, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *asked).into_iter().partition(|asked| asked.token == token);
                *asked = kept;
                swept
            };
            if swept.is_empty() {
                return found;
            }
            found = true;
        }
    }

    /// Give the host's answers to the turn parked on `token`: its rest goes to the front of its process's mailbox and
    /// resumes there; false when none is parked on it. A caller parked on a callee's asks hands the replies to the callee.
    pub(crate) fn answer_asked(self: &Arc<Self>, token: u64, replies: Vec<IoReply>) -> bool {
        let taken = self.take_asked(token, AskedTurn::askable);
        let Some(AskedTurn { stage: AskStage::Askable(askable), holds, .. }) = taken else { return false };
        let Askable { mut parked, mut collected, after, kernel } = *askable;
        let Some(kernel) = kernel.upgrade() else { return false };
        if let Some(replies) = kernel.answer_callee(&mut parked.turn.continuation, replies) {
            collected.extend(replies);
        }
        self.advance(token, holds, parked, after, collected, &kernel);
        true
    }
}

impl RuntimeKernel {
    /// Have the host answer the asks of a unit another owner called, handed to it as the requests of the caller's flight.
    /// Only a kernel [`Self::serve_here`] serves has the runner for it.
    pub fn answer_calls_by_host(&self) {
        if let Some(runner) = self.here_runner.get() {
            runner.by_host.store(true, Ordering::Release);
        }
    }

    /// The runner of this kernel when the host answers the asks of a unit another owner called.
    pub(crate) fn host_runner(&self) -> Option<Arc<HereRunner>> {
        self.here_runner.get().filter(|runner| runner.by_host())
    }

    /// Wait on the call `pending` while the host answers its callee's asks: the queue runs until the callee replies or parks
    /// on host asks. True when it parked, the caller's flight then hands the host its requests; a call this runner
    /// does not track, or a callee that replied, is false.
    pub(crate) fn callee_asks_host(&self, pending: &super::owners::PendingCall) -> Result<bool, super::KernelError> {
        let Some(runner) = self.host_runner() else { return Ok(false) };
        let slot = pending.slot();
        let Some(token) = slot.token() else { return Ok(false) };
        let settled = || slot.ready() || runner.is_asking(token);
        slot.when_ready(super::scheduler::host_wait::queue_wake(&self.owners));
        if super::scheduler::serve::serve_queue_until(runner.queue(), &settled, super::scheduler::serve::OnIdle::Return)? == super::scheduler::serve::Served::Idle {
            return Err(super::KernelError::SelfWait("the call can never be answered: nothing is runnable on the calling-thread scheduler and its callee did not ask the host, so its caller would wait on itself (EXEC-CONC-2)".to_string()));
        }
        Ok(!slot.ready())
    }

    /// A fresh token a dispatch posted for this host-answered kernel parks its host asks under; `None` when the host does
    /// not answer through this kernel's runner.
    pub(crate) fn host_token(&self) -> Option<u64> {
        self.host_runner().map(|runner| runner.new_token())
    }

    /// Tell `then`, once, that the dispatch posted under `token` replied (`landing` runs its wake then) or that a turn
    /// it reached parked on host asks. Every watch of `token` is told: a drive that gave up leaves its own behind, and the
    /// poster that concludes later must not displace or be displaced by it. Refused on a kernel no host answers.
    pub(crate) fn notify_posted(&self, token: u64, landing: Box<dyn FnOnce(super::call::Wake)>, then: Watch) -> Result<(), super::KernelError> {
        let Some(runner) = self.host_runner() else {
            return Err(super::KernelError::Internal("a posted dispatch was watched on a kernel whose host answers no asks".to_string()));
        };
        runner.watches.lock().entry(token).or_default().push(then);
        let landed = Arc::downgrade(&runner);
        landing(Box::new(move || {
            if let Some(runner) = landed.upgrade() {
                runner.fire(token, Notice::Replied);
            }
        }));
        if let Some(asked) = runner.asking_under(token) {
            runner.fire(token, Notice::Asking(asked));
        }
        Ok(())
    }

    /// Run the calling-thread queue until `reply` lands or the dispatch posted under `token` parks on host asks.
    /// A turn parked on host asks whose token no flight names yet (`claimed`): the dispatch's own, else a unit it called.
    pub(crate) fn wait_posted(&self, token: u64, reply: &super::viewer_dispatch::ViewerReply, claimed: &[u64]) -> super::viewer_dispatch::HostWait {
        use super::viewer_dispatch::HostWait;
        let Some(runner) = self.host_runner() else { return HostWait::Idle };
        let asking = || if runner.is_asking(token) { Some(token) } else { runner.asking_tokens().into_iter().find(|asked| !claimed.contains(asked)) };
        (reply.landing())(super::scheduler::host_wait::queue_wake(&self.owners));
        match super::scheduler::serve::serve_queue_until(runner.queue(), &|| reply.ready() || asking().is_some(), super::scheduler::serve::OnIdle::Return) {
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
        let runner = self.here_runner.get();
        runner.and_then(|runner| slot.token().map(|token| runner.requests_of(token))).unwrap_or_default()
    }

    /// The host's `replies` to a dispatch parked on a call whose callee asked the host: the callee resumes with them and
    /// `Ok(None)` says so; `Ok(Some(replies))` hands back the replies of a dispatch that is not.
    pub(crate) fn answer_callee(&self, continuation: &mut DispatchContinuation, replies: Vec<IoReply>) -> Option<Vec<IoReply>> {
        let runner = self.here_runner.get();
        let routed = runner.and_then(|runner| {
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

impl RuntimeKernel {
    /// Keep the live items this kernel publishes until [`Self::take_published_live`]: the host sends them.
    pub(crate) fn collect_published_live(&self) {
        if let Some(runner) = self.here_runner.get() {
            runner.published.lock().get_or_insert_with(Vec::new);
        }
    }

    /// Whether a take would hand the host anything.
    pub(crate) fn has_published_live(&self) -> bool {
        self.here_runner.get().is_some_and(|runner| runner.published.lock().as_ref().is_some_and(|held| !held.is_empty()))
    }

    /// The live items published since the last take, in order and unreleased: the host relays each through
    /// [`RuntimeKernel::live_release`].
    pub(crate) fn take_published_live(&self) -> Vec<LiveBroadcastItem> {
        self.here_runner.get().and_then(|runner| runner.published.lock().as_mut().map(std::mem::take)).unwrap_or_default()
    }

    /// The live items of a tick a program asked for itself, held when this kernel's host collects them. A host with its
    /// own runner hears the same tick through [`OwnerRunner::report`] instead.
    pub(crate) fn publish_asked_tick(&self, site: &CallSite, event: &str, outcomes: &DispatchOutcomes) {
        let Some(runner) = self.here_runner.get().filter(|runner| runner.published.lock().is_some()) else { return };
        let mut response = EventResponse::from_process_results(outcomes, &site.trait_name, event);
        self.stamp_emitted_sources(&mut response);
        let turn = self.host_turn(None);
        turn.seal_outcomes(&mut response, outcomes, None, false);
        self.stamp_hops(&mut response, outcomes);
        let ran = HostRan { orbital: site.orbital.clone(), trait_name: &site.trait_name, event, payload: &Value::Null, entity_id: Some(&site.entity_id) };
        let items = self.live_items_of_completion(&ran, response, None);
        drop(turn);
        runner.publish_live(items);
    }
}

impl OwnerRunner for HereRunner {
    fn publish_live(&self, items: Vec<LiveBroadcastItem>) {
        if let Some(held) = self.published.lock().as_mut() {
            held.extend(items);
        }
    }

    fn threads(&self) -> bool {
        self.queue.is_none()
    }

    fn here_queue(&self) -> Option<&HereQueue> {
        self.queue.as_deref()
    }

    fn kernel_answers(&self) -> bool {
        true
    }

    fn scope(&self, of: AskScopeOf<'_>) -> Box<dyn AskScope> {
        let called = match of {
            AskScopeOf::Caller(Some(handle)) => handle.ask_scope(),
            _ => None,
        };
        called.unwrap_or_else(|| Box::new(KernelAnswers))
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
pub(super) mod tests {
    use super::*;
    use crate::resumable::GuestWorkOnce;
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
        let runner = kernel.here_runner.get().expect("a kernel no host drives has a runner");
        let ask = super::super::Answering::of(super::super::AskId::mint(), 0, None, false);
        let request = IoRequest::Substrate { op: "audio/clock".to_string(), args: Vec::new(), key: None, site: None, asker: Default::default() };
        runner.scope(AskScopeOf::Program).answer(kernel, &ask, &request)
    }

    struct Marked;

    impl AskScope for Marked {
        fn answer(&self, _: &RuntimeKernel, _: &super::super::Answering, _: &IoRequest) -> IoAnswer {
            IoAnswer::Substrate(Ok(Value::Bool(false)))
        }

        fn start_later(&self, kernel: &RuntimeKernel, ask: &super::super::Answering, request: &IoRequest, done: LaterDone) {
            done(self.answer(kernel, ask, request));
        }
    }

    struct Scoped;

    impl super::super::owners::CallerScope for Scoped {
        fn ask_scope(&self) -> Option<Box<dyn AskScope>> {
            Some(Box::new(Marked))
        }
    }

    struct Unscoped;

    impl super::super::owners::CallerScope for Unscoped {}

    fn called_answer(handle: super::super::owners::HostHandle) -> IoAnswer {
        let kernel = kernel();
        let runner = kernel.here_runner.get().expect("a kernel no host drives has a runner");
        let ask = super::super::Answering::of(super::super::AskId::mint(), 0, None, false);
        let request = IoRequest::Substrate { op: "audio/clock".to_string(), args: Vec::new(), key: None, site: None, asker: Default::default() };
        runner.scope(AskScopeOf::Caller(Some(&handle))).answer(&kernel, &ask, &request)
    }

    fn handed_to_the_host(requests: Vec<IoRequest>) -> Vec<PendingRequest> {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None };
        let requests = requests.into_iter().zip(1..).map(|(request, id)| PendingRequest { id: crate::resumable::RequestId::from_raw(id), request }).collect();
        runner.park_asked(&kernel, &kernel.program_turn(), 7, turn, None, false, requests);
        runner.requests_of(7)
    }

    fn unkeyed_guest() -> IoRequest {
        IoRequest::Guest {
            guest: "g".to_string(),
            kernel: Box::new(crate::resumable::GuestKernel(None)),
            targets: Vec::new(),
            event: "E".to_string(),
            payload: Value::Null,
            row: None,
            grants: Box::default(),
            leg: None,
            key: None,
            site: None,
            reply: None,
        }
    }

    #[test]
    fn an_unkeyed_guest_ask_is_later_work_never_handed_to_the_host() {
        let handed = handed_to_the_host(vec![unkeyed_guest(), IoRequest::Clock]);
        assert!(handed.is_empty(), "the guest ask starts first, so nothing is handed over yet");
    }

    #[test]
    fn control_an_ask_that_is_no_later_work_is_handed_to_the_host() {
        assert_eq!(handed_to_the_host(vec![IoRequest::Clock]).len(), 1);
    }

    #[test]
    fn a_host_less_kernel_refuses_a_later_os_read_through_done() {
        let guest = kernel();
        guest.io.set_no_port_host();
        let ask = super::super::Answering::of(super::super::AskId::mint(), 0, None, false);
        let request = IoRequest::Os { op: orbital_core_base::os::OsOp::Read, args: Vec::new(), key: None, site: None, principal: None, orbital: None };
        let (tx, rx) = std::sync::mpsc::channel();
        KernelAnswers.start_later(&guest, &ask, &request, Box::new(move |answer| {
            let _ = tx.send(answer);
        }));
        let answer = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("done was called");
        assert!(matches!(answer, IoAnswer::Os(Err(error)) if error.kind == orbital_core_base::os::OsErrorKind::Unsupported));
    }

    /// `View`'s `HIT` calls the keyed row of `Line`, whose step asks the host; `LOOK` asks nothing.
    pub(in crate::kernel) fn calling_kernel() -> Arc<RuntimeKernel> {
        let config = KernelConfig { service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..KernelConfig::default() };
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
        kernel.serve_here();
        kernel.answer_calls_by_host();
        let schema = serde_json::json!({ "name": "called", "typeContractVersion": 1, "orbitals": [{
            "name": "Ui",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "View", "linkedEntity": "Note",
                "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "LOOK" },
                    { "from": "idle", "to": "idle", "event": "HIT", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } }],
            "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "View" }] }]
        }, {
            "name": "Back",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [{ "name": "Line", "linkedEntity": "Job",
                "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "WORK", "effects": [["call-service", "svc", "work", {}]] }] } }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }]
        }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&schema).unwrap()).unwrap();
        kernel
    }

    /// A dispatch of `View` posted to `session`, its notices sent to the channel each time it is watched.
    struct Watched {
        token: u64,
        reply: super::super::viewer_dispatch::ViewerReply,
        told: std::sync::mpsc::Sender<Notice>,
        heard: std::sync::mpsc::Receiver<Notice>,
    }

    fn post(kernel: &RuntimeKernel, session: &str, event: &'static str) -> Watched {
        let token = kernel.host_token().expect("a host-answered kernel has a runner");
        let start: crate::kernel::viewer_dispatch::DispatchStart = Box::new(move |turn| {
            let payload = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "key": "k1" })).unwrap();
            turn.start_dispatch("View", None, event, payload, None, None)
        });
        let dispatch = crate::kernel::viewer_dispatch::ViewerDispatch::new(None, None, start).asked_by_host(token);
        let reply = kernel.host_turn(Some(session)).post_dispatch(dispatch, crate::kernel::viewer_dispatch::PostTo::Viewer);
        let (told, heard) = std::sync::mpsc::channel();
        Watched { token, reply, told, heard }
    }

    /// Watch once and serve: what was told, which is at most one notice.
    fn told_after_serving(kernel: &RuntimeKernel, watched: &Watched) -> Vec<Notice> {
        let told = watched.told.clone();
        kernel.notify_posted(watched.token, watched.reply.landing(), Box::new(move |notice| {
            let _ = told.send(notice);
        }))
        .expect("a host-answered kernel is watched");
        kernel.settle_host_work();
        watched.heard.try_iter().collect()
    }

    fn answer_asks(kernel: &RuntimeKernel, asked: u64) {
        let replies = kernel
            .posted_requests(asked)
            .iter()
            .map(|pending| IoReply {
                id: pending.id,
                answer: match &pending.request {
                    IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                    other => crate::resumable::BlockingHost { source: &InMemoryEntityCache::new(), service: None, substrate: None }.answer(other),
                },
            })
            .collect();
        assert!(kernel.answer_posted(asked, replies), "no turn was parked under {asked}");
    }

    /// Serve and answer until the reply: the token of each park that asked the service.
    fn service_parks(kernel: &RuntimeKernel, watched: &Watched) -> Vec<u64> {
        let mut parks = Vec::new();
        for _ in 0..8 {
            let told = told_after_serving(kernel, watched);
            assert_eq!(told.len(), 1, "told {told:?}");
            let Notice::Asking(asked) = told[0] else { return parks };
            if kernel.posted_requests(asked).iter().any(|pending| matches!(pending.request, IoRequest::CallService { .. })) {
                parks.push(asked);
            }
            answer_asks(kernel, asked);
        }
        panic!("the dispatch did not end");
    }

    fn bounded<R: Send + 'static>(run: impl FnOnce() -> R + Send + 'static) -> R {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(run()));
        result.recv_timeout(std::time::Duration::from_secs(5)).expect("the run did not end")
    }

    type Started = Arc<Mutex<Vec<u64>>>;

    /// Asks 1, 3 and 5 are answered by the driver's answerer; 2 and 4 are later work. Each records its id when started.
    fn mixed_batch(started: &Started) -> Vec<PendingRequest> {
        (1..=5u64)
            .map(|n| {
                let log = Arc::clone(started);
                let work = if n % 2 == 0 {
                    GuestWorkOnce::later(Box::new(move |done| {
                        log.lock().push(n);
                        done(Ok(Value::Null));
                    }))
                } else {
                    GuestWorkOnce::of(Box::new(move || {
                        log.lock().push(n);
                        Ok(Value::Null)
                    }))
                };
                PendingRequest { id: crate::resumable::RequestId::from_raw(n), request: IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None } }
            })
            .collect()
    }

    fn host_answer(request: &IoRequest) -> IoAnswer {
        crate::resumable::BlockingHost { source: &InMemoryEntityCache::new(), service: None, substrate: None }.answer(request)
    }

    /// A turn with its driver held, taken from a real park of [`calling_kernel`].
    pub(in crate::kernel) fn held_turn(kernel: &RuntimeKernel) -> YieldedTurn {
        let watched = post(kernel, "a", "HIT");
        let told = told_after_serving(kernel, &watched);
        let [Notice::Asking(asked)] = told[..] else { panic!("told {told:?}") };
        let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
        let Some(AskedTurn { stage: AskStage::Askable(askable), .. }) = runner.take_asked(asked, AskedTurn::askable) else { panic!("no turn parked under {asked}") };
        askable.parked.turn
    }

    fn driven_blocking(kernel: &RuntimeKernel, started: &Started) {
        let progress = crate::resumable::Progress::Await { continuation: kernel.program_turn().idle_continuation(), requests: mixed_batch(started) };
        // The idle continuation waits on none of these asks, so the resume is refused once they are all answered.
        let _refused = crate::resumable::drive_blocking(kernel, progress, &host_answer);
    }

    fn driven_on_this_thread(kernel: &RuntimeKernel, started: &Started) {
        let turn = held_turn(kernel);
        kernel.park_on_host_asks(&kernel.program_turn(), turn, None, mixed_batch(started), super::super::owners::AnswerOn::ThisThread);
    }

    fn driven_by_the_host(kernel: &RuntimeKernel, started: &Started) {
        let turn = held_turn(kernel);
        let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
        let token = runner.new_token();
        runner.park_asked(kernel, &kernel.program_turn(), token, turn, None, false, mixed_batch(started));
        for _ in 0..5 {
            kernel.settle_host_work();
            if !runner.is_asking(token) {
                return;
            }
            let replies = runner.requests_of(token).iter().map(|pending| IoReply { id: pending.id, answer: host_answer(&pending.request) }).collect();
            assert!(runner.answer_asked(token, replies));
        }
        panic!("the host was asked more often than the batch has asks");
    }

    #[test]
    fn a_batch_of_own_later_and_host_asks_is_started_in_one_order_by_every_driver() {
        let drivers: [(&str, fn(&RuntimeKernel, &Started)); 3] = [("drive_with", driven_blocking), ("park_on_host_asks", driven_on_this_thread), ("park_asked", driven_by_the_host)];
        for (driver, drive) in drivers {
            let order = bounded(move || {
                let kernel = calling_kernel();
                let started = Started::default();
                drive(&kernel, &started);
                kernel.settle_host_work();
                let order = started.lock().clone();
                order
            });
            assert_eq!(order, [1, 2, 3, 4, 5], "{driver}");
        }
    }

    #[test]
    fn a_posted_dispatch_is_told_once_when_it_parks() {
        bounded(|| {
            let kernel = calling_kernel();
            let watched = post(&kernel, "a", "HIT");
            let told = told_after_serving(&kernel, &watched);
            assert!(matches!(told[..], [Notice::Asking(_)]), "told {told:?}");
            service_parks(&kernel, &watched);
        });
    }

    #[test]
    fn control_a_dispatch_with_no_ask_is_told_replied() {
        bounded(|| {
            let kernel = calling_kernel();
            let watched = post(&kernel, "a", "LOOK");
            assert_eq!(told_after_serving(&kernel, &watched), [Notice::Replied]);
        });
    }

    #[test]
    fn a_callees_park_is_told_to_its_callers_token() {
        bounded(|| {
            let kernel = calling_kernel();
            let watched = post(&kernel, "a", "HIT");
            let parks = service_parks(&kernel, &watched);
            assert!(!parks.is_empty() && parks.iter().all(|asked| *asked != watched.token), "parks {parks:?} of {}", watched.token);
        });
    }

    #[test]
    fn another_posts_parked_turn_is_never_handed_to_this_poster() {
        bounded(|| {
            let kernel = calling_kernel();
            let first = post(&kernel, "a", "HIT");
            let told = told_after_serving(&kernel, &first);
            assert!(matches!(told[..], [Notice::Asking(_)]), "told {told:?}");
            let second = post(&kernel, "b", "LOOK");
            assert_eq!(told_after_serving(&kernel, &second), [Notice::Replied]);
        });
    }

    #[test]
    fn a_nested_callees_park_reaches_the_root_token() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let (told, heard) = std::sync::mpsc::channel();
        let watch: Watch = Box::new(move |notice| {
            let _ = told.send(notice);
        });
        runner.watches.lock().insert(7, vec![watch]);
        runner.link(8, 7);
        runner.link(9, 8);
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None };
        runner.park_asked(&kernel, &kernel.program_turn(), 9, turn, None, false, vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }]);
        assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Notice::Asking(9)]);
        assert_eq!(runner.asking_under(7), Some(9));
        runner.unlink(8);
        assert_eq!(runner.asking_under(7), None, "control: an unlinked chain reaches no root");
    }

    #[test]
    fn a_drop_requested_while_later_work_runs_first_is_honoured() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None };
        let parked = kernel.park_for_host(&kernel.program_turn(), turn, None, false);
        let requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }];
        let starting = runner.register_starting(7, requests, true);
        assert!(!runner.is_asking(7) && runner.requests_of(7).is_empty(), "the host is not asked while the later work runs");
        assert!(runner.holds_of(7));
        assert!(runner.drop_asked(7), "the drop finds the turn");
        runner.later_landed(&starting, parked, Vec::new(), VecDeque::new(), Arc::downgrade(&kernel));
        assert!(!runner.is_asking(7) && !runner.holds_of(7), "a dropped turn is never asked");
    }

    /// An asker waiting on its later work and the turn it posted, parked on a host ask, both under `token`.
    fn park_pair(kernel: &Arc<RuntimeKernel>, runner: &Arc<HereRunner>, token: u64) -> Starting {
        let starting = runner.register_starting(token, Vec::new(), true);
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None };
        let requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }];
        runner.park_asked(kernel, &kernel.program_turn(), token, turn, None, false, requests);
        starting
    }

    #[test]
    fn abandoning_a_flight_releases_every_turn_parked_under_its_token() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let _starting = park_pair(&kernel, &runner, 7);
        assert!(runner.is_asking(7) && runner.holds_of(7));
        assert!(runner.drop_asked(7));
        assert!(!runner.is_asking(7) && !runner.holds_of(7), "neither turn stays parked");
    }

    #[test]
    fn control_abandoning_a_flight_leaves_another_token_s_turns() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let _starting = park_pair(&kernel, &runner, 7);
        assert!(!runner.drop_asked(8), "nothing is parked under it");
        assert!(runner.is_asking(7) && runner.holds_of(7));
    }

    #[test]
    fn control_a_turn_whose_later_work_landed_is_asked() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None };
        let parked = kernel.park_for_host(&kernel.program_turn(), turn, None, false);
        let requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }];
        let starting = runner.register_starting(7, requests, false);
        runner.later_landed(&starting, parked, Vec::new(), VecDeque::new(), Arc::downgrade(&kernel));
        assert!(runner.is_asking(7));
        assert_eq!(runner.requests_of(7).len(), 1);
    }

    #[test]
    fn a_starting_entry_is_removed_when_its_later_work_is_dropped_unrun() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        // A turn with no held driver starts no later work: the rest it was to return to is dropped unrun.
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None };
        let requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: unkeyed_guest() }];
        runner.park_asked(&kernel, &kernel.program_turn(), 7, turn, None, true, requests);
        assert!(runner.asked.lock().is_empty());
    }

    #[test]
    fn control_a_starting_guard_leaves_an_asked_entry() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None };
        let parked = kernel.park_for_host(&kernel.program_turn(), turn, None, false);
        let starting = runner.register_starting(7, vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }], false);
        runner.later_landed(&starting, parked, Vec::new(), VecDeque::new(), Arc::downgrade(&kernel));
        drop(starting);
        assert!(runner.is_asking(7));
    }

    #[test]
    fn a_starting_guard_dropped_late_never_removes_a_later_park_of_its_token() {
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let first = runner.register_starting(7, Vec::new(), false);
        assert!(runner.drop_asked(7), "the first park has left");
        let _second = runner.register_starting(7, Vec::new(), true);
        drop(first);
        assert!(runner.holds_of(7), "the later park of the token stays");
    }

    #[test]
    fn control_a_starting_guard_removes_the_park_it_registered() {
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let starting = runner.register_starting(7, Vec::new(), true);
        drop(starting);
        assert!(!runner.holds_of(7));
    }

    #[test]
    fn a_watch_with_no_runner_is_refused_not_dropped() {
        let refused = kernel().notify_posted(7, Box::new(|wake| wake()), Box::new(|_| {}));
        assert!(matches!(refused, Err(super::super::KernelError::Internal(_))), "{refused:?}");
    }

    #[test]
    fn control_a_second_watch_of_a_token_leaves_the_first_told() {
        let kernel = calling_kernel();
        let token = kernel.host_token().expect("a host-answered kernel has a runner");
        let (told, heard) = std::sync::mpsc::channel();
        let second = told.clone();
        kernel.notify_posted(token, Box::new(|_| {}), Box::new(move |notice| {
            let _ = told.send((1, notice));
        }))
        .expect("watched");
        kernel.notify_posted(token, Box::new(|wake| wake()), Box::new(move |notice| {
            let _ = second.send((2, notice));
        }))
        .expect("watched");
        let timeout = std::time::Duration::from_secs(5);
        assert_eq!(heard.recv_timeout(timeout).expect("the first is told"), (1, Notice::Replied));
        assert_eq!(heard.recv_timeout(timeout).expect("the second is told"), (2, Notice::Replied));
    }

    #[test]
    fn a_called_unit_is_answered_by_its_callers_scope() {
        assert!(matches!(called_answer(Arc::new(Scoped)), IoAnswer::Substrate(Ok(Value::Bool(false)))));
    }

    #[test]
    fn a_caller_with_no_scope_is_answered_by_the_kernel() {
        assert!(matches!(called_answer(Arc::new(Unscoped)), IoAnswer::Substrate(Ok(Value::Bool(true)))));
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
