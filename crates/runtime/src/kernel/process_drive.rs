//! The kernel drives every message's cascade to its next wait and sends its end where its reply goes (P-058 step 11,
//! W3): a runner only gives the scope a dispatch's asks are answered in, and hears what a cascade nobody waits on did.

#[cfg(not(target_arch = "wasm32"))]
use super::completion_route::{RouteEnd, RouteRun};
use super::here_runner::{HereRunner, KernelAnswers};
use super::owners::{CalledAnswer,ChildWait, HostHandle, OwnerRunner, YieldedTurn};
use super::process::{ProcessId, Sender};
use super::viewer_dispatch::{ViewerDispatch, ViewerReplyTo, ViewerThread};
use super::RuntimeKernel;
use crate::resumable::{Asking, CallSite, DispatchContinuation, DispatchError, DispatchOutcomes, IoAnswer, IoReply, IoRequest, LaterDone, PendingRequest, Progress, Turn};
use orbital_core_base::value::Value;
use std::sync::{Arc, Weak};

/// The identity of one host answer: a dispatch its host sends from inside the answer names it, and the process whose
/// work waits on the answer admits that dispatch beside the waiting work (EXEC-CONC-3). It also says whether its asker
/// waits in place for the answer, and which process asked, which are no part of its identity (EXEC-CONC-14).
#[derive(Clone, Debug)]
pub struct AskId {
    number: u64,
    sender: Sender,
    /// The process whose parked turn asked: its own record holds what the ask is part of ([`super::owners`]).
    asker: Option<ProcessId>,
}

impl PartialEq for AskId {
    fn eq(&self, other: &Self) -> bool {
        self.number == other.number
    }
}

impl Eq for AskId {}

impl core::hash::Hash for AskId {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.number.hash(state);
    }
}

impl AskId {
    pub(crate) fn mint() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        AskId { number: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), sender: Sender::Waits, asker: None }
    }

    /// The ask of a turn of `process` that parks on its answer.
    pub(crate) fn of_parked(process: ProcessId) -> Self {
        AskId { asker: Some(process), ..Self::mint() }
    }

    pub(crate) fn asker(&self) -> Option<&ProcessId> {
        self.asker.as_ref()
    }

    pub(crate) fn sender(&self) -> Sender {
        self.sender
    }
}

/// What a host's answer runs under, handed to the host with the ask: which answer it is, the dispatch whose cascade waits
/// on it, and the owner pool whose mailbox message, or parked turn, that cascade is.
#[derive(Clone, Debug)]
pub struct Answering {
    ask: AskId,
    dispatch: Option<u64>,
    pool: Option<u64>,
    parked: bool,
    host: Option<u64>,
}

impl Answering {
    /// An answer no cascade waits on.
    pub fn outside() -> Self {
        Answering { ask: AskId::mint(), dispatch: None, pool: None, parked: false, host: None }
    }

    pub(crate) fn of(ask: AskId, dispatch: u64, pool: Option<u64>, parked: bool) -> Self {
        Answering { ask, dispatch: Some(dispatch), pool, parked, host: None }
    }

    /// This answer for work of an ask that completes later ([`IoRequest::completes_later`]): its asker waits on nothing.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub(crate) fn unwaited(&self) -> Self {
        Answering { ask: AskId { sender: Sender::DoesNotWait, ..self.ask.clone() }, ..self.clone() }
    }

    /// This answer for a turn whose asks the host answers under `token`.
    pub(crate) fn for_host(self, token: Option<u64>) -> Self {
        Answering { host: token, ..self }
    }

    /// The host flight of the turn that waits on this answer: work posted for it parks its host asks there too.
    pub(crate) fn host(&self) -> Option<u64> {
        self.host
    }

    pub fn ask(&self) -> AskId {
        self.ask.clone()
    }

    /// The dispatch whose cascade waits on this answer; `None` for an answer none waits on.
    pub fn dispatch_id(&self) -> Option<u64> {
        self.dispatch
    }

    pub(crate) fn pool(&self) -> Option<u64> {
        self.pool
    }

    pub(crate) fn parked(&self) -> bool {
        self.parked
    }
}

/// How a host answers the asks of one dispatch it was handed, for as long as that dispatch lives.
pub trait AskScope: Send + Sync {
    fn answer(&self, kernel: &RuntimeKernel, ask: &Answering, request: &IoRequest) -> IoAnswer;
    /// Start an ask that is later work ([`IoRequest::is_later_work`]) without waiting on its I/O; `done` takes its answer.
    fn start_later(&self, kernel: &RuntimeKernel, ask: &Answering, request: &IoRequest, done: LaterDone);
    /// What a run the scope's dispatch starts carries, so a unit it calls another owner for is answered in this scope.
    fn handle(&self) -> Option<HostHandle> {
        None
    }
}

