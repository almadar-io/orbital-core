//! A viewer's dispatch as a message to its session's owner (P-058 P5-3, owner 2026-11-30 night, R1): a dispatch a host
//! begins for a viewer off the scheduler threads is sent to the mailbox of the session kernel that viewer's dispatches
//! run on, and a scheduler thread runs it there, in the viewer's session and asker and in the host's own per-thread
//! state, re-entered around every turn; the thread that began it waits for its result. A dispatch begun on a scheduler
//! thread, on a kernel no host serves owners for, or nested inside another dispatch's turn runs where it is.

use super::call::{CallSlot, Callee, Down, OpenCalls};
use super::RuntimeKernel;
use crate::resumable::{DispatchError, DispatchOutcomes, Progress};
use std::sync::Arc;

pub(crate) use super::viewer_scope::RunContext;

/// What a posted dispatch is, as its message records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchName {
    Event { trait_name: String, event: String },
    Tick { trait_name: String, tick: String },
    Each { event: String },
    /// A route mount's announce of its `$MOUNT`.
    Announce { route: String },
    /// A route mount's seeds.
    Mount { route: String },
    /// The seeds of a mount that names no route.
    Seeds,
    Kernel(KernelEntry),
}

/// A message of the kernel's own that names no trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelEntry {
    Fold,
    Rerender,
    BackgroundTickRead,
    ClockSubmit,
    ProcSubmit,
    KernelSubmit,
}

impl KernelEntry {
    pub fn as_str(self) -> &'static str {
        match self {
            KernelEntry::Fold => "fold",
            KernelEntry::Rerender => "rerender",
            KernelEntry::BackgroundTickRead => "background-tick-read",
            KernelEntry::ClockSubmit => "clock-submit",
            KernelEntry::ProcSubmit => "proc-submit",
            KernelEntry::KernelSubmit => "kernel-submit",
        }
    }
}

/// The work of a [`DispatchStart`] as a wrapper runs it: everything it reads is its own, so any thread may run it.
pub type StartFn = Box<dyn for<'k> FnOnce(&super::Turn<'k>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send>;

/// A [`DispatchName`] borrowed from the start that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchNameRef<'a> {
    Event { trait_name: &'a str, event: &'a str },
    Tick { trait_name: &'a str, tick: &'a str },
    Each { event: &'a str },
    Announce { route: &'a str },
    Mount { route: &'a str },
    Seeds,
    Kernel(KernelEntry),
}

impl DispatchNameRef<'_> {
    /// Whether the dispatch opens a page: its announcement, its route's mount or its seeds.
    pub(super) fn opens_a_page(self) -> bool {
        matches!(self, DispatchNameRef::Announce { .. } | DispatchNameRef::Mount { .. } | DispatchNameRef::Seeds)
    }

    /// Whether the dispatch saves rows, itself or by what it leads to, as the program declares it.
    pub(super) fn saves(self, declared: &orbital_core_base::client_origin::Saves) -> bool {
        match self {
            DispatchNameRef::Event { trait_name, event } => declared.step(trait_name, event),
            DispatchNameRef::Tick { trait_name, tick } => declared.tick(trait_name, tick),
            DispatchNameRef::Each { event } => declared.any_step(event),
            DispatchNameRef::Announce { .. } | DispatchNameRef::Mount { .. } | DispatchNameRef::Seeds | DispatchNameRef::Kernel(_) => false,
        }
    }
}

impl DispatchName {
    fn borrowed(&self) -> DispatchNameRef<'_> {
        match self {
            DispatchName::Event { trait_name, event } => DispatchNameRef::Event { trait_name, event },
            DispatchName::Tick { trait_name, tick } => DispatchNameRef::Tick { trait_name, tick },
            DispatchName::Each { event } => DispatchNameRef::Each { event },
            DispatchName::Announce { route } => DispatchNameRef::Announce { route },
            DispatchName::Mount { route } => DispatchNameRef::Mount { route },
            DispatchName::Seeds => DispatchNameRef::Seeds,
            DispatchName::Kernel(entry) => DispatchNameRef::Kernel(*entry),
        }
    }
}

