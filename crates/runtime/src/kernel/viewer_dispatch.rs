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

/// What starts a dispatch: everything it reads is its own, so any thread may run it.
pub type DispatchStart = Box<dyn for<'k> FnOnce(&super::Turn<'k>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send>;

/// The start of `event` delivered to `trait_name` (on `row`), as the viewer `viewer` when one is named: what a host posts
/// through [`super::Turn::post_dispatch`] to run a step, never running it itself (G-ORBITAL-CORE-379).
/// `start` as a run its host wants measured (EXEC-COST-1): every step and authored effect of the run it begins is metered.
pub fn measured_start(start: DispatchStart) -> DispatchStart {
    Box::new(move |turn| {
        turn.measure();
        start(turn)
    })
}

pub fn event_start(
    trait_name: String,
    row: Option<String>,
    event: String,
    payload: orbital_core_base::value::Value,
    delivery: Option<crate::effects::response::DeliveryRecord>,
    log: Option<crate::effects::response::DispatchLog>,
    viewer: Option<super::HostViewer>,
) -> DispatchStart {
    Box::new(move |turn| {
        let _as_viewer = viewer.as_ref().map(|viewer| turn.enter_host_viewer(viewer));
        turn.start_dispatch(&trait_name, row.as_deref(), &event, payload, delivery.as_ref(), log.as_ref())
    })
}

/// The start of `event` delivered to each of `traits` (on `row`) as one dispatch: what a host posts for a mount's
/// lifecycle or a broadcast to the traits a page places (G-ORBITAL-CORE-379).
pub fn each_event_start(traits: Vec<String>, row: Option<String>, event: String, payload: orbital_core_base::value::Value) -> DispatchStart {
    Box::new(move |turn| turn.start_dispatch_each(&traits, row.as_deref(), &event, payload, None, None))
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
    Box::new(move |turn| turn.start_isolated_step(&trait_name, row.as_deref(), &event, payload, tick.as_deref(), frame))
}

/// A dispatch a host begins for a viewer, as a message carries it.
pub struct ViewerDispatch {
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) client_id: Option<String>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) lineage: Option<Arc<super::mount_barrier::MountLineage>>,
    pub(crate) start: DispatchStart,
    /// The keyed row `(trait, row)` the dispatch is addressed to, when it names one.
    pub(crate) target: Option<(String, String)>,
    /// The `(trait, event)` the dispatch starts with, when it starts with one: recorded with its message (G-CROSS-993).
    pub(crate) named: Option<(String, String)>,
    /// The route a mount's dispatch opens, when it is one: recorded with its message (G-CROSS-993).
    pub(crate) route: Option<String>,
    /// Whether it is that mount's announce of the route's `$MOUNT`, recorded as that event; else its seeds.
    pub(crate) announces: bool,
    /// The host's thread that sent it while answering a parked turn's ask (P-058 W19b, EXEC-CONC-1): the asking process
    /// admits it beside that turn, as it admits a call, while this thread answers its ask.
    pub(crate) for_ask: Option<super::process_drive::AskId>,
    /// The token a host-answered kernel's host answers this dispatch's asks under: its turn parks on host asks with it
    /// ([`super::here_runner::HereRunner::park_asked`]) instead of answering them in a scope.
    pub(crate) asked_by_host: Option<u64>,
    /// The viewer's locale the request carried: the message's turn enters it where it enters the viewer thread.
    pub(crate) locale: Option<String>,
    /// Held from the send until the run ends, so the lineage counts a queued dispatch as work still to come.
    pub(crate) _ticket: Option<super::mount_barrier::LineageTicket>,
}

impl ViewerDispatch {
    /// `start`, for the tab `client_id` in the route mount `lineage` (EXEC-SEED-7).
    pub fn new(client_id: Option<String>, lineage: Option<Arc<super::mount_barrier::MountLineage>>, start: DispatchStart) -> Self {
        let _ticket = lineage.as_ref().map(|l| l.ticket());
        ViewerDispatch { client_id, lineage, start, target: None, named: None, route: None, announces: false, for_ask: None, asked_by_host: None, locale: None, _ticket }
    }

    /// This dispatch as one that starts with `trait_name`'s `event`.
    pub fn naming(mut self, trait_name: &str, event: &str) -> Self {
        self.named = Some((trait_name.to_string(), event.to_string()));
        self
    }


    /// This dispatch as one of the mount that opens `route`.
    pub fn routing(mut self, route: &str) -> Self {
        self.route = Some(route.to_string());
        self
    }

    /// This dispatch with its host asks answered under `token` (a host-answered kernel's embedded server).
    pub fn asked_by_host(mut self, token: u64) -> Self {
        self.asked_by_host = Some(token);
        self
    }

    /// This dispatch as one the viewer asked in `locale`.
    pub fn in_locale(mut self, locale: Option<&str>) -> Self {
        self.locale = locale.map(str::to_string);
        self
    }

    /// This dispatch as the announce of its route's `$MOUNT`.
    pub fn announcing(mut self) -> Self {
        self.announces = true;
        self
    }

    /// This dispatch addressed to `trait_name`'s keyed `row` (P-058 L8b): a host's thread sends it to that row's owner.
    pub fn addressed_to(mut self, trait_name: &str, row: &str) -> Self {
        self.target = Some((trait_name.to_string(), row.to_string()));
        self
    }

    /// The start, for a dispatch answered back to run where it is.
    pub fn into_start(self) -> DispatchStart {
        self.start
    }
}

/// Who a viewer's dispatch runs as on whichever thread runs its turn: the context the thread that began it stepped in
/// (its session, asker, detachment and who it stepped as).
#[derive(Clone)]
pub struct ViewerThread {
    pub(crate) context: Arc<RunContext>,
}