/// Whose dispatch a scope answers the asks of.
pub enum AskScopeOf<'a> {
    /// A message's cascade or a store driver's pass: the program's own work.
    Program,
    /// One unit another owner called this kernel for, in the scope the caller's host opened for the caller's dispatch.
    Caller(Option<&'a HostHandle>),
    /// A viewer's dispatch, for the tab `client_id` in the route mount `lineage` (EXEC-SEED-7), stepping in `session`.
    Viewer { client_id: Option<&'a str>, lineage: Option<Arc<super::mount_barrier::MountLineage>>, session: Option<Arc<str>> },
}

/// A host's answer's route run as its owner's message (P-058 L3): its site and key, the route, who asked, and what is
/// held until it has run (the asking lineage's ticket, a store call's booked work).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct RouteReply {
    pub(crate) site: CallSite,
    pub(crate) key: String,
    pub(crate) route: RouteRun,
    pub(crate) context: Arc<super::viewer_dispatch::RunContext>,
    pub(crate) client_id: Option<String>,
    pub(crate) frame: Option<String>,
    pub(crate) _ticket: Option<super::mount_barrier::LineageTicket>,
    pub(crate) _work: Option<super::store_park::BookedWork>,
}

/// Which of the program's own cascades a turn drives.
enum OwnedRun {
    /// `sender`: the viewer the message works for, `None` for the program's own.
    Delivery { chain: Option<super::mount_barrier::LineageTicket>, sender: Option<Arc<str>>, fired: Option<MailedTick> },
    DueTick { waiter: Option<Box<super::owners::DueWaiter>>, asked_by_host: Option<u64> },
}

/// A tick mailed to the owner that runs it.
pub(crate) struct MailedTick {
    pub(crate) session: Option<Arc<str>>,
    pub(crate) failure_is_a_crash: bool,
}

/// Where a cascade's end goes.
pub(crate) enum ReplyTo {
    /// A delivery's, a tick's or a due tick's cascade: the runner reports it, or, for a due tick a host's own pass
    /// waits on, its waiter hears it.
    /// `sender`: the viewer a delivery works for, whom alone it answers (EXEC-DIST-8).
    /// `due_tick` is set for a tick's cascade: the session it beats in, `None` inside for the program's.
    Owned { site: CallSite, event: String, sender: Option<Arc<str>>, waiter: Option<Box<super::owners::DueWaiter>>, due_tick: Option<Option<Arc<str>>>, monitored: bool, _ticket: Option<super::mount_barrier::LineageTicket> },
    /// A store driver's pass: its call lands, parks or fails.
    StorePass(super::store_park::StoreCall),
    /// A viewer's dispatch sent to its session's owner (P5-3): its caller waits on the result.
    Viewer { reply: ViewerReplyTo, thread: ViewerThread, _ticket: Option<super::mount_barrier::LineageTicket>, _opening: Option<super::owners::PageOpening> },
    /// A unit another owner called this kernel for (P-058 L2): its caller waits on the answer.
    Called(CalledAnswer),
    /// A host's answer's route (P-058 L3).
    #[cfg(not(target_arch = "wasm32"))]
    Completion(Box<RouteReply>),
}

impl ReplyTo {
    fn what(&self) -> String {
        match self {
            ReplyTo::Owned { site, event, .. } => format!("{}:{event}", site.trait_name),
            ReplyTo::StorePass(call) => format!("store-pass:{}", call.key()),
            ReplyTo::Viewer { thread, .. } => format!("viewer:{}", thread.context.session().or(thread.context.asker().map(|asker| &**asker)).unwrap_or("program")),
            ReplyTo::Called(called) => format!("called:{}", called.what()),
            #[cfg(not(target_arch = "wasm32"))]
            ReplyTo::Completion(end) => format!("completion:{}:{}", end.site.trait_name, end.route.event),
        }
    }
}

/// A [`Held`] cascade's scope, kept as it was handed over: a runner's new one, or one a viewer's dispatch already shares.
/// Neither is moved to another allocation.
enum HeldScope {
    Runner(Box<dyn AskScope>),
    Entry(Arc<dyn AskScope>),
}

impl core::ops::Deref for HeldScope {
    type Target = dyn AskScope;

    fn deref(&self) -> &Self::Target {
        match self {
            HeldScope::Runner(scope) => &**scope,
            HeldScope::Entry(scope) => &**scope,
        }
    }
}

/// What a cascade keeps from its first turn to its end: where its end goes, the scope its asks are answered in, and, for
/// a unit another owner called whose asks the host answers through its caller's flight, that call. Dropped unended, it
/// tells its reply that the cascade ended unrun.
pub(crate) struct Held {
    reply: Option<ReplyTo>,
    scope: HeldScope,
    runner: Weak<dyn OwnerRunner>,
    program: Weak<RuntimeKernel>,
    pub(crate) token: Option<u64>,
    locale: Option<String>,
}