/// An event's or tick's work, handed the two names its start is named by.
type NamesFn = Box<dyn for<'k> FnOnce(&super::Turn<'k>, String, String) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send>;

/// A start's work beside exactly what it takes back.
enum Work {
    Event { trait_name: String, event: String, run: NamesFn },
    Tick { trait_name: String, tick: String, run: NamesFn },
    Named { name: DispatchName, run: StartFn },
}

/// What starts a dispatch, and its name: none is made without one.
pub struct DispatchStart {
    work: Work,
}

impl DispatchStart {
    pub fn new(name: DispatchName, run: impl for<'k> FnOnce(&super::Turn<'k>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static) -> Self {
        DispatchStart { work: Work::Named { name, run: Box::new(run) } }
    }

    /// A [`DispatchName::Event`] start whose work takes the trait and event back instead of holding copies of them.
    pub(crate) fn event(trait_name: String, event: String, run: impl for<'k> FnOnce(&super::Turn<'k>, String, String) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static) -> Self {
        DispatchStart { work: Work::Event { trait_name, event, run: Box::new(run) } }
    }

    /// A [`DispatchName::Tick`] start whose work takes the trait and tick back instead of holding copies of them.
    pub(crate) fn tick(trait_name: String, tick: String, run: impl for<'k> FnOnce(&super::Turn<'k>, String, String) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static) -> Self {
        DispatchStart { work: Work::Tick { trait_name, tick, run: Box::new(run) } }
    }

    pub fn name(&self) -> DispatchNameRef<'_> {
        match &self.work {
            Work::Event { trait_name, event, .. } => DispatchNameRef::Event { trait_name, event },
            Work::Tick { trait_name, tick, .. } => DispatchNameRef::Tick { trait_name, tick },
            Work::Named { name, .. } => name.borrowed(),
        }
    }

    pub fn run(self, turn: &super::Turn<'_>) -> Result<Progress<DispatchOutcomes>, DispatchError> {
        match self.work {
            Work::Event { trait_name, event, run } => run(turn, trait_name, event),
            Work::Tick { trait_name, tick, run } => run(turn, trait_name, tick),
            Work::Named { run, .. } => run(turn),
        }
    }

    /// The same work under the same name, run inside `wrap`.
    pub fn around(self, wrap: impl for<'k> FnOnce(&super::Turn<'k>, StartFn) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static) -> Self {
        let work = match self.work {
            Work::Event { trait_name, event, run } => Work::Event {
                trait_name,
                event,
                run: Box::new(move |turn: &super::Turn<'_>, trait_name, event| wrap(turn, Box::new(move |turn: &super::Turn<'_>| run(turn, trait_name, event)))),
            },
            Work::Tick { trait_name, tick, run } => Work::Tick {
                trait_name,
                tick,
                run: Box::new(move |turn: &super::Turn<'_>, trait_name, tick| wrap(turn, Box::new(move |turn: &super::Turn<'_>| run(turn, trait_name, tick)))),
            },
            Work::Named { name, run } => Work::Named { name, run: Box::new(move |turn: &super::Turn<'_>| wrap(turn, run)) },
        };
        DispatchStart { work }
    }
}

/// `start` as a run its host wants measured (EXEC-COST-1): every step and authored effect of the run it begins is metered.
pub fn measured_start(start: DispatchStart) -> DispatchStart {
    let work = match start.work {
        Work::Event { trait_name, event, run } => Work::Event {
            trait_name,
            event,
            run: Box::new(move |turn: &super::Turn<'_>, trait_name, event| {
                turn.measure();
                run(turn, trait_name, event)
            }),
        },
        Work::Tick { trait_name, tick, run } => Work::Tick {
            trait_name,
            tick,
            run: Box::new(move |turn: &super::Turn<'_>, trait_name, tick| {
                turn.measure();
                run(turn, trait_name, tick)
            }),
        },
        Work::Named { name, run } => Work::Named {
            name,
            run: Box::new(move |turn: &super::Turn<'_>| {
                turn.measure();
                run(turn)
            }),
        },
    };
    DispatchStart { work }
}