impl ViewerThread {
    /// What `turn` steps in now, as a turn of a dispatch it began enters it; `route` is the page route that dispatch opens,
    /// when it opens one.
    pub(crate) fn of_turn(turn: &super::Turn<'_>, route: Option<Arc<super::viewer_scope::RouteFacts>>) -> Self {
        let context = turn.thread_context().viewer_entry(turn.thread_detached());
        let locale = turn.stamp_locale().or_else(|| context.locale().cloned());
        let context = context.in_locale(locale);
        ViewerThread { context: Arc::new(match route { Some(route) => context.on_route(Some(route)), None => context }) }
    }
}

type Reply = Result<DispatchOutcomes, DispatchError>;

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
    pub(crate) wake: Option<WakeOnEnd>,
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
    pub entity_id: Option<String>,
    pub payload: orbital_core_base::value::Value,
    /// The locale the viewer's request carried: both dispatches of the mount (the announce and the seeds) read it.
    pub locale: Option<String>,
}

/// Where a host posts a dispatch it begins (P-058 step 11 W9): the kernel sends it there, or runs it where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostTo {
    /// The viewer's session owner, else the program's mailbox (a keyed row's owner when addressed to one).
    Viewer,
    /// The program's mailbox, or a keyed row's owner when addressed to one.
    Program,
    /// A guest's host posting on the guest's program, judged by the guest's own owners: `calls_back` for a guest that calls
    /// back into its opener, `program_only` for a start that never looks for its viewer's owner.
    Guest { calls_back: bool, program_only: bool },
}

impl ViewerReply {
    /// A reply whose result is already in: the dispatch ran where it was posted.
    pub(crate) fn answered(result: Reply) -> Self {
        let slot = Arc::new(CallSlot::new("a dispatch run where it was posted".to_string(), None));
        let now = super::scheduler::clock_ns();
        slot.fill(Ok((now, result)));
        ViewerReply { slot, sent_ns: now, times: Arc::default(), resend: None, here: None }
    }

    /// Run `then` with the result once it lands, on the thread that lands it, at once when it has.
    pub fn when_ready(self, then: impl FnOnce(Reply) + Send + 'static) {
        let slot = Arc::clone(&self.slot);
        slot.when_ready(Box::new(move || {
            let landed = self.slot.take().unwrap_or(Err(Down::NoReply));
            then(self.landed(landed));
        }));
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

    /// Run `then` with the result on an I/O worker once it lands, holding no thread meanwhile (EXEC-CONC-3): `then` must
    /// not wait on another dispatch. On the calling-thread scheduler the dispatch runs only while its poster drains, so
    /// there it is waited for here and `then` runs in place.
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    pub fn then_off_turn(self, then: impl FnOnce(Reply) + Send + 'static) {
        if self.here.is_some() {
            then(self.wait());
            return;
        }
        self.when_ready(move |reply| {
            let (job, ran) = {
                let slot = Arc::new(std::sync::Mutex::new(Some((then, reply))));
                (Arc::clone(&slot), slot)
            };
            let run = move || {
                if let Some((then, reply)) = job.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                    then(reply);
                }
            };
            if let Err(error) = crate::os_host::workers::Workers::shared().submit(run) {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, %error, "the I/O pool refused a landed dispatch's answer; it runs where it landed");
                if let Some((then, reply)) = ran.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                    then(reply);
                }
            }
        });
    }

    /// Whether the dispatch's result has landed.
    pub(crate) fn ready(&self) -> bool {
        self.slot.ready()
    }

    /// Wait for the dispatch's result.
    #[track_caller]
    pub fn wait(self) -> Reply {
        if let Some(pool) = self.here.as_ref().and_then(std::sync::Weak::upgrade) {
            super::scheduler::host_wait::drain_here_until(&pool, || self.slot.ready());
        }
        if !self.slot.ready() {
            super::scheduler::never_blocks_a_scheduler("a dispatch's reply");
        }
        let landed = self.slot.wait();
        self.landed(landed)
    }
}

/// Where a dispatch posted for a host-answered kernel stands after its poster drained the calling-thread queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostWait {
    /// Its reply landed.
    Replied,
    /// A turn it reached parked on host asks under the token named: its own, or a called unit's (the callee is its own
    /// process and its asks are its own flight, P-058 W19b A4).
    Asking(u64),
    /// Nothing runnable is left and it did neither: its process holds other work, which runs it once it ends.
    Idle,
}

/// A viewer's dispatch sent and not yet answered.
struct OpenDispatch(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for OpenDispatch {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// A viewer's dispatch that has started: when it ends, its owners' postponed completions may run.
pub struct WakeOnEnd(std::sync::Weak<RuntimeKernel>);

impl WakeOnEnd {
    pub(crate) fn new(program: std::sync::Weak<RuntimeKernel>) -> Self {
        Self(program)
    }
}

impl Drop for WakeOnEnd {
    fn drop(&mut self) {
        if let Some(program) = self.0.upgrade() {
            program.wake_postponed();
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
    pub(crate) fn reply_to(&self) -> (ViewerReplyTo, ViewerReply) {
        let slot = Arc::new(CallSlot::new("viewer dispatch".to_string(), None));
        self.calls.enroll(&slot);
        self.open.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let sent_ns = super::scheduler::clock_ns();
        let callee = Callee::new(
            Arc::clone(&slot),
            "the viewer's dispatch was dropped before it ended: its owner's mailbox, its session or its kernel ended",
            "a turn of the viewer's dispatch panicked; the message was dropped",
        );
        (ViewerReplyTo { callee, wake: None, _open: OpenDispatch(Arc::clone(&self.open)), sent_ns }, ViewerReply { slot, sent_ns, times: Arc::clone(&self.times), resend: None, here: None })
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
