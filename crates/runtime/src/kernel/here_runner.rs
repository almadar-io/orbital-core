//! The runner of a kernel no host drives (EXEC-CONC-2, one scheduler): its owners' mailboxes run on the calling-thread
//! scheduler ([`super::scheduler::driven`]), one bounded turn at a time, and every ask a step makes is answered by the
//! kernel's own port ([`crate::resumable::IoPort`]'s `answer_here`, or `answer_hostless` for a guest with no host). A kernel behind the `Arc` of
//! [`RuntimeKernel::shared`] is served when it is made shared, so every entry is a message to its Program mailbox and
//! the caller drains until the reply lands.

use super::owners::{LaterJoin, LaterParked, OwnerCompletion, OwnerRunner, YieldedTurn};
use super::process_drive::{AskScope, AskScopeOf};
use super::scheduler::driven::DrivenLane;
use super::viewer_dispatch::Notice;
use super::{HostRan, RuntimeKernel};
use crate::effects::LiveBroadcastItem;
use crate::resumable::{ask_runs, AskRun, CallSite, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, LaterDone, PendingRequest};
use orbital_core_base::sync::Mutex;
use orbital_core_base::value::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// The asks a turn parks on: the token its flight names, whether it holds its process, and the requests.
pub(crate) struct HostAsk {
    pub(crate) token: u64,
    pub(crate) holds: bool,
    pub(crate) requests: Vec<PendingRequest>,
}

/// Whose run a parked turn is: its session (`None` for the program session) and locale.
#[derive(Default)]
pub(crate) struct RunScope {
    pub(crate) session: Option<String>,
    pub(crate) locale: Option<String>,
    pub(crate) op: Option<crate::kernel::OpId>,
}

/// A turn parked on the host's answers to its asks, by the token its flight names: it is parked in its process's
/// mailbox record ([`super::owners::HostParked`]), and the host's answers send it its rest.
struct AskedTurn {
    token: u64,
    requests: Vec<PendingRequest>,
    /// Whether the turn holds its process until the host answers it (an unkeyed ask does, EXEC-CONC-13).
    holds: bool,
    /// The turn parked here was posted by nobody: the host's hook for such turns hears its asks.
    unposted: bool,
    /// That hook has been told of this park.
    told: bool,
    stage: AskStage,
}

enum AskStage {
    /// The host has nothing left to answer: the turn waits for its later work to land. Removing the entry before then
    /// ends the turn.
    Starting { id: u64, _turn: LaterParked },
    Askable(Box<Askable>),
}

/// The host asks of a batch and the later work the kernel starts before handing them over: stages keep ask order.
struct Stage {
    later: Vec<PendingRequest>,
    host: Vec<PendingRequest>,
}

/// Who starts a later ask ([`IoRequest::is_later_work`]) on a host-answered kernel: the host does its raw `os/` I/O
/// while the turn is parked; the kernel starts the rest.
fn host_starts_later(request: &IoRequest) -> bool {
    matches!(request, IoRequest::Os { .. })
}

fn stages(requests: Vec<PendingRequest>) -> VecDeque<Stage> {
    let mut stages = VecDeque::new();
    let mut later = Vec::new();
    let mut host = Vec::new();
    for run in ask_runs(requests) {
        match run {
            AskRun::Later(run) => {
                for pending in run {
                    if host_starts_later(&pending.request) {
                        host.push(pending);
                        continue;
                    }
                    if !host.is_empty() {
                        stages.push_back(Stage { later: std::mem::take(&mut later), host: std::mem::take(&mut host) });
                    }
                    later.push(pending);
                }
            }
            AskRun::Answered(run) => host.extend(run),
        }
    }
    if !later.is_empty() || !host.is_empty() || stages.is_empty() {
        stages.push_back(Stage { later, host });
    }
    stages
}

struct Askable {
    join: LaterJoin,
    /// What is started and asked once the host has answered this ask.
    after: VecDeque<Stage>,
    /// Weak: the runner is the kernel's own, so a strong hold here is a cycle that outlives a closed program (G-CROSS-632).
    kernel: std::sync::Weak<RuntimeKernel>,
}

impl AskedTurn {
    fn askable(&self) -> bool {
        matches!(self.stage, AskStage::Askable(_))
    }

    /// The session and locale the parked run steps in.
    fn run_scope(&self) -> RunScope {
        let AskStage::Askable(askable) = &self.stage else { return RunScope::default() };
        askable.join.parked.with_turn(|turn| RunScope {
            session: turn.continuation.run.session().map(str::to_string),
            locale: turn.continuation.run.locale().map(str::to_string),
            op: turn.continuation.run.op(),
        }).unwrap_or_default()
    }