/// The start of `event` delivered to `trait_name` (on `row`), as the viewer `viewer` when one is named: what a host posts
/// through [`super::Turn::post_dispatch`] to run a step, never running it itself (G-ORBITAL-CORE-379).
pub fn event_start(
    trait_name: String,
    row: Option<String>,
    event: String,
    payload: orbital_core_base::value::Value,
    delivery: Option<crate::effects::response::DeliveryRecord>,
    log: Option<crate::effects::response::DispatchLog>,
    viewer: Option<super::HostViewer>,
) -> DispatchStart {
    DispatchStart::event(trait_name, event, move |turn, trait_name, event| {
        let _as_viewer = viewer.as_ref().map(|viewer| turn.enter_host_viewer(viewer));
        turn.start_dispatch(&trait_name, row.as_deref(), &event, payload, delivery.as_ref(), log.as_ref())
    })
}

/// The start of `event` delivered to each of `traits` (on `row`) as one dispatch: what a host posts for a mount's
/// lifecycle or a broadcast to the traits a page places (G-ORBITAL-CORE-379).
pub fn each_event_start(traits: Vec<String>, row: Option<String>, event: String, payload: orbital_core_base::value::Value) -> DispatchStart {
    let name = DispatchName::Each { event: event.clone() };
    DispatchStart::new(name, move |turn| turn.start_dispatch_each(&traits, row.as_deref(), &event, payload, None, None))
}

/// The start of one isolated step of `trait_name` on `row` (`kernel/step`, EXEC-METAL-7): `event` with `payload`, or the
/// tick `tick`, with `frame` set up first when given. What a guest's host posts for a step (G-ORBITAL-CORE-379).
pub fn isolated_step_start(
    trait_name: String,
    row: Option<String>,
    event: String,
    payload: orbital_core_base::value::Value,
    tick: Option<String>,
    frame: Option<super::guest_hosting::IsolatedFrame>,
) -> DispatchStart {
    match tick {
        Some(tick) => {
            let name = DispatchName::Tick { trait_name: trait_name.clone(), tick: tick.clone() };
            DispatchStart::new(name, move |turn| turn.start_isolated_step(&trait_name, row.as_deref(), &event, payload, Some(&tick), frame))
        }
        None => DispatchStart::event(trait_name, event, move |turn, trait_name, event| turn.start_isolated_step(&trait_name, row.as_deref(), &event, payload, None, frame)),
    }
}

/// A dispatch a host begins for a viewer, as a message carries it.
pub struct ViewerDispatch {
    pub(crate) client_id: Option<String>,
    pub(crate) lineage: Option<Arc<super::mount_barrier::MountLineage>>,
    pub(crate) start: DispatchStart,
    /// The keyed row `(trait, row)` the dispatch is addressed to, when it names one.
    pub(crate) target: Option<(String, String)>,
    /// The host's thread that sent it while answering a parked turn's ask (P-058 W19b, EXEC-CONC-1): the asking process
    /// admits it beside that turn, as it admits a call, while this thread answers its ask.
    pub(crate) for_ask: Option<super::process_drive::AskId>,
    /// The works this dispatch is part of: whoever waits on one of them waits on it (EXEC-CONC-14).
    pub(crate) origin: super::process::Origin,
    /// Whether its sender waits for the reply: no turn on its way adds works to a send nobody waits on.
    sender: super::process::Sender,
    /// The token a host-answered kernel's host answers this dispatch's asks under: its turn parks on host asks with it
    /// ([`super::here_runner::HereRunner::park_asked`]) instead of answering them in a scope.
    pub(crate) asked_by_host: Option<u64>,
    /// The scope its asks are answered in instead of its runner's.
    pub(crate) scope: Option<Arc<dyn super::process_drive::AskScope>>,
    /// The viewer's locale the request carried: the message's turn enters it where it enters the viewer thread.
    pub(crate) locale: Option<String>,
    /// A program's own keyed send: the asking call's ticket stays open until this dispatch has run.
    pub(crate) completes_ask: bool,
    /// Set while its asker's mailbox holds it back; declared before the ticket, so it is uncounted first.
    pub(crate) held_back: Option<super::mount_barrier::HeldBack>,
    /// Held from the send until the run ends, so the lineage counts a queued dispatch as work still to come.
    pub(crate) _ticket: Option<super::mount_barrier::LineageTicket>,
    /// What keeps the session's later events behind this one, held as the ticket is.
    pub(super) _keeps: Option<super::owners::KeepsOrder>,
}