impl YieldedTurn {
    /// The rest of the cascade `held` drives, stopped at `continuation`: not yet parked, resumed or answered.
    fn of(turn: &crate::kernel::Turn<'_>, continuation: DispatchContinuation, held: Held) -> Self {
        let what = held.what();
        let viewer = matches!(held.reply, Some(ReplyTo::Viewer { .. }));
        #[cfg(not(target_arch = "wasm32"))]
        let completion = matches!(held.reply, Some(ReplyTo::Completion(_)));
        #[cfg(target_arch = "wasm32")]
        let completion = false;
        YieldedTurn { continuation, held: Some(held), what, viewer, completion, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: turn.origin() }
    }
}

impl Held {
    pub(crate) fn what(&self) -> String {
        self.reply.as_ref().map(ReplyTo::what).unwrap_or_default()
    }

    pub(crate) fn runs_frame(&self) -> bool {
        self.frame().is_some()
    }

    fn frame(&self) -> Option<String> {
        match &self.reply {
            Some(ReplyTo::StorePass(call)) => Some(call.key().to_string()),
            // A store driver's answer runs as its frame's message: its rest goes back to that frame (P-058 L5).
            #[cfg(not(target_arch = "wasm32"))]
            Some(ReplyTo::Completion(end)) => end.frame.clone(),
            _ => None,
        }
    }

    /// Answer `requests`, the asks the cascade parked on, in its own scope and on the I/O pool where there is one (S9).
    pub(crate) fn answer_asks(&mut self, kernel: &RuntimeKernel, continuation: &DispatchContinuation, requests: &[PendingRequest], ask: AskId, pool: u64) -> Vec<IoReply> {
        let program = self.program.upgrade();
        let on = program.as_deref().unwrap_or(kernel);
        let _viewer = self.viewer_thread().map(|thread| on.viewer_turn(&thread));
        #[cfg(not(target_arch = "wasm32"))]
        let _requester = match &self.reply {
            Some(ReplyTo::Completion(end)) => Some(kernel.turn(Arc::clone(&end.context))),
            _ => None,
        };
        let scope = &self.scope;
        let answering = Answering::of(ask, continuation.dispatch_id(), Some(pool), true);
        let answer = |request: &IoRequest| scope.answer(kernel, &answering, request);
        super::scheduler::off_budget(|| {
            #[cfg(feature = "std")]
            let replies = crate::resumable::answer_batch(requests, &answer);
            #[cfg(not(feature = "std"))]
            let replies = requests.iter().map(|p| IoReply { id: p.id, answer: answer(&p.request) }).collect();
            replies
        })
    }

    /// Start `later`, the asks of the parked cascade that [`crate::resumable::ask_runs`] gave its driver to start, in its own scope as
    /// [`Self::answer_asks`] answers the rest: each lands through `landed`, and no thread waits on it (G-ORBITAL-CORE-366).
    pub(crate) fn start_later(&self, kernel: &RuntimeKernel, later: &[PendingRequest], asked: &Answering, landed: &Arc<dyn Fn(IoReply) + Send + Sync>) {
        let program = self.program.upgrade();
        let on = program.as_deref().unwrap_or(kernel);
        let _viewer = self.viewer_thread().map(|thread| on.viewer_turn(&thread));
        super::scheduler::off_budget(|| {
            for pending in later {
                let id = pending.id;
                let landed = Arc::clone(landed);
                self.scope.start_later(kernel, asked, &pending.request, Box::new(move |answer| landed(IoReply { id, answer })));
            }
        });
    }

    pub(crate) fn viewer_thread(&self) -> Option<ViewerThread> {
        match &self.reply {
            Some(ReplyTo::Viewer { thread, .. }) => Some(thread.clone()),
            _ => None,
        }
    }

    /// A row's failed message told to the rows that monitor it.
    fn tell_monitors(&self, kernel: Option<&RuntimeKernel>, site: &CallSite, result: &Result<DispatchOutcomes, DispatchError>) {
        let program = self.program.upgrade();
        if let (Err(error), false, Some(on)) = (result, site.entity_id == crate::process_result::RUNTIME_SINGLETON, program.as_deref().or(kernel)) {
            on.notify_proc_down(&super::process::ProcessId::Row(on.row_owner(&site.trait_name), site.entity_id.as_str().into()), "crashed", Some(&error.to_string()));
        }
    }