    /// Who the parked run answers as.
    fn run_viewer(&self) -> super::RunViewer {
        let AskStage::Askable(askable) = &self.stage else { return super::RunViewer::default() };
        askable.join.parked.with_turn(|turn| turn.continuation.run.run_viewer()).unwrap_or_default()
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
        asked.token == self.token && matches!(asked.stage, AskStage::Starting { id, .. } if id == self.id)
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
pub(super) struct KernelAnswers;

impl AskScope for KernelAnswers {
    fn answer(&self, kernel: &RuntimeKernel, _ask: &super::Answering, request: &IoRequest) -> IoAnswer {
        if kernel.io.no_port_host() {
            if let IoRequest::CancelCall { key } = request {
                kernel.cancel_keyed_call(key);
                return IoAnswer::Cancelled(Ok(()));
            }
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
    queue: Option<Arc<DrivenLane>>,
    /// Whether the host answers the asks of a unit another owner called, through its caller's flight.
    by_host: AtomicBool,
    next_token: AtomicU64,
    asked: Mutex<Vec<AskedTurn>>,
    /// Tokens whose asker is gone ([`Self::drop_asked`]): nothing parks under one again. Locked before `asked`.
    retired: Mutex<HashSet<u64>>,
    /// Who is told of the next park or reply of the dispatch posted under a token.
    watches: Mutex<HashMap<u64, Vec<Watch>>>,
    /// A called unit's token to its caller's, while the caller is parked on the call; `None` for a caller nobody posted.
    reports_to: Mutex<HashMap<u64, Option<u64>>>,
    /// The live items not yet taken; `None` until the host says it sends them.
    published: Mutex<Option<Vec<LiveBroadcastItem>>>,
    /// Told the token of a turn parked on host asks that no posted dispatch leads to, and whose run it is.
    unposted: super::handle_slot::HandleSlot<dyn Fn(u64, RunScope) + Send + Sync>,
    /// Told a judgement of leaving rows parked on host asks, and the asks.
    judging: super::handle_slot::HandleSlot<JudgementParked>,
}

pub(crate) type JudgementParked = dyn Fn(crate::resumable::ResolveContinuation, Vec<crate::resumable::PendingRequest>) + Send + Sync;

impl HereRunner {
    pub(crate) fn on(queue: Option<Arc<DrivenLane>>) -> Self {
        HereRunner { queue, by_host: AtomicBool::default(), next_token: AtomicU64::default(), asked: Mutex::default(), retired: Mutex::default(), watches: Mutex::default(), reports_to: Mutex::default(), published: Mutex::default(), unposted: Default::default(), judging: Default::default() }
    }

    /// Whether this kernel's host takes the asks of a turn nobody posted: on every target, such a turn's asks are its.
    pub(crate) fn hears_unposted(&self) -> bool {
        self.unposted.get().is_some()
    }

    pub(crate) fn link(&self, callee: u64, caller: Option<u64>) {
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
        asking.into_iter().find(|asked| std::iter::successors(up.get(asked).copied().flatten(), |at| up.get(at).copied().flatten()).any(|at| at == token))
    }

    /// Tell who hears `asked`'s chain of callers that it asks the host: its nearest watcher, or the host's hook when
    /// nobody posted the chain. A chain with neither yet is heard when its caller links it or its poster watches it.
    /// Every writer (the park, [`Self::link`], a watch) writes first and reads the others after, so one of them sees both.
    fn tell_asking(&self, asked: u64) {
        if let Some(queue) = self.queue() {
            queue.wake();
        }
        let mut token = asked;
        while !self.fire(token, Notice::Asking(asked)) {
            let caller = self.reports_to.lock().get(&token).copied();
            match caller {
                Some(Some(caller)) => token = caller,
                Some(None) => return self.tell_unposted(asked, false),
                None if token == asked => return self.tell_unposted(asked, true),
                None => return,
            }
        }
    }

    /// Tell the hook of the turn parked on `asked`, once per park; `own` when no caller leads to it, so only a turn
    /// nobody posted is told. With no hook nobody can ever answer it: the turn ends.
    fn tell_unposted(&self, asked: u64, own: bool) {
        let claimed = self.asked.lock().iter_mut().find(|entry| entry.token == asked && entry.askable() && !entry.told && (entry.unposted || !own)).map(|entry| {
            entry.told = true;
            entry.run_scope()
        });
        let Some(scope) = claimed else { return };
        match self.unposted.get() {
            Some(told) => told(asked, scope),
            None => {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, token = asked, "a turn nobody posted asked a host that hears none; it ends");
                drop(self.take_asked(asked, AskedTurn::askable));
            }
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

    pub(crate) fn queue(&self) -> Option<&DrivenLane> {
        self.queue.as_deref()
    }

    pub(crate) fn shared_queue(&self) -> Option<Arc<DrivenLane>> {
        self.queue.clone()
    }

    pub(crate) fn by_host(&self) -> bool {
        self.by_host.load(Ordering::Acquire)
    }

    pub(crate) fn new_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::AcqRel)
    }

    #[cfg(test)]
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

    /// Who the turn parked under `token` runs as; `None` when none is parked on it.
    pub(crate) fn run_viewer_of(&self, token: u64) -> Option<super::RunViewer> {
        self.asked.lock().iter().find(|asked| asked.token == token && asked.askable()).map(AskedTurn::run_viewer)
    }

    pub(crate) fn requests_of(&self, token: u64) -> Vec<PendingRequest> {
        self.asked.lock().iter().find(|asked| asked.token == token && asked.askable()).map(|asked| asked.requests.clone()).unwrap_or_default()
    }

    /// A turn's host asks: it parks holding them in its process's mailbox record, its flight hands them to the host and
    /// the host's answers come back through [`Self::answer_asked`]. Later work the host does not start
    /// ([`host_starts_later`]) is started here, and the asks after it are handed over without waiting for it to land;
    /// later work after a host ask starts once the host has answered that ask.
    pub(crate) fn park_asked(self: &Arc<Self>, kernel: &RuntimeKernel, message: &super::Turn<'_>, turn: YieldedTurn, frame: Option<String>, ask: HostAsk) {
        self.park(kernel, message, turn, frame, ask, false);
    }

    /// [`Self::park_asked`] for a turn nobody posted, under a token of its own.
    pub(crate) fn park_unposted(self: &Arc<Self>, kernel: &RuntimeKernel, message: &super::Turn<'_>, turn: YieldedTurn, frame: Option<String>, holds: bool, requests: Vec<PendingRequest>) {
        let token = self.new_token();
        self.park(kernel, message, turn, frame, HostAsk { token, holds, requests }, true);
    }

    fn park(self: &Arc<Self>, kernel: &RuntimeKernel, message: &super::Turn<'_>, turn: YieldedTurn, frame: Option<String>, ask: HostAsk, unposted: bool) {
        let HostAsk { token, holds, requests } = ask;
        let Some(own) = kernel.self_ref.read().as_ref().and_then(std::sync::Weak::upgrade) else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "a turn asked the host on a kernel no host holds; its dispatch ends");
            return;
        };
        let join = kernel.park_for_host(message, turn, frame, holds).join();
        let Some(holds) = join.parked.holds_process() else { return };
        self.advance(token, unposted, holds, join, stages(requests), &own);
    }

    /// Start the next run's later work, then hand the host its run; with no host ask left the turn resumes once all of its
    /// later work has landed. The start order is [`ask_runs`]'s, ask index ascending, as every driver keeps it.
    fn advance(self: &Arc<Self>, token: u64, unposted: bool, holds: bool, mut join: LaterJoin, mut after: VecDeque<Stage>, kernel: &Arc<RuntimeKernel>) {
        // The asker is gone: dropping `join` drops the turn, whose reply hears `Down::Ended`.
        if self.retired.lock().contains(&token) {
            return;
        }
        let Some(Stage { later, host }) = after.pop_front() else { return self.resume_when_landed(token, holds, join) };
        if !later.is_empty() && !join.start(kernel, &later) {
            return;
        }
        if host.is_empty() {
            return self.resume_when_landed(token, holds, join);
        }
        let askable = Askable { join, after, kernel: Arc::downgrade(kernel) };
        if self.register(AskedTurn { token, requests: host, holds, unposted, told: false, stage: AskStage::Askable(Box::new(askable)) }).is_ok() {
            self.tell_asking(token);
        }
    }

    /// Park `entry`, unless its token is retired: it is handed back to drop with the locks released.
    fn register(&self, entry: AskedTurn) -> Result<(), AskedTurn> {
        let retired = self.retired.lock();
        if retired.contains(&entry.token) {
            return Err(entry);
        }
        self.asked.lock().push(entry);
        Ok(())
    }

    fn register_starting(self: &Arc<Self>, token: u64, holds: bool, turn: LaterParked) -> Starting {
        let id = self.new_token();
        // Refused under a retired token: the entry drops here, which ends the turn.
        drop(self.register(AskedTurn { token, requests: Vec::new(), holds, unposted: false, told: false, stage: AskStage::Starting { id, _turn: turn } }));
        Starting { runner: Arc::downgrade(self), token, id }
    }

    fn resume_when_landed(self: &Arc<Self>, token: u64, holds: bool, join: LaterJoin) {
        let starting = self.register_starting(token, holds, join.parked_hold());
        join.close(move |parked, replies| {
            // With the runner gone or the entry swept, dropping `parked` ends the cascade, which its reply hears.
            let Some(runner) = starting.runner.upgrade() else { return };
            if runner.take_asked(starting.token, |asked| starting.owns(asked)).is_some() {
                parked.answer(replies);
            }
        });
    }

    /// Remove the turn registered under `token` that `which` accepts. It is handed out so it drops with the lock
    /// released (EXEC-CONC-15).
    fn take_asked(&self, token: u64, which: impl Fn(&AskedTurn) -> bool) -> Option<AskedTurn> {
        let mut asked = self.asked.lock();
        let at = asked.iter().position(|asked| asked.token == token && which(asked))?;
        Some(asked.remove(at))
    }

    /// Retire `token` and end every turn parked on it unanswered (the asker's and the one it posted share it), one that
    /// waits only on later work included: each rest is dropped and its reply hears `Down::Ended`, as does any later park
    /// under it. What that later work answers afterwards is discarded. False when no turn was parked on it.
    pub(crate) fn drop_asked(&self, token: u64) -> bool {
        self.retired.lock().insert(token);
        // All leave in one sweep, so a dropped turn's reply finds its asker's entry already gone; they drop unlocked.
        let swept: Vec<AskedTurn> = {
            let mut asked = self.asked.lock();
            let (swept, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *asked).into_iter().partition(|asked| asked.token == token);
            *asked = kept;
            swept
        };
        !swept.is_empty()
    }

    /// Give the host's answers to the turn parked on `token`: it hands the host its next asks, or its rest goes to the
    /// front of its process's mailbox and resumes there; false when none is parked on it.
    pub(crate) fn answer_asked(self: &Arc<Self>, token: u64, replies: Vec<IoReply>) -> bool {
        let taken = self.take_asked(token, AskedTurn::askable);
        let Some(AskedTurn { stage: AskStage::Askable(askable), holds, unposted, .. }) = taken else { return false };
        let Askable { join, after, kernel } = *askable;
        let Some(kernel) = kernel.upgrade() else { return false };
        join.answered(replies);
        self.advance(token, unposted, holds, join, after, &kernel);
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

    pub(crate) fn on_judgement_parked(&self, told: Arc<JudgementParked>) {
        if let Some(runner) = self.here_runner.get() {
            runner.judging.set(Some(told));
        }
    }

    pub(super) fn judging_sink(&self) -> Option<Arc<JudgementParked>> {
        self.here_runner.get().and_then(|runner| runner.judging.get())
    }

    pub(crate) fn on_unposted_ask(&self, told: Arc<dyn Fn(u64, RunScope) + Send + Sync>) {
        if let Some(runner) = self.here_runner.get() {
            runner.unposted.set(Some(told));
        }
    }

    /// The runner of this kernel when the host answers the asks of a unit another owner called.
    pub(crate) fn host_runner(&self) -> Option<Arc<HereRunner>> {
        self.here_runner.get().filter(|runner| runner.by_host())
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

    /// The host asks the dispatch parked under `token` waits on.
    pub(crate) fn posted_requests(&self, token: u64) -> Vec<PendingRequest> {
        self.host_runner().map(|runner| runner.requests_of(token)).unwrap_or_default()
    }

    /// The wire name of who the dispatch parked under `token` runs as.
    pub(crate) fn posted_run_ref(&self, token: u64) -> Option<String> {
        self.run_ref(&self.host_runner()?.run_viewer_of(token)?)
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

    /// Send what a session composed in a turn of its own: held for a host that takes this kernel's published items, else
    /// handed to its runner.
    pub(crate) fn publish_pushed(&self, items: Vec<LiveBroadcastItem>) {
        if let Some(here) = self.here_runner.get().filter(|here| here.published.lock().is_some()) {
            return here.publish_live(items);
        }
        let runner = self.owner_runner.read().clone();
        if let Some(runner) = runner.and_then(|runner| runner.upgrade()) {
            runner.publish_live(items);
        }
    }

    /// The live items of a message no caller waits on (a tick, a mailed delivery, a completion), held when this kernel's
    /// host collects them; a `session`'s is published to that session as a completion it asked for is. A host with its
    /// own runner hears the same message through [`OwnerRunner::report`] instead.
    pub(crate) fn publish_owned(&self, site: &CallSite, event: &str, payload: &Value, outcomes: &DispatchOutcomes, session: Option<&str>) {
        let Some(runner) = self.here_runner.get().filter(|runner| runner.published.lock().is_some()) else { return };
        let ran = HostRan { orbital: site.orbital.clone(), trait_name: &site.trait_name, event, payload, entity_id: Some(&site.entity_id) };
        if session.is_some() && !outcomes.iter().any(|(_, result)| result.executed) {
            return;
        }
        runner.publish_live(self.completion_publish(&ran, outcomes, session));
    }
}

impl OwnerRunner for HereRunner {
    fn publish_live(&self, items: Vec<LiveBroadcastItem>) {
        if let Some(held) = self.published.lock().as_mut() {
            held.extend(items);
        }
    }

    fn lane(&self) -> Option<&DrivenLane> {
        self.queue.as_deref()
    }

    fn kernel_answers(&self) -> bool {
        true
    }

    fn host_answers_asks(&self) -> bool {
        self.by_host()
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

    fn run_completion(&self, kernel: &RuntimeKernel, message: &super::Turn<'_>, completion: OwnerCompletion, _postponed: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        kernel.run_hostless_completion(message, completion);
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (kernel, message);
            drop(completion);
        }
    }

    fn completion_waits(&self, _key: &str, _session_waits: &dyn Fn(&str) -> bool) -> bool {
        false
    }
}

#[cfg(all(feature = "std", not(target_arch = "wasm32")))]
impl super::Turn<'_> {
    /// The context a host-less completion of `key` steps in: the one a host's sink books ([`Self::ask_context`]).
    pub(in crate::kernel) fn hostless_completion_context(&self, context: &super::viewer_dispatch::RunContext, key: &str) -> Arc<super::viewer_dispatch::RunContext> {
        let _asking = self.enter_context(context);
        self.ask_context(key)
    }

    /// Start the keyed guest work a host-less guest's step asks, its outcome mailed to the asking row's owner as a host's
    /// sink mails one (EXEC-CONC-1), with the hold that keeps it behind the asking run; a `cancel-call` drops it. `None`
    /// for any other ask, and where nothing would hear it: a reply or a leg is its host's, and a guest a `.lolo` kernel
    /// holds mail for takes completions from its host alone.
    pub(in crate::kernel) fn start_hostless_keyed(&self, request: &IoRequest, context: &super::viewer_dispatch::RunContext, dispatch: u64) -> Option<(IoAnswer, Option<Box<super::keyed_parks::KeyedHold>>)> {
        let kernel = self.kernel();
        if kernel.holds_mail_for_opener() {
            return None;
        }
        if let IoRequest::CancelCall { key } = request {
            kernel.cancel_keyed_call(key);
            return Some((IoAnswer::Cancelled(Ok(())), None));
        }
        if !matches!(request, IoRequest::GuestWork { reply: None, .. } | IoRequest::Guest { reply: None, leg: None, .. }) {
            return None;
        }
        let (key, site, _) = request.completes_later()?;
        let runner = kernel.here_runner.get()?;
        let Some(lease) = kernel.keyed_parks.leases.begin(key) else {
            let pending = crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, format!("key {key} already has a completion pending"));
            return Some((IoAnswer::Substrate(Err(pending)), None));
        };
        let pool = Arc::clone(kernel.owner_pool());
        let receiver = kernel.completion_receiver_for(Some(site), None, context);
        let landing = super::scheduler::driven::Landing::on(runner, |runner| runner.lane());
        let ticket = context.lineage().map(|lineage| lineage.ticket());
        let asked = super::Answering::of(super::AskId::mint(), dispatch, Some(pool.id()), false).unwaited();
        let context = self.hostless_completion_context(context, key);
        let hold = Box::new(kernel.hold_keys(vec![(receiver.clone(), key.clone())]));
        let parks = Arc::clone(&kernel.keyed_parks);
        let (key, site) = (key.clone(), site.clone());
        let done = super::guests::owed(Box::new(move |answered: Result<Value, crate::effects::executor::SubstrateFailure>| {
            if parks.leases.claim(&key, lease) {
                let outcome = answered.map_err(|failure| crate::agent_ports::failure_payload(&failure));
                let completion = OwnerCompletion { site, key, kind: super::owners::CompletionKind::Settle(outcome), receipt: ticket.map(|ticket| super::owners::Receipt::new(ticket).holding(1)), context, receiver: receiver.clone() };
                pool.mail(receiver, super::owners::OwnerMessage::Completion(completion));
            }
            drop(landing);
        }));
        match request {
            IoRequest::GuestWork { work, .. } => work.start_asked(&asked, done),
            _ => crate::native_host::run_guest_later(&asked, request, done),
        }
        Some((IoAnswer::ServiceDeferred, Some(hold)))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl RuntimeKernel {
    /// A completion with no host sink: the route a hosted completion takes, in the context of the run that asked.
    fn run_hostless_completion(&self, message: &super::Turn<'_>, completion: OwnerCompletion) {
        let OwnerCompletion { site, key, kind, receipt, context, receiver: _ } = completion;
        let _receipt = receipt;
        let super::owners::CompletionKind::Settle(outcome) = kind else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, key, kind = kind.as_str(), "a completion only a host answers reached a kernel no host drives");
            return;
        };
        let Some(here) = self.here_runner.get() else { return };
        let runner: Arc<dyn OwnerRunner> = here;
        let context = self.program_wide_context(&site, &context).unwrap_or(context);
        if context.session().is_some_and(|session| self.session_ended(session)) {
            tracing::debug!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %site.trait_name, key, "completion:session-ended");
            self.release_ask(&key);
            return;
        }
        let turn = message.carrying(self.turn(Arc::clone(&context)));
        let _context = turn.enter_context(&context);
        let failed = outcome.is_err();
        let Some((event, payload)) = crate::resumable::substrate_completion_event(&site, &key, outcome) else {
            if let Err(error) = turn.end_keyed_ask(&site.trait_name, &site.entity_id, &key) {
                tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, key, error = %error, "a keyed call whose outcome took no route could not settle its row");
            }
            return;
        };
        if let Some(refused) = self.refused_route(&site, &key, &event) {
            runner.report(&site, &event, &payload, None, Err(refused));
            return;
        }
        let route = match turn.begin_route(&site, event.clone(), payload.clone(), failed) {
            Ok(route) => route,
            Err(refused) => {
                self.release_refused(&site, &key, &event);
                runner.report(&site, &event, &payload, None, Err(refused));
                return;
            }
        };
        let scope = runner.scope(AskScopeOf::Program);
        let ticket = context.lineage().map(|lineage| lineage.ticket());
        let end = super::process_drive::RouteReply { site, key, route, context, client_id: None, frame: None, _ticket: ticket, _work: None };
        self.drive_route(message, &runner, scope, end);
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
        let config = KernelConfig { substrate_handler: Some(Arc::new(Answered)), ..KernelConfig::new(crate::support::SCHEDULER) };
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
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: crate::kernel::process::Origin::root() };
        let requests = requests.into_iter().zip(1..).map(|(request, id)| PendingRequest { id: crate::resumable::RequestId::from_raw(id), request }).collect();
        runner.park_asked(&kernel, &kernel.program_turn(), turn, None, HostAsk { token: 7, holds: false, requests });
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
        assert!(handed_to_the_host(vec![unkeyed_guest()]).is_empty(), "a guest ask is started here");
    }

    /// A held turn of a host-answered kernel parked on `requests`: how many asks the host holds once all work settled.
    fn parked_for_the_host(requests: Vec<PendingRequest>) -> (bool, usize) {
        bounded(move || {
            let kernel = calling_kernel();
            let turn = held_turn(&kernel);
            let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
            let token = runner.new_token();
            runner.park_asked(&kernel, &kernel.program_turn(), turn, None, HostAsk { token, holds: false, requests });
            kernel.settle_host_work();
            (runner.is_asking(token), runner.requests_of(token).len())
        })
    }

    #[test]
    fn an_unkeyed_os_wait_is_handed_to_the_host_and_its_turn_parks() {
        let wait = IoRequest::Os { op: orbital_core_base::os::OsOp::Wait, args: Vec::new(), key: None, site: None, principal: None, orbital: None };
        assert_eq!(parked_for_the_host(vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: wait }]), (true, 1));
    }

    #[test]
    fn control_later_guest_work_is_not_handed_to_the_host() {
        let (_done, requests) = later_then_host(false);
        assert_eq!(parked_for_the_host(requests), (false, 0));
    }

    #[test]
    fn control_an_ask_that_is_no_later_work_is_handed_to_the_host() {
        assert_eq!(handed_to_the_host(vec![IoRequest::Clock]).len(), 1);
    }

    /// Keyed guest work `key` whose completion callback is never run by the test.
    fn keyed_work<D: Send + 'static>(kept: &Arc<Mutex<Option<D>>>, work: impl FnOnce(&Arc<Mutex<Option<D>>>) -> GuestWorkOnce) -> IoRequest {
        let site = CallSite { orbital: None, trait_name: "Asker".to_string(), follow_on: false, entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(), emit: crate::resumable::CallRoutes { success: Some("DONE".to_string()), ..Default::default() } };
        IoRequest::GuestWork { op: "kernel/submit", work: work(kept), key: Some("k".to_string()), site: Some(site), reply: None }
    }

    /// The hold `start_hostless_keyed` hands back for a pending keyed work, with the kernel and the work's kept callback.
    fn started_keyed(cancel: bool, check: impl FnOnce(&RuntimeKernel, Option<Box<super::super::keyed_parks::KeyedHold>>)) {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let kept = Arc::new(Mutex::new(None));
        let request = keyed_work(&kept, |kept| {
            let kept = Arc::clone(kept);
            GuestWorkOnce::later(Box::new(move |done| *kept.lock() = Some(done)))
        });
        let (_, hold) = turn.start_hostless_keyed(&request, &turn.thread_context(), 0).expect("keyed guest work is started here");
        if cancel {
            let cancel = IoRequest::CancelCall { key: "k".to_string() };
            assert!(matches!(turn.start_hostless_keyed(&cancel, &turn.thread_context(), 0), Some((IoAnswer::Cancelled(Ok(())), None))));
        }
        check(&kernel, hold);
    }

    // EXEC-CONC-1
    #[test]
    fn a_host_less_keyed_ask_holds_its_key_until_its_asking_run_ends() {
        started_keyed(false, |kernel, hold| {
            assert!(kernel.keyed_open_anywhere("k"));
            drop(hold);
            assert!(!kernel.keyed_open_anywhere("k"), "control: the ended run releases it");
        });
    }

    // EXEC-CONC-7: a cancelled call's lease is gone, so its completion claims nothing.
    #[test]
    fn a_cancelled_host_less_keyed_call_routes_no_completion() {
        started_keyed(true, |kernel, _hold| assert!(kernel.keyed_parks.leases.begin("k").is_some()));
    }

    #[test]
    fn control_an_uncancelled_host_less_keyed_call_keeps_its_lease() {
        started_keyed(false, |kernel, _hold| assert!(kernel.keyed_parks.leases.begin("k").is_none()));
    }

    #[test]
    fn a_host_less_completion_context_is_the_hosted_sinks_with_a_fixed_identity() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let asking = turn.thread_context();
        let completion = turn.hostless_completion_context(&asking, "k");
        assert!(completion.identity().is_some() && !completion.is_called());
    }

    #[test]
    fn control_a_host_less_completion_context_keeps_its_askers_program_step() {
        let kernel = kernel();
        let turn = kernel.program_turn();
        let _program = turn.enter_program_step(true);
        assert!(turn.hostless_completion_context(&turn.thread_context(), "k").program_step());
    }

    #[test]
    fn a_host_less_completion_context_keeps_its_askers_operation() {
        let kernel = kernel();
        let op = kernel.mint_op();
        let asking = crate::kernel::viewer_dispatch::RunContext::default().with_op(Some(op));
        assert_eq!(kernel.program_turn().hostless_completion_context(&asking, "k").op(), Some(op));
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
        calling_kernel_running(serde_json::json!(["call-service", "svc", "work", {}]))
    }

    /// [`calling_kernel`] with `effect` as the ask of `Line`'s step.
    fn calling_kernel_running(effect: serde_json::Value) -> Arc<RuntimeKernel> {
        let job = serde_json::json!({ "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] });
        calling_kernel_over(job, serde_json::json!([effect]))
    }

    /// [`calling_kernel`] with `job` as `Line`'s entity and `effects` as its step.
    fn calling_kernel_over(job: serde_json::Value, effects: serde_json::Value) -> Arc<RuntimeKernel> {
        let config = KernelConfig { service_handler: Some(Arc::new(crate::resumable::HostAnswered) as Arc<dyn crate::effects::ServiceHandler>), ..KernelConfig::new(crate::support::SCHEDULER) };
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
            "entity": job,
            "traits": [{ "name": "Line", "linkedEntity": "Job",
                "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "orbital", "orbital": "Ui", "trait": "View" } }],
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "WORK", "effects": effects }] } }],
            "pages": [{ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }] }]
        }] });
        kernel.register_schema(orbital_core_base::json_value::from_json_value(&schema).unwrap()).unwrap();
        kernel
    }

    impl RuntimeKernel {
        pub(crate) fn host_asking_kernel() -> Arc<RuntimeKernel> {
            calling_kernel()
        }

        /// [`Self::host_asking_kernel`] whose `Line` step runs `effect`.
        pub(crate) fn host_asking_kernel_running(effect: serde_json::Value) -> Arc<RuntimeKernel> {
            calling_kernel_running(effect)
        }

        /// Park a held turn of [`Self::host_asking_kernel`] that nobody posted on `requests`, holding its process.
        pub(crate) fn park_unposted_turn(&self, requests: Vec<PendingRequest>) {
            let turn = held_turn(self);
            let runner = self.host_runner().expect("a host-answered kernel has a runner");
            runner.park_unposted(self, &self.program_turn(), turn, None, true, requests);
        }

        /// Post `View.HIT`, whose cascade calls the keyed row `Back.Line`, which asks the host; `token` when a poster
        /// will watch it.
        pub(crate) fn post_hit(&self, token: Option<u64>) -> crate::kernel::viewer_dispatch::ViewerReply {
            let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "View".to_string(), event: "HIT".to_string() };
            let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn| {
                let payload = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "key": "k1" })).unwrap();
                turn.start_dispatch("View", None, "HIT", payload, None, None)
            });
            let dispatch = crate::kernel::viewer_dispatch::ViewerDispatch::new(None, None, start);
            let dispatch = match token {
                Some(token) => dispatch.asked_by_host(token),
                None => dispatch,
            };
            self.host_turn(Some("a")).post_dispatch(dispatch, crate::kernel::viewer_dispatch::PostTo::Viewer)
        }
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
        let name = crate::kernel::viewer_dispatch::DispatchName::Event { trait_name: "View".to_string(), event: event.to_string() };
        let start = crate::kernel::viewer_dispatch::DispatchStart::new(name, move |turn| {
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

    // The control is the service count: the called unit's own ask still reaches its caller's flight.
    #[test]
    fn a_called_unit_under_a_flighted_caller_asks_the_flight_for_no_row() {
        let job = serde_json::json!({ "name": "Job", "persistence": "persistent", "read_policy": true, "create_policy": true, "fields": [{ "name": "id", "type": "string" }] });
        let kernel = calling_kernel_over(job, serde_json::json!([["fetch", "Job"], ["call-service", "svc", "work", {}]]));
        let watched = post(&kernel, "a", "HIT");
        let (mut rows, mut services) = (Vec::new(), 0);
        // The called unit parks under a token of its own, which the watcher of the posted dispatch is told.
        for _ in 0..8 {
            let told = told_after_serving(&kernel, &watched);
            assert_eq!(told.len(), 1, "told {told:?}");
            let Notice::Asking(asked) = told[0] else { break };
            for pending in &kernel.posted_requests(asked) {
                if pending.request.is_row_ask() {
                    rows.push(format!("{:?}", pending.request));
                }
                services += usize::from(matches!(pending.request, IoRequest::CallService { .. }));
            }
            answer_asks(&kernel, asked);
        }
        assert!(rows.is_empty(), "the flight was asked for rows: {rows:?}");
        assert_eq!(services, 1, "the called unit's service ask reaches the flight");
        assert!(crate::kernel::scheduler::outcome(watched.reply).is_ok(), "the dispatch ends");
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
                PendingRequest { id: crate::resumable::RequestId::from_raw(n), request: IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None, reply: None } }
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
        askable.join.parked.take_turn().expect("parked")
    }

    fn driven_blocking(kernel: &RuntimeKernel, started: &Started) {
        let progress = crate::resumable::Progress::Await { continuation: kernel.program_turn().idle_continuation(), requests: mixed_batch(started) };
        // The idle continuation waits on none of these asks, so the resume is refused once they are all answered.
        let _refused = crate::resumable::drive_blocking(kernel, progress, &host_answer);
    }

    fn driven_by_the_pool(kernel: &RuntimeKernel, started: &Started) {
        let turn = held_turn(kernel);
        kernel.park_on_host_asks(&kernel.program_turn(), turn, None, mixed_batch(started));
        while started.lock().len() < 5 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn driven_by_the_host(kernel: &RuntimeKernel, started: &Started) {
        let turn = held_turn(kernel);
        let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
        let token = runner.new_token();
        runner.park_asked(kernel, &kernel.program_turn(), turn, None, HostAsk { token, holds: false, requests: mixed_batch(started) });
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

    // EXEC-QUEUE-8b
    #[test]
    fn a_batch_of_own_later_and_host_asks_is_started_in_one_order_by_every_driver() {
        let drivers: [(&str, fn(&RuntimeKernel, &Started)); 3] = [("drive_with", driven_blocking), ("park_on_host_asks", driven_by_the_pool), ("park_asked", driven_by_the_host)];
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
    fn a_called_unit_no_host_can_hear_ends_instead_of_hanging() {
        bounded(|| {
            let kernel = calling_kernel();
            let reply = kernel.post_hit(None);
            kernel.settle_host_work();
            assert!(kernel.host_runner().unwrap().asking_tokens().is_empty(), "no turn is left asking nobody");
            let _ended = crate::kernel::scheduler::outcome(reply);
        });
    }

    #[test]
    fn control_a_posted_dispatches_called_unit_stays_parked_for_its_poster() {
        bounded(|| {
            let kernel = calling_kernel();
            let token = kernel.host_token().expect("a host-answered kernel has a runner");
            let _reply = kernel.post_hit(Some(token));
            kernel.settle_host_work();
            assert_eq!(kernel.host_runner().unwrap().asking_tokens().len(), 1);
        });
    }

    /// Post a host run for `Line`'s row `row`; whether it has run once the queue is drained.
    fn row_run(kernel: &RuntimeKernel, row: &str) -> Arc<AtomicBool> {
        let ran = Arc::new(AtomicBool::default());
        let into = Arc::clone(&ran);
        kernel.post_process_run(crate::kernel::process::ProcessId::Row(kernel.row_owner("Line"), row.into()), Box::new(move |_| into.store(true, Ordering::Release)));
        kernel.settle_host_work();
        ran
    }

    // EXEC-CONC-1: one hold rule for every kind of process, a called unit's row included.
    #[test]
    fn a_called_units_row_runs_nothing_else_while_its_ask_is_out() {
        bounded(|| {
            let kernel = calling_kernel();
            let watched = post(&kernel, "a", "HIT");
            let asked = loop {
                let told = told_after_serving(&kernel, &watched);
                let [Notice::Asking(asked)] = told[..] else { panic!("told {told:?}") };
                if kernel.posted_requests(asked).iter().any(|pending| matches!(pending.request, IoRequest::CallService { .. })) {
                    break asked;
                }
                answer_asks(&kernel, asked);
            };
            let (same, other) = (row_run(&kernel, "k1"), row_run(&kernel, "k2"));
            assert!(!same.load(Ordering::Acquire), "the parked row ran another message");
            assert!(other.load(Ordering::Acquire), "control: another row runs meanwhile");
            answer_asks(&kernel, asked);
            service_parks(&kernel, &watched);
            kernel.settle_host_work();
            assert!(same.load(Ordering::Acquire), "the held message runs once the answer has landed");
        });
    }

    struct RealService;

    impl crate::effects::ServiceHandler for RealService {
        fn call(&self, _: &str, _: &str, _: &Value, _: Option<&str>, _: Option<&crate::effects::executor::ServiceCaller>) -> Result<Value, String> {
            Ok(Value::Null)
        }
        fn cancel(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn control_a_kernel_whose_host_hears_no_unposted_turn_answers_it_from_its_own_port() {
        bounded(|| {
            let config = KernelConfig { service_handler: Some(Arc::new(RealService) as Arc<dyn crate::effects::ServiceHandler>), ..KernelConfig::new(crate::support::SCHEDULER) };
            let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), config);
            kernel.serve_here();
            let schema = serde_json::json!({ "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Worker", "linkedEntity": "Job", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["call-service", "svc", "work", {}, { "emit": { "success": "OK" } }]] },
                        { "from": "idle", "to": "done", "event": "OK" }] } }]
            }] });
            kernel.register_schema(orbital_core_base::json_value::from_json_value(&schema).unwrap()).unwrap();
            let start = crate::kernel::viewer_dispatch::event_start("Worker".to_string(), None, "GO".to_string(), Value::Null, None, None, None);
            drop(kernel.program_turn().post_dispatch(crate::kernel::viewer_dispatch::ViewerDispatch::new(None, None, start), crate::kernel::viewer_dispatch::PostTo::Program));
            loop {
                kernel.settle_host_work();
                if kernel.program_turn().held_states(&["Worker".to_string()], None).remove("Worker").as_deref() == Some("done") {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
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
        runner.link(8, Some(7));
        runner.link(9, Some(8));
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: crate::kernel::process::Origin::root() };
        runner.park_asked(&kernel, &kernel.program_turn(), turn, None, HostAsk { token: 9, holds: false, requests: vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }] });
        assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Notice::Asking(9)]);
        assert_eq!(runner.asking_under(7), Some(9));
        runner.unlink(8);
        assert_eq!(runner.asking_under(7), None, "control: an unlinked chain reaches no root");
    }

    type Done = Arc<Mutex<Option<Box<dyn FnOnce(Result<Value, SubstrateFailure>) + Send>>>>;

    /// Later work 1, which lands when the returned slot is called, then the host ask 2.
    fn later_then_host(with_host_ask: bool) -> (Done, Vec<PendingRequest>) {
        let done = Done::default();
        let slot = Arc::clone(&done);
        let work = GuestWorkOnce::later(Box::new(move |land| *slot.lock() = Some(Box::new(land))));
        let mut requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None, reply: None } }];
        if with_host_ask {
            requests.push(PendingRequest { id: crate::resumable::RequestId::from_raw(2), request: IoRequest::Clock });
        }
        (done, requests)
    }

    fn land(done: &Done) {
        let land = done.lock().take().expect("the later work was started");
        land(Ok(Value::Null));
    }

    #[test]
    fn the_host_is_asked_while_the_later_work_before_its_ask_runs() {
        bounded(|| {
            let kernel = calling_kernel();
            let turn = held_turn(&kernel);
            let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
            let token = runner.new_token();
            let (done, requests) = later_then_host(true);
            runner.park_asked(&kernel, &kernel.program_turn(), turn, None, HostAsk { token, holds: false, requests });
            assert_eq!(runner.requests_of(token).len(), 1, "the ask after the later work is handed over");
            assert!(runner.answer_asked(token, vec![IoReply { id: crate::resumable::RequestId::from_raw(2), answer: host_answer(&IoRequest::Clock) }]));
            assert!(!runner.is_asking(token) && runner.asked.lock().len() == 1, "the turn still waits for its later work");
            land(&done);
            assert!(runner.asked.lock().is_empty());
        });
    }

    #[test]
    fn a_drop_requested_while_later_work_runs_first_is_honoured() {
        bounded(|| {
            let kernel = calling_kernel();
            let turn = held_turn(&kernel);
            let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
            let token = runner.new_token();
            let (done, requests) = later_then_host(false);
            runner.park_asked(&kernel, &kernel.program_turn(), turn, None, HostAsk { token, holds: false, requests });
            assert!(!runner.is_asking(token), "the host has nothing to answer");
            assert!(runner.drop_asked(token), "the drop finds the turn");
            land(&done);
            assert!(runner.asked.lock().is_empty(), "a dropped turn is never asked");
        });
    }

    /// The callee's parked turn of a posted `HIT`, parked again on later work alone and dropped when `abandon`: what the
    /// poster is told while that work still runs, and how many turns the runner holds.
    fn waiting_on_later_work(abandon: bool) -> (Vec<Notice>, usize) {
        bounded(move || {
            let kernel = calling_kernel();
            let watched = post(&kernel, "a", "HIT");
            let told = told_after_serving(&kernel, &watched);
            let [Notice::Asking(asked)] = told[..] else { panic!("told {told:?}") };
            let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
            let Some(AskedTurn { stage: AskStage::Askable(askable), .. }) = runner.take_asked(asked, AskedTurn::askable) else { panic!("no turn parked under {asked}") };
            let token = runner.new_token();
            let (done, requests) = later_then_host(false);
            runner.park_asked(&kernel, &kernel.program_turn(), askable.join.parked.take_turn().expect("parked"), None, HostAsk { token, holds: false, requests });
            if abandon {
                assert!(runner.drop_asked(token), "the drop finds the turn");
            }
            let told = told_after_serving(&kernel, &watched);
            let held = runner.asked.lock().len();
            land(&done);
            kernel.settle_host_work();
            (told, held)
        })
    }

    #[test]
    fn an_abandoned_flight_waiting_only_on_later_work_ends_at_once() {
        assert_eq!(waiting_on_later_work(true), (vec![Notice::Replied], 0));
    }

    #[test]
    fn control_a_live_flight_waiting_on_later_work_is_held() {
        assert_eq!(waiting_on_later_work(false), (Vec::new(), 1));
    }

    fn unkeyed_read(id: u64) -> PendingRequest {
        let read = IoRequest::Os { op: orbital_core_base::os::OsOp::Read, args: Vec::new(), key: None, site: None, principal: None, orbital: None };
        PendingRequest { id: crate::resumable::RequestId::from_raw(id), request: read }
    }

    /// Guest work and an unkeyed `os/` read in one batch: whether the work had started when the host was first asked.
    fn started_before_the_host_answers(read_first: bool) -> (bool, usize) {
        bounded(move || {
            let kernel = calling_kernel();
            let turn = held_turn(&kernel);
            let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
            let token = runner.new_token();
            let (done, mut requests) = later_then_host(false);
            requests.insert(if read_first { 0 } else { 1 }, unkeyed_read(2));
            runner.park_asked(&kernel, &kernel.program_turn(), turn, None, HostAsk { token, holds: false, requests });
            let before = (done.lock().is_some(), runner.requests_of(token).len());
            let failed = orbital_core_base::os::OsError::new(orbital_core_base::os::OsErrorKind::Unsupported, "no read".to_string());
            assert!(runner.answer_asked(token, vec![IoReply { id: crate::resumable::RequestId::from_raw(2), answer: IoAnswer::Os(Err(failed)) }]));
            land(&done);
            before
        })
    }

    #[test]
    fn an_os_read_is_handed_over_before_the_guest_work_after_it_starts() {
        assert_eq!(started_before_the_host_answers(true), (false, 1));
    }

    #[test]
    fn control_guest_work_before_an_os_read_starts_as_the_host_is_asked() {
        assert_eq!(started_before_the_host_answers(false), (true, 1));
    }

    /// The callee's parked turn of a posted `HIT`, parked again under a new token, retired first when `retire`: whether
    /// the host is asked under it, and what the poster is then told.
    fn parked_again(retire: bool) -> (bool, Vec<Notice>) {
        bounded(move || {
            let kernel = calling_kernel();
            let watched = post(&kernel, "a", "HIT");
            let told = told_after_serving(&kernel, &watched);
            let [Notice::Asking(asked)] = told[..] else { panic!("told {told:?}") };
            let runner = kernel.host_runner().expect("a host-answered kernel has a runner");
            let Some(AskedTurn { stage: AskStage::Askable(askable), .. }) = runner.take_asked(asked, AskedTurn::askable) else { panic!("no turn parked under {asked}") };
            let token = runner.new_token();
            if retire {
                runner.drop_asked(token);
            }
            let requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }];
            runner.park_asked(&kernel, &kernel.program_turn(), askable.join.parked.take_turn().expect("parked"), None, HostAsk { token, holds: false, requests });
            (runner.is_asking(token), told_after_serving(&kernel, &watched))
        })
    }

    #[test]
    fn a_park_under_a_retired_token_ends_its_turn_at_once() {
        assert_eq!(parked_again(true), (false, vec![Notice::Replied]), "the caller hears the dropped call");
    }

    #[test]
    fn control_a_park_under_a_live_token_is_asked() {
        assert_eq!(parked_again(false), (true, Vec::new()));
    }

    #[test]
    fn an_unposted_drive_of_a_callee_that_asks_the_host_is_refused_not_hung() {
        let ended = bounded(|| {
            let kernel = calling_kernel();
            let turn = kernel.program_turn();
            let payload = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "key": "k1" })).unwrap();
            turn.start_dispatch("View", None, "HIT", payload, None, None)
                .and_then(|progress| crate::resumable::drive_blocking(&kernel, progress, &|request| match request {
                    IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
                    other => host_answer(other),
                }))
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        assert!(ended.as_ref().is_err_and(|error| error.contains("wait on itself")), "{ended:?}");
    }

    /// An asker waiting on its later work and the turn it posted, parked on a host ask, both under `token`.
    fn park_pair(kernel: &Arc<RuntimeKernel>, runner: &Arc<HereRunner>, token: u64) -> Starting {
        let starting = runner.register_starting(token, true, LaterParked::default());
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: crate::kernel::process::Origin::root() };
        let requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: IoRequest::Clock }];
        runner.park_asked(kernel, &kernel.program_turn(), turn, None, HostAsk { token, holds: false, requests });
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
    fn a_batch_whose_later_work_cannot_start_leaves_nothing_parked() {
        let kernel = kernel();
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        // A turn with no held driver starts no later work, so it is dropped.
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asked".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: crate::kernel::process::Origin::root() };
        let requests = vec![PendingRequest { id: crate::resumable::RequestId::from_raw(1), request: unkeyed_guest() }];
        runner.park_asked(&kernel, &kernel.program_turn(), turn, None, HostAsk { token: 7, holds: true, requests });
        assert!(runner.asked.lock().is_empty());
    }

    #[test]
    fn a_starting_guard_dropped_late_never_removes_a_later_park_of_its_token() {
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let first = runner.register_starting(7, false, LaterParked::default());
        assert!(runner.take_asked(7, |_| true).is_some(), "the first park has left");
        let _second = runner.register_starting(7, true, LaterParked::default());
        drop(first);
        assert!(runner.holds_of(7), "the later park of the token stays");
    }

    #[test]
    fn control_a_starting_guard_removes_the_park_it_registered() {
        let runner = Arc::new(HereRunner::on(Some(Default::default())));
        let starting = runner.register_starting(7, true, LaterParked::default());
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