impl ViewerDispatch {
    /// `start`, for the tab `client_id` in the route mount `lineage` (EXEC-SEED-7).
    pub fn new(client_id: Option<String>, lineage: Option<Arc<super::mount_barrier::MountLineage>>, start: DispatchStart) -> Self {
        let _ticket = lineage.as_ref().map(|l| l.ticket());
        ViewerDispatch { client_id, lineage, start, target: None, for_ask: None, origin: super::process::Origin::root(), sender: super::process::Sender::Waits, asked_by_host: None, scope: None, locale: None, completes_ask: false, held_back: None, _ticket, _keeps: None }
    }

    /// This dispatch sent by `sender`, a step that is part of `works`.
    pub(crate) fn sent_by(mut self, sender: super::process::Sender, works: &super::process::Origin) -> Self {
        self.origin = match sender {
            super::process::Sender::Waits => works.clone(),
            super::process::Sender::DoesNotWait => works.for_unwaited_send(),
        };
        self.sender = sender;
        self
    }

    /// Add the works of a turn on this dispatch's way, when its sender waits.
    pub(crate) fn join_waited(&mut self, works: &super::process::Origin) {
        if self.sender == super::process::Sender::Waits {
            self.origin.join(works);
        }
    }

    /// This dispatch with its host asks answered under `token` (a host-answered kernel's embedded server).
    pub fn asked_by_host(mut self, token: u64) -> Self {
        self.asked_by_host = Some(token);
        self
    }

    /// This dispatch with its asks answered in `scope`, for as long as it lives.
    pub(crate) fn answered_by(mut self, scope: Arc<dyn super::process_drive::AskScope>) -> Self {
        self.scope = Some(scope);
        self
    }

    /// This dispatch as one the viewer asked in `locale`.
    pub fn in_locale(mut self, locale: Option<&str>) -> Self {
        self.locale = locale.map(str::to_string);
        self
    }

    /// This dispatch addressed to `trait_name`'s keyed `row` (P-058 L8b): a host's thread sends it to that row's owner.
    pub fn addressed_to(mut self, trait_name: &str, row: &str) -> Self {
        self.target = Some((trait_name.to_string(), row.to_string()));
        self
    }
}

/// Who a viewer's dispatch runs as on whichever thread runs its turn: the context the thread that began it stepped in
/// (its session, asker, detachment and who it stepped as).
#[derive(Clone)]
pub struct ViewerThread {
    pub(crate) context: Arc<RunContext>,
}

impl ViewerThread {
    /// What `turn` steps in now, as a turn of a dispatch it began enters it.
    pub(crate) fn of_turn(turn: &super::Turn<'_>) -> Self {
        let context = turn.thread_context().viewer_entry(turn.thread_detached());
        let locale = turn.stamp_locale().or_else(|| context.locale().cloned());
        let context = context.in_locale(locale);
        ViewerThread { context: Arc::new(context) }
    }
}