    /// What a message nobody waits on did, told to whoever hears the program's own work.
    fn report_owned(&self, kernel: Option<&RuntimeKernel>, site: &CallSite, event: &str, session: Option<&str>, result: Result<DispatchOutcomes, DispatchError>) {
        let program = self.program.upgrade();
        let on = program.as_deref().or(kernel);
        // What a guest does that nobody waits on goes to its outbox, the one path its viewer's pass reads.
        if let (Some(sink), Ok(outcomes)) = (on.and_then(RuntimeKernel::due_sink), &result) {
            sink(outcomes);
            return;
        }
        if let (Some(on), Ok(outcomes)) = (on, &result) {
            on.publish_owned(site, event, &Value::Null, outcomes, session);
        }
        if let Some(runner) = self.runner.upgrade() {
            runner.report(site, event, &Value::Null, session, result);
        }
    }

    fn report(&self, kernel: Option<&RuntimeKernel>, reply: ReplyTo, result: Result<DispatchOutcomes, DispatchError>) {
        match reply {
            ReplyTo::Owned { site, event, sender, waiter, due_tick, monitored, .. } => {
                let session = due_tick.flatten().or(sender);
                let session = session.as_deref();
                match waiter {
                None => {
                    if monitored {
                        self.tell_monitors(kernel, &site, &result);
                    }
                    self.report_owned(kernel, &site, &event, session, result)
                }
                Some(waiter) if !waiter.report => waiter.reply.send(result),
                Some(waiter) => {
                    // A kernel error is not `Clone`: the waiter is the asker and keeps it, the runner hears a report of it.
                    let (answer, heard) = match result {
                        Ok(outcomes) => (Ok(outcomes.clone()), Ok(outcomes)),
                        Err(error) => {
                            let heard = match &error {
                                DispatchError::Down(down) => DispatchError::Down(down.clone()),
                                DispatchError::Resume(resume) => DispatchError::Resume(resume.clone()),
                                DispatchError::Kernel(kernel) => DispatchError::Kernel(super::KernelError::Internal(kernel.to_string())),
                            };
                            (Err(error), Err(heard))
                        }
                    };
                    self.report_owned(kernel, &site, &event, session, heard);
                    waiter.reply.send(answer);
                }
                }
            }
            ReplyTo::StorePass(call) => match (kernel, self.program.upgrade()) {
                (Some(kernel), _) => kernel.program_turn().finish_driver_pass(&call, result),
                (None, Some(program)) => program.program_turn().finish_driver_pass(&call, result),
                (None, None) => {
                    if let Err(error) = result {
                        call.end(super::call::Down::Crashed(error.to_string()));
                    }
                }
            },
            ReplyTo::Viewer { reply, .. } => reply.send(result),
            ReplyTo::Called(called) => called.finish(result),
            #[cfg(not(target_arch = "wasm32"))]
            ReplyTo::Completion(end) => {
                if let (Some(on), Ok(outcomes)) = (self.program.upgrade().as_deref().or(kernel), &result) {
                    on.publish_owned(&end.site, &end.route.event, &end.route.payload, outcomes, end.client_id.as_deref());
                }
                if let Some(runner) = self.runner.upgrade() {
                    runner.report(&end.site, &end.route.event, &end.route.payload, end.client_id.as_deref(), result);
                }
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(reply) = self.reply.take() else { return };
        let (why, down) = if std::thread::panicking() {
            ("a turn of the cascade panicked; the rest of it was dropped", super::call::Down::Crashed("a turn of the cascade panicked; the rest of it was dropped".to_string()))
        } else {
            let why = "the rest of the cascade was dropped before it ran: its owner's mailbox, its session or its kernel ended";
            (why, super::call::Down::Ended(why.to_string()))
        };
        tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, what = %reply.what(), why, "a yielded cascade ended unrun");
        self.report(None, reply, Err(DispatchError::Down(down)));
    }
}

impl RuntimeKernel {
    fn held(&self, runner: &Arc<dyn OwnerRunner>, reply: ReplyTo, scope: HeldScope, token: Option<u64>) -> Held {
        let program = self.owners.program();
        Held { reply: Some(reply), scope, runner: Arc::downgrade(runner), program, token, locale: None }
    }

    /// A message's cascade (a delivery, a tick, a due tick), first at `(trait, row, event)`, driven as the program's own
    /// work: its keyed asks are booked as a completion's are, and the runner reports what it did.
    pub(crate) fn drive_owned(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, first: (&str, &str, &str), progress: Progress<DispatchOutcomes>, chain: Option<super::mount_barrier::LineageTicket>, sender: Option<Arc<str>>, fired: Option<MailedTick>) {
        self.drive_owned_waited(message, runner, first, progress, OwnedRun::Delivery { chain, sender, fired });
    }

    /// A due tick's program-session firing driven on its turns; `waiter`, when a host's own pass waits on it, hears it.
    pub(crate) fn drive_due_tick(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, first: (&str, &str), progress: Progress<DispatchOutcomes>, waiter: Option<Box<super::owners::DueWaiter>>, asked_by_host: Option<u64>) {
        let event = orbital_core_base::bus_event::tick_event_key(first.1);
        self.drive_owned_waited(message, runner, (first.0, "", &event), progress, OwnedRun::DueTick { waiter, asked_by_host });
    }