type Reply = Result<DispatchOutcomes, DispatchError>;

/// Takes the wake to run once a result lands.
pub(crate) type Landing = Box<dyn FnOnce(Box<dyn FnOnce() + Send>)>;

/// What a host does with a posted dispatch's answer: the turn that brings it and the answer, or, for a continuation
/// dropped unrun, only why, with no turn to read state on.
pub type AnswerThen = Box<dyn for<'a, 'k> FnOnce(Result<(&'a super::Turn<'k>, Reply), Down>) + Send>;

/// A landed answer and what is left to do with it: run once by its message, or answered ended when dropped unrun.
pub(crate) struct AnswerContinuation {
    rest: Option<(AnswerThen, Reply)>,
    /// The ask of the dispatch it finishes, when that was sent by the thread answering one: admitted as it was.
    pub(crate) for_ask: Option<super::process_drive::AskId>,
    /// The works of the dispatch it finishes.
    pub(crate) origin: super::process::Origin,
}

impl AnswerContinuation {
    pub(crate) fn run(mut self, turn: &super::Turn<'_>) {
        if let Some((then, reply)) = self.rest.take() {
            then(Ok((turn, reply)));
        }
    }
}

impl Drop for AnswerContinuation {
    fn drop(&mut self) {
        if let Some((then, _)) = self.rest.take() {
            let why = "the dispatch's answer was dropped before its continuation ran: its owner's mailbox or its kernel ended";
            then(Err(Down::Ended(why.to_string())));
        }
    }
}

/// A result and when it was sent, by the kernel's monotonic clock.
type Sent = (u64, Reply);

/// The legs of viewers' dispatches sent to their owners, as running totals (P-058 park cost).
#[derive(Default)]
pub(crate) struct ViewerTimes {
    /// From the message being sent to its first turn starting.
    pub(crate) queue: super::scheduler::Timing,
    /// Each turn of a viewer's dispatch, its first and its resumes.
    pub(crate) run: super::scheduler::Timing,
    /// From a park to the reply it waits on landing.
    pub(crate) parked: super::scheduler::Timing,
    /// From the result being sent to the waiting thread having it.
    reply: super::scheduler::Timing,
    /// From the message being sent to the waiting thread having the result.
    total: super::scheduler::Timing,
}

impl ViewerTimes {
    pub(crate) fn tables(&self) -> Vec<(&'static str, usize)> {
        let mut rows = Vec::with_capacity(15);
        rows.extend(self.queue.rows(["viewerQueueUs", "viewerQueueCount", "viewerQueueMaxUs"]));
        rows.extend(self.run.rows(["viewerRunUs", "viewerRunCount", "viewerRunMaxUs"]));
        rows.extend(self.parked.rows(["viewerParkedUs", "viewerParkedCount", "viewerParkedMaxUs"]));
        rows.extend(self.reply.rows(["viewerReplyUs", "viewerReplyCount", "viewerReplyMaxUs"]));
        rows.extend(self.total.rows(["viewerTotalUs", "viewerTotalCount", "viewerTotalMaxUs"]));
        rows
    }
}

/// Where a viewer's dispatch's result goes: answered once; dropped unanswered (its mailbox, its kernel or its turn went),
/// it answers that.
pub struct ViewerReplyTo {
    callee: Callee<Sent>,
    _open: OpenDispatch,
    /// When the dispatch was sent to its owner.
    pub(crate) sent_ns: u64,
}

impl ViewerReplyTo {
    /// Whether this end answers `reply`.
    pub(crate) fn answers(&self, reply: &ViewerReply) -> bool {
        Arc::ptr_eq(self.callee.slot(), &reply.slot)
    }

    pub(crate) fn send(self, result: Reply) {
        self.callee.answer(Ok((super::scheduler::clock_ns(), result)));
    }
}

/// The caller's end of a viewer's dispatch sent to its owner.
pub struct ViewerReply {
    slot: Arc<CallSlot<Sent>>,
    sent_ns: u64,
    times: Arc<ViewerTimes>,
    /// Where the dispatch was sent and who it runs as, for a later dispatch of the same work sent there with no thread to
    /// read (a route mount's seeds); `None` for one run where it was posted.
    pub(crate) resend: Option<Resend>,
    /// The calling-thread pool it was sent to, whose queued turns its waiter runs until it lands.
    pub(crate) here: Option<std::sync::Weak<super::owners::OwnerPool>>,
    /// The sent dispatch's `for_ask` ([`ViewerDispatch`]).
    pub(crate) for_ask: Option<super::process_drive::AskId>,
    /// The sent dispatch's works ([`ViewerDispatch`]).
    pub(crate) origin: super::process::Origin,
}

/// The mailbox a viewer's dispatch was sent to and the context it runs in, taken by value when it was sent.
#[derive(Clone)]
pub(crate) struct Resend {
    pub(crate) to: super::process::ProcessId,
    pub(crate) viewer: String,
    pub(crate) thread: ViewerThread,
}

/// A route mount a host posts (EXEC-SEED-7): the route's `$MOUNT` deliveries, then, once the work they started has
/// settled, the page's seeds.
pub struct RouteMount {
    pub route: Option<String>,
    pub crumb: Option<String>,
    pub seeds: Vec<crate::effects::MountSeed>,
    /// The browser-run seeds the browser posted because their step owes this host (EXEC-DIST-2): those run here, every
    /// other browser-run seed is left to the browser (EXEC-ENDPOINT-3a).
    pub owed: std::collections::HashSet<String>,
    pub entity_id: Option<String>,
    pub payload: orbital_core_base::value::Value,
    /// The locale the viewer's request carried: both dispatches of the mount (the announce and the seeds) read it.
    pub locale: Option<String>,
    /// The visitor both dispatches of the mount step as; `None`: whoever the posted session is.
    pub viewer: Option<super::HostViewer>,
}

/// Where a host posts a dispatch it begins (P-058 step 11 W9): the kernel sends it there, or runs it where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostTo {
    /// The viewer's session owner, else the program's mailbox (a keyed row's owner when addressed to one).
    Viewer,
    /// The program's mailbox, or a keyed row's owner when addressed to one.
    Program,
    /// A guest's host posting on the guest's program, judged by the guest's own owners: `calls_back` for a guest that calls
    /// back into its opener.
    Guest { calls_back: bool },
}

impl ViewerReply {
    /// A reply whose result is already in: the dispatch ran where it was posted.
    pub(crate) fn answered(result: Reply) -> Self {
        let slot = Arc::new(CallSlot::new("a dispatch run where it was posted".to_string(), None));
        let now = super::scheduler::clock_ns();
        slot.fill(Ok((now, result)));
        ViewerReply { slot, sent_ns: now, times: Arc::default(), resend: None, here: None, for_ask: None, origin: super::process::Origin::root() }
    }

    /// Run `then` with the result once it lands, on the thread that lands it, at once when it has.
    pub fn when_ready(self, then: impl FnOnce(Reply) + Send + 'static) {
        let slot = Arc::clone(&self.slot);
        slot.when_ready(Box::new(move || {
            let landed = self.slot.take().unwrap_or(Err(Down::NoReply));
            then(self.landed(landed));
        }));
    }

    /// Runs the wake it is given once the result lands, at once when it has, leaving the result here.
    pub(crate) fn landing(&self) -> Landing {
        let slot = Arc::clone(&self.slot);
        Box::new(move |wake| slot.when_ready(wake))
    }