    fn drive_owned_waited(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, first: (&str, &str, &str), progress: Progress<DispatchOutcomes>, run: OwnedRun) {
        let (waiter, asked_by_host, due_tick, monitored, chain, sender) = match run {
            OwnedRun::Delivery { chain, sender, fired: None } => (None, None, None, true, chain, sender),
            OwnedRun::Delivery { chain, sender, fired: Some(tick) } => (None, None, Some(tick.session), tick.failure_is_a_crash, chain, sender),
            OwnedRun::DueTick { waiter, asked_by_host } => (waiter, asked_by_host, Some(None), false, None, None),
        };
        let (trait_name, row, event) = first;
        let site = CallSite {
            orbital: None,
            trait_name: trait_name.to_string(),
            follow_on: true,
            entity_id: if row.is_empty() { crate::process_result::RUNTIME_SINGLETON.to_string() } else { row.to_string() },
            emit: crate::resumable::CallRoutes::default(),
        };
        let held = self.held(runner, ReplyTo::Owned { site, event: event.to_string(), sender, waiter, due_tick, monitored, _ticket: chain }, HeldScope::Runner(runner.scope(AskScopeOf::Program)), asked_by_host);
        self.drive_held(message, runner, progress, held);
    }

    /// A store driver's pass driven on its frame's turns; it ends there, or goes on as the frame's next turn.
    pub(crate) fn drive_store_pass(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, progress: Progress<DispatchOutcomes>, call: super::store_park::StoreCall) {
        let held = self.held(runner, ReplyTo::StorePass(call), HeldScope::Runner(runner.scope(AskScopeOf::Program)), None);
        self.drive_held(message, runner, progress, held);
    }

    /// A unit another owner called this kernel for, driven on this kernel's turns in the scope its caller's host opened;
    /// `called` is answered when its run ends (P-058 L2). `token` names the call when the host answers its asks through
    /// its caller's flight.
    pub(crate) fn drive_called(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, progress: Progress<DispatchOutcomes>, caller: Option<&HostHandle>, called: CalledAnswer, token: Option<u64>) {
        let held = self.held(runner, ReplyTo::Called(called), HeldScope::Runner(runner.scope(AskScopeOf::Caller(caller))), token);
        self.drive_held(message, runner, progress, held);
    }

    /// A host's answer's route run as its owner's message (P-058 L3), its asks answered in `scope`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn drive_route(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, scope: Box<dyn AskScope>, end: RouteReply) {
        let started = message.carrying(self.turn(Arc::clone(&end.context))).start_route(&end.site, &end.route);
        let held = self.held(runner, ReplyTo::Completion(Box::new(end)), HeldScope::Runner(scope), None);
        match started {
            Err(error) => self.end_held(message, runner, held, Err(error)),
            Ok(progress) => self.drive_held(message, runner, progress, held),
        }
    }

    /// A viewer's dispatch sent to its session's owner (P5-3), started and driven as the host's request thread drove it:
    /// in the viewer's thread state on the program's kernel, in a scope for the viewer's tab and route mount, one bounded
    /// turn at a time.
    pub(crate) fn run_viewer_message(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, dispatch: ViewerDispatch, thread: ViewerThread, reply: ViewerReplyTo) {
        let program = self.owners.program().upgrade();
        let on = program.as_deref().unwrap_or(self);
        let entered = message.carrying(on.viewer_turn(&thread));
        let ViewerDispatch { client_id, lineage, start, _ticket, _opening, asked_by_host, locale, scope, .. } = dispatch;
        let _chain = entered.in_lineage(lineage.clone());
        let scope = match scope {
            Some(shared) => HeldScope::Entry(shared),
            None => HeldScope::Runner(runner.scope(AskScopeOf::Viewer { client_id: client_id.as_deref(), lineage, session: thread.context.session_held().cloned() })),
        };
        let _serving = entered.serving(scope.handle());
        let mut held = self.held(runner, ReplyTo::Viewer { reply, thread, _ticket, _opening }, scope, asked_by_host);
        let locale = locale.or_else(|| entered.thread_context().locale().cloned());
        held.locale = locale.clone();
        let _locale = match locale.as_deref().map(|locale| entered.enter_locale(Some(locale))).transpose() {
            Ok(guard) => guard,
            Err(error) => return self.end_held(message, runner, held, Err(DispatchError::Kernel(error))),
        };
        let started = {
            let _now = self.io.kernel_answers().then(|| self.answer_kernel_now_in(entered.scratch()));
            start.run(&entered)
        };
        match started {
            Err(error) => self.end_held(message, runner, held, Err(error)),
            Ok(progress) => self.drive_held(message, runner, progress, held),
        }
    }