    fn landed(&self, landed: Result<Sent, Down>) -> Reply {
        match landed {
            Ok((replied_ns, result)) => {
                self.times.reply.since(replied_ns);
                self.times.total.since(self.sent_ns);
                result
            }
            Err(down) => {
                tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, why = %down, "a viewer's dispatch ended unrun");
                Err(DispatchError::Down(down))
            }
        }
    }

    /// Once the result lands, post `then` with it to `session`'s process of `on`: it runs as that process's message,
    /// never where the result landed, and hears `Down::Ended` if it is dropped unrun.
    pub fn then_posted(self, on: Arc<RuntimeKernel>, session: Option<String>, then: AnswerThen) {
        let for_ask = self.for_ask.clone();
        let origin = self.origin.clone();
        self.when_ready(move |reply| {
            let answer = AnswerContinuation { rest: Some((then, reply)), for_ask, origin };
            on.post_answer(session.as_deref(), answer);
        });
    }

    /// Whether the dispatch's result has landed.
    pub(crate) fn ready(&self) -> bool {
        self.slot.ready()
    }

    /// Wait for the dispatch's result.
    #[track_caller]
    pub fn wait(self) -> Reply {
        let pool = self.here.as_ref().and_then(std::sync::Weak::upgrade);
        let landed = super::scheduler::host_wait::wait_for_reply(pool.as_ref(), &self.slot).inspect_err(|_| {
            if let Some(pool) = pool.as_ref() {
                pool.withdraw(&self);
            }
        })?;
        self.landed(landed)
    }
}

/// What the poster of a dispatch is told, once: it replied, or a turn it reached parked on host asks under the token
/// named (its own, or a unit it called).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Replied,
    Asking(u64),
}

/// A viewer's dispatch sent and not yet answered.
struct OpenDispatch(Arc<std::sync::atomic::AtomicUsize>, std::sync::Weak<RuntimeKernel>);

impl Drop for OpenDispatch {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(program) = self.1.upgrade() {
            program.ring_host();
        }
    }
}

/// An owner pool's book of viewers' dispatches sent and not answered.
#[derive(Default)]
pub(crate) struct ViewerBook {
    open: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) times: Arc<ViewerTimes>,
    calls: OpenCalls<Sent>,
}

impl ViewerBook {
    /// `program`'s bell rings once the reply is let go.
    pub(crate) fn reply_to(&self, program: &std::sync::Weak<RuntimeKernel>) -> (ViewerReplyTo, ViewerReply) {
        let slot = self.calls.open(CallSlot::new("viewer dispatch".to_string(), None));
        self.open.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let sent_ns = super::scheduler::clock_ns();
        let callee = Callee::new(
            Arc::clone(&slot),
            "the viewer's dispatch was dropped before it ended: its owner's mailbox, its session or its kernel ended",
            "a turn of the viewer's dispatch panicked; the message was dropped",
        );
        (ViewerReplyTo { callee, _open: OpenDispatch(Arc::clone(&self.open), std::sync::Weak::clone(program)), sent_ns }, ViewerReply { slot, sent_ns, times: Arc::clone(&self.times), resend: None, here: None, for_ask: None, origin: super::process::Origin::root() })
    }

    /// End every dispatch sent and not answered with `down`.
    pub(crate) fn end_open(&self, down: &Down) {
        self.calls.end_all(down);
    }

    pub(crate) fn open(&self) -> usize {
        self.open.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// A viewer's dispatch in its session kernel's mailbox.
pub(crate) struct ViewerMessage {
    pub(crate) dispatch: ViewerDispatch,
    pub(crate) thread: ViewerThread,
    /// The session, else the asker, whose dispatches run on the mailbox's kernel.
    pub(crate) viewer: String,
    pub(crate) reply: ViewerReplyTo,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity_source::InMemoryEntityCache;
    use crate::kernel::owners::{OwnerRunner, YieldedTurn};
    use orbital_core_base::effect_types::RuntimeEnvironment;
    use std::sync::Mutex;

    type Heard = Arc<Mutex<Option<(bool, Result<(), Down>)>>>;

    fn kernel() -> Arc<RuntimeKernel> {
        RuntimeKernel::new(RuntimeEnvironment::Server, Arc::new(InMemoryEntityCache::new()), crate::support::config())
    }

    /// Records whether the continuation ran on a mailbox message, and how it was answered.
    fn hearing() -> (Heard, AnswerThen) {
        let heard = Heard::default();
        let into = Arc::clone(&heard);
        let then: AnswerThen = Box::new(move |landed| {
            let heard = match landed {
                Ok((turn, reply)) => {
                    let reply = match reply {
                        Ok(_) => Ok(()),
                        Err(DispatchError::Down(down)) => Err(down),
                        Err(other) => Err(Down::Crashed(other.to_string())),
                    };
                    (turn.own_mailbox().is_some(), reply)
                }
                Err(down) => (false, Err(down)),
            };
            *into.lock().unwrap() = Some(heard);
        });
        (heard, then)
    }

    fn landed() -> ViewerReply {
        ViewerReply::answered(Ok(DispatchOutcomes::default()))
    }

    #[test]
    fn a_landed_dispatch_answer_runs_as_a_message_of_its_owner_never_in_place() {
        let kernel = kernel();
        let (heard, then) = hearing();
        let ran_at_once = Arc::new(Mutex::new(None));
        let (on, seen, at_once) = (Arc::clone(&kernel), Arc::clone(&heard), Arc::clone(&ran_at_once));
        kernel.post_host_run(None, false, Box::new(move |_| {
            landed().then_posted(on, None, then);
            *at_once.lock().unwrap() = Some(seen.lock().unwrap().is_some());
        }));
        kernel.settle_host_work();
        assert_eq!(*ran_at_once.lock().unwrap(), Some(false), "it ran in place");
        assert_eq!(*heard.lock().unwrap(), Some((true, Ok(()))));
    }

    #[test]
    fn an_answer_continuation_waits_for_its_processs_parked_turn() {
        let kernel = kernel();
        let held = kernel.program_turn().hold_parked_owner(None);
        let turn = YieldedTurn { continuation: kernel.program_turn().idle_continuation(), held: None, what: "asking".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: crate::kernel::process::Origin::root() };
        let asking = kernel.park_for_host(&kernel.program_turn(), turn, None, true);
        let (heard, then) = hearing();
        landed().then_posted(Arc::clone(&kernel), None, then);
        assert_eq!(*heard.lock().unwrap(), None, "it ran beside the parked turn");
        drop((held, asking));
        kernel.settle_host_work();
        assert_eq!(*heard.lock().unwrap(), Some((true, Ok(()))), "control: it runs once the turn has ended");
    }

    // EXEC-CONC-3: a reply posted off any turn tells the host.
    #[test]
    fn an_answer_posted_off_any_turn_tells_the_host() {
        let kernel = kernel();
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let into = Arc::clone(&wakes);
        kernel.on_landed(Arc::new(move || {
            into.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let (heard, then) = hearing();
        let on = Arc::clone(&kernel);
        std::thread::spawn(move || landed().then_posted(on, None, then)).join().expect("posted");
        assert_eq!(*heard.lock().unwrap(), None, "it ran on the posting thread");
        assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 1, "the host was not told");
        kernel.settle_host_work();
        assert_eq!(*heard.lock().unwrap(), Some((true, Ok(()))));
    }

    #[test]
    fn a_dropped_continuation_is_told_ended_without_a_turn() {
        let kernel = kernel();
        let runner: Arc<dyn OwnerRunner> = Arc::new(crate::kernel::here_runner::HereRunner::on(Some(Default::default())));
        kernel.serve_owners(Arc::downgrade(&runner));
        drop(runner);
        let (heard, then) = hearing();
        landed().then_posted(Arc::clone(&kernel), None, then);
        assert!(matches!(*heard.lock().unwrap(), Some((false, Err(Down::Ended(_))))));
    }
}