    /// The next turn of a cascade a turn yielded or parked: resumed where it stopped, in its own scope and thread state.
    pub(crate) fn continue_held(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, turn: YieldedTurn) {
        let YieldedTurn { continuation, held, asked, .. } = turn;
        let Some(held) = held else {
            tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, "a yielded cascade that held nothing was dropped");
            return;
        };
        let program = held.program.upgrade();
        let on = program.as_deref().unwrap_or(self);
        let viewer = held.viewer_thread().map(|thread| message.carrying(on.viewer_turn(&thread)));
        let _locale = match viewer.as_ref().zip(held.locale.as_deref()).map(|(viewer, locale)| viewer.enter_locale(Some(locale))).transpose() {
            Ok(guard) => guard,
            Err(error) => return self.end_held(message, runner, held, Err(DispatchError::Kernel(error))),
        };
        #[cfg(not(target_arch = "wasm32"))]
        let mut held = held;
        #[cfg(not(target_arch = "wasm32"))]
        let requester = match &held.reply {
            Some(ReplyTo::Completion(end)) => Some(message.carrying(self.turn(Arc::clone(&end.context)))),
            _ => None,
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let (Some(ReplyTo::Completion(end)), Some(requester)) = (held.reply.as_mut(), requester.as_ref()) {
                requester.route_resumed(&end.site, &mut end.route);
            }
        }
        let _now = self.io.kernel_answers().then(|| self.answer_kernel_now_in(Arc::clone(continuation.run.run_scratch())));
        let replies = match asked.map(|asked| asked.replies) {
            None => Vec::new(),
            Some(Ok(replies)) => replies,
            Some(Err(why)) => return self.end_held(message, runner, held, Err(DispatchError::Down(super::call::Down::Crashed(why)))),
        };
        match self.resume_as(message, continuation, replies) {
            Err(error) => self.end_held(message, runner, held, Err(error)),
            Ok(progress) => self.drive_held(message, runner, progress, held),
        }
    }

    /// Drive `progress` for the rest of this scheduler turn (P5-1b): ended, its reply hears; yielded at a unit boundary or
    /// parked on a call, the rest goes to the front of its owner's or its frame's mailbox with what it holds.
    pub(crate) fn drive_held(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, progress: Progress<DispatchOutcomes>, held: Held) {
        let _now = match &progress {
            Progress::Await { continuation, .. } if self.io.kernel_answers() => Some(self.answer_kernel_now_in(Arc::clone(continuation.run.run_scratch()))),
            _ => None,
        };
        let flight = held.token.and_then(|token| held.program.upgrade().and_then(|program| program.host_runner()).map(|here| (token, here)));
        let (continuation, parked) = match crate::resumable::drive_turn_asking(self, message, progress) {
            Asking::Turn(Turn::Ended(result)) => return self.end_held(message, runner, held, result),
            Asking::Turn(Turn::Yielded(continuation)) => (continuation, false),
            Asking::Turn(Turn::Parked(continuation)) => (continuation, true),
            Asking::Asked(continuation, requests) => {
                if self.answered_here(&held, flight.is_some(), &requests) {
                    return self.answer_without_io(message, runner, held, continuation, &requests);
                }
                let Some((token, here)) = flight else { return self.park_held_on_host_asks(message, held, continuation, requests) };
                let (holds, frame) = (continuation.holds_process(), held.frame());
                return here.park_asked(self, message, YieldedTurn::of(message, continuation, held), frame, crate::kernel::here_runner::HostAsk { token, holds, requests });
            }
        };
        self.yield_held(message, held, continuation, parked);
    }

    /// Whether no host is asked for `requests`: rows this kernel holds are its own to answer, whoever posted the turn; an
    /// ask that never waits is answered here when no host hears the turn (EXEC-CONC-3).
    fn answered_here(&self, held: &Held, flighted: bool, requests: &[PendingRequest]) -> bool {
        let rows_here = self.io.kernel_answers();
        let unheard = || !flighted && Self::unposted_hearer(held).is_none();
        requests.iter().all(|pending| (rows_here && pending.request.is_row_ask()) || (pending.request.answers_without_io() && unheard()))
    }

    /// The host that hears the asks of a turn nobody posted.
    fn unposted_hearer(held: &Held) -> Option<Arc<HereRunner>> {
        held.program.upgrade().and_then(|program| program.host_runner()).filter(|here| here.hears_unposted())
    }

    /// A turn stopped on host asks. A host that hears unposted turns takes every one, as it does a posted turn's; else the
    /// turn parks while they are answered off it (EXEC-CONC-3).
    fn park_held_on_host_asks(&self, message: &crate::kernel::Turn<'_>, held: Held, continuation: DispatchContinuation, requests: Vec<PendingRequest>) {
        let hearer = Self::unposted_hearer(&held);
        #[cfg(not(target_arch = "wasm32"))]
        let mut held = held;
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(ReplyTo::Completion(end)) = held.reply.as_mut() {
                message.carrying(self.turn(Arc::clone(&end.context))).route_parked(&end.site, &mut end.route);
            }
        }
        if let Some(here) = hearer {
            let (holds, frame) = (continuation.holds_process(), held.frame());
            return here.park_unposted(self, message, YieldedTurn::of(message, continuation, held), frame, holds, requests);
        }
        let frame = held.frame();
        let turn = YieldedTurn::of(message, continuation, held);
        self.park_on_host_asks(message, turn, frame, requests);
    }

    /// Answer `requests`, none of which waits on I/O, on this thread and drive the cascade on. A row the kernel holds is
    /// the kernel's answer, never the turn's host's.
    fn answer_without_io(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, held: Held, continuation: DispatchContinuation, requests: &[PendingRequest]) {
        let replies = super::scheduler::off_budget(|| {
            let scope = &held.scope;
            let rows_here = self.io.kernel_answers();
            let _unwound = message.answer_unwound(continuation.dispatch_id());
            let answering = Answering::of(AskId::mint(), continuation.dispatch_id(), message.own_mailbox().map(|mailbox| mailbox.pool), false);
            requests.iter().map(|p| IoReply { id: p.id, answer: if rows_here && p.request.is_row_ask() { KernelAnswers.answer(self, &answering, &p.request) } else { scope.answer(self, &answering, &p.request) } }).collect()
        });
        match self.resume_as(message, continuation, replies) {
            Err(error) => self.end_held(message, runner, held, Err(error)),
            Ok(progress) => self.drive_held(message, runner, progress, held),
        }
    }

    /// The parks of the units `continuation` waits on are told to the token `held`'s own asks are posted under, or to the
    /// host's hook when nobody posted `held`.
    fn link_callees(held: &Held, continuation: &DispatchContinuation) {
        let caller = held.token;
        let Some(here) = held.program.upgrade().and_then(|program| program.host_runner()) else { return };
        let children = RuntimeKernel::child_waits(continuation);
        let of_children = children.iter().filter_map(|wait| match wait {
            ChildWait::Owner(slot) => Some(slot),
            ChildWait::Store(_) => None,
        });
        for slot in continuation.parked_on_owner_call().into_iter().chain(of_children) {
            let Some(callee) = slot.token() else { continue };
            here.link(callee, caller);
            let runner = Arc::downgrade(&here);
            slot.when_ready(Box::new(move || {
                if let Some(runner) = runner.upgrade() {
                    runner.unlink(callee);
                }
            }));
        }
    }

    fn yield_held(&self, message: &crate::kernel::Turn<'_>, held: Held, continuation: DispatchContinuation, parked: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        let mut held = held;
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(ReplyTo::Completion(end)) = held.reply.as_mut() {
                message.carrying(self.turn(Arc::clone(&end.context))).route_parked(&end.site, &mut end.route);
            }
        }
        let frame = held.frame();
        if parked {
            Self::link_callees(&held, &continuation);
        }
        let turn = YieldedTurn::of(message, continuation, held);
        match (parked, frame) {
            (true, Some(frame)) => self.park_store_call_turn(message, &frame, turn),
            (true, None) => self.park_turn(message, turn),
            (false, Some(frame)) => self.continue_store_call_turn(message, &frame, turn),
            (false, None) => self.continue_owner_turn(message, turn),
        }
    }

    /// The cascade `held` drives ended with `result`. A host's answer's route decides its next step (P-058 L3): its failure
    /// route starts and is driven on, or the route has ended and is reported; any other cascade's reply hears now.
    pub(crate) fn end_held(&self, message: &crate::kernel::Turn<'_>, runner: &Arc<dyn OwnerRunner>, mut held: Held, result: Result<DispatchOutcomes, DispatchError>) {
        match held.reply.take() {
            #[cfg(not(target_arch = "wasm32"))]
            Some(ReplyTo::Completion(mut end)) => match message.carrying(self.turn(Arc::clone(&end.context))).finish_route(&end.site, &end.key, &mut end.route, result) {
                RouteEnd::Done(result) => {
                    if let Ok(outcomes) = &result {
                        self.publish_owned(&end.site, &end.route.event, &end.route.payload, outcomes, end.client_id.as_deref());
                    }
                    runner.report(&end.site, &end.route.event, &end.route.payload, end.client_id.as_deref(), result);
                    drop(held);
                    drop(end);
                }
                RouteEnd::Again => {
                    let started = message.carrying(self.turn(Arc::clone(&end.context))).start_route(&end.site, &end.route);
                    held.reply = Some(ReplyTo::Completion(end));
                    match started {
                        Err(error) => self.end_held(message, runner, held, Err(error)),
                        Ok(progress) => self.drive_held(message, runner, progress, held),
                    }
                }
            },
            // A viewer's dispatch's scope ends before its caller hears the result, as it does when the caller drives it.
            Some(ReplyTo::Viewer { reply, thread, _ticket, _opening }) => {
                drop(held);
                // Over before its caller hears it: what the caller sends next is not behind it any more.
                drop(_opening);
                reply.send(result);
                drop((thread, _ticket));
            }
            Some(reply) => held.report(Some(self), reply, result),
            None => {
                if let Err(error) = result {
                    tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, process = ?message.running_process(), ?error, "a turn nobody waits on failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::owners::{DueWaiter, OwnerCompletion};
    use crate::kernel::KernelError;
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use orbital_core_base::sync::Mutex;

    #[derive(Default)]
    struct Hears {
        reported: Mutex<Vec<String>>,
    }

    struct NoAsks;

    impl AskScope for NoAsks {
        fn answer(&self, _: &RuntimeKernel, _: &Answering, request: &IoRequest) -> IoAnswer {
            panic!("no ask is made: {request:?}")
        }
        fn start_later(&self, _: &RuntimeKernel, _: &Answering, request: &IoRequest, _: LaterDone) {
            panic!("no ask is made: {request:?}")
        }
    }

    impl OwnerRunner for Hears {
        fn scope(&self, _: AskScopeOf<'_>) -> Box<dyn AskScope> {
            Box::new(NoAsks)
        }
        fn report(&self, _: &CallSite, _: &str, _: &Value, _: Option<&str>, result: Result<DispatchOutcomes, DispatchError>) {
            if let Err(error) = result {
                self.reported.lock().push(error.to_string());
            }
        }
        fn run_completion(&self, _: &RuntimeKernel, _: &crate::kernel::Turn<'_>, completion: OwnerCompletion, _: bool) {
            panic!("no completion was asked for, got one for {}", completion.key)
        }
        fn completion_waits(&self, _: &str, _: &dyn Fn(&str) -> bool) -> bool {
            false
        }
    }

    fn outbox_heard(result: Result<DispatchOutcomes, DispatchError>) -> usize {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::support::config());
        let heard: Arc<Mutex<usize>> = Arc::default();
        let seen = Arc::clone(&heard);
        kernel.set_due_sink(Some(Arc::new(move |_: &DispatchOutcomes| *seen.lock() += 1)));
        let runner: Arc<dyn OwnerRunner> = Arc::new(Hears::default());
        let site = CallSite { orbital: None, trait_name: "Painter".to_string(), follow_on: true, entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(), emit: Default::default() };
        let mut held = kernel.held(&runner, ReplyTo::Owned { site, event: "PING".to_string(), sender: None, waiter: None, due_tick: None, monitored: false, _ticket: None }, HeldScope::Runner(Box::new(NoAsks)), None);
        let reply = held.reply.take().expect("the held reply");
        held.report(Some(&*kernel), reply, result);
        let count = *heard.lock();
        count
    }

    #[test]
    fn a_guests_mailed_message_nobody_waits_on_reaches_its_outbox() {
        assert_eq!(outbox_heard(Ok(Vec::new())), 1);
    }

    #[test]
    fn control_a_failed_mailed_message_puts_nothing_in_the_outbox() {
        assert_eq!(outbox_heard(Err(DispatchError::Kernel(KernelError::Internal("refused".to_string())))), 0);
    }

    #[test]
    fn a_failed_asked_tick_gives_its_asker_the_original_error_kind() {
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::support::config());
        let hears = Arc::new(Hears::default());
        let runner: Arc<dyn OwnerRunner> = Arc::clone(&hears) as Arc<dyn OwnerRunner>;
        let (reply, waiting) = kernel.owner_pool().viewer_dispatches_reply_to();
        let site = CallSite { orbital: None, trait_name: "Clock".to_string(), follow_on: true, entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(), emit: Default::default() };
        let waiter = Box::new(DueWaiter { reply, _ticket: None, for_ask: None, report: true, origin: crate::kernel::process::Origin::root(), op: None });
        let mut held = kernel.held(&runner, ReplyTo::Owned { site, event: "tick".to_string(), sender: None, waiter: Some(waiter), due_tick: Some(None), monitored: false, _ticket: None }, HeldScope::Runner(Box::new(NoAsks)), None);
        let failed = DispatchError::Kernel(KernelError::ProcessBusy { process: "Clock".to_string() });
        let text = failed.to_string();
        let reply = held.reply.take().expect("the held reply");
        held.report(Some(&*kernel), reply, Err(failed));
        let answer = waiting.wait();
        assert!(matches!(answer, Err(DispatchError::Kernel(KernelError::ProcessBusy { .. }))), "the asker lost the error's kind: {answer:?}");
        assert_eq!(*hears.reported.lock(), vec![format!("Internal error: {text}")], "control: the runner still hears the failure");
    }
}
