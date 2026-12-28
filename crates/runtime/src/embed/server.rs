//! The server-role embedding: a `Server`-environment [`RuntimeKernel`] whose every read, write,
//! service call and substrate operator is an `Await` the host answers. A JavaScript host cannot block
//! on a promise, so it starts a dispatch, answers the requests it is handed (in any order, all at
//! once) and resumes. The continuation never leaves this module; only requests and answers cross.
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::wire::{AskerWire, CallSiteWire, FiredTick, Settled, Wake, IoReplyWire, NextWire, PendingRequestWire, ResolveProgressWire, ServerProgressWire};
use crate::effects::response::RunTick;
use crate::effects::executor::{ServiceHandler, SubstrateHandler};
use crate::resumable::{completion_event, CallSite, DispatchError, DispatchOutcomes, GuestWorkOnce, HostAnswered, IoAnswer, IoReply, IoRequest, PendingRequest, Progress, RequestId, ResolveContinuation, ResolveProgress};
use crate::kernel::guest_hosting::GuestLegDone;
use crate::kernel::reply_wait::{reply_ask, CallGate};
use crate::row_query::RowPage;
use orbital_core_base::js_readable::to_js_readable_json;
use orbital_core_base::row_set::RowSetRef;
use crate::config::{HostScheduler, KernelConfig, ProgramHalves};
use crate::tick_clock::Calendar;
use crate::kernel::scheduler::{drive, refuse_in_turn, Driven, OnAsk};
use crate::kernel::viewer_dispatch::{AnswerThen, DispatchName, DispatchStart, Notice, PostTo, ViewerDispatch, ViewerReply};
use crate::kernel::request::{Opened, RequestCaller, RequestFailure, RequestPlan, RequestRun};
use crate::kernel::process::Sender;
use crate::kernel::{Answering, AskId, EntryError, KernelError, LiveStream, NextRequest, NumberedRequest, OpId, RuntimeKernel, SessionStream};
use crate::entity_source::EntitySource;
use crate::effects::response::{EventRequest, EventResponse, RequestPlace};
use orbital_core_base::schema::types::OrbitalSchema;
use orbital_core_base::effect_types::RuntimeEnvironment;
use orbital_core_base::failure::Refusal;
use orbital_core_base::os::{OsError, OsOp};
#[cfg(feature = "std")]
use orbital_core_base::os_grants::{resolve_anchored_args, EnvSnapshot, FsMode, OsAnchors};
use orbital_core_base::os_grants::{OsGrants, OsRequirement};
use orbital_core_base::value::Value;
use orbital_core_base::sync::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

/// Where a server dispatch stands.
#[derive(Debug)]
#[expect(clippy::large_enum_variant, reason = "public unboxed layout is the API; pinned by tests/public_layout_contract.rs")]
pub enum ServerProgress {
    Done(EventResponse),
    Await {
        flight: u64,
        requests: Vec<PendingRequest>,
    },
    /// A dispatch parked on a host ask holds the request's process, so the kernel queued the request in arrival order
    /// (EXEC-CONC-2); [`EmbeddedServer::next`] starts it, under this ticket, once the process is free.
    Queued {
        ticket: u64,
    },
}

impl From<&ServerProgress> for ServerProgressWire {
    fn from(progress: &ServerProgress) -> Self {
        match progress {
            ServerProgress::Done(response) => ServerProgressWire::Done {
                response: response.clone(),
            },
            ServerProgress::Await { flight, requests } => ServerProgressWire::Await {
                flight: *flight,
                requests: requests.iter().map(PendingRequestWire::from).collect(),
            },
            ServerProgress::Queued { ticket } => ServerProgressWire::Queued { ticket: *ticket },
        }
    }
}

/// Where a row-set resolve stands: the page, or the reads the host answers next.
#[derive(Debug)]
pub enum ServerResolve {
    Done(RowPage),
    Await {
        flight: u64,
        requests: Vec<PendingRequest>,
    },
}

impl From<&ServerResolve> for ResolveProgressWire {
    fn from(progress: &ServerResolve) -> Self {
        match progress {
            ServerResolve::Done(page) => ResolveProgressWire::Done {
                rows: page.rows.clone(),
                total: page.total,
            },
            ServerResolve::Await { flight, requests } => ResolveProgressWire::Await {
                flight: *flight,
                requests: requests.iter().map(PendingRequestWire::from).collect(),
            },
        }
    }
}

/// A dispatch posted to its process's mailbox that parked on host asks under `park`'s token (EXEC-CONC-4, EXEC-CONC-13).
struct Flight {
    park: ParkGuard,
    /// Whether its asks hold its process (an unkeyed ask), read when it parked.
    holds: bool,
    /// The `program/dispatch { reply }` asks among its requests, and the ones the kernel answers itself.
    waits: ReplyAsks,
    owed: Owed,
    /// Names the run that asked, for the live messages of a streaming call among its requests.
    ran_as_ref: Option<String>,
}

/// What a parked dispatch still owes once the host has answered it.
enum Owed {
    Request {
        /// The dispatch's reply, which lands when its process ends it.
        reply: ViewerReply,
        /// The token the dispatch itself was posted under; `park` names the turn that asked (its own or a callee's).
        dispatch: u64,
        /// The opened request the dispatch runs: its session is held active until the dispatch ends (EXEC-DIST-9).
        run: Box<RequestRun>,
        /// The tick a firing runs: its response is the tick's, which never reports a rejected seed.
        tick: Option<TickAsked>,
        caller: RequestCaller,
    },
    /// The target of a keyed call the kernel runs: the call's own completion answers it.
    Work(Arc<KernelWork>),
    /// A turn nobody posted (a delivery, a driver's pass, a unit one of those called): its own mailbox ends it. The
    /// scope is its run's.
    Unposted(CallScope),
}

impl Owed {
    fn scope(&self) -> CallScope {
        match self {
            Owed::Request { run, .. } => CallScope {
                asker: AskerWire { client_id: run.request.client_id.clone(), locale: run.request.locale.clone() },
                scratch: run.request.client_id.is_none().then(|| run.runs_in().map(str::to_string)).flatten(),
                session: run.session().map(str::to_string),
                op: run.op(),
            },
            Owed::Work(work) => work.scope.clone(),
            Owed::Unposted(scope) => scope.clone(),
        }
    }
}

/// Who a flight's asks are made for.
#[derive(Clone)]
struct CallScope {
    asker: AskerWire,
    /// The throwaway session of a request that named none: the kernel's own, never told to the host.
    scratch: Option<String>,
    session: Option<String>,
    op: Option<OpId>,
}

/// A keyed call's work the kernel runs itself: its host asks park under `token` and reach the host through
/// [`EmbeddedServer::next`].
struct KernelWork {
    token: u64,
    scope: CallScope,
    /// Ends the watch of `token`, so a finished call leaves none behind.
    ended: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Flight {
    /// Whether the dispatch holds its process: a turn parked on an unkeyed host ask does (EXEC-CONC-13).
    fn holds_process(&self) -> bool {
        self.holds
    }
}

/// The token a posted dispatch's turn is parked under on the kernel's host runner: dropped with the flight, it ends the
/// parked turn unanswered.
struct ParkGuard {
    kernel: Arc<RuntimeKernel>,
    token: Option<u64>,
    /// The reply waits opened for its asks: they end with a turn ended unanswered.
    waiting: Vec<String>,
    tickets: Arc<Mutex<Tickets>>,
    /// The keyless calls among its asks, as `(request id, askRef)`.
    asked: Vec<(u64, u64)>,
    traces: Arc<TraceKeys>,
    /// The trace streams among its asks, as `(request id, key, session)`.
    traced: Vec<(u64, String, Option<String>)>,
}

impl ParkGuard {
    /// The token, once the host answers it: the guard no longer ends the turn.
    fn release(mut self) -> u64 {
        self.token.take().unwrap_or_default()
    }
}

impl Drop for ParkGuard {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.kernel.drop_posted(token);
            for key in &self.waiting {
                self.kernel.drop_reply_gate(key);
            }
            let mut tickets = self.tickets.lock();
            for (_, asked) in &self.asked {
                tickets.asked.remove(asked);
            }
            drop(tickets);
            for (_, key, session) in &self.traced {
                self.traces.refused(key, session.as_deref());
            }
        }
    }
}

/// The keys of the open `program/live` trace streams, whose items write no hops, each with the sessions that asked for
/// it. `count` is read first, so a server that never opened one takes no lock.
#[derive(Default)]
struct TraceKeys {
    count: AtomicUsize,
    keys: Mutex<HashMap<String, Vec<Option<String>>>>,
}

impl TraceKeys {
    fn edit(&self, change: impl FnOnce(&mut HashMap<String, Vec<Option<String>>>)) {
        let mut keys = self.keys.lock();
        change(&mut keys);
        self.count.store(keys.len(), Ordering::Release);
    }

    fn any(&self) -> bool {
        self.count.load(Ordering::Acquire) != 0
    }

    fn holds(&self, key: &str) -> bool {
        self.any() && self.keys.lock().contains_key(key)
    }

    fn open(&self, key: &str, session: Option<&str>) {
        self.edit(|keys| keys.entry(key.to_string()).or_default().push(session.map(str::to_string)));
    }

    /// The stream of `key` was cancelled or completed.
    fn close(&self, key: &str) {
        if self.any() {
            self.edit(|keys| {
                keys.remove(key);
            });
        }
    }

    /// `session`'s ask for `key` opened no stream.
    fn refused(&self, key: &str, session: Option<&str>) {
        self.edit(|keys| {
            let Some(askers) = keys.get_mut(key) else { return };
            if let Some(at) = askers.iter().rposition(|asker| asker.as_deref() == session) {
                askers.remove(at);
            }
            if askers.is_empty() {
                keys.remove(key);
            }
        });
    }

    fn close_ended(&self, ended: impl Fn(&str) -> bool) {
        if self.any() {
            self.edit(|keys| {
                keys.retain(|_, askers| {
                    askers.retain(|asker| !asker.as_deref().is_some_and(&ended));
                    !askers.is_empty()
                });
            });
        }
    }
}

#[derive(Default)]
struct ReplyAsks {
    held: Vec<(RequestId, String)>,
    /// The asks the kernel answered itself: a refused one, and a keyed call whose work it runs.
    answered: Vec<IoReply>,
}

/// A completion whose reply has come, or whose wait ran out: the host takes it at its next wake.
struct Released {
    key: String,
    orbital: String,
    request: EventRequest,
    /// The step that asked was the program's, as the kernel held it at the ask.
    program: bool,
    /// The step that asked served an outside request, as the kernel held it at the ask.
    outside: bool,
    /// The operation of the step that asked.
    op: Option<OpId>,
}

/// The authority the kernel gives a request it made itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Minted {
    /// A boot mount batch or a due tick: admitted as the program's own.
    Boot,
    /// The completion of an ask a program step made: admitted and run as a program step.
    ProgramCompletion,
    /// The completion of an ask made while serving an outside request: judged as that caller.
    OutsideCompletion,
}

impl Minted {
    /// The authority of a completion: an ask made for an outside caller never regains the program's.
    pub(super) fn completion(outside: bool, program: bool) -> Option<Minted> {
        match outside {
            true => Some(Minted::OutsideCompletion),
            false => program.then_some(Minted::ProgramCompletion),
        }
    }

    fn steps_as_program(self) -> bool {
        self != Minted::OutsideCompletion
    }
}

/// The requests the kernel made and handed its host, by the ticket each names as `heldPayload`, and the keyless calls
/// it asked, by the `askRef` each site names.
#[derive(Default)]
struct Tickets {
    next: u64,
    minted: HashMap<u64, MintedRequest>,
    asked: HashMap<u64, AskedCall>,
}

/// What the kernel holds of a keyless call for its completion: the site as it asked, requester included.
struct AskedCall {
    site: CallSiteWire,
    /// The record this ask is named by.
    record: Option<Arc<str>>,
    /// [`CallScope::scratch`] of the asking dispatch.
    scratch: Option<String>,
    program: bool,
    /// The asking step served an outside request.
    outside: bool,
    /// The operation of the step that asked.
    op: Option<OpId>,
}

struct MintedRequest {
    orbital: String,
    request: EventRequest,
    booked: Booked,
}

/// What the kernel recorded of a request it made itself: its authority, and the operation of the step it answers.
#[derive(Debug, Clone)]
pub(super) struct Booked {
    minted: Option<Minted>,
    op: Option<OpId>,
    /// The host key of the keyed call this completion ends: refused before its step, its record goes.
    answers: Option<Arc<str>>,
    /// The record of the keyless call this completion answers: no payload key ends it, so it goes when its run opens.
    keyless: Option<Arc<str>>,
}

impl From<Option<Minted>> for Booked {
    fn from(minted: Option<Minted>) -> Self {
        Booked { minted, op: None, answers: None, keyless: None }
    }
}

impl Tickets {
    fn next_id(&mut self) -> u64 {
        let id = self.next;
        self.next += 1;
        id
    }
}

/// The request `event` with `payload` starts at the trait and frame that made the call at `site`.
fn site_request(orbital: String, site: CallSiteWire, event: String, payload: Value) -> (String, EventRequest) {
    let asker = site.asker.unwrap_or_default();
    let request = EventRequest {
        event,
        payload: Some(payload),
        entity_id: site.entity_id,
        target_trait: Some(site.trait_name),
        client_id: asker.client_id,
        locale: asker.locale,
        ..Default::default()
    };
    (orbital, request)
}

/// The request a waited `program/dispatch` answer starts, shaped as any settled substrate op's.
fn replied_request(orbital: String, site: CallSiteWire, key: &str, op: &str, args: &[Value], outcome: Result<Value, Value>) -> Option<(String, EventRequest)> {
    let outcome = outcome.and_then(|value| crate::agent_ports::program_answer(op, args, value).map_err(|failure| crate::agent_ports::failure_payload(&failure)));
    let (event, payload) = crate::resumable::substrate_completion_event(&CallSite::from(site.clone()), key, outcome)?;
    Some(site_request(orbital, site, event, payload))
}

struct TickAsked {
    trait_name: String,
}

/// A dispatch posted to its process's mailbox whose reply or host asks are still to come.
struct Posted {
    token: u64,
    reply: ViewerReply,
    run: Box<RequestRun>,
    tick: Option<TickAsked>,
    /// Who asked: what the answer and the dispatch stream are shaped for.
    caller: RequestCaller,
}

type Stream = Vec<crate::effects::live_push::StreamItem>;

/// An answer with the dispatch stream it left.
type Ready = std::collections::VecDeque<(u64, Result<ServerProgress, ServerRefusal>, Stream)>;
/// A completion's call site with the event and payload it fires.
type Fired = (CallSiteWire, (String, Value));
type Landed = Result<(ServerProgress, Stream), ServerRefusal>;

/// What takes a replied request's conclusion, inside the turn that made it.
type Concluded = Box<dyn FnOnce(&Core, Landed) + Send>;

/// Where a host call's own conclusion stands: still in its process's mailbox, made, or left to be taken by its ticket.
/// `None`: in the mailbox; `Ok`: made; `Err`: left to its ticket.
type Direct = Option<Result<Landed, u64>>;

/// A server-role kernel and the dispatches it has in flight.
pub struct EmbeddedServer {
    core: Core,
    /// The live streams the host reported open, by the id it closes them with: while one is open its session lives.
    streams: Mutex<HashMap<u64, SessionStream>>,
    /// The row source the kernel was built over, carried to its forks.
    source: Arc<dyn EntitySource>,
    /// The client live streams the host opened, by the id it reads and closes them with.
    live_streams: Mutex<HashMap<u64, LiveStream>>,
    /// The inbound deliveries not answered yet (EXEC-INBOUND): the kernel holds them, the host's one wake timer settles them.
    inbound_open: Arc<Mutex<OpenInbounds>>,
}

/// [`Core`] as a posted dispatch's notice holds it: the kernel keeps the notice, so it keeps nothing of the server alive
/// (G-CROSS-632).
struct WeakCore {
    kernel: Weak<RuntimeKernel>,
    flights: Weak<Mutex<HashMap<u64, Flight>>>,
    ended_flights: Weak<Mutex<HashMap<u64, String>>>,
    resolves: Weak<Mutex<HashMap<u64, ResolveContinuation>>>,
    next_flight: Weak<Mutex<u64>>,
    dispatch_stream: Weak<Mutex<Stream>>,
    held: Weak<Mutex<HeldGpu>>,
    tickets: Weak<Mutex<Tickets>>,
    traces: Weak<TraceKeys>,
    ready:Weak<Mutex<Ready>>,
    on_ready: Weak<crate::kernel::handle_slot::HandleSlot<dyn Fn() + Send + Sync>>,
    released: Weak<Mutex<Vec<Released>>>,
    untold: Weak<AtomicU64>,
}

impl WeakCore {
    /// `None` once the server is gone: nothing is left to answer.
    fn upgrade(&self) -> Option<Core> {
        Some(Core {
            kernel: self.kernel.upgrade()?,
            flights: self.flights.upgrade()?,
            ended_flights: self.ended_flights.upgrade()?,
            resolves: self.resolves.upgrade()?,
            next_flight: self.next_flight.upgrade()?,
            dispatch_stream: self.dispatch_stream.upgrade()?,
            held: self.held.upgrade()?,
            tickets: self.tickets.upgrade()?,
            traces: self.traces.upgrade()?,
            ready: self.ready.upgrade()?,
            on_ready: self.on_ready.upgrade()?,
            released: self.released.upgrade()?,
            untold: self.untold.upgrade()?,
        })
    }
}

/// What running a request needs, shared with the host work a process's mailbox runs for this server (P-058 W19b-3).
#[derive(Clone)]
pub struct Core {
    kernel: Arc<RuntimeKernel>,
    flights: Arc<Mutex<HashMap<u64, Flight>>>,
    /// The parked dispatches dropped because their session ended, by flight, with that session: the host's late answer to
    /// one is refused as `DISPATCH_ENDED`: its ask may have run, so no client sends it again (EXEC-DIST-19).
    ended_flights: Arc<Mutex<HashMap<u64, String>>>,
    /// Row-set resolves waiting on the host; they share `next_flight`'s ids with the dispatches.
    resolves: Arc<Mutex<HashMap<u64, ResolveContinuation>>>,
    next_flight: Arc<Mutex<u64>>,
    dispatch_stream: Arc<Mutex<Vec<crate::effects::live_push::StreamItem>>>,
    /// The `gpu/` asks, answers and completion payloads the server holds for a host that installed a GPU answerer in
    /// it ([`EmbeddedServer::hold_gpu`]): their bytes never cross the host boundary.
    held: Arc<Mutex<HeldGpu>>,
    /// Shared with [`EmbeddedServer::fork_session`]'s servers: one built there may be posted here.
    tickets: Arc<Mutex<Tickets>>,
    /// Shared as `tickets` is.
    traces: Arc<TraceKeys>,
    /// The answers of host work that waited for its process (a start or a resume answered `Queued`), by its ticket, in the
    /// order its process's mailbox ran it; the host takes them with [`EmbeddedServer::next`] when told by its wake.
    /// Each with the dispatch stream it left, which the host reads after taking it.
    ready: Arc<Mutex<Ready>>,
    /// Told each time an answer is ready (a host installs it): the host never polls for one.
    on_ready: Arc<crate::kernel::handle_slot::HandleSlot<dyn Fn() + Send + Sync>>,
    /// The completions released by a reply or a timeout, until a wake hands them to the host.
    released: Arc<Mutex<Vec<Released>>>,
    /// Ready answers the host has not been told of: a turn counts one, a host call tells it once the turn is over.
    untold: Arc<AtomicU64>,
}

impl std::ops::Deref for EmbeddedServer {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

impl Core {
    fn of(kernel: Arc<RuntimeKernel>) -> Self {
        Self {
            kernel,
            flights: Arc::default(),
            ended_flights: Arc::default(),
            resolves: Arc::default(),
            next_flight: Arc::default(),
            dispatch_stream: Arc::default(),
            held: Arc::default(),
            tickets: Arc::default(),
            traces: Arc::default(),
            ready: Arc::default(),
            on_ready: Arc::default(),
            released: Arc::default(),
            untold: Arc::default(),
        }
    }

    fn weakly(&self) -> WeakCore {
        WeakCore {
            kernel: Arc::downgrade(&self.kernel),
            flights: Arc::downgrade(&self.flights),
            ended_flights: Arc::downgrade(&self.ended_flights),
            resolves: Arc::downgrade(&self.resolves),
            next_flight: Arc::downgrade(&self.next_flight),
            dispatch_stream: Arc::downgrade(&self.dispatch_stream),
            held: Arc::downgrade(&self.held),
            tickets: Arc::downgrade(&self.tickets),
            traces: Arc::downgrade(&self.traces),
            ready: Arc::downgrade(&self.ready),
            on_ready: Arc::downgrade(&self.on_ready),
            released: Arc::downgrade(&self.released),
            untold: Arc::downgrade(&self.untold),
        }
    }

    /// Hold the answer of the host work `ticket` names for the host; [`Self::tell_ready`] tells it.
    fn answer_ready(&self, ticket: u64, landed: Landed) {
        let (answer, stream) = match landed {
            Ok((progress, stream)) => (Ok(progress), stream),
            Err(refusal) => (Err(refusal), Stream::new()),
        };
        self.ready.lock().push_back((ticket, answer, stream));
        self.untold.fetch_add(1, Ordering::AcqRel);
    }

    /// Tell the host of each untold answer, off any turn so its callback may drive; inside one, the kernel's wake
    /// tells it once the draining call leaves.
    fn tell_ready(&self) {
        if refuse_in_turn().is_err() {
            return self.kernel.owe_host();
        }
        let mut owed_cleared = false;
        while self.untold.fetch_update(Ordering::AcqRel, Ordering::Acquire, |untold| untold.checked_sub(1)).is_ok() {
            if let Some(told) = self.on_ready.get() {
                if !std::mem::replace(&mut owed_cleared, true) {
                    self.kernel.host_told();
                }
                told();
            }
        }
    }

    /// A host call's own answer: the stream it left is the one the host reads next.
    fn publish(&self, landed: Landed) -> Result<ServerProgress, ServerRefusal> {
        let (answer, stream) = match landed {
            Ok((progress, stream)) => (Ok(progress), stream),
            Err(refusal) => (Err(refusal), Stream::new()),
        };
        *self.dispatch_stream.lock() = stream;
        answer
    }

    /// Run the host work that waited for a process this call freed.
    fn settle_after<T>(&self, answer: T) -> T {
        self.kernel.settle_host_work();
        self.tell_ready();
        answer
    }

    /// [`EmbeddedServer::next_wake_in_ms`] for a reader that is not a host call.
    fn due_in_ms(&self, now_ms: u64) -> Option<u64> {
        let released = (!self.released.lock().is_empty()).then_some(0);
        self.kernel
            .next_wake_in_ms(now_ms)
            .into_iter()
            .chain(self.kernel.next_host_reply_due_in_ms())
            .chain(self.guests_next_wake_in_ms(now_ms))
            .chain(released)
            .chain(self.kernel.has_published_live().then_some(0))
            .min()
    }

    #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
    fn guests_next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        self.kernel.guests_next_wake_in_ms(now_ms)
    }

    /// A native build keeps each hosted guest's clock itself ([`RuntimeKernel::keep_guest_clock`]).
    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    fn guests_next_wake_in_ms(&self, _now_ms: u64) -> Option<u64> {
        None
    }

    /// Open `request` through the kernel's one request lifecycle and run its plan; the answer is the kernel's, from
    /// [`RuntimeKernel::finish_request`]. A tick firing (`runTick`) is the one request the plan has no case for.
    fn start_now(&self, message: Option<&crate::kernel::Turn<'_>>, orbital: &str, request: EventRequest, caller: RequestCaller, ticket: Option<u64>, booked: Booked) -> Landed {
        self.start_kept(message, orbital, (request, caller), ticket, booked, None)
    }

    /// No step comes for the call `booked` ends: its record goes. Every such way out calls this.
    fn release_booked(&self, booked: &Booked) {
        for record in booked.answers.iter().chain(&booked.keyless) {
            self.kernel.release_ask(record);
        }
    }

    /// [`Self::start_now`] of a numbered request: its client's `next` one opens once its run has ended or its dispatch is in
    /// the session's mailbox ([`RequestRun::keep_next`]).
    fn start_kept(&self, message: Option<&crate::kernel::Turn<'_>>, orbital: &str, (request, caller): (EventRequest, RequestCaller), ticket: Option<u64>, booked: Booked, next: Option<NextRequest>) -> Landed {
        let minted = booked.minted;
        fn in_message<'o>(message: Option<&crate::kernel::Turn<'_>>, turn: crate::kernel::Turn<'o>) -> crate::kernel::Turn<'o> {
            match message {
                Some(message) => message.carrying(turn),
                None => turn,
            }
        }
        if message.is_none() {
            if let Err(refused) = refuse_in_turn() {
                self.release_booked(&booked);
                return Err(dispatch_error(DispatchError::Kernel(refused)));
            }
        }
        let turn = in_message(message, self.kernel.host_turn(request.client_id.as_deref()));
        let opened = {
            let _op = booked.op.map(|op| turn.enter_op(op));
            let _program = minted.filter(|minted| minted.steps_as_program()).map(|_| turn.enter_program_step(true));
            turn.open_request(orbital, &request, caller)
        };
        // Refused or answered at the door: no step comes for the call this completion ends.
        if !matches!(opened, Ok(Opened::Run(_))) {
            self.release_booked(&booked);
        }
        let mut run = match opened.map_err(Core::refused)? {
            Opened::Answered(answer) => return Ok((self.done(*answer, request.client_id.as_deref(), caller)?, Stream::new())),
            Opened::Run(run) => run,
        };
        let _next = next.and_then(|next| run.keep_next(next, false));
        // The run holds its session from here to its end, so the ask's record can go.
        if let Some(record) = &booked.keyless {
            self.kernel.release_ask(record);
        }
        if minted == Some(Minted::OutsideCompletion) {
            run.posted_to = run.request.target_trait.clone().map(|trait_name| Arc::<[String]>::from([trait_name]));
        }
        let turn_a = in_message(message, self.kernel.host_turn(run.runs_in())).posted_to(run.posted_to());
        let _op = run.op().map(|op| turn_a.enter_op(op));
        let _locale = turn_a.enter_locale(run.locale()).map_err(|e| e.to_string())?;
        if run.locale().is_none() && request.run_tick.is_none() {
            turn_a.enter_no_locale();
        }
        if let Some(tick) = request.run_tick.as_ref() {
            return self.start_tick(message, ticket, tick, run, caller);
        }
        let entity_id = run.entity_id.clone();
        let event = request.event.clone();
        let payload = run.payload.clone();
        let (route, crumb) = (request.route.clone(), request.crumb.clone());
        let delivery = request.delivery.clone().map(|delivery| delivery.resolved(request.payload.as_ref()));
        let log = request.dispatch_log.clone();
        let mounting = |route: &Option<String>| match route {
            Some(route) => DispatchName::Mount { route: route.clone() },
            None => DispatchName::Seeds,
        };
        let posting: Option<DispatchStart> = match &run.plan {
            RequestPlan::Input { trait_name } => {
                let trait_name = trait_name.clone();
                let name = DispatchName::Event { trait_name: trait_name.clone(), event: event.clone() };
                Some(boxed_start(name, move |turn| turn.start_dispatch(&trait_name, Some(entity_id.as_str()), &event, payload, None, None)))
            }
            RequestPlan::Targeted { trait_name, delivery } => {
                let (trait_name, delivery, log) = (trait_name.clone(), delivery.clone(), run.request.dispatch_log.clone());
                let name = DispatchName::Event { trait_name: trait_name.clone(), event: event.clone() };
                Some(boxed_start(name, move |turn| turn.start_dispatch(&trait_name, Some(entity_id.as_str()), &event, payload, delivery.as_ref(), log.as_ref())))
            }
            RequestPlan::Mount { seeds, .. } if seeds.is_empty() && route.is_some() => {
                Some(boxed_start(mounting(&route), move |turn| turn.start_dispatch_route_mount_crumbed(route.as_deref(), crumb.as_deref(), &[], Some(entity_id.as_str()), payload)))
            }
            RequestPlan::Mount { unseeded, .. } if unseeded.is_empty() => None,
            RequestPlan::Mount { unseeded, owed, .. } => {
                let (unseeded, owed) = (unseeded.clone(), owed.clone());
                Some(boxed_start(mounting(&route), move |turn| turn.start_dispatch_route_mount_owed(route.as_deref(), crumb.as_deref(), &unseeded, &owed, Some(entity_id.as_str()), payload)))
            }
            RequestPlan::Discover { handlers, .. } if handlers.is_empty() => None,
            RequestPlan::Discover { handlers, .. } => {
                let handlers = handlers.clone();
                let name = DispatchName::Each { event: event.clone() };
                Some(boxed_start(name, move |turn| turn.start_dispatch_each(&handlers, Some(entity_id.as_str()), &event, payload, delivery.as_ref(), log.as_ref())))
            }
        };
        let Some(start) = posting else {
            return self.landed_here(ticket, message.is_none(), |then| self.settle(message, Vec::new(), run, None, caller, then));
        };
        let token = self.kernel.host_token().ok_or_else(|| dispatch_error(DispatchError::Kernel(KernelError::Internal("the embedded server's kernel has no host runner to park a dispatch's host asks under".to_string()))))?;
        let dispatch = ViewerDispatch::new(request.client_id.clone(), None, start).asked_by_host(token).in_locale(request.locale.as_deref());
        let reply = {
            let _program = (minted == Some(Minted::ProgramCompletion)).then(|| turn_a.enter_program_step(true));
            turn_a.post_dispatch(dispatch, PostTo::Viewer)
        };
        self.land(message, ticket, Posted { token, reply, run, tick: None, caller })
    }

    /// A host call serves the scheduler until its dispatch replies or asks the host. Inside a message nothing is waited
    /// for, and a call nothing runnable can answer is queued: the kernel's notice concludes it.
    fn land(&self, message: Option<&crate::kernel::Turn<'_>>, ticket: Option<u64>, posted: Posted) -> Landed {
        // On scheduler threads this host's thread never waits: the kernel's notice concludes the call.
        if message.is_none() && !self.kernel.owner_pool().threads() {
            let driven = drive(&self.kernel, posted.token, &posted.reply, &mut |_| OnAsk::Handed).map_err(|refused| dispatch_error(DispatchError::Kernel(refused)))?;
            match driven {
                Driven::Replied => return self.conclude_now(ticket, posted),
                Driven::Handed(asked) => return self.park_flight(asked, posted),
                Driven::Idle => {}
            }
        }
        let ticket = ticket.unwrap_or_else(|| self.next_id());
        let core = self.weakly();
        let (token, landing) = (posted.token, posted.reply.landing());
        self.kernel.notify_posted(token, landing, Box::new(move |notice| {
            let Some(core) = core.upgrade() else { return };
            match notice {
                // Recorded where it parked: a message to that process would wait behind the very ask the host must answer.
                Notice::Asking(asked) => {
                    core.answer_ready(ticket, core.park_flight(asked, posted));
                    core.tell_ready();
                }
                Notice::Replied => {
                    core.post_conclusion(posted, Box::new(move |core, landed| core.answer_ready(ticket, landed)));
                    core.tell_ready();
                }
            }
        }))
        .map_err(|refused| dispatch_error(DispatchError::Kernel(refused)))?;
        Ok((ServerProgress::Queued { ticket }, Stream::new()))
    }

    /// Finish a replied request as a message of its own process (EXEC-CONC-2), where its session state is read and written.
    fn post_conclusion(&self, posted: Posted, concluded: Concluded) {
        let Posted { reply, run, tick, caller, .. } = posted;
        let session = run.runs_in().map(str::to_string);
        let weak = self.weakly();
        let then: AnswerThen = Box::new(move |brought| {
            let Some(core) = weak.upgrade() else { return };
            match brought {
                Ok((turn, Ok(outcomes))) => core.settle(Some(turn), outcomes, run, tick, caller, concluded),
                Ok((_, Err(error))) => concluded(&core, Err(dispatch_error(error))),
                Err(down) => concluded(&core, Err(dispatch_error(DispatchError::Down(down)))),
            }
        });
        reply.then_posted(Arc::clone(&self.kernel), session, then);
    }

    /// A host call's own replied request: answered here when its conclusion's turn ran at once, else `Queued` behind
    /// what holds its process.
    fn conclude_now(&self, ticket: Option<u64>, posted: Posted) -> Landed {
        self.landed_here(ticket, true, |then| self.post_conclusion(posted, then))
    }

    /// What `conclude` lands: at once when it does before this returns, else `Queued` under a ticket. `drains`: a host's
    /// own call, outside any message, which runs what is ready first.
    fn landed_here(&self, ticket: Option<u64>, drains: bool, conclude: impl FnOnce(Concluded)) -> Landed {
        let state: Arc<Mutex<Direct>> = Arc::new(Mutex::new(None));
        let into = Arc::clone(&state);
        conclude(Box::new(move |core, landed| {
            let mut at = into.lock();
            let queued = match *at {
                Some(Err(ticket)) => Some(ticket),
                _ => None,
            };
            match queued {
                Some(ticket) => {
                    drop(at);
                    core.answer_ready(ticket, landed);
                }
                None => *at = Some(Ok(landed)),
            }
        }));
        if drains {
            self.kernel.settle_host_work();
        }
        let mut at = state.lock();
        if let Some(Ok(landed)) = at.take() {
            return landed;
        }
        let ticket = ticket.unwrap_or_else(|| self.next_id());
        *at = Some(Err(ticket));
        Ok((ServerProgress::Queued { ticket }, Stream::new()))
    }

    /// Keep the dispatch whose turn parked under `asked` as a flight, and hand the host its requests.
    fn park_flight(&self, asked: u64, posted: Posted) -> Landed {
        let Posted { token, reply, run, tick, caller } = posted;
        self.park_owed(asked, token, Owed::Request { reply, dispatch: token, run, tick, caller })
    }

    /// The flight of the turn parked under `asked`, reached by the dispatch posted under `token`.
    fn park_owed(&self, asked: u64, token: u64, owed: Owed) -> Landed {
        let mut requests = self.kernel.posted_requests(asked);
        let waits = self.hold_reply_waits(&mut requests, &owed.scope());
        let flight = self.next_id();
        // A callee's park: the dispatch's own turn waits on that call, holding its process (EXEC-CONC-1).
        let holds = self.kernel.posted_holds(asked) || asked != token;
        let waiting = waits.held.iter().map(|(_, key)| key.clone()).collect();
        let park = ParkGuard { kernel: Arc::clone(&self.kernel), token: Some(asked), waiting, tickets: Arc::clone(&self.tickets), asked: Vec::new(), traces: Arc::clone(&self.traces), traced: Vec::new() };
        let streams = requests.iter().any(|pending| matches!(&pending.request, IoRequest::CallService { site: Some(site), .. } if site.emit.on_message.is_some()));
        let ran_as_ref = streams.then(|| self.kernel.posted_run_ref(asked)).flatten();
        self.flights.lock().insert(flight, Flight { park, holds, waits, owed, ran_as_ref });
        Ok((ServerProgress::Await { flight, requests }, Stream::new()))
    }

    /// Each time the dispatch `work` posted asks the host, queue its asks under a ticket minted for them.
    fn watch_kernel_work(&self, work: &Arc<KernelWork>) -> Result<(), KernelError> {
        let core = self.weakly();
        let (watched, ends) = (Arc::clone(work), Arc::clone(work));
        self.kernel.notify_posted(work.token, Box::new(move |end| *ends.ended.lock() = Some(end)), Box::new(move |notice| {
            let Notice::Asking(asked) = notice else { return };
            let Some(core) = core.upgrade() else { return };
            let ticket = core.next_id();
            let token = watched.token;
            core.answer_ready(ticket, core.park_owed(asked, token, Owed::Work(watched)));
            core.tell_ready();
        }))
    }

    fn hear_unposted(&self) {
        let core = self.weakly();
        self.kernel.on_unposted_ask(Arc::new(move |asked, run| {
            let Some(core) = core.upgrade() else { return };
            let ticket = core.next_id();
            let scope = CallScope { asker: AskerWire { client_id: run.session.clone(), locale: run.locale }, scratch: None, session: run.session, op: run.op };
            core.answer_ready(ticket, core.park_owed(asked, asked, Owed::Unposted(scope)));
            core.tell_ready();
        }));
        let core = self.weakly();
        self.kernel.on_judgement_parked(Arc::new(move |continuation, requests| {
            let Some(core) = core.upgrade() else { return };
            let (ticket, flight) = (core.next_id(), core.next_id());
            core.resolves.lock().insert(flight, continuation);
            core.answer_ready(ticket, Ok((ServerProgress::Await { flight, requests }, Stream::new())));
            core.tell_ready();
        }));
    }

    /// Run a keyed call's kernel work: the kernel books the key, runs the work and releases the call's completion
    /// (EXEC-BOUND-2); the host is only asked what the work itself asks.
    fn run_kernel_work(&self, work: GuestWorkOnce, key: String, site: &CallSite, scope: &CallScope) -> IoAnswer {
        let refused = |message: String| IoAnswer::Substrate(Err(crate::agent_ports::guest_failure(orbital_core_base::os::OsErrorKind::Invalid, message)));
        let Some(lease) = self.kernel.keyed_parks.leases.begin(&key) else {
            return refused(format!("key {key} already has a completion pending"));
        };
        let Some(token) = self.kernel.host_token() else {
            self.kernel.keyed_parks.leases.remove(&key);
            return refused("the embedded server's kernel has no host runner to park a call's host asks under".to_string());
        };
        // Read while the asking dispatch is parked: its ask context is let go when it resumes.
        #[cfg(not(target_arch = "wasm32"))]
        let program = self.kernel.program_turn().ask_context(&key).program_step();
        #[cfg(target_arch = "wasm32")]
        let program = false;
        let outside = self.kernel.completion_is_outside(&site.trait_name, &key);
        let kernel_work = Arc::new(KernelWork { token, scope: scope.clone(), ended: Mutex::default() });
        if let Err(error) = self.watch_kernel_work(&kernel_work) {
            self.kernel.keyed_parks.leases.remove(&key);
            return refused(error.to_string());
        }
        let answering = Answering::of(AskId::mint(), token, Some(self.kernel.owner_pool().id()), true).for_host(Some(token));
        let mut at = CallSiteWire::from(site);
        at.asker = Some(scope.asker.clone());
        let core = self.weakly();
        let asked_by = scope.op;
        let done: GuestLegDone = Box::new(move |answered| {
            let ended = kernel_work.ended.lock().take();
            if let Some(end) = ended {
                end();
            }
            let Some(core) = core.upgrade() else { return };
            if !core.kernel.keyed_parks.leases.claim(&key, lease) {
                return;
            }
            let Some(orbital) = at.orbital.clone().or_else(|| core.kernel.orbital_of_trait(&at.trait_name)) else {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %at.trait_name, "a keyed call's completion names a trait no orbital declares");
                return;
            };
            let outcome = answered.map_err(|failure| crate::agent_ports::failure_payload(&failure));
            let gate = core.kernel.reply_gate(&key);
            let (released, call) = (Arc::clone(&core.released), key);
            // Weak: the kernel's waits keep this closure.
            let kernel = Arc::downgrade(&core.kernel);
            let release = move |outcome: Result<Value, Value>| {
                if let Some((event, payload)) = crate::resumable::substrate_completion_event(&CallSite::from(at.clone()), &call, outcome) {
                    let (orbital, request) = site_request(orbital, at, event, payload);
                    released.lock().push(Released { key: call, orbital, request, program, outside, op: asked_by });
                    if let Some(kernel) = kernel.upgrade() {
                        kernel.owe_host();
                    }
                }
            };
            match gate {
                Some(gate) => {
                    let later = release.clone();
                    if let Some(outcome) = core.kernel.answer_host_wait(&gate, outcome, Box::new(later)) {
                        release(outcome);
                    }
                }
                None => release(outcome),
            }
        });
        work.start_asked(&answering, done);
        IoAnswer::ServiceDeferred
    }

    /// Open the wait of each `program/dispatch { reply }` among `requests` before the host runs it, leaving it the
    /// dispatch alone (EXEC-AGENT-1). A key already waiting is refused here and never reaches the host.
    fn hold_reply_waits(&self, requests: &mut Vec<PendingRequest>, scope: &CallScope) -> ReplyAsks {
        let mut asks = ReplyAsks::default();
        requests.retain_mut(|pending| {
            if let IoRequest::CancelCall { key } = &pending.request {
                self.kernel.cancel_keyed_call(key);
                return true;
            }
            if let Some((wanted, offering, alone)) = reply_ask(&pending.request) {
                if let Some(key) = alone.completes_later().map(|(key, _, _)| key.clone()) {
                    if self.kernel.reply_gate(&key).is_some() {
                        let failure = crate::effects::executor::SubstrateFailure { message: format!("key {key} already has a completion pending"), errors: Vec::new() };
                        asks.answered.push(IoReply { id: pending.id, answer: IoAnswer::Substrate(Err(failure)) });
                        return false;
                    }
                    self.kernel.hold_reply(offering.as_deref().unwrap_or(&self.kernel), &key, wanted);
                    asks.held.push((pending.id, key));
                    pending.request = alone;
                }
            }
            if let IoRequest::GuestWork { work, key: Some(key), site: Some(site), .. } = &pending.request {
                let answer = self.run_kernel_work(work.clone(), key.clone(), site, scope);
                asks.answered.push(IoReply { id: pending.id, answer });
                return false;
            }
            true
        });
        asks
    }

    fn start_tick(&self, message: Option<&crate::kernel::Turn<'_>>, ticket: Option<u64>, tick: &RunTick, run: Box<RequestRun>, caller: RequestCaller) -> Landed {
        let event = run.request.event.as_str();
        if self.kernel.tick_of(&tick.trait_name, &tick.tick).is_none() && !self.kernel.is_armed_tick(&tick.tick) {
            return Ok((self.done(EventResponse::from_discovery(&[], &[], event, HashMap::new()), run.request.client_id.as_deref(), caller)?, Stream::new()));
        }
        if !self.kernel.runs_posted_tick(&tick.trait_name, &tick.tick) {
            tracing::warn!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %tick.trait_name, tick = %tick.tick, "a posted tick this kernel does not run was dropped");
            return Ok((self.done(EventResponse::success(""), run.request.client_id.as_deref(), caller)?, Stream::new()));
        }
        let token = self.kernel.host_token().ok_or_else(|| dispatch_error(DispatchError::Kernel(KernelError::Internal("the embedded server's kernel has no host runner to park a tick's host asks under".to_string()))))?;
        // The program's own firing is its due-tick message; a session's tick leg is that session's dispatch (EXEC-CONC-0).
        let posted = |client: Option<String>, to: PostTo| {
            let (trait_name, tick_name, entity_id) = (tick.trait_name.clone(), tick.tick.clone(), run.request.entity_id.clone());
            let name = DispatchName::Tick { trait_name: trait_name.clone(), tick: tick_name.clone() };
            let judged = client.is_some() && self.kernel.judged_where_fired(&trait_name, &tick_name);
            let start = boxed_start(name, move |turn| match entity_id.as_deref() {
                Some(entity) if judged => turn.start_judged_tick(&trait_name, entity, &tick_name),
                entity => turn.start_dispatch_tick(&trait_name, entity, &tick_name),
            });
            let mut dispatch = ViewerDispatch::new(client, None, start).asked_by_host(token).in_locale(run.request.locale.as_deref());
            if let (None, Some(row)) = (dispatch.client_id.as_ref(), run.request.entity_id.as_deref()) {
                dispatch = dispatch.addressed_to(&tick.trait_name, row);
            }
            let host = self.kernel.host_turn(run.runs_in());
            let turn = match message {
                Some(message) => message.carrying(host),
                None => host,
            };
            let _op = run.op().map(|op| turn.enter_op(op));
            match message {
                // The posting message answers `Queued` and concludes by continuation: nothing waits in place.
                Some(message) => turn.post_dispatch(dispatch.sent_by(Sender::DoesNotWait, &message.origin()), to),
                None => turn.post_dispatch(dispatch, to),
            }
        };
        // A row's tick is its row's message; the program's own firing (admitted as the program's) its due-tick message; a
        // session's tick leg, a visitor's included, that session's dispatch (EXEC-CONC-0).
        let reply = match run.request.client_id.clone() {
            None if run.runs_in().is_some() => posted(None, PostTo::Viewer),
            None if run.request.entity_id.is_some() => posted(None, PostTo::Program),
            None => match self.kernel.post_due_tick(&tick.trait_name, &tick.tick, token, message) {
                (_, Some(reply)) => reply,
                // The kernel logs and counts a tick it does not send (EXEC-CONC-0, EXEC-TICK-10).
                (sent, None) => {
                    tracing::trace!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %tick.trait_name, tick = %tick.tick, ?sent, "a host's tick was not sent");
                    return Ok((self.done(EventResponse::success(""), None, caller)?, Stream::new()));
                }
            },
            Some(client) => posted(Some(client), PostTo::Viewer),
        };
        let asked = TickAsked { trait_name: tick.trait_name.clone() };
        self.land(message, ticket, Posted { token, reply, run, tick: Some(asked), caller })
    }

    /// The work a request posted behind its process's hold runs once the mailbox reaches it, admitted already, opened and
    /// started then, so a session that ends meanwhile is revived by it (EXEC-DIST-9).
    fn waiting_work(&self, ticket: u64, orbital: String, request: EventRequest, caller: RequestCaller, admitted: crate::kernel::RequestSession, booked: Booked) -> crate::kernel::owners::HostWork {
        let core = self.clone();
        Box::new(move |message| {
            let started = core.start_now(Some(message), &orbital, request, caller, Some(ticket), booked);
            drop(admitted);
            if !matches!(started, Ok((ServerProgress::Queued { .. }, _))) {
                core.answer_ready(ticket, started);
            }
        })
    }

    fn resume_now(&self, flight: u64, replies: Vec<IoReply>) -> Landed {
        refuse_in_turn().map_err(|refused| dispatch_error(DispatchError::Kernel(refused)))?;
        let judging = {
            let mut resolves = self.resolves.lock();
            if resolves.get(&flight).is_some_and(ResolveContinuation::judges) { resolves.remove(&flight) } else { None }
        };
        if let Some(continuation) = judging {
            // What it lands, or asks next, comes through `next()`.
            self.kernel.host_turn(None).resume_judgement(continuation, replies);
            return Ok((ServerProgress::Done(EventResponse::success("")), Stream::new()));
        }
        let Flight { mut park, waits, owed, .. } = self
            .flights
            .lock()
            .remove(&flight)
            .ok_or_else(|| self.missing_flight(flight))?;
        // Only a deferred call is completed later: every other answer ends the record of its ask.
        for (id, ask_ref) in core::mem::take(&mut park.asked) {
            if !replies.iter().any(|reply| reply.id.raw() == id && matches!(reply.answer, IoAnswer::ServiceDeferred)) {
                self.tickets.lock().asked.remove(&ask_ref);
            }
        }
        for (id, key, session) in core::mem::take(&mut park.traced) {
            if !replies.iter().any(|reply| reply.id.raw() == id && matches!(reply.answer, IoAnswer::ServiceDeferred)) {
                self.traces.refused(&key, session.as_deref());
            }
        }
        let asked = park.release();
        let mut replies = replies;
        for answered in &mut replies {
            let Some((_, key)) = waits.held.iter().find(|(id, _)| *id == answered.id) else { continue };
            if matches!(answered.answer, IoAnswer::ServiceDeferred) {
                continue;
            }
            self.kernel.drop_reply_gate(key);
            if matches!(answered.answer, IoAnswer::Substrate(Ok(_))) {
                let failure = crate::effects::executor::SubstrateFailure { message: "program/dispatch: a reply is waited for only by a host that completes keyed calls later".to_string(), errors: Vec::new() };
                answered.answer = IoAnswer::Substrate(Err(failure));
            }
        }
        replies.extend(waits.answered);
        if !self.kernel.answer_posted(asked, replies) {
            return Err(self.missing_flight(flight));
        }
        match owed {
            Owed::Request { reply, dispatch, run, tick, caller } => self.land(None, None, Posted { token: dispatch, reply, run, tick, caller }),
            // Its next asks come through `next()`; its end is the call's completion.
            Owed::Work(work) => {
                self.watch_kernel_work(&work).map_err(|refused| dispatch_error(DispatchError::Kernel(refused)))?;
                Ok((ServerProgress::Done(EventResponse::success("")), Stream::new()))
            }
            Owed::Unposted(_) => Ok((ServerProgress::Done(EventResponse::success("")), Stream::new())),
        }
    }

    /// The turn a finished run answers in, and its whole answer.
    fn finished<'t>(&'t self, message: Option<&crate::kernel::Turn<'_>>, outcomes: &DispatchOutcomes, run: &RequestRun, tick: Option<&TickAsked>) -> (crate::kernel::Turn<'t>, EventResponse) {
        let host = self.kernel.host_turn(run.runs_in());
        let turn = match message {
            Some(message) => message.carrying(host),
            None => host,
        };
        let response = match tick {
            Some(TickAsked { trait_name }) => self.finish_tick(&turn, run, trait_name, outcomes),
            None => turn.finish_request(run, outcomes),
        };
        (turn, response)
    }

    fn settle(&self, message: Option<&crate::kernel::Turn<'_>>, outcomes: DispatchOutcomes, run: Box<RequestRun>, tick: Option<TickAsked>, caller: RequestCaller, then: Concluded) {
        let (turn, response) = self.finished(message, &outcomes, &run, tick.as_ref());
        let (client, weak, whole) = (run.request.client_id.clone(), self.weakly(), response.clone());
        let may_wait = self.kernel.reads_by_membership();
        turn.answer_then(outcomes, response, client, caller, true, move |judged| {
            // The request holds its session until its answer is out.
            let _run = run;
            let Some(core) = weak.upgrade() else { return };
            let landed = judged.map(|(view, stream)| (Self::told(&core.kernel, whole, view, caller), stream));
            then(&core, landed.map_err(|refused| dispatch_error(DispatchError::Kernel(refused))));
            if may_wait {
                core.tell_ready();
            }
        });
    }

    /// A request's finished answer, whole (the host makes live items from it). It carries what its caller is told
    /// beside it ([`RuntimeKernel::answer_for`]), made here while the run's identity is still on the response
    /// (EXEC-FIELD-3).
    fn done(&self, response: EventResponse, client: Option<&str>, caller: RequestCaller) -> Result<ServerProgress, ServerRefusal> {
        let view = self.kernel.answer_for(response.clone(), client, caller).map_err(|refused| dispatch_error(DispatchError::Kernel(refused)))?;
        Ok(Self::told(&self.kernel, response, view, caller))
    }

    /// `response` with what its caller is told, `view`, beside it.
    fn told(kernel: &RuntimeKernel, mut response: EventResponse, view: EventResponse, caller: RequestCaller) -> ServerProgress {
        response.client_view = Some(Box::new(view));
        if !caller.wire {
            // The host may hand this answer back as JSON to make its live items (`liveItems`, `liveItemsCompletion`):
            // the name says a viewer's session made the step, for a request that names no client too.
            response.ran_as_ref = kernel.run_ref(&response.ran_as).map(Into::into);
        }
        ServerProgress::Done(response)
    }

    fn next_id(&self) -> u64 {
        let mut next = self.next_flight.lock();
        let id = *next;
        *next += 1;
        id
    }

    /// The refusal for an answer to `flight`, which no dispatch waits as: `DISPATCH_ENDED` when its session's end dropped it.
    fn missing_flight(&self, flight: u64) -> ServerRefusal {
        match self.ended_flights.lock().remove(&flight) {
            Some(session) => ServerRefusal::of(
                Refusal::DISPATCH_ENDED,
                format!("session {session} ended while its dispatch (flight {flight}) was parked"),
            ),
            None => ServerRefusal::of(Refusal::RESUME_REFUSED, format!("no dispatch is waiting as flight {flight}")),
        }
    }

    /// A tick firing's answer: the plan has no case for it, so its response is the tick's own (it never reports a
    /// rejected seed) under the same seal, echo, hops and stamp as a request's.
    fn finish_tick(&self, turn: &crate::kernel::Turn<'_>, run: &RequestRun, trait_name: &str, outcomes: &DispatchOutcomes) -> EventResponse {
        let entity_id = run.request.entity_id.as_deref();
        let mut response = EventResponse::from_process_results(outcomes, "", &run.request.event);
        turn.seal_outcomes(&mut response, outcomes, entity_id, false);
        turn.echo_held_states(&mut response, trait_name, entity_id);
        self.kernel.stamp_hops(&mut response, outcomes);
        turn.withhold_hidden(&mut response, outcomes, entity_id);
        self.kernel.stamp_emitted_sources(&mut response);
        response
    }

    fn refused(failure: RequestFailure) -> ServerRefusal {
        ServerRefusal::from(failure)
    }
}

/// A `gpu/` ask the server holds for the host's installed answerer, as the kernel asked it.
#[derive(Debug, Clone)]
pub struct HeldGpuAsk {
    pub ticket: u64,
    pub op: OsOp,
    pub args: Vec<Value>,
    pub key: Option<String>,
    pub site: Option<CallSiteWire>,
    pub orbital: Option<String>,
}

/// A held ask's deferred completion: the route event the kernel fires and the ticket its payload is held under. The
/// host starts it as an ordinary request naming `heldPayload`.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldGpuCompletion {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orbital: Option<String>,
    pub trait_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    pub event: String,
    pub held_payload: u64,
}

/// The completion of the held ask `ask`: the route event `outcome` fires on its call site, its payload kept by `hold`
/// under the ticket it returns, so the payload never crosses to the host. `None` when the ask has no route for this
/// outcome (EXEC-QUEUE-10). The server and the client role hold their gpu asks through it.
pub(crate) fn held_completion(
    kernel: &RuntimeKernel,
    ask: &HeldGpuAsk,
    outcome: Result<Value, OsError>,
    hold: impl FnOnce(Value) -> u64,
) -> Option<HeldGpuCompletion> {
    let (wire, key) = (ask.site.clone()?, ask.key.as_deref()?);
    let entity_id = wire.entity_id.clone();
    let site = CallSite::from(wire);
    let Some((event, payload, _)) = kernel.completion_route(&site, key, outcome) else {
        kernel.release_ask(key);
        return None;
    };
    Some(HeldGpuCompletion {
        orbital: site.orbital.clone().or_else(|| ask.orbital.clone()),
        trait_name: site.trait_name,
        entity_id,
        event,
        held_payload: hold(payload),
    })
}

#[derive(Debug, Default)]
struct HeldGpu {
    on: bool,
    asks: HashMap<u64, HeldGpuAsk>,
    answers: HashMap<u64, Result<Value, OsError>>,
    /// A completion payload held for its request, with the operation of the step that asked and the host key of the
    /// call it ends.
    payloads: HashMap<u64, (Value, Option<OpId>, Option<Arc<str>>)>,
}

#[cfg(feature = "std")]
/// A host's anchors as it sends them: its home and start directories, its executable's directory and its boot
/// environment.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OsAnchorsWire {
    #[serde(default)]
    home: Option<std::path::PathBuf>,
    #[serde(default)]
    start: Option<std::path::PathBuf>,
    #[serde(default)]
    exe_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    exe: Option<std::path::PathBuf>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
}

/// The row source and config of a server-role kernel whose host answers every ask except the rows `rows` holds: with a
/// source the kernel answers row asks itself.
fn host_answered(rows: Option<Arc<dyn EntitySource>>, scheduler: HostScheduler) -> (Arc<dyn EntitySource>, KernelConfig) {
    let host = Arc::new(HostAnswered);
    let config = KernelConfig {
        environment: RuntimeEnvironment::Server,
        service_handler: Some(host.clone() as Arc<dyn ServiceHandler>),
        substrate_handler: Some(host.clone() as Arc<dyn SubstrateHandler>),
        runtime_rows_in_kernel: true,
        ..KernelConfig::for_role(crate::config::KernelRole::Served, scheduler)
    };
    (rows.unwrap_or(host as Arc<dyn EntitySource>), config)
}

impl EmbeddedServer {
    /// Carry each executed hop's effects on the answers' `transitions`, for a verifier or debugger (P-049); off by default.
    pub fn set_hop_effects(&self, carry: bool) {
        self.kernel.set_hop_effects(carry);
    }

    /// Register an already-resolved schema in a fresh server-role kernel.
    pub fn new(schema: OrbitalSchema, scheduler: HostScheduler) -> Result<Self, EntryError> {
        Self::built(schema, None, crate::config::LoadCheck::default(), None, None, ProgramHalves::Whole, scheduler)
    }

    /// [`Self::new`] on a host that states whether another kernel runs the other half of the program (EXEC-TICK-3) and
    /// which threads run its turns (EXEC-CONC-2). A program's `uses lazy` orbitals load through `lazy` on the first
    /// dispatch that reaches them (EXEC-LOAD-2); without a source a lazy page is the client's to open.
    pub fn with_halves(
        schema: OrbitalSchema,
        halves: ProgramHalves,
        scheduler: HostScheduler,
        lazy: Option<Arc<dyn crate::kernel::lazy::LazySource>>,
    ) -> Result<Self, EntryError> {
        Self::built(schema, lazy, crate::config::LoadCheck::default(), None, None, halves, scheduler)
    }

    /// [`Self::new`] whose kernel answers row asks from `source` itself; service and substrate asks stay the host's.
    pub fn with_source(schema: OrbitalSchema, source: Arc<dyn EntitySource>, scheduler: HostScheduler) -> Result<Self, EntryError> {
        Self::built(schema, None, crate::config::LoadCheck::default(), None, Some(source), ProgramHalves::Whole, scheduler)
    }

    /// [`Self::new`] whose dispatches stamp `@now` from `clock` instead of the wall clock.
    pub fn with_clock(schema: OrbitalSchema, clock: crate::config::DispatchClock, scheduler: HostScheduler) -> Result<Self, EntryError> {
        Self::built(schema, None, crate::config::LoadCheck::default(), Some(clock), None, ProgramHalves::Whole, scheduler)
    }

    /// The entries the schedule this server's kernel follows recorded, as the kernel recorded them
    /// ([`RuntimeKernel::recorded_schedule`]); empty while it follows none.
    #[cfg(feature = "std")]
    pub fn recorded_schedule(&self) -> Vec<crate::kernel::schedule::RecordedEntry> {
        self.kernel.recorded_schedule()
    }

    /// [`Self::new`] whose registration runs the check at load in `load_check` mode (EXEC-LOAD-3).
    pub fn with_load_check(schema: OrbitalSchema, load_check: crate::config::LoadCheck, scheduler: HostScheduler) -> Result<Self, EntryError> {
        Self::built(schema, None, load_check, None, None, ProgramHalves::Whole, scheduler)
    }

    fn built(
        schema: OrbitalSchema,
        lazy: Option<Arc<dyn crate::kernel::lazy::LazySource>>,
        load_check: crate::config::LoadCheck,
        clock: Option<crate::config::DispatchClock>,
        rows: Option<Arc<dyn EntitySource>>,
        halves: ProgramHalves,
        scheduler: HostScheduler,
    ) -> Result<Self, EntryError> {
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        orbital_core_eval::language_loader::preflight().map_err(EntryError::Language)?;
        let (host, config) = host_answered(rows, scheduler);
        let source = host.clone();
        let kernel = RuntimeKernel::new(RuntimeEnvironment::Server, host, KernelConfig { load_check, clock, halves, ..config });
        kernel.answer_calls_by_host();
        kernel.collect_published_live();
        // A wasm build has no process environment to read (std::env::vars panics there).
        #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
        kernel.set_os_anchors(OsAnchors::of_process());
        if let Some(lazy) = lazy {
            kernel.set_lazy_source(lazy);
        }
        kernel
            .register_schema(schema)
            .map_err(EntryError::Register)?;
        let server = Self {
            core: Core::of(kernel),
            source,
            streams: Mutex::new(HashMap::new()),
            live_streams: Mutex::new(HashMap::new()),
            inbound_open: Arc::default(),
        };
        server.core.hear_unposted();
        Ok(server)
    }

    /// Load the lazy files the host read, each with its resolved program, so the requests for their traits run here
    /// (EXEC-LOAD-2): the door of a host that reads files only asynchronously. They are one registration; a file loaded
    /// already is nothing to do, and one that cannot be loaded fails alone: it is answered with why, the rest are taken.
    pub fn load_lazy_files(&self, files: Vec<(String, OrbitalSchema)>) -> Result<Vec<super::wire::RefusedLazyFile>, String> {
        let _call = self.kernel.host_drain();
        let mut refused = Vec::new();
        let mut linked = Vec::new();
        for (file, mut schema) in files {
            match orbital_core_eval::link::link(&mut schema) {
                Ok(_) => linked.push((file, crate::kernel::lazy::LazyProgram { schema })),
                Err(e) => refused.push(super::wire::RefusedLazyFile { file, reason: crate::kernel::KernelError::LinkFailed(e).to_string() }),
            }
        }
        let left = self.kernel.load_lazy_files(linked).map_err(|e| e.to_string())?;
        refused.extend(left.into_iter().map(|(file, e)| super::wire::RefusedLazyFile { file, reason: e.to_string() }));
        Ok(refused)
    }

    /// A server holding this one's registered program and none of its session ([`RuntimeKernel::fork_session`]):
    /// its mounted ticks and locales carry over, nothing a dispatch left does.
    pub fn fork_session(&self) -> Result<Self, EntryError> {
        let _call = self.kernel.host_drain();
        let (host, config) = host_answered(Some(self.source.clone()), self.kernel.config().scheduler);
        let source = host.clone();
        let kernel = self.kernel.fork_session(host, config).map_err(EntryError::ForkSession)?;
        kernel.answer_calls_by_host();
        kernel.collect_published_live();
        let mut server = Self {
            core: Core::of(kernel),
            source,
            streams: Mutex::new(HashMap::new()),
            live_streams: Mutex::new(HashMap::new()),
            inbound_open: Arc::default(),
        };
        server.core.tickets = Arc::clone(&self.core.tickets);
        server.core.traces = Arc::clone(&self.core.traces);
        server.core.hear_unposted();
        Ok(server)
    }

    /// A fresh control program using this app's entity policies; app routes, sessions and grants are not inherited.
    pub fn fork_program(&self, schema: OrbitalSchema) -> Result<Self, EntryError> {
        let _call = self.kernel.host_drain();
        if schema.orbitals.is_empty() {
            return Err(EntryError::NoOrbitals);
        }
        let (host, config) = host_answered(Some(self.source.clone()), self.kernel.config().scheduler);
        let source = host.clone();
        let kernel = self
            .kernel
            .program_context(host, config, schema)
            .map_err(EntryError::ForkProgram)?;
        kernel.answer_calls_by_host();
        kernel.collect_published_live();
        let server = Self {
            core: Core::of(kernel),
            source,
            streams: Mutex::new(HashMap::new()),
            live_streams: Mutex::new(HashMap::new()),
            inbound_open: Arc::default(),
        };
        server.core.hear_unposted();
        Ok(server)
    }

    pub fn kernel(&self) -> &RuntimeKernel {
        &self.kernel
    }

    /// Name the program whose declared credentials this server's credential effects manage
    /// ([`RuntimeKernel::set_managed_program`]).
    pub fn set_managed_program(&self, program: &serde_json::Value) {
        self.kernel.set_managed_program(program);
    }

    /// Declare what the host's row store honours for `entity_type`, as JSON: `query` is a
    /// `QueryCapabilities`, `write` a `WriteCapabilities`; either may be `null` to declare nothing.
    pub fn set_capabilities_json(
        &self,
        entity_type: &str,
        query_json: &str,
        write_json: &str,
    ) -> Result<(), String> {
        let query: Option<crate::row_query::QueryCapabilities> =
            orbital_core_base::json_value::parse_deep_json(query_json, "query_json")?;
        let write: Option<crate::row_query::WriteCapabilities> =
            orbital_core_base::json_value::parse_deep_json(write_json, "write_json")?;
        if let Some(q) = query {
            self.kernel.set_query_capabilities(entity_type, q);
        }
        if let Some(w) = write {
            self.kernel.set_write_capabilities(entity_type, w);
        }
        Ok(())
    }

    /// Put `rows` into the kernel's own store for `entity_type`, each under its `id`: how a host or a test
    /// gives a `[runtime]` entity rows, which are never a host ask.
    pub fn seed_rows(&self, entity_type: &str, rows: &[Value]) -> Result<(), String> {
        let _call = self.kernel.host_drain();
        let rows = self.kernel.new_rows(entity_type, rows);
        if let Some(misfit) = self.kernel.rows_misfit(entity_type, &rows) {
            return Err(format!("seed_rows: {misfit}"));
        }
        for row in &rows {
            let id = row.get_path("id");
            let id = id
                .as_deref()
                .and_then(Value::as_str)
                .ok_or_else(|| format!("seed_rows: a {entity_type} row has no string id"))?;
            self.kernel.entity_source().write(entity_type, id, row)?;
        }
        Ok(())
    }

    /// One pass of the tick clock at monotonic `now_ms`: the `(orbital, trait, tick)` triples due now that this server
    /// runs, the `[background]` ticks and those of a trait some client has mounted ([`Self::mount_client`]). The host
    /// starts each as a `runTick` request to the orbital named. Same selection as the kernel's clock
    /// ([`RuntimeKernel::due_ticks_at`]) for `[background]` ticks.
    pub fn tick_pass(&self, now_ms: u64) -> BTreeMap<String, Vec<FiredTick>> {
        let _call = self.kernel.host_drain();
        let due = self.kernel.due_ticks_at(now_ms, || Calendar::at(self.kernel.clock_now() as i64));
        let mut by_orbital: BTreeMap<String, Vec<FiredTick>> = BTreeMap::new();
        for crate::tick_clock::TickRef { trait_name, tick } in due {
            let Some(orbital) = self.kernel.tick_orbital(&trait_name, &tick) else { continue };
            let orbital = orbital.as_str();
            let entry = FiredTick { trait_name: trait_name.to_string(), tick: tick.to_string() };
            match by_orbital.get_mut(orbital) {
                Some(ticks) => ticks.push(entry),
                None => {
                    by_orbital.insert(orbital.to_string(), vec![entry]);
                }
            }
        }
        by_orbital
    }

    /// The one fact a host's clock needs (P-058 step 11 W7, W10): how many milliseconds after monotonic `now_ms` the
    /// next [`Self::wake`] can hand it anything, the declared ticks and the armed deadlines alike;
    /// `None` while nothing is due ever. A host sleeps until then, and asks again after each request it posts.
    pub fn next_wake_in_ms(&self, now_ms: u64) -> Option<u64> {
        let _call = self.kernel.host_drain();
        self.due_in_ms(now_ms)
    }

    /// One wake of the program's clock at monotonic `now_ms`: the ticks due ([`Self::tick_pass`]), the live items the
    /// kernel published, the completions a reply or a timeout released, and the next wake.
    pub fn wake(&self, now_ms: u64) -> Wake {
        let _call = self.kernel.host_drain();
        let ticks = self.tick_pass(now_ms);
        self.wake_guests();
        let relayed = self.take_relayed();
        let completions = self
            .released_completions()
            .into_iter()
            .map(|(_, orbital, mut request, booked)| {
                let scratch = booked.answers.as_deref().and_then(|key| self.scratch_of(key));
                self.mint_booked(&orbital, &mut request, booked);
                self.keep_in(&request, scratch);
                CompletionRequestWire { orbital, request }
            })
            .collect();
        self.tell_ready();
        Wake { ticks, relayed, completions, next_wake_in_ms: self.next_wake_in_ms(now_ms) }
    }

    /// The items the kernel published, taken once. Every driver of [`Self::next_wake_in_ms`] takes them here; the host
    /// relays each through [`Self::live_release`].
    pub(super) fn take_relayed(&self) -> Vec<crate::effects::LiveBroadcastItem> {
        self.kernel.take_published_live()
    }

    /// The hosted guests' due ticks, where this build keeps no clock of its own for them.
    pub(super) fn wake_guests(&self) {
        #[cfg(not(all(feature = "std", not(target_arch = "wasm32"))))]
        self.kernel.guests_wake();
    }

    /// One wake of the program's clock at `now_ms` as what the host starts: each due tick as the `runTick` request the
    /// kernel builds for the orbital that keys it, the published live items, the released completions, and
    /// the next wake. The host evaluates these through its ask loop and decides nothing about what is due.
    pub fn drive_due(&self, now_ms: u64) -> DriveDue {
        let woke = self.wake(now_ms);
        let requests = woke
            .ticks
            .into_iter()
            .map(|(orbital, fired)| {
                let requests = fired
                    .iter()
                    .map(|fired| {
                        let mut request = tick_request(fired);
                        self.mint(&orbital, &mut request, Some(Minted::Boot), None);
                        request
                    })
                    .collect();
                (orbital, requests)
            })
            .collect();
        DriveDue { requests, relayed: woke.relayed, completions: woke.completions, next_wake_in_ms: woke.next_wake_in_ms }
    }

    /// [`Self::drive_due`] as JSON.
    pub fn drive_due_json(&self, now_ms: u64) -> Result<String, String> {
        to_js_readable_json(&self.drive_due(now_ms))
    }

    /// The delivery whose handler event the host just evaluated: `answered` hears its answer, now or once a later
    /// [`Self::inbound_settle`] makes it due. The host's wake timer already names the instant the next tick is due.
    pub fn inbound_hold(&self, route: orbital_core_base::inbound::InboundRoute, emitted: Vec<crate::kernel::contract_query::EmittedEventQuery>, error: Option<String>, now_ms: u64, answered: InboundAnswered) {
        let _call = self.kernel.host_drain();
        let id = {
            let mut open = self.inbound_open.lock();
            open.next += 1;
            let id = open.next;
            open.open.insert(id, OpenInbound { route, emitted, error, answered });
            id
        };
        self.judge_inbound(vec![id], None, now_ms);
    }

    /// What the host's wake evaluated (`emitted`, the events the due ticks emitted) is added to every open delivery; those
    /// whose answer is now due are answered. `failure` is why one of those ticks failed: a delivery `emitted` does not
    /// answer is closed with it.
    pub fn inbound_settle(&self, emitted: &[crate::kernel::contract_query::EmittedEventQuery], failure: Option<&str>, now_ms: u64) {
        let _call = self.kernel.host_drain();
        let ids = {
            let mut open = self.inbound_open.lock();
            for delivery in open.open.values_mut() {
                delivery.emitted.extend(emitted.iter().cloned());
            }
            open.open.keys().copied().collect()
        };
        self.judge_inbound(ids, failure.map(str::to_string), now_ms);
    }

    /// Answer those of `ids` that are due. Whether a `[background]` tick may still answer one is read by the program's own
    /// message, which this thread does not wait for.
    fn judge_inbound(&self, ids: Vec<u64>, failure: Option<String>, now_ms: u64) {
        let open = self.inbound_open.lock();
        let unanswered = ids.iter().filter_map(|id| open.open.get(id)).any(|delivery| !inbound_answered(&delivery.route, &delivery.emitted, delivery.error.as_deref()));
        drop(open);
        if !unanswered {
            close_inbound(&self.inbound_open, &ids, failure.as_deref(), Ok(false));
        } else {
            let (open, core) = (Arc::clone(&self.inbound_open), self.weakly());
            self.kernel.when_background_tick_read(Box::new(move |read| {
                let tick_may_answer = read.map_err(|refused| refused.to_string()).map(|awaited| awaited && core.upgrade().is_some_and(|core| core.due_in_ms(now_ms).is_some()));
                close_inbound(&open, &ids, failure.as_deref(), tick_may_answer);
            }));
            self.settle_after(());
        }
    }

    /// [`Self::inbound_hold`] over JSON: `{ route, emitted, error? }` in; `answered` hears the answer as JSON.
    pub fn inbound_hold_json(&self, hold_json: &str, now_ms: u64, answered: Box<dyn FnOnce(Result<String, String>) + Send>) -> Result<(), String> {
        let hold: InboundHoldQuery = orbital_core_base::json_value::parse_deep_json(hold_json, "hold_json")?;
        self.inbound_hold(hold.route, hold.emitted, hold.error, now_ms, Box::new(move |answer| answered(answer.and_then(|answer| to_js_readable_json(&answer)))));
        Ok(())
    }

    /// [`Self::inbound_settle`] over JSON: `{ emitted, failure? }` in.
    pub fn inbound_settle_json(&self, settle_json: &str, now_ms: u64) -> Result<(), String> {
        let settle: InboundSettleQuery = orbital_core_base::json_value::parse_deep_json(settle_json, "settle_json")?;
        self.inbound_settle(&settle.emitted, settle.failure.as_deref(), now_ms);
        Ok(())
    }

    fn take_released(&self) -> Vec<Released> {
        self.kernel.expire_host_reply_waits();
        std::mem::take(&mut *self.released.lock())
    }

    /// The released completions as `(key, orbital, request, authority)`, for a port that starts them itself.
    pub(super) fn released_completions(&self) -> Vec<(String, String, EventRequest, Booked)> {
        self.take_released()
            .into_iter()
            .map(|released| {
                let target = released.request.target_trait.as_deref();
                let program = released.program || target.is_some_and(|trait_name| self.kernel.completion_is_programs(trait_name, &released.key));
                let outside = released.outside || target.is_some_and(|trait_name| self.kernel.completion_is_outside(trait_name, &released.key));
                let booked = Booked { minted: Minted::completion(outside, program), op: released.op, answers: Some(Arc::from(released.key.as_str())), keyless: None };
                (released.key, released.orbital, released.request, booked)
            })
            .collect()
    }

    /// The operation of the step that made the keyed ask `key`; looked up only while someone reads hops.
    fn asked_op(&self, key: &str) -> Option<OpId> {
        self.kernel.hop_clock()?;
        self.kernel.asked_op(key)
    }

    /// Name a request the kernel made by a ticket: posted back, the copy kept here runs, once.
    fn mint(&self, orbital: &str, request: &mut EventRequest, minted: Option<Minted>, op: Option<OpId>) {
        self.mint_booked(orbital, request, Booked { minted, op, answers: None, keyless: None });
    }

    /// The scratch session the step that made the keyed ask `key` ran in.
    fn scratch_of(&self, key: &str) -> Option<String> {
        let session = crate::resumable::call_key_session(key).flatten()?;
        self.kernel.is_scratch_session(session).then(|| session.to_string())
    }

    /// The kept copy of the completion `minted` names runs in `scratch`, the session that made its ask (EXEC-DIST-9);
    /// the host's copy names none.
    fn keep_in(&self, minted: &EventRequest, scratch: Option<String>) {
        let (Some(ticket), Some(scratch)) = (minted.held_payload, scratch) else { return };
        if let Some(made) = self.tickets.lock().minted.get_mut(&ticket) {
            made.request.client_id.get_or_insert(scratch);
        }
    }

    fn mint_booked(&self, orbital: &str, request: &mut EventRequest, booked: Booked) {
        let mut tickets = self.tickets.lock();
        let ticket = tickets.next_id();
        tickets.minted.insert(ticket, MintedRequest { orbital: orbital.to_string(), request: request.clone(), booked });
        request.held_payload = Some(ticket);
    }

    /// Whether the program declares any tick: a host runs its timer only then.
    pub fn declares_ticks(&self) -> bool {
        self.kernel.declares_ticks()
    }

    /// Stop the tick clock; declared ticks and their phase are kept.
    pub fn tick_pause(&self) {
        self.kernel.tick_pause();
    }

    /// Restart the tick clock; the paused span is never counted.
    pub fn tick_resume(&self) {
        self.kernel.tick_resume();
    }

    /// Whether the tick clock is stopped.
    pub fn tick_paused(&self) -> bool {
        self.kernel.tick_paused()
    }

    /// This host holds the circuit state ([`RuntimeKernel::set_stateful`]).
    pub fn set_stateful(&self, stateful: bool) {
        self.kernel.set_stateful(stateful);
    }

    /// `client` has mounted `traits` of `orbital`: their mount-scoped ticks fire while any client holds them. A request
    /// derives this itself ([`Self::start`]); a host calls it for a mount it makes outside a request.
    pub fn mount_client(&self, client: &str, orbital: &str, traits: Vec<String>) {
        let _call = self.kernel.host_drain();
        self.kernel.mount_client(client, orbital, traits);
    }

    /// `client` has unmounted `traits` of `orbital`.
    pub fn unmount_client(&self, client: &str, orbital: &str, traits: Vec<String>) {
        let _call = self.kernel.host_drain();
        self.kernel.unmount_client(client, orbital, traits);
    }

    /// `client` is gone: everything it had mounted is released. A session the kernel frees (EXEC-DIST-9) releases its
    /// client the same way.
    pub fn release_client(&self, client: &str) {
        let _call = self.kernel.host_drain();
        self.kernel.release_client(client);
    }

    /// The kernel's mounts for a host start on `side` (EXEC-ENDPOINT-3).
    pub fn boot_mounts(&self, side: orbital_core_base::protocols::ProtocolSide) -> Vec<crate::effects::response::MountSeed> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.boot_mounts(side)
    }

    /// The answer to one [`crate::kernel::contract_query::ContractQuery`] about the registered program, as JSON.
    pub fn contract_query(&self, query: crate::kernel::contract_query::ContractQuery) -> Result<serde_json::Value, String> {
        let _call = self.kernel.host_drain();
        self.kernel.contract_query(query)
    }

    /// The kernel's mounts for a client opening `route_path` (EXEC-ENDPOINT-3).
    pub fn page_circuit(&self, page: Option<&str>, route: Option<&str>) -> Result<crate::kernel::page_circuit::PageCircuit, String> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.page_circuit(page, route)
    }

    pub fn route_mounts(&self, route_path: &str) -> Vec<crate::effects::response::MountSeed> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.route_mounts(route_path)
    }

    /// Add traits to the current mount without dropping those already mounted.
    pub fn mount(&self, traits: Vec<String>) {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.mount_traits(traits);
    }

    /// A new mount replacing the previous one.
    pub fn remount(&self, traits: Vec<String>) {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn.remount_traits(traits);
    }

    /// The state a trait instance holds: its current one, or its initial one while nothing has touched it (a trait that has
    /// not mounted yet is at its initial state, as the whole-orbital `states` of a response says); `""` for a trait the
    /// program does not declare.
    pub fn get_state(&self, trait_name: &str, entity_id: Option<&str>) -> String {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.program_turn();
        turn
            .held_states(&[trait_name.to_string()], entity_id)
            .remove(trait_name)
            .unwrap_or_default()
    }

    /// How many dispatches are waiting on the host.
    pub fn in_flight(&self) -> usize {
        self.flights.lock().len() + self.resolves.lock().len()
    }

    /// Forget a dispatch the host gave up on.
    pub fn abandon(&self, flight: u64) -> bool {
        let _call = self.kernel.host_drain();
        let ended = self.ended_flights.lock().remove(&flight).is_some();
        let parked = self.flights.lock().remove(&flight);
        let resolving = self.resolves.lock().remove(&flight);
        let dropped = parked.is_some() || resolving.is_some() || ended;
        drop((parked, resolving));
        self.settle_after(dropped)
    }

    /// Drop every parked dispatch whose session ended while it waited, with the process hold it kept (EXEC-DIST-9,
    /// EXEC-CONC-9a): the work queued behind it runs, and the host's later answer to it is refused.
    fn drop_ended_flights(&self) {
        self.traces.close_ended(|session| self.kernel.session_ended(session));
        let dropped: Vec<(u64, String, Flight)> = {
            let mut flights = self.flights.lock();
            let ended: Vec<(u64, String)> = flights
                .iter()
                .filter_map(|(id, flight)| {
                    flight.owed.scope().session.filter(|session| self.kernel.session_ended(session)).map(|session| (*id, session))
                })
                .collect();
            ended.into_iter().filter_map(|(id, session)| flights.remove(&id).map(|flight| (id, session, flight))).collect()
        };
        if dropped.is_empty() {
            return;
        }
        let mut ended = self.ended_flights.lock();
        for (id, session, _) in &dropped {
            ended.insert(*id, session.clone());
        }
        drop(ended);
        let sessions: Vec<String> = dropped.iter().map(|(_, session, _)| session.clone()).collect();
        for session in sessions {
            self.kernel.run_session_end(&session);
        }
        drop(dropped);
    }

    /// `reference` resolved for the session `client_id` names (the program session with none) against the
    /// host-answered store (EXEC-RENDER-3): the ids that still match its query and the `@read` of that session's
    /// identity (EXEC-IDENTITY-1), a missing or hidden row omitted and `total` re-counted. Each read is a request the
    /// host answers, as in a dispatch; resume the flight with [`Self::resume_resolve`].
    pub fn resolve_rows(
        &self,
        reference: &RowSetRef,
        client_id: Option<&str>,
    ) -> Result<ServerResolve, ServerRefusal> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.host_turn(client_id);
        let _admitted = turn.admit_or_refuse(client_id, false, false).map_err(Core::refused)?;
        let progress = turn
            .start_resolve_rows(reference, client_id)
            .map_err(dispatch_error)?;
        Ok(self.settle_resolve(progress))
    }

    /// Every row of `entity` as `viewer` (`None`: no viewer) reads it: the store's rows, asked of the host, narrowed by
    /// the entity's declared `@read`. Resume the flight with [`Self::resume_resolve`].
    pub fn read_entity_rows(
        &self,
        entity: &str,
        viewer: Option<&serde_json::Value>,
    ) -> Result<ServerResolve, ServerRefusal> {
        let _call = self.kernel.host_drain();
        let turn = self.kernel.host_turn(None);
        let _admitted = turn.admit_or_refuse(None, false, false).map_err(Core::refused)?;
        let progress = turn.start_read_service_rows(entity, viewer).map_err(dispatch_error)?;
        Ok(self.settle_resolve(progress))
    }

    /// Go on with a resolve `flight`, given an answer to each request it is waiting on.
    pub fn resume_resolve(
        &self,
        flight: u64,
        replies: Vec<IoReply>,
    ) -> Result<ServerResolve, ServerRefusal> {
        let _call = self.kernel.host_drain();
        let continuation = self
            .resolves
            .lock()
            .remove(&flight)
            .ok_or_else(|| ServerRefusal::of(Refusal::RESUME_REFUSED, format!("no resolve is waiting as flight {flight}")))?;
        let turn = self.kernel.host_turn(continuation.session.as_deref());
        let progress = turn
            .resume_resolve_rows(continuation, replies)
            .map_err(dispatch_error)?;
        Ok(self.settle_resolve(progress))
    }

    /// Run `wake` once resolve `flight`, which awaited no host request, has the reply it is parked on: at once when it has. The kernel's wake: the
    /// host resumes the flight when told. `false` when no resolve waits as `flight`.
    pub fn when_resolve_ready(&self, flight: u64, wake: Box<dyn FnOnce() + Send>) -> bool {
        let call = {
            let resolves = self.resolves.lock();
            let Some(continuation) = resolves.get(&flight) else { return false };
            continuation.awaited_call().cloned()
        };
        // Registered off the lock: a reply that has landed runs `wake` at once.
        match call {
            Some(call) => call.when_ready(wake),
            None => wake(),
        }
        true
    }

    /// [`Self::resolve_rows`] over JSON: the reference in, a `ResolveProgressWire` out.
    pub fn resolve_rows_json(&self, ref_json: &str, client_id: Option<&str>) -> Result<String, ServerRefusal> {
        let reference: RowSetRef =
            orbital_core_base::json_value::parse_deep_json(ref_json, "ref_json").map_err(ServerRefusal::invalid)?;
        let progress = self.resolve_rows(&reference, client_id)?;
        to_js_readable_json(&ResolveProgressWire::from(&progress)).map_err(ServerRefusal::from)
    }

    /// [`Self::read_entity_rows`] over JSON: the viewer's `UserContext` (empty: none) in, a `ResolveProgressWire` out.
    pub fn read_entity_rows_json(&self, entity: &str, viewer_json: Option<&str>) -> Result<String, ServerRefusal> {
        let viewer: Option<serde_json::Value> = match viewer_json {
            Some(json) => Some(orbital_core_base::json_value::parse_deep_json(json, "viewer_json").map_err(ServerRefusal::invalid)?),
            None => None,
        };
        let progress = self.read_entity_rows(entity, viewer.as_ref())?;
        to_js_readable_json(&ResolveProgressWire::from(&progress)).map_err(ServerRefusal::from)
    }

    /// [`Self::resume_resolve`] over JSON: the answers (`IoReplyWire[]`) in, a `ResolveProgressWire` out.
    pub fn resume_resolve_json(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        let replies: Vec<IoReplyWire> =
            orbital_core_base::json_value::parse_deep_json(replies_json, "replies_json").map_err(ServerRefusal::invalid)?;
        let progress =
            self.resume_resolve(flight, replies.into_iter().map(IoReply::from).collect())?;
        to_js_readable_json(&ResolveProgressWire::from(&progress)).map_err(ServerRefusal::from)
    }

    fn settle_resolve(&self, progress: ResolveProgress) -> ServerResolve {
        match progress {
            ResolveProgress::Done(page) => ServerResolve::Done(page),
            ResolveProgress::Await {
                continuation,
                requests,
            } => {
                let flight = self.next_id();
                self.resolves.lock().insert(flight, continuation);
                ServerResolve::Await { flight, requests }
            }
        }
    }

    /// Start `request` against `orbital`. A delegated leg (`traits` / `entityByTrait`) first seeds the client's
    /// states and rows. A mount batch seeds each lifecycle event; otherwise the target is `targetTrait`, else
    /// every declared trait of `traits`, else every trait of the orbital whose held state handles the event.
    ///
    /// While a dispatch parked on a host ask holds the request's process, or earlier requests still wait for it, the
    /// request is queued behind them and answered `Queued`; the host starts nothing itself (EXEC-CONC-2). A request for
    /// another process starts at once.
    pub fn start(&self, orbital: &str, request: EventRequest) -> Result<ServerProgress, ServerRefusal> {
        self.start_as(orbital, request, RequestCaller::default())
    }

    /// [`Self::start`] for a client's request: the kernel admits only an event the client side can produce or a declared
    /// external input (G-CROSS-959). What the client is told is the answer's `clientView`; the answer beside it is the
    /// host's own.
    pub fn start_client(&self, orbital: &str, request: EventRequest) -> Result<ServerProgress, ServerRefusal> {
        self.start_as(orbital, request, RequestCaller { client: Some(true), ..RequestCaller::default() })
    }

    /// [`Self::start`] for a caller the request does not describe: `input` admits only a declared external input of the
    /// request's trait, `wire` is a browser's request (EXEC-DIST). The kernel's `open_request` refuses what it refuses.
    pub fn start_as(&self, orbital: &str, request: EventRequest, caller: RequestCaller) -> Result<ServerProgress, ServerRefusal> {
        self.start_minted(orbital, request, caller, Booked::from(None))
    }

    /// [`Self::start`] for one of [`Self::boot_requests`], posted by the kernel's own host port.
    pub(super) fn start_boot(&self, orbital: &str, request: EventRequest) -> Result<ServerProgress, ServerRefusal> {
        self.start_minted(orbital, request, RequestCaller::default(), Booked::from(Some(Minted::Boot)))
    }

    /// [`Self::start`] for one of [`Self::released_completions`], with the authority the kernel recorded for its ask.
    pub(super) fn start_released(&self, orbital: &str, request: EventRequest, authority: impl Into<Booked>) -> Result<ServerProgress, ServerRefusal> {
        self.start_minted(orbital, request, RequestCaller::default(), authority.into())
    }

    fn start_minted(&self, orbital: &str, mut request: EventRequest, caller: RequestCaller, mut booked: Booked) -> Result<ServerProgress, ServerRefusal> {
        let _call = self.kernel.host_drain();
        let mut kept_orbital = None;
        if let Some(ticket) = request.held_payload.take() {
            // Refused before anything is taken: tickets are guessable.
            if caller.wire || caller.channel() != crate::effects::response::RequestChannel::Program {
                let refusal = ServerRefusal::of(Refusal::INVALID_REQUEST, "`heldPayload` is the kernel's own: a client or an input names none".to_string());
                return Err(self.refused_in_place(request.client_id.zip(request.order), refusal));
            }
            let made = self.tickets.lock().minted.remove(&ticket);
            match made {
                Some(made) => {
                    let (asked_under, locale) = (request.asked_under, request.locale.take());
                    request = made.request;
                    request.asked_under = asked_under;
                    // A browser host stamps its page's locale on a request that names none.
                    request.locale = request.locale.or(locale);
                    booked = made.booked;
                    kept_orbital = Some(made.orbital);
                }
                None => {
                    let held = self.held.lock().payloads.remove(&ticket);
                    let (payload, op, answers) = held.ok_or_else(|| ServerRefusal::of(Refusal::INVALID_REQUEST, format!("no completion payload is held as {ticket}")))?;
                    request.payload = Some(payload);
                    booked.op = op;
                    booked.answers = answers;
                }
            }
        }
        let orbital = kept_orbital.as_deref().unwrap_or(orbital);
        self.drop_ended_flights();
        let process = request.client_id.clone();
        if let Some(asker) = request.asked_under {
            if self.flights.lock().get(&asker).is_some_and(|f| f.holds_process() && f.owed.scope().session == process) {
                let refusal = ServerRefusal::of(Refusal::DISPATCH_NO_REPLY, format!("a dispatch made while answering dispatch #{asker}'s host asks runs in the process that dispatch holds until this answer: it would wait on itself (EXEC-CONC-2)"));
                self.release_booked(&booked);
                return Err(self.refused_in_place(process.zip(request.order), refusal));
            }
        }
        if let Some(heard) = self.kernel.page_says(&request) {
            self.release_booked(&booked);
            let answer = Core::told(&self.kernel, heard.clone(), heard, caller);
            let answer = self.settle_after(Ok((answer, Stream::new())));
            return self.publish(answer);
        }
        if let (Some(place), Some(client)) = (request.order.clone(), process.as_deref()) {
            let orbital = orbital.to_string();
            return self.start_in_order(&place, client, RuntimeKernel::request_mounts(&request), booked, move |core, message, next, ticket, booked| {
                core.start_kept(Some(message), &orbital, (request, caller), Some(ticket), booked, Some(next))
            });
        }
        let mut pending = Some((request, caller));
        let ticket = std::cell::Cell::new(0);
        let posted = self.kernel.host_run_or_post(process.as_deref(), || {
            let (request, caller) = pending.take().expect("a start is prepared once");
            let turn = self.kernel.host_turn(process.as_deref());
            let admitted = {
                let _program = booked.minted.filter(|minted| minted.steps_as_program()).map(|_| turn.enter_program_step(true));
                turn.admit_or_refuse(process.as_deref(), RuntimeKernel::request_mounts(&request), caller.wire).map_err(Core::refused)?
            };
            ticket.set(self.next_id());
            Ok(self.waiting_work(ticket.get(), orbital.to_string(), request, caller, admitted, booked.clone()))
        });
        // Published after the settle: a callback told during it may drive, and this call's stream is the one left to read.
        match (posted, pending) {
            (Err(refusal), _) => {
                self.release_booked(&booked);
                self.settle_after(Err(refusal))
            }
            (Ok(crate::kernel::owners::HostSlot::Posted), _) => self.settle_after(Ok(ServerProgress::Queued { ticket: ticket.get() })),
            (Ok(crate::kernel::owners::HostSlot::Free(claim)), Some((request, caller))) => {
                let started = self.start_now(None, orbital, request, caller, None, booked);
                drop(claim);
                let started = self.settle_after(started);
                self.publish(started)
            }
            (Ok(crate::kernel::owners::HostSlot::Free(_)), None) => unreachable!("a free process prepares nothing"),
        }
    }

    /// Start a request its client kernel numbered in its place ([`RuntimeKernel::open_in_order`]): answered here when its
    /// turn came and it landed within this call, else `Queued` under a ticket, as one whose process is held is.
    /// `start` runs it, keeping the client's next request until its own work is in the session's mailbox.
    fn start_in_order(
        &self,
        place: &RequestPlace,
        client: &str,
        mounts: bool,
        booked: Booked,
        start: impl FnOnce(&Core, &crate::kernel::Turn<'_>, NextRequest, u64, Booked) -> Landed + Send + 'static,
    ) -> Result<ServerProgress, ServerRefusal> {
        let ticket = self.next_id();
        let core = self.weakly();
        let numbered = NumberedRequest::new(mounts, move |opening| {
            let Some(core) = core.upgrade() else { return };
            let (message, next) = match opening {
                Ok(opening) => opening,
                Err(refused) => {
                    core.release_booked(&booked);
                    core.answer_ready(ticket, Err(Core::refused(refused)));
                    return core.tell_ready();
                }
            };
            let started = start(&core, message, next, ticket, booked);
            if !matches!(started, Ok((ServerProgress::Queued { .. }, _))) {
                core.answer_ready(ticket, started);
                core.tell_ready();
            }
        });
        self.kernel.open_in_order(client, place, numbered);
        self.kernel.settle_host_work();
        let landed = {
            let mut ready = self.ready.lock();
            let at = ready.iter().position(|(answered, ..)| *answered == ticket);
            at.and_then(|at| ready.remove(at))
        };
        self.tell_ready();
        match landed {
            Some((_, answer, stream)) => self.publish(answer.map(|progress| (progress, stream))),
            None => Ok(ServerProgress::Queued { ticket }),
        }
    }

    /// `refusal`, answered to a request that stated its place: the ones its client made after it do not wait for it.
    fn refused_in_place(&self, stated: Option<(String, RequestPlace)>, refusal: ServerRefusal) -> ServerRefusal {
        if let Some((client, place)) = stated {
            let _call = self.kernel.host_drain();
            self.kernel.answered_at_the_door(&client, &place);
            return self.settle_after(refusal);
        }
        refusal
    }

    /// The requests a host start on `side` runs (EXEC-ENDPOINT-3): the kernel's boot mounts, one mount batch per owning
    /// orbital in the order the kernel lists them, on the frame `entity_id`. The host sends them and chooses nothing.
    pub fn boot_requests(&self, side: orbital_core_base::protocols::ProtocolSide, entity_id: Option<&str>) -> Vec<(String, EventRequest)> {
        let _call = self.kernel.host_drain();
        let seeds = self.kernel.program_turn().boot_mounts(side);
        let mut requests = self.mount_requests(seeds, entity_id);
        for (orbital, request) in &mut requests {
            self.mint(orbital, request, Some(Minted::Boot), None);
        }
        requests
    }

    /// The requests a client opening `route_path` sends: the route's mounts, one batch per owning orbital. The host sends
    /// them and groups nothing.
    pub fn route_requests(&self, route_path: &str) -> Vec<(String, EventRequest)> {
        let _call = self.kernel.host_drain();
        let seeds = self.kernel.program_turn().route_mounts(route_path);
        self.mount_requests(seeds, None)
    }

    /// `seeds` as one mount request per owning orbital, in the order the seeds list them.
    fn mount_requests(&self, seeds: Vec<crate::effects::response::MountSeed>, entity_id: Option<&str>) -> Vec<(String, EventRequest)> {
        let mut batches: Vec<(String, Vec<crate::effects::response::MountSeed>)> = Vec::new();
        for seed in seeds {
            let Some(orbital) = self.kernel.orbital_of_trait(&seed.r#trait) else {
                tracing::error!(target: orbital_core_base::logging::ns::RUNTIME_KERNEL, trait_name = %seed.r#trait, "a mount names a trait no orbital declares");
                continue;
            };
            match batches.iter_mut().find(|(owner, _)| *owner == orbital) {
                Some((_, seeds)) => seeds.push(seed),
                None => batches.push((orbital, vec![seed])),
            }
        }
        batches
            .into_iter()
            .map(|(orbital, mount)| {
                let event = mount.first().map_or("INIT", |seed| seed.event.as_str()).to_string();
                let request = EventRequest { event, mount: Some(mount), entity_id: entity_id.map(str::to_string), payload: Some(Value::object(orbital_core_base::value::ValueMap::new())), ..Default::default() };
                (orbital, request)
            })
            .collect()
    }

    /// The request a deferred keyed ask's outcome starts (EXEC-QUEUE-10): the event its call site routes, at the trait and
    /// frame that made the call, for the tab and locale the asking dispatch served (the asker the kernel stamped on the
    /// ask). `None` when the site declares no route for the outcome or its trait has no orbital.
    pub fn completion_request(&self, completion: CompletionWire) -> Result<Option<(String, EventRequest)>, String> {
        let _call = self.kernel.host_drain();
        let mut completion = completion;
        let mut program = completion.asked().is_some_and(|(trait_name, key)| self.kernel.completion_is_programs(trait_name, key));
        let mut outside = completion.asked().is_some_and(|(trait_name, key)| self.kernel.completion_is_outside(trait_name, key));
        // A subscription's item is a root; every other keyed completion is its asker's work.
        let mut asker_op = match &completion {
            CompletionWire::Message { key, .. } => self.kernel.root_op().map(|op| if self.traces.holds(key) { op.untraced() } else { op }),
            CompletionWire::Substrate { key, op, args, .. } if orbital_core_base::runs_on::is_trace_subscription(op, args) => {
                self.traces.close(key);
                self.kernel.root_op().map(OpId::untraced)
            }
            _ => completion.asked().and_then(|(_, key)| self.asked_op(key)),
        };
        let mut keyless = None;
        let mut scratch = completion.asked().and_then(|(_, key)| self.scratch_of(key));
        // A keyless call is the kernel's record, never what the host echoes beside the reference.
        if let CompletionWire::Call { site, key: None, .. } = &mut completion {
            if let Some(ask_ref) = site.ask_ref {
                let kept = self.tickets.lock().asked.remove(&ask_ref).ok_or_else(|| format!("no keyless call is asked as askRef {ask_ref}"))?;
                *site = kept.site;
                keyless = kept.record;
                scratch = kept.scratch;
                program = kept.program;
                outside = kept.outside;
                asker_op = kept.op;
            }
        }
        // The keyed call this completion ends; a stream's item ends none.
        let answers: Option<Arc<str>> = match &completion {
            CompletionWire::Message { .. } => None,
            CompletionWire::Os { key, .. } | CompletionWire::Substrate { key, .. } => Some(Arc::from(key.as_str())),
            CompletionWire::Call { key, .. } => key.as_deref().map(Arc::from),
        };
        let waited = match &completion {


            CompletionWire::Substrate { site, key, op, args, outcome } => {
                self.kernel.reply_gate(key).map(|gate| self.waited_completion(&gate, site, (key, asker_op), op, args, outcome.clone().into()))
            }
            _ => None,
        };
        let made = match waited {
            Some(made) => made,
            None => {
                let ended = Booked { answers: answers.clone(), keyless: keyless.clone(), ..Booked::from(None) };
                let fired = completion.fired().inspect_err(|_| self.release_booked(&ended))?;
                let made = fired.and_then(|(site, (event, payload))| self.fired_request(site, event, payload));
                // No route: no step comes, so the call ends here.
                if made.is_none() {
                    self.release_booked(&ended);
                }
                made
            }
        };
        Ok(made.map(|(orbital, mut request)| {
            self.mint_booked(&orbital, &mut request, Booked { minted: Minted::completion(outside, program), op: asker_op, answers, keyless });
            self.keep_in(&request, scratch);
            (orbital, request)
        }))
    }

    /// The completion of a call that waits for a reply: its request now when the reply is already in, else kept until a
    /// wake releases it.
    fn waited_completion(
        &self,
        gate: &Arc<CallGate>,
        site: &CallSiteWire,
        (key, asked_by): (&str, Option<OpId>),
        op: &str,
        args: &[Value],
        outcome: Result<Value, super::wire::SubstrateFailureWire>,
    ) -> Option<(String, EventRequest)> {
        let outcome = outcome.map_err(|failure| crate::agent_ports::failure_payload(&crate::effects::executor::SubstrateFailure { message: failure.message, errors: failure.errors }));
        let orbital = site.orbital.clone().or_else(|| self.kernel.orbital_of_trait(&site.trait_name))?;
        let released = Arc::clone(&self.released);
        let outside = self.kernel.completion_is_outside(&site.trait_name, key);
        let (at, to, call, asked, given) = (site.clone(), orbital.clone(), key.to_string(), op.to_string(), args.to_vec());
        let kernel = Arc::downgrade(&self.kernel);
        let resume = Box::new(move |outcome: Result<Value, Value>| {
            if let Some((orbital, request)) = replied_request(to, at, &call, &asked, &given, outcome) {
                released.lock().push(Released { key: call, orbital, request, program: false, outside, op: asked_by });
                if let Some(kernel) = kernel.upgrade() {
                    kernel.owe_host();
                }
            }
        });
        let outcome = self.kernel.answer_host_wait(gate, outcome, resume)?;
        replied_request(orbital, site.clone(), key, op, args, outcome)
    }

    fn fired_request(&self, site: CallSiteWire, event: String, payload: Value) -> Option<(String, EventRequest)> {
        let orbital = site.orbital.clone().or_else(|| self.kernel.orbital_of_trait(&site.trait_name))?;
        Some(site_request(orbital, site, event, payload))
    }

    /// [`Self::completion_request`] over JSON: a `CompletionWire` in, `{ orbital, request }` or `null` out.
    pub fn completion_request_json(&self, completion_json: &str) -> Result<String, String> {
        let completion: CompletionWire = orbital_core_base::json_value::parse_deep_json(completion_json, "completion_json")?;
        let made = self.completion_request(completion)?.map(|(orbital, request)| CompletionRequestWire { orbital, request });
        to_js_readable_json(&made)
    }

    /// The answer of the next work that waited for its process (answered `Queued` under its ticket), in the order its
    /// process's mailbox ran it; `None` while none is ready. The kernel runs the work, a resume before a later start, once
    /// its process is free; the host only takes answers, when [`Self::on_ready`] tells it.
    pub fn next(&self) -> Option<(u64, Result<ServerProgress, ServerRefusal>)> {
        let _call = self.kernel.host_drain();
        self.drop_ended_flights();
        self.kernel.settle_host_work();
        let next = self.ready.lock().pop_front();
        let next = next.map(|(ticket, answer, stream)| {
            *self.dispatch_stream.lock() = stream;
            (ticket, answer)
        });
        self.tell_ready();
        next
    }

    /// Tell `told` each time [`Self::next`] has something to run or take: the host waits on this, never polling. A host
    /// call tells it off any turn; an answer landing on an I/O worker tells it on that worker, where it only wakes the
    /// host's thread.
    pub fn on_ready(&self, told: Arc<dyn Fn() + Send + Sync>) {
        self.on_ready.set(Some(told));
        let slot = Arc::downgrade(&self.on_ready);
        self.kernel.on_landed(Arc::new(move || {
            if let Some(told) = slot.upgrade().and_then(|slot| slot.get()) {
                told();
            }
        }));
    }

    /// A live stream of `client`'s session opened (EXEC-DIST-9): the session is not freed while one is open. Answers the
    /// id the host closes it with.
    pub fn open_session_stream(&self, client: &str) -> u64 {
        let _call = self.kernel.host_drain();
        let id = self.next_id();
        let stream = self.kernel.open_session_stream(client);
        self.streams.lock().insert(id, stream);
        id
    }

    /// The stream `id` dropped; once a session's streams have all dropped and it is quiet, the kernel frees it.
    pub fn close_session_stream(&self, id: u64) -> bool {
        let _call = self.kernel.host_drain();
        let stream = self.streams.lock().remove(&id);
        let closed = stream.is_some();
        drop(stream);
        self.settle_after(closed)
    }

    /// A live stream of `client` opened, resumed after the frame `since` names (EXEC-DIST-9). Answers the id the host
    /// reads it and closes it with.
    pub fn open_live_stream(&self, client: &str, since: Option<&str>) -> Result<u64, String> {
        let _call = self.kernel.host_drain();
        let stream = self.kernel.open_live_stream(client, since)?;
        let id = self.next_id();
        self.live_streams.lock().insert(id, stream);
        Ok(id)
    }

    /// The next frame live stream `id` sends, as JSON with its `id`; `null` when it has none now or is closed.
    pub fn live_stream_next(&self, id: u64) -> Result<String, String> {
        let _call = self.kernel.host_drain();
        let next = match self.live_streams.lock().get_mut(&id) {
            Some(stream) => stream.next(&self.kernel).map_err(|error| error.to_string())?.map(|frame| (frame, stream.client_held())),
            None => None,
        };
        match next {
            Some((frame, client)) => to_js_readable_json(&frame.value(&client, self.kernel.clock_now())),
            None => Ok("null".to_string()),
        }
    }

    /// The live stream `id` closed; the client's frames stay with its session for the next stream it opens.
    pub fn close_live_stream(&self, id: u64) -> bool {
        let _call = self.kernel.host_drain();
        let stream = self.live_streams.lock().remove(&id);
        let closed = stream.is_some();
        drop(stream);
        self.settle_after(closed)
    }

    /// Release `item` in its session's frame-version order and publish each released item to the clients' live windows (EXEC-DIST-9); answers the open live streams that have a frame to
    /// read, as a JSON array of ids.
    pub fn live_publish(&self, item_json: &str) -> Result<String, String> {
        let _call = self.kernel.host_drain();
        let item: crate::effects::LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        let (_, clients) = self.kernel.live_release_reaching(item);
        to_js_readable_json(&self.streams_of(&clients.iter().map(String::as_str).collect()))
    }

    /// [`Self::live_publish`] in frame-version order: answers `{ items, streams }`, the items the kernel released (the
    /// ones now freed by this one included) in seal order, each published to the clients' live windows, and the ids of
    /// the open live streams with a frame to read.
    pub fn live_release(&self, item_json: &str) -> Result<String, String> {
        let _call = self.kernel.host_drain();
        let item: crate::effects::LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        let (released, clients) = self.kernel.live_release_reaching(item);
        self.released_json(released, &clients.iter().map(String::as_str).collect())
    }

    /// A response with frames `delta_json` was answered straight to its asking tab: the pushes of its session waiting
    /// behind those versions are released to the clients' live windows, in frame-version order. Answers
    /// `{ items, streams }` as [`Self::live_release`] does.
    pub fn live_direct_answered(&self, delta_json: &str) -> Result<String, String> {
        let _call = self.kernel.host_drain();
        let delta: crate::effects::FrameDelta = orbital_core_base::json_value::parse_deep_json(delta_json, "delta_json")?;
        let freed = self.kernel.live_direct_answered(&delta);
        let watching: Vec<Arc<str>> = self.live_streams.lock().values().map(LiveStream::client_held).collect();
        // Judged off the lock: a viewer's `@read` may ask the row source.
        let clients = watching.iter().map(AsRef::as_ref).filter(|client| freed.iter().any(|item| self.kernel.live_item_reaches(item, client))).collect();
        self.released_json(freed, &clients)
    }

    fn streams_of(&self, clients: &HashSet<&str>) -> Vec<u64> {
        self.live_streams.lock().iter().filter(|(_, stream)| clients.contains(stream.client())).map(|(id, _)| *id).collect()
    }

    fn released_json(&self, items: Vec<crate::effects::LiveBroadcastItem>, clients: &HashSet<&str>) -> Result<String, String> {
        let streams = self.streams_of(clients);
        #[derive(serde::Serialize)]
        struct Released<'a> {
            items: &'a [crate::effects::LiveBroadcastItem],
            streams: Vec<u64>,
        }
        to_js_readable_json(&Released { items: &items, streams })
    }

    /// Whether `flight` is a dispatch parked on host asks: it holds its process, so a request for that process queues
    /// behind it and its own answers resume it at once (EXEC-CONC-0).
    pub fn holds_process(&self, flight: u64) -> bool {
        self.flights.lock().get(&flight).is_some_and(|f| f.holds_process())
    }

    /// Go on with `flight`, given an answer to each request it is waiting on. A refused set of
    /// answers ends the dispatch: the host asked for something it cannot supply.
    ///
    /// A dispatch parked without holding its process resumes only in its turn: while another dispatch parked on a host ask
    /// holds the process, or earlier work for it waits, its answers are queued and the kernel resumes it from
    /// [`Self::next`] (EXEC-CONC-1).
    pub fn resume(&self, flight: u64, replies: Vec<IoReply>) -> Result<ServerProgress, ServerRefusal> {
        let _call = self.kernel.host_drain();
        self.drop_ended_flights();
        let resumed = self.resume_now(flight, replies);
        let resumed = self.settle_after(resumed);
        self.publish(resumed)
    }

    /// [`Self::resume`] with the wire's answers.
    pub fn resume_wire(
        &self,
        flight: u64,
        replies: Vec<IoReplyWire>,
    ) -> Result<ServerProgress, ServerRefusal> {
        let replies = replies
            .into_iter()
            .map(|reply| match reply.answer {
                super::wire::IoAnswerWire::GpuHeld { ticket } => {
                    let held = self.held.lock().answers.remove(&ticket);
                    let result = held.unwrap_or_else(|| {
                        Err(OsError::new(
                            orbital_core_base::os::OsErrorKind::Invalid,
                            format!("no gpu answer is held as {ticket}"),
                        ))
                    });
                    IoReplyWire { id: reply.id, answer: super::wire::IoAnswerWire::Os { result: result.into() } }
                }
                _ => reply,
            })
            .map(IoReply::from)
            .collect();
        self.resume(flight, replies)
    }

    /// Finish a TLS operation the kernel parked on a deferred raw ask (EXEC-HTTP-7): `outcome_json` is the host's
    /// `Settled<_, OsError>` for the raw ask under `key`. Answers `null` when `key` parks nothing, `{ "ask": { op,
    /// args } }` when the host must answer one more raw ask (call again with its outcome), or `{ "done": Settled }`
    /// with the program's outcome.
    pub fn tls_complete_json(&self, key: &str, outcome_json: &str) -> Result<String, String> {
        let _call = self.kernel.host_drain();
        let outcome: Result<Value, OsError> = orbital_core_base::json_value::parse_deep_json::<Settled<Value, OsError>>(outcome_json, "outcome_json")?
            .into();
        #[cfg(feature = "wire-drivers")]
        let step = self.kernel.tls_complete(key, outcome).map(|completion| match completion {
            crate::kernel::TlsCompletion::Ask { op, args } => serde_json::json!({ "ask": { "op": op, "args": args } }),
            crate::kernel::TlsCompletion::Done(done) => serde_json::json!({ "done": Settled::from(done) }),
        });
        #[cfg(not(feature = "wire-drivers"))]
        let step: Option<serde_json::Value> = {
            let _ = (key, outcome);
            None
        };
        to_js_readable_json(&step)
    }

    /// The program's `os/` grants the kernel holds.
    /// The program's grants with every anchored entry resolved under the host's anchors.
    #[cfg(feature = "std")]
    pub fn os_grants(&self) -> OsGrants {
        self.kernel.os_grants().resolve_anchors(&self.kernel.os_anchors()).0
    }

    /// The program's grants as declared: a bare-metal host has no filesystem anchors to place.
    #[cfg(not(feature = "std"))]
    pub fn os_grants(&self) -> OsGrants {
        self.kernel.os_grants()
    }

    #[cfg(feature = "std")]
    /// Place the program's anchored grants and arguments under the host's anchors (`OsAnchorsWire` JSON); answers the
    /// entries that grant nothing under them, as `[{ path, message }]`.
    pub fn set_os_anchors_json(&self, anchors_json: &str) -> Result<String, String> {
        let wire: OsAnchorsWire = orbital_core_base::json_value::parse_deep_json(anchors_json, "anchors_json")?;
        let anchors = OsAnchors { home: wire.home, start: wire.start, exe_dir: wire.exe_dir, exe: wire.exe, env: EnvSnapshot::from_pairs(wire.env), tools: Default::default() };
        let (_, problems) = self.kernel.os_grants().resolve_anchors(&anchors);
        self.kernel.set_os_anchors(anchors);
        let problems: Vec<serde_json::Value> =
            problems.into_iter().map(|p| serde_json::json!({ "path": p.path, "message": p.message })).collect();
        to_js_readable_json(&problems)
    }

    #[cfg(feature = "std")]
    /// The `op` call's arguments with every anchored path, `cwd` and `env` host or port replaced by what it names under
    /// the host's anchors, as `Settled<args, OsError>` JSON.
    pub fn os_resolve_args_json(&self, op: &str, args_json: &str) -> Result<String, String> {
        let op = OsOp::from_name(op).ok_or_else(|| format!("{op} is not an os operation"))?;
        let args: Vec<Value> = orbital_core_base::json_value::parse_deep_json(args_json, "args_json")?;
        let resolved: Settled<Vec<Value>, OsError> = resolve_anchored_args(op, &args, &self.kernel.os_anchors()).into();
        to_js_readable_json(&resolved)
    }

    /// Whether `url`'s origin is one the registered programs declare in `egress`: the kernel's rule for a host that sends
    /// a request the program did not itself write (a token exchange).
    pub fn egress_allows(&self, url: &str) -> bool {
        orbital_core_base::http_wire::origin_allowed(url, &self.kernel.egress())
    }

    /// Whether the grants of `orbital` (its own plus the app level; the app level alone when none is named) cover
    /// `requirement_json` (an `OsRequirement`): the one check every host makes.
    pub fn os_allows_json(&self, requirement_json: &str, orbital: Option<&str>) -> Result<bool, String> {
        let need: OsRequirement = orbital_core_base::json_value::parse_deep_json(requirement_json, "requirement_json")?;
        Ok(self.os_grants_for(orbital).allows(&need))
    }

    /// The grants that answer an ask from `orbital`, with every anchored entry resolved under the host's anchors.
    #[cfg(feature = "std")]
    pub fn os_grants_for(&self, orbital: Option<&str>) -> OsGrants {
        self.kernel.os_grant_table().resolve_anchors(&self.kernel.os_anchors()).0.for_orbital(orbital).clone()
    }

    /// The grants that answer an ask from `orbital`, as declared: a bare-metal host has no filesystem anchors to place.
    #[cfg(not(feature = "std"))]
    pub fn os_grants_for(&self, orbital: Option<&str>) -> OsGrants {
        self.kernel.os_grant_table().for_orbital(orbital).clone()
    }

    /// The `program/live` value the client `client_id` (none: the anonymous viewer) receives for a live item, without
    /// the rows it may not read; `None` when the item does not reach it.
    pub fn live_item_for_client(&self, item_json: &str, client_id: Option<&str>) -> Result<Option<String>, String> {
        let _call = self.kernel.host_drain();
        let item: crate::effects::LiveBroadcastItem = orbital_core_base::json_value::parse_deep_json(item_json, "item_json")?;
        let received = match client_id {
            Some(client) => self.kernel.live_item_to(&item, client),
            None => self.kernel.anonymous_item(item, None),
        }
        .map_err(|e| e.to_string())?;
        received.map(|item| serde_json::to_string(&self.kernel.live_stream_value(&item)).map_err(|e| e.to_string())).transpose()
    }

    /// The last settled dispatch's ordered event and effect items; read before another dispatch starts. The response
    /// crosses once, in the dispatch's own answer: the stream carries no `complete`.
    pub fn dispatch_stream_json(&self) -> Result<String, String> {
        to_js_readable_json(&*self.dispatch_stream.lock())
    }

    /// [`Self::start`] over JSON: the request in, a `ServerProgressWire` out.
    pub fn start_json(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.start_json_as(orbital, request_json, RequestCaller::default())
    }

    /// [`Self::start_as`] over JSON.
    pub fn start_json_as(&self, orbital: &str, request_json: &str, caller: RequestCaller) -> Result<String, ServerRefusal> {
        let progress = match orbital_core_base::json_value::parse_deep_json(request_json, "request_json") {
            Ok(request) => self.start_as(orbital, request, caller)?,
            Err(unread) => {
                let stated: Option<serde_json::Value> = orbital_core_base::json_value::parse_deep_json(request_json, "request_json").ok();
                let place = stated.and_then(|stated| RequestPlace::stated(|key| stated.get(key).cloned()));
                return Err(self.refused_in_place(place, ServerRefusal::invalid(unread)));
            }
        };
        to_js_readable_json(&self.started_wire(&progress)).map_err(ServerRefusal::from)
    }

    /// [`Self::start_client`] over JSON: a client's request (an events route), a `ServerProgressWire` as JSON.
    pub fn start_client_json(&self, orbital: &str, request_json: &str) -> Result<String, ServerRefusal> {
        self.start_json_as(orbital, request_json, RequestCaller { client: Some(true), ..RequestCaller::default() })
    }

    /// [`Self::next`] over JSON: `null` while nothing can start, else a `NextWire` naming the ticket.
    pub fn next_json(&self) -> Result<String, ServerRefusal> {
        let next = self.next().map(|(ticket, started)| match started {
            Ok(progress) => NextWire::Started { ticket, progress: Box::new(self.started_wire(&progress)) },
            Err(error) => NextWire::Failed { ticket, code: error.code.to_string(), status: error.status, error: error.into() },
        });
        to_js_readable_json(&next).map_err(ServerRefusal::from)
    }

    /// The wire form of a dispatch that just started.
    fn started_wire(&self, progress: &ServerProgress) -> ServerProgressWire {
        self.held_wire(ServerProgressWire::from(progress))
    }

    /// Hold every `gpu/` ask of `wire` when the host installed a GPU answerer: the host gets a ticket in its place.
    fn held_wire(&self, mut wire: ServerProgressWire) -> ServerProgressWire {
        let ServerProgressWire::Await { requests, flight } = &mut wire else {
            return wire;
        };
        self.stamp_askers(*flight, requests);
        if !self.held.lock().on {
            return wire;
        }
        for pending in requests.iter_mut() {
            let op = match &pending.request {
                super::wire::IoRequestWire::Os { op, .. } => *op,
                _ => continue,
            };
            if orbital_core_base::os::family_of(op) != orbital_core_base::os::OsFamily::Gpu {
                continue;
            }
            let ticket = self.next_id();
            let held = core::mem::replace(
                &mut pending.request,
                super::wire::IoRequestWire::Gpu { ticket, op, key: None },
            );
            if let super::wire::IoRequestWire::Os { op, args, key, site, orbital, .. } = held {
                pending.request = super::wire::IoRequestWire::Gpu { ticket, op, key: key.clone() };
                self.held.lock().asks.insert(ticket, HeldGpuAsk { ticket, op, args, key, site, orbital });
            }
        }
        wire
    }

    /// Stamp on each call site of flight `flight`'s asks the tab and locale its dispatch serves, so a deferred
    /// outcome returns to them without the host keeping who asked.
    fn stamp_askers(&self, flight: u64, requests: &mut [PendingRequestWire]) {
        let (scope, kernel_run, ran_as_ref, programs_dispatch, posted_to) = match self.flights.lock().get(&flight) {
            Some(held) => (
                held.owed.scope(),
                matches!(held.owed, Owed::Work(_) | Owed::Unposted(_)),
                held.ran_as_ref.clone(),
                matches!(&held.owed, Owed::Request { run, .. } if run.runs_in().is_none()),
                match &held.owed {
                    Owed::Request { run, .. } => run.posted_to(),
                    Owed::Work(_) | Owed::Unposted(_) => None,
                },
            ),
            None => return,
        };
        let mut asked = Vec::new();
        let mut traced = Vec::new();
        for pending in requests.iter_mut() {
            let keyless_call = matches!(pending.request, super::wire::IoRequestWire::CallService { key: None, .. });
            let record: Option<Arc<str>> = match &pending.request {
                super::wire::IoRequestWire::CallService { record, .. } => record.as_deref().map(Arc::from),
                _ => None,
            };
            match &pending.request {
                super::wire::IoRequestWire::Substrate { op, args, key: Some(key), .. } if orbital_core_base::runs_on::is_trace_subscription(op, args) => {
                    self.traces.open(key, scope.session.as_deref());
                    traced.push((pending.id, key.clone(), scope.session.clone()));
                }
                super::wire::IoRequestWire::CancelCall { key } => self.traces.close(key),
                _ => {}
            }
            if let Some(site) = pending.request.site_mut() {
                site.asker = Some(scope.asker.clone());
                if site.emit.on_message.is_some() {
                    site.ran_as_ref = ran_as_ref.clone();
                }
                // No host call named an orbital for work the kernel started: the site carries it.
                if kernel_run && site.orbital.is_none() {
                    site.orbital = self.kernel.orbital_of_trait(&site.trait_name);
                }
                if keyless_call {
                    let program = self.kernel.keyless_call_is_programs(&site.trait_name, programs_dispatch, posted_to.as_ref());
                    let outside = crate::kernel::addresses(posted_to.as_ref(), &site.trait_name);
                    let mut tickets = self.tickets.lock();
                    let ask_ref = tickets.next_id();
                    tickets.asked.insert(ask_ref, AskedCall { site: site.clone(), record, scratch: scope.scratch.clone(), program, outside, op: scope.op });
                    site.ask_ref = Some(ask_ref);
                    asked.push((pending.id, ask_ref));
                }
            }
        }
        if let Some(held) = self.flights.lock().get_mut(&flight) {
            held.park.asked.extend(asked);
            held.park.traced.extend(traced);
        }
    }

    /// The host installed a GPU answerer in this server (orbital-wasm's `installGpu`): from now on every `gpu/` ask is
    /// held here, and the host answers it by ticket.
    pub fn hold_gpu(&self) {
        self.held.lock().on = true;
    }

    /// The held ask `ticket`, taken once.
    pub fn take_gpu_ask(&self, ticket: u64) -> Option<HeldGpuAsk> {
        self.held.lock().asks.remove(&ticket)
    }

    /// Hold the answerer's answer to a held ask; the host replies with `GpuHeld { ticket }`.
    pub fn hold_gpu_answer(&self, answer: Result<Value, OsError>) -> u64 {
        let ticket = self.next_id();
        self.held.lock().answers.insert(ticket, answer);
        ticket
    }

    /// Drop a held completion payload no request will start (its call was cancelled); whether one was held.
    pub fn drop_held_payload(&self, ticket: u64) -> bool {
        let _call = self.kernel.host_drain();
        let held = self.held.lock().payloads.remove(&ticket).is_some();
        let minted = self.tickets.lock().minted.remove(&ticket);
        // A keyed call's key may name a newer call by now (cancelled, then asked again): only a keyless record is this
        // request's own.
        if let Some(record) = minted.as_ref().and_then(|made| made.booked.keyless.as_deref()) {
            self.kernel.release_ask(record);
        }
        held || minted.is_some()    }

    /// A held deferring ask finished: the route event its outcome fires, its payload held for the request the host
    /// starts. `None` when the ask has no route for this outcome (EXEC-QUEUE-10).
    pub fn gpu_completion(&self, ask: &HeldGpuAsk, outcome: Result<Value, OsError>) -> Option<HeldGpuCompletion> {
        let op = ask.key.as_deref().and_then(|key| self.asked_op(key));
        held_completion(&self.kernel, ask, outcome, |payload| {
            // One namespace with the minted requests: both are named by `heldPayload`.
            let held_payload = self.tickets.lock().next_id();
            self.held.lock().payloads.insert(held_payload, (payload, op, ask.key.as_deref().map(Arc::from)));
            held_payload
        })
    }

    /// [`Self::gpu_completion`] as the request it starts: the held payload named on it, for the asker stamped on the ask.
    pub fn gpu_completion_request(&self, ask: &HeldGpuAsk, outcome: Result<Value, OsError>) -> Option<CompletionRequestWire> {
        let done = self.gpu_completion(ask, outcome)?;
        let mut site = ask.site.clone()?;
        site.orbital = done.orbital.clone();
        let program = ask.key.as_deref().is_some_and(|key| self.kernel.completion_is_programs(&site.trait_name, key));
        let payload = self.held.lock().payloads.remove(&done.held_payload);
        let (orbital, mut request) = self.fired_request(site, done.event, Value::Null)?;
        let (payload, op, _) = payload?;
        request.payload = Some(payload);
        let outside = ask.key.as_deref().zip(request.target_trait.as_deref()).is_some_and(|(key, trait_name)| self.kernel.completion_is_outside(trait_name, key));
        self.mint_booked(&orbital, &mut request, Booked { minted: Minted::completion(outside, program), op, answers: ask.key.as_deref().map(Arc::from), keyless: None });
        self.keep_in(&request, ask.key.as_deref().and_then(|key| self.scratch_of(key)));
        request.payload = None;
        Some(CompletionRequestWire { orbital, request })
    }

    /// [`Self::resume`] over JSON: the answers (`IoReplyWire[]`) in, a `ServerProgressWire` out.
    pub fn resume_json(&self, flight: u64, replies_json: &str) -> Result<String, ServerRefusal> {
        let replies: Vec<IoReplyWire> =
            orbital_core_base::json_value::parse_deep_json(replies_json, "replies_json").map_err(ServerRefusal::invalid)?;
        let progress = self.resume_wire(flight, replies)?;
        to_js_readable_json(&self.held_wire(ServerProgressWire::from(&progress))).map_err(ServerRefusal::from)
    }

}

/// A request the server refused or failed, with the `(code, status)` every host answers it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRefusal {
    pub code: &'static str,
    pub status: u16,
    pub message: String,
}

impl ServerRefusal {
    pub fn of(refusal: Refusal, message: impl Into<String>) -> Self {
        Self { code: refusal.code, status: refusal.status, message: message.into() }
    }

    fn invalid(message: String) -> Self {
        Self::of(Refusal::INVALID_REQUEST, message)
    }
}

impl std::fmt::Display for ServerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}: {}", self.code, self.status, self.message)
    }
}

impl std::error::Error for ServerRefusal {}

impl From<RequestFailure> for ServerRefusal {
    fn from(failure: RequestFailure) -> Self {
        Self { code: failure.code, status: failure.status, message: failure.message }
    }
}

impl From<String> for ServerRefusal {
    fn from(message: String) -> Self {
        Self::of(Refusal::EVENT_PROCESSING_ERROR, message)
    }
}

impl From<&str> for ServerRefusal {
    fn from(message: &str) -> Self {
        Self::of(Refusal::EVENT_PROCESSING_ERROR, message)
    }
}

impl From<ServerRefusal> for String {
    fn from(refusal: ServerRefusal) -> Self {
        refusal.to_string()
    }
}

fn boxed_start(name: DispatchName, start: impl for<'k> FnOnce(&crate::kernel::Turn<'k>) -> Result<Progress<DispatchOutcomes>, DispatchError> + Send + 'static) -> DispatchStart {
    DispatchStart::new(name, start)
}

fn dispatch_error(error: DispatchError) -> ServerRefusal {
    let refusal = error.refusal();
    let message = match error {
        DispatchError::Kernel(KernelError::TraitNotFound(name)) => {
            format!("Trait not found: {name}")
        }
        DispatchError::Kernel(other) => other.to_string(),
        DispatchError::Resume(resume) => resume.to_string(),
        DispatchError::Down(down) => down.to_string(),
    };
    ServerRefusal::of(refusal, message)
}

/// The `os/` operations that may defer their completion (`OsOp::defers_completion`), as a JSON array of names.
pub fn os_deferring_ops_json() -> Result<String, String> {
    let names: Vec<&str> = OsOp::ALL.iter().filter(|op| op.defers_completion()).map(|op| op.name()).collect();
    to_js_readable_json(&names)
}

/// The `os/` operations whose keyed call is a stream (`OsOp::is_stream`): answered once in place, then each message
/// delivered to its call site's `onMessage` route (EXEC-QUEUE-12), as a JSON array of names.
pub fn os_stream_ops_json() -> Result<String, String> {
    let names: Vec<&str> = OsOp::ALL.iter().filter(|op| op.is_stream()).map(|op| op.name()).collect();
    to_js_readable_json(&names)
}

/// A deferred keyed ask's outcome as its host reports it, for the kernel to build the request it starts.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum CompletionWire {
    /// An `os/` call settled.
    Os { site: CallSiteWire, key: String, outcome: Settled<Value, OsError> },
    /// One message of a keyed stream (`os/` or substrate): its call site's `onMessage` route.
    Message { site: CallSiteWire, key: String, value: Value },
    /// A substrate or `program/*` op settled.
    Substrate { site: CallSiteWire, key: String, op: String, args: Vec<Value>, outcome: Settled<Value, super::wire::SubstrateFailureWire> },
    /// A follow-on `call-service` settled; `key` absent for a keyless call.
    Call {
        site: CallSiteWire,
        #[serde(default)]
        key: Option<String>,
        outcome: CallOutcomeWire,
    },
}

impl CompletionWire {
    /// The calling trait and the key of a keyed ask's outcome.
    fn asked(&self) -> Option<(&str, &str)> {
        let (site, key) = match self {
            CompletionWire::Os { site, key, .. } | CompletionWire::Message { site, key, .. } | CompletionWire::Substrate { site, key, .. } => (site, Some(key)),
            CompletionWire::Call { site, key, .. } => (site, key.as_ref()),
        };
        key.map(|key| (site.trait_name.as_str(), key.as_str()))
    }

    /// The call site and the event and payload the outcome fires on its routes; `None` when it routes nothing, an error
    /// when the outcome is no outcome a host reports.
    fn fired(self) -> Result<Option<Fired>, String> {
        Ok(match self {
            CompletionWire::Os { site, key, outcome } => {
                completion_event(&CallSite::from(site.clone()), &key, outcome.into()).map(|fired| (site, fired))
            }
            CompletionWire::Message { site, key, value } => {
                let mut routed = CallSite::from(site.clone());
                routed.emit.success = routed.emit.on_message.clone();
                completion_event(&routed, &key, Ok(value)).map(|fired| (site, fired))
            }
            CompletionWire::Substrate { site, key, op, args, outcome } => {
                let outcome: Result<Value, super::wire::SubstrateFailureWire> = outcome.into();
                let outcome = outcome.map_err(|failure| crate::effects::executor::SubstrateFailure { message: failure.message, errors: failure.errors });
                crate::resumable::substrate_answer_event(&CallSite::from(site.clone()), &key, &op, &args, outcome).map(|fired| (site, fired))
            }
            CompletionWire::Call { site, key, outcome } => {
                let outcome = match outcome {
                    CallOutcomeWire::Cancelled { cancelled: true } => crate::resumable::CallOutcome::Cancelled,
                    CallOutcomeWire::Cancelled { cancelled: false } => return Err("completion_json: `cancelled` is only ever true".to_string()),
                    CallOutcomeWire::Failed { error } => crate::resumable::CallOutcome::Failed(error),
                    CallOutcomeWire::Answered { ok } => crate::resumable::CallOutcome::Answered(ok),
                };
                crate::resumable::call_completion_event(&CallSite::from(site.clone()), key.as_deref(), outcome).map(|fired| (site, fired))
            }
        })
    }
}

/// How a follow-on `call-service` settled: `{ ok }`, `{ error }` (the message) or `{ cancelled: true }`.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
pub enum CallOutcomeWire {
    Cancelled { cancelled: bool },
    Failed { error: String },
    Answered { ok: Value },
}

/// The request that runs one due tick: addressed to its trait, keyed by the tick's event and stamped with the tick.
pub fn tick_request(fired: &FiredTick) -> EventRequest {
    EventRequest {
        event: orbital_core_base::bus_event::tick_event_key(&fired.tick),
        run_tick: Some(RunTick { trait_name: fired.trait_name.clone(), tick: fired.tick.clone() }),
        target_trait: Some(fired.trait_name.clone()),
        source_trait: Some(fired.trait_name.clone()),
        tick: Some(fired.tick.clone()),
        ..Default::default()
    }
}

/// What one drive of the program's clock hands its host: the `runTick` requests by orbital, and when to wake next.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveDue {
    pub requests: BTreeMap<String, Vec<EventRequest>>,
    pub relayed: Vec<crate::effects::LiveBroadcastItem>,
    pub completions: Vec<CompletionRequestWire>,
    pub next_wake_in_ms: Option<u64>,
}

/// Hears a delivery's answer, or why it could not be judged, once.
pub type InboundAnswered = Box<dyn FnOnce(Result<orbital_core_base::inbound::InboundAnswer, String>) + Send>;

/// An inbound delivery not answered yet: its route, every event emitted for it so far and who hears its answer.
struct OpenInbound {
    route: orbital_core_base::inbound::InboundRoute,
    emitted: Vec<crate::kernel::contract_query::EmittedEventQuery>,
    error: Option<String>,
    answered: InboundAnswered,
}

/// Answer and close those of `ids` still open that are due. No lock is held while one hears its answer.
fn close_inbound(open: &Mutex<OpenInbounds>, ids: &[u64], failure: Option<&str>, tick_may_answer: Result<bool, String>) {
    let mut due = Vec::new();
    {
        let mut open = open.lock();
        for id in ids {
            let Some(delivery) = open.open.get(id) else { continue };
            let done = inbound_answered(&delivery.route, &delivery.emitted, delivery.error.as_deref());
            // A read that failed concerns only a delivery still waiting on it.
            let may_answer = match &tick_may_answer {
                Ok(may_answer) => Ok(*may_answer),
                Err(_) if done => Ok(false),
                Err(unread) => Err(unread.clone()),
            };
            let error = if done { delivery.error.as_deref() } else { failure };
            let Some(answer) = may_answer.map(|may_answer| inbound_step(&delivery.route, &delivery.emitted, error, may_answer)).transpose() else { continue };
            if let Some(delivery) = open.open.remove(id) {
                due.push((delivery.answered, answer));
            }
        }
    }
    for (answered, answer) in due {
        answered(answer);
    }
}

#[derive(Default)]
struct OpenInbounds {
    next: u64,
    open: BTreeMap<u64, OpenInbound>,
}

fn inbound_answered(route: &orbital_core_base::inbound::InboundRoute, emitted: &[crate::kernel::contract_query::EmittedEventQuery], error: Option<&str>) -> bool {
    error.is_some() || emitted.iter().any(|emit| emit.event == route.answer)
}

/// The answer of an inbound delivery, `None` while it still waits: it is answered once the route's answer event was
/// emitted, the delivery failed, or no tick may still answer it.
fn inbound_step(route: &orbital_core_base::inbound::InboundRoute, emitted: &[crate::kernel::contract_query::EmittedEventQuery], error: Option<&str>, tick_may_answer: bool) -> Option<orbital_core_base::inbound::InboundAnswer> {
    if tick_may_answer && !inbound_answered(route, emitted, error) {
        return None;
    }
    let empty = Value::object(orbital_core_base::value::ValueMap::default());
    let emits: Vec<(&str, &Value)> = emitted.iter().map(|e| (e.event.as_str(), e.payload.as_ref().unwrap_or(&empty))).collect();
    Some(orbital_core_base::inbound::answer_of_response(route, emits, error))
}

#[derive(Debug, serde::Deserialize)]
struct InboundHoldQuery {
    route: orbital_core_base::inbound::InboundRoute,
    emitted: Vec<crate::kernel::contract_query::EmittedEventQuery>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct InboundSettleQuery {
    emitted: Vec<crate::kernel::contract_query::EmittedEventQuery>,
    #[serde(default)]
    failure: Option<String>,
}

/// The request a completion starts, at the orbital it runs on.
#[derive(Debug, Clone, serde::Serialize)]
pub struct CompletionRequestWire {
    pub orbital: String,
    pub request: EventRequest,
}

#[cfg(feature = "std")]
/// Whether the one glob `glob` matches `path` lexically, as `os/glob` filters its results.
pub fn os_glob_matches(glob: &str, path: &str) -> bool {
    OsGrants::read_matcher(glob).fs_allows(std::path::Path::new(path), FsMode::Read)
}

/// Whether the Chrome match pattern `pattern` matches `url`: the one rule `browser/tab-list` filters by, and a browser
/// host attaches a `browser/tab-watch` to the tabs it names with.
pub fn tab_url_matches(pattern: &str, url: &str) -> bool {
    orbital_core_base::tab_call::matches_pattern(pattern, url)
}

#[cfg(test)]
mod program_context_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::{json, Value as Json};

    fn program(
        name: &str,
        orbital: &str,
        entity: &str,
        trait_name: &str,
        effect: Json,
    ) -> OrbitalSchema {
        from_json_value(&json!({
            "name":name, "typeContractVersion": 1, "orbitals":[{"name":orbital,"entity":{"name":entity,"persistence":"runtime","fields":[{"name":"id","type":"string"}]},
            "traits":[{"name":trait_name,"linkedEntity":entity,"stateMachine":{"states":[{"name":"idle","isInitial":true},{"name":"done"}],"transitions":[{"from":"idle","to":"done","event":"GO","effects":[effect]}]}}]}]
        })).unwrap()
    }

    fn app() -> EmbeddedServer {
        let mut schema = program(
            "App",
            "AppOrbital",
            "Note",
            "AppTrait",
            json!(["emit", "APP_DONE", {}]),
        );
        let orbital_core_base::schema::types::EntityRef::Inline(entity) =
            &mut schema.orbitals[0].entity
        else {
            panic!("inline entity")
        };
        entity.collection = Some("notes".to_string());
        let policy = from_json_value(&json!([
            "=",
            ["object/get", "@entity", "ownerId"],
            "@user.id"
        ]))
        .unwrap();
        entity.read_policy = Some(policy);
        entity.create_policy = entity.read_policy.clone();
        schema.os_grants = Some(from_json_value(&json!({"exec":["parent-only"]})).unwrap());
        schema.egress = Some(vec!["https://parent.example".to_string()]);
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn request(trait_name: &str) -> EventRequest {
        EventRequest {
            event: "GO".to_string(),
            target_trait: Some(trait_name.to_string()),
            ..Default::default()
        }
    }

    fn start_with_payload_nested(depth: usize) -> Result<String, String> {
        let nested = format!("{}1{}", "[".repeat(depth), "]".repeat(depth));
        let request = format!(r#"{{"event":"GO","targetTrait":"AppTrait","payload":{{"deep":{nested}}}}}"#);
        app().start_json("AppOrbital", &request).map_err(|refusal| refusal.message)
    }

    #[test]
    fn a_replaced_ready_callback_is_dropped_outside_the_lock() {
        type Slot = crate::kernel::handle_slot::HandleSlot<dyn Fn() + Send + Sync>;
        struct Probe(Arc<Slot>, std::sync::mpsc::Sender<bool>);
        impl Drop for Probe {
            fn drop(&mut self) {
                let _ = self.1.send(self.0.get().is_some());
            }
        }
        let server = app();
        let (seen, read) = std::sync::mpsc::channel();
        let probe = Probe(Arc::clone(&server.on_ready), seen);
        server.on_ready(Arc::new(move || {
            let _ = &probe;
        }));
        std::thread::spawn(move || server.on_ready(Arc::new(|| {})));
        assert!(read.recv_timeout(std::time::Duration::from_secs(5)).expect("the replaced callback was dropped under the slot's lock"));
    }

    /// How often the ready callback is told by a door that owes a wake (`owes`) and tells no ready answer.
    fn told_after_an_empty_tell_ready(owes: bool) -> usize {
        let (answered, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let server = app();
            let tells = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let into = Arc::clone(&tells);
            server.on_ready(Arc::new(move || {
                into.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            let registered = tells.load(std::sync::atomic::Ordering::SeqCst);
            {
                let _call = server.kernel.host_drain();
                if owes {
                    server.kernel.owe_host();
                }
                server.tell_ready();
            }
            let _ = answered.send(tells.load(std::sync::atomic::Ordering::SeqCst) - registered);
        });
        answer.recv_timeout(std::time::Duration::from_secs(5)).expect("the door did not end")
    }

    #[test]
    fn a_tell_ready_with_nothing_to_tell_keeps_the_hosts_owed_wake() {
        assert_eq!(told_after_an_empty_tell_ready(true), 1);
    }

    #[test]
    fn control_a_tell_ready_with_nothing_to_tell_tells_nobody_of_itself() {
        assert_eq!(told_after_an_empty_tell_ready(false), 0);
    }

    #[test]
    fn g_orbital_core_128_start_json_parses_a_payload_nested_past_128_levels() {
        let shallow = start_with_payload_nested(10);
        assert!(!shallow.as_ref().err().is_some_and(|e| e.starts_with("parse request_json")), "control: {shallow:?}");
        let deep = start_with_payload_nested(200);
        assert!(!deep.as_ref().err().is_some_and(|e| e.starts_with("parse request_json")), "{deep:?}");
    }

    #[test]
    fn g_orbital_core_128_start_json_refuses_past_the_depth_bound_with_a_typed_parse_error() {
        let err = start_with_payload_nested(8193).unwrap_err();
        assert_eq!(err, "parse request_json: nesting exceeds 8192 levels");
    }

    #[test]
    fn control_checks_app_policies_without_inheriting_routes_or_grants() {
        let parent = app();
        for action in ["create", "read"] {
            for (viewer, allowed) in [
                (json!({"id":"owner"}), true),
                (json!({"id":"other"}), false),
                (Json::Null, false),
            ] {
                let effect = json!(["access-check",{"entity":"Note","action":action,"row":{"ownerId":"owner"},"identity":viewer},{"emit":{"success":"CHECKED","failure":"FAILED"}}]);
                let mut control = program(
                    "Control",
                    "ControlOrbital",
                    "ControlRow",
                    "ControlTrait",
                    effect,
                );
                control.os_grants =
                    Some(from_json_value(&json!({"exec":["child-only"]})).unwrap());
                let child = parent.fork_program(control).unwrap();
                let ServerProgress::Done(response) = child
                    .start("ControlOrbital", request("ControlTrait"))
                    .unwrap()
                else {
                    panic!("access-check must not ask host")
                };
                let checked = response
                    .emitted_events
                    .iter()
                    .find(|e| e.event == "CHECKED")
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(&checked.payload).unwrap(),
                    json!({"allowed":allowed})
                );
                assert!(child.kernel.os_grants().exec_allows("child-only"));
                assert!(!child.kernel.os_grants().exec_allows("parent-only"));
                assert!(child.kernel.egress().is_empty());
                assert!(child.kernel.get_orbital("AppOrbital").is_none());
                assert!(child.kernel.get_initial_state("AppTrait").is_none());
            }
        }
        assert!(parent.kernel.os_grants().exec_allows("parent-only"));
        assert!(!parent.kernel.os_grants().exec_allows("child-only"));
        assert!(parent.kernel.get_orbital("ControlOrbital").is_none());
        assert_eq!(parent.get_state("AppTrait", None), "idle");
        assert_eq!(parent.in_flight(), 0);
        assert!(parent.dispatch_stream.lock().is_empty());
    }

    #[test]
    fn collisions_are_refused_without_mutating_parent() {
        let parent = app();
        let plain = || {
            program(
                "Control",
                "ControlOrbital",
                "ControlRow",
                "ControlTrait",
                json!(["emit", "DONE", {}]),
            )
        };
        let mut cases = Vec::new();
        let mut schema = plain();
        schema.name = "App".to_string();
        cases.push((schema, "schema"));
        let mut schema = plain();
        schema.orbitals[0].name = "AppOrbital".to_string();
        cases.push((schema, "orbital"));
        let mut schema = plain();
        let orbital_core_base::schema::types::TraitReference::Inline(def) =
            &mut schema.orbitals[0].traits[0]
        else {
            panic!("inline trait")
        };
        std::sync::Arc::make_mut(def).name = "AppTrait".to_string();
        cases.push((schema, "trait"));
        let mut schema = plain();
        let orbital_core_base::schema::types::EntityRef::Inline(def) =
            &mut schema.orbitals[0].entity
        else {
            panic!("inline entity")
        };
        def.name = "Note".to_string();
        cases.push((schema, "entity"));
        let mut schema = plain();
        let orbital_core_base::schema::types::EntityRef::Inline(def) =
            &mut schema.orbitals[0].entity
        else {
            panic!("inline entity")
        };
        def.collection = Some("notes".to_string());
        cases.push((schema, "collection"));
        for (schema, kind) in cases {
            let error = match parent.fork_program(schema) {
                Ok(_) => panic!("collision accepted"),
                Err(error) => error,
            };
            assert!(
                matches!(&error, EntryError::ForkProgram(KernelError::Internal(m)) if m.contains(&format!("{kind} collision"))),
                "{error}"
            );
            assert!(parent.kernel.get_orbital("ControlOrbital").is_none());
            assert_eq!(parent.get_state("AppTrait", None), "idle");
        }
        assert!(parent.fork_program(plain()).is_ok());
    }

    #[cfg(all(feature = "std", not(target_arch = "wasm32")))]
    #[test]
    fn a_forked_server_runs_on_the_scheduler_its_opener_states() {
        let forks = |scheduler: HostScheduler| {
            let app = program("App", "AppOrbital", "Note", "AppTrait", json!(["emit", "APP_DONE", {}]));
            let parent = EmbeddedServer::with_halves(app, ProgramHalves::Whole, scheduler, None).unwrap();
            let control = program("Control", "ControlOrbital", "ControlRow", "ControlTrait", json!(["emit", "CONTROL_DONE", {}]));
            let child = parent.fork_program(control).unwrap();
            [child.kernel.config().scheduler, parent.fork_session().unwrap().kernel.config().scheduler]
        };
        assert_eq!(forks(HostScheduler::Threads), [HostScheduler::Threads; 2]);
        assert_eq!(forks(HostScheduler::CallingThread), [HostScheduler::CallingThread; 2], "control");
    }

    fn asking_server() -> EmbeddedServer {
        asking_server_ticking(json!([]))
    }

    /// A waited completion its reply releases outside any door: how often a hooked host is told, and the next ask's wake.
    fn released_outside_a_door(hooked: bool) -> (usize, Option<u64>) {
        bounded(move || {
            let server = asking_server();
            let tells = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            if hooked {
                let into = Arc::clone(&tells);
                server.on_ready(Arc::new(move || {
                    into.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }));
            }
            let wanted = crate::resumable::GuestReply { events: Vec::new(), field: "key".to_string(), value: Value::string("k".to_string()), timeout_ms: 60_000 };
            let gate = server.kernel.hold_reply(&server.kernel, "k1", wanted);
            let site = CallSiteWire {
                orbital: Some("Main".to_string()),
                trait_name: "Host".to_string(),
                follow_on: false,
                entity_id: None,
                emit: crate::embed::wire::CallRoutesWire { success: Some("OK".to_string()), failure: Some("BAD".to_string()), cancelled: None, on_message: None },
                asker: None,
                ran_as_ref: None,
                ask_ref: None,
            };
            let completion = CompletionWire::Substrate { site, key: "k1".to_string(), op: "program/dispatch".to_string(), args: Vec::new(), outcome: Settled::Ok(Value::Null) };
            assert!(matches!(server.completion_request(completion), Ok(None)), "the call waits for its reply");
            let before = tells.load(std::sync::atomic::Ordering::SeqCst);
            gate.replied(Ok(("ANSWERED".to_string(), Value::Null)));
            let told = tells.load(std::sync::atomic::Ordering::SeqCst) - before;
            (told, server.next_wake_in_ms(0))
        })
    }

    #[test]
    fn a_completion_released_outside_a_door_tells_the_host() {
        assert_eq!(released_outside_a_door(true), (1, Some(0)));
    }

    #[test]
    fn control_a_hookless_hosts_released_completion_is_named_by_its_next_ask() {
        assert_eq!(released_outside_a_door(false), (0, Some(0)));
    }

    fn asking_server_ticking(ticks: Json) -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App",
            "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Host", "linkedEntity": "Job",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [["random-bytes", 2, { "emit": { "success": "OK", "failure": "BAD" } }]] },
                            { "from": "idle", "to": "idle", "event": "OK" },
                            { "from": "idle", "to": "failed", "event": "BAD" }
                        ]
                    }, "ticks": ticks }]
            }]
        }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn asking_request() -> EventRequest {
        EventRequest { event: "GO".to_string(), target_trait: Some("Host".to_string()), ..Default::default() }
    }

    fn random_replies(requests: Vec<PendingRequest>) -> Vec<IoReply> {
        requests.into_iter().map(|pending| IoReply { id: pending.id, answer: crate::resumable::IoAnswer::Random(Ok((vec![0xfb, 0xff]).into())) }).collect()
    }

    fn awaiting(progress: Result<ServerProgress, ServerRefusal>) -> (u64, Vec<PendingRequest>) {
        match progress {
            Ok(ServerProgress::Await { flight, requests }) => (flight, requests),
            other => panic!("the request should wait on the host, got {other:?}"),
        }
    }

    /// `Asker`'s `GO` runs `effect`; `Desk.Target.HIT` is a declared input running `target`.
    fn self_dispatching(effect: Json, target: Json) -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                        { "from": "idle", "to": "idle", "event": "DONE" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                    { "name": "Target", "linkedEntity": "Note",
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "hit" }],
                        "events": [{ "key": "HIT", "input": true }],
                        "transitions": [{ "from": "idle", "to": "hit", "event": "HIT", "effects": target },
                            { "from": "hit", "to": "hit", "event": "OK" }, { "from": "hit", "to": "hit", "event": "BAD" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }] }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        mounted(&server, "ana");
        server
    }

    fn keyed_hit() -> Json {
        json!(["program/dispatch", "Desk.Target.HIT", {}, { "key": "k1", "emit": { "success": "DONE", "failure": "REFUSED" } }])
    }

    fn go_asker() -> EventRequest {
        EventRequest { event: "GO".to_string(), target_trait: Some("Asker".to_string()), client_id: Some("ana".to_string()), ..Default::default() }
    }

    /// A request naming no client is a visitor's, in a session of its own: one that waits on another names the session.
    fn ana_request() -> EventRequest {
        EventRequest { client_id: Some("ana".to_string()), ..asking_request() }
    }

    fn asking_for_ana() -> EmbeddedServer {
        let server = asking_server();
        mounted(&server, "ana");
        server
    }

    /// `AppTrait`'s `GO` as the program session's own dispatch.
    fn program_go(server: &EmbeddedServer) {
        let start = crate::kernel::viewer_dispatch::event_start("AppTrait".to_string(), None, "GO".to_string(), Value::Null, None, None, None);
        drop(server.kernel.program_turn().post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program));
        server.kernel.settle_host_work();
    }

    /// Start `GO` and answer the asking flight, which holds nothing for the host to do.
    fn start_keyed(server: &EmbeddedServer) {
        let (flight, requests) = awaiting(server.start("Desk", go_asker()));
        assert!(requests.is_empty(), "the kernel answers the keyed call itself: {requests:?}");
        server.resume(flight, Vec::new()).unwrap();
    }

    fn completions(server: &EmbeddedServer) -> Vec<String> {
        server.wake(0).completions.into_iter().map(|completion| completion.request.event).collect()
    }

    /// `Log` keeps the words its session's `SAY` requests bring, in the order they ran.
    fn saying_server() -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "say", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Said", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "words", "type": "string", "default": "" }] },
                "traits": [{ "name": "Log", "linkedEntity": "Said", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT" }, { "key": "SAY", "input": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT" },
                        { "from": "idle", "to": "idle", "event": "SAY", "effects": [["set", "@entity.words", ["str/concat", "@entity.words", "@payload.word"]]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Log" }] }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn placed(client: &str, by: &str, number: u64, floor: u64) -> EventRequest {
        EventRequest {
            client_id: Some(client.to_string()),
            order: Some(RequestPlace { by: by.to_string(), number, floor }),
            ..Default::default()
        }
    }

    /// Request `number` of `client`'s kernel `by`: a click that says its own number.
    fn say(client: &str, by: &str, number: u64, floor: u64) -> EventRequest {
        let payload = from_json_value(&json!({ "word": number.to_string() })).unwrap();
        EventRequest { event: "SAY".to_string(), target_trait: Some("Log".to_string()), payload: Some(payload), ..placed(client, by, number, floor) }
    }

    fn mount_of(client: &str, by: &str, number: u64, floor: u64) -> EventRequest {
        let mount = from_json_value(&json!([{ "trait": "Log", "event": "INIT" }])).unwrap();
        EventRequest { event: "INIT".to_string(), mount: Some(mount), ..placed(client, by, number, floor) }
    }

    fn said(server: &EmbeddedServer, client: &str) -> String {
        let entity = serde_json::to_value(&server.kernel.host_turn(Some(client)).snapshot_trait("Log", None).entity).unwrap();
        entity["words"].as_str().unwrap_or_default().to_string()
    }

    fn queued(progress: Result<ServerProgress, ServerRefusal>) -> u64 {
        match progress {
            Ok(ServerProgress::Queued { ticket }) => ticket,
            other => panic!("the request should wait for an earlier one, got {other:?}"),
        }
    }

    fn ran(progress: Result<ServerProgress, ServerRefusal>) {
        match progress {
            Ok(ServerProgress::Done(response)) => assert!(response.success, "{response:?}"),
            other => panic!("the request should be answered, got {other:?}"),
        }
    }

    fn refusal(progress: Result<ServerProgress, ServerRefusal>) -> &'static str {
        match progress {
            Err(refused) => refused.code,
            other => panic!("the request should be refused, got {other:?}"),
        }
    }

    #[test]
    fn a_numbered_request_that_overtakes_an_earlier_one_runs_after_it() {
        let server = saying_server();
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        let third = queued(server.start("Desk", say("ana", "k", 3, 2)));
        assert_eq!(said(&server, "ana"), "");
        assert!(server.next().is_none(), "nothing of it is ready while request 2 is missing");
        ran(server.start("Desk", say("ana", "k", 2, 2)));
        let (ticket, answer) = server.next().expect("the request that waited is answered under its ticket");
        assert_eq!(ticket, third);
        ran(answer);
        assert_eq!(said(&server, "ana"), "23");
    }

    #[test]
    fn control_requests_with_no_order_run_as_they_arrive() {
        let server = saying_server();
        mounted(&server, "ana");
        for number in [3, 2] {
            ran(server.start("Desk", EventRequest { order: None, ..say("ana", "k", number, 1) }));
        }
        assert_eq!(said(&server, "ana"), "32");
    }

    #[test]
    fn a_numbered_request_sent_twice_runs_once() {
        let server = saying_server();
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        ran(server.start("Desk", say("ana", "k", 2, 2)));
        assert_eq!(refusal(server.start("Desk", say("ana", "k", 2, 2))), "REQUEST_STALE");
        assert_eq!(said(&server, "ana"), "2");
    }

    #[test]
    fn a_floor_past_a_lost_request_runs_what_waited_for_it() {
        let server = saying_server();
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        let third = queued(server.start("Desk", say("ana", "k", 3, 2)));
        ran(server.start("Desk", say("ana", "k", 4, 3)));
        let (ticket, answer) = server.next().expect("request 3 ran once 2 was given up");
        assert_eq!(ticket, third);
        ran(answer);
        assert_eq!(said(&server, "ana"), "34");
        assert_eq!(refusal(server.start("Desk", say("ana", "k", 2, 2))), "REQUEST_STALE");
    }

    #[test]
    fn a_click_that_overtakes_its_mount_waits_for_it() {
        let server = saying_server();
        queued(server.start("Desk", say("ana", "k", 2, 1)));
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        ran(server.next().expect("the click runs behind its mount").1);
        assert_eq!(said(&server, "ana"), "2");
    }

    #[test]
    fn a_server_that_knows_no_client_takes_up_at_its_floor() {
        let server = saying_server();
        assert_eq!(refusal(server.start("Desk", say("ana", "k", 7, 7))), "SESSION_ENDED", "a click of a session no mount set up");
        queued(server.start("Desk", say("ana", "k", 9, 8)));
        ran(server.start("Desk", mount_of("ana", "k", 8, 8)));
        ran(server.next().expect("the click runs behind the mount").1);
        assert_eq!(said(&server, "ana"), "9");
    }

    fn session_lives(server: &EmbeddedServer) -> Json {
        let tables = orbital_core_base::json_value::value_to_json(&server.kernel.tables_fact());
        tables.as_array().unwrap().iter().find(|table| table["table"] == "sessionLives").unwrap()["entries"].clone()
    }

    #[test]
    fn a_mount_sent_while_a_request_of_an_unknown_session_was_out_runs_after_its_refusal() {
        let server = saying_server();
        assert_eq!(refusal(server.start("Desk", say("ana", "k", 5, 5))), "SESSION_ENDED");
        ran(server.start("Desk", mount_of("ana", "k", 6, 5)));
        ran(server.start("Desk", say("ana", "k", 7, 7)));
        assert_eq!(said(&server, "ana"), "7");
    }

    #[test]
    fn control_a_refused_request_with_no_order_leaves_nothing() {
        let server = saying_server();
        assert_eq!(refusal(server.start("Desk", EventRequest { order: None, ..say("ana", "k", 5, 5) })), "SESSION_ENDED");
        assert_eq!(session_lives(&server).as_f64(), Some(0.0));
    }

    #[test]
    fn a_session_with_no_room_to_keep_a_request_refuses_it_by_name() {
        let server = saying_server();
        for number in 0..crate::kernel::owners::MAILBOX_BOUND as u64 {
            queued(server.start("Desk", say("ana", "k", number + 2, 1)));
        }
        assert_eq!(refusal(server.start("Desk", say("ana", "k", 1 << 20, 1))), "DISPATCH_REFUSED");
    }

    #[test]
    fn a_request_refused_at_the_door_uses_its_number() {
        let server = saying_server();
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        assert!(server.start("Nowhere", say("ana", "k", 2, 2)).is_err());
        ran(server.start("Desk", say("ana", "k", 3, 2)));
        assert_eq!(said(&server, "ana"), "3");
    }

    #[test]
    fn a_gap_of_one_client_kernel_or_session_holds_no_other() {
        let server = saying_server();
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        ran(server.start("Desk", mount_of("bea", "k", 1, 1)));
        queued(server.start("Desk", say("ana", "k", 3, 2)));
        ran(server.start("Desk", say("ana", "reloaded", 5, 5)));
        ran(server.start("Desk", say("bea", "k", 2, 2)));
        assert_eq!((said(&server, "ana"), said(&server, "bea")), ("5".to_string(), "2".to_string()));
    }

    #[test]
    fn a_session_that_ends_answers_the_requests_it_held() {
        let server = saying_server();
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        let held = queued(server.start("Desk", say("ana", "k", 3, 2)));
        server.kernel.free_session("ana");
        let (ticket, answer) = server.next().expect("the held request is answered");
        assert_eq!((ticket, refusal(answer)), (held, "SESSION_ENDED"));
    }

    #[test]
    fn a_mount_after_a_session_ended_with_requests_waiting_waits_for_none_of_them() {
        let server = saying_server();
        ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
        for number in [3, 4] {
            queued(server.start("Desk", say("ana", "k", number, 2)));
        }
        server.kernel.free_session("ana");
        for _ in [3, 4] {
            assert_eq!(refusal(server.next().expect("the held request is answered").1), "SESSION_ENDED");
        }
        let mount = queued(server.start("Desk", mount_of("ana", "k", 5, 2)));
        assert_eq!(refusal(server.start("Desk", say("ana", "k", 2, 2))), "SESSION_ENDED");
        let (ticket, answer) = server.next().expect("the mount runs once number 2 is answered");
        assert_eq!(ticket, mount);
        ran(answer);
    }

    #[test]
    fn a_request_that_cannot_be_read_holds_nothing_behind_it() {
        let unread = json!({ "event": 7, "clientId": "ana", "order": { "by": "k", "number": 2, "floor": 2 } }).to_string();
        let held = || {
            let server = saying_server();
            ran(server.start("Desk", mount_of("ana", "k", 1, 1)));
            queued(server.start("Desk", say("ana", "k", 3, 2)));
            server
        };
        let server = held();
        assert_eq!(server.start_json("Desk", &unread).unwrap_err().code, "INVALID_REQUEST");
        ran(server.next().expect("request 3 runs").1);
        assert_eq!(said(&server, "ana"), "3");
        let server = held();
        let claims = EventRequest { held_payload: Some(1), ..say("ana", "k", 2, 2) };
        assert_eq!(refusal(server.start_client("Desk", claims)), "INVALID_REQUEST");
        ran(server.next().expect("request 3 runs").1);
    }

    /// A route mount parked on the host posts its seeds after what it announces has settled: the click behind it runs last.
    #[test]
    fn a_click_behind_a_mount_parked_on_the_host_runs_after_the_mounts_seeds() {
        let ask = json!(["random-bytes", 2, { "emit": { "success": "OK", "failure": "BAD" } }]);
        let schema = from_json_value(&json!({
            "name": "say", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Said", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "words", "type": "string", "default": "" }] },
                "traits": [{ "name": "Log", "linkedEntity": "Said", "listens": [{ "event": "$MOUNT", "triggers": "SEED" }], "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "SEED" }, { "key": "INIT" }, { "key": "OK" }, { "key": "BAD" }, { "key": "SAY", "input": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "SEED", "effects": [ask] },
                        { "from": "idle", "to": "idle", "event": "OK" },
                        { "from": "idle", "to": "idle", "event": "BAD" },
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.words", ["str/concat", "@entity.words", "i"]]] },
                        { "from": "idle", "to": "idle", "event": "SAY", "effects": [["set", "@entity.words", ["str/concat", "@entity.words", "@payload.word"]]] }] } }],
                "pages": [{ "name": "Home", "path": "/", "traits": [{ "ref": "Log" }] }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        let mount = EventRequest { route: Some("/".to_string()), ..mount_of("ana", "k", 1, 1) };
        let (flight, requests) = awaiting(server.start("Desk", mount));
        queued(server.start("Desk", say("ana", "k", 2, 1)));
        assert!(server.next().is_none(), "the click ran before the mount");
        ran(server.resume(flight, random_replies(requests)));
        ran(server.next().expect("the click runs next").1);
        assert_eq!(said(&server, "ana"), "i2");
    }

    #[test]
    fn a_place_whose_floor_is_past_its_number_is_refused() {
        assert_eq!(refusal(saying_server().start("Desk", say("ana", "k", 2, 3))), "INVALID_REQUEST");
    }

    #[test]
    fn a_request_behind_one_parked_on_the_host_waits_for_its_turn_in_the_mailbox() {
        let server = asking_for_ana();
        let ask = |number| EventRequest { order: Some(RequestPlace { by: "k".to_string(), number, floor: 1 }), ..ana_request() };
        let (flight, requests) = awaiting(server.start("Main", ask(1)));
        queued(server.start("Main", ask(2)));
        assert!(server.next().is_none(), "request 2 ran past the one parked before it");
        server.resume(flight, random_replies(requests)).unwrap();
        awaiting(server.next().expect("request 2 runs next").1);
    }

    #[test]
    fn a_keyed_self_dispatch_on_the_embedded_server_is_run_by_the_kernel() {
        let server = self_dispatching(keyed_hit(), json!([]));
        start_keyed(&server);
        assert_eq!(server.get_state("Target", None), "hit");
        assert_eq!(completions(&server), ["DONE"]);
    }

    #[test]
    fn control_an_unkeyed_self_dispatch_on_the_embedded_server_answers_in_turn() {
        let server = self_dispatching(json!(["program/dispatch", "Desk.Target.HIT", {}, { "emit": { "success": "DONE", "failure": "REFUSED" } }]), json!([]));
        assert!(matches!(server.start("Desk", go_asker()), Ok(ServerProgress::Done(_))));
        assert_eq!(server.get_state("Target", None), "hit");
        assert!(completions(&server).is_empty());
    }

    #[test]
    fn a_keyed_targets_host_ask_reaches_the_host_and_its_answer_resumes_it() {
        let server = self_dispatching(keyed_hit(), json!([["random-bytes", 2, { "emit": { "success": "OK", "failure": "BAD" } }]]));
        start_keyed(&server);
        let (_, progress) = server.next().expect("the target's ask is queued for the host");
        let (flight, requests) = awaiting(progress);
        assert!(matches!(requests[..], [PendingRequest { request: IoRequest::Random { .. }, .. }]), "{requests:?}");
        assert!(completions(&server).is_empty(), "the call waits on the target");
        server.resume(flight, random_replies(requests)).unwrap();
        assert_eq!(completions(&server), ["DONE"]);
    }

    /// Asks `1..=asks`: odd ones the host answers, even ones are later work the kernel starts, so each odd one is a
    /// host stage of its own.
    fn staged_batch(asks: u64) -> Vec<PendingRequest> {
        (1..=asks)
            .map(|n| {
                let work = if n % 2 == 0 { GuestWorkOnce::later(Box::new(|done| done(Ok(Value::Null)))) } else { GuestWorkOnce::of(Box::new(|| Ok(Value::Null))) };
                PendingRequest { id: RequestId::from_raw(n), request: IoRequest::GuestWork { op: "kernel/submit", work, key: None, site: None, reply: None } }
            })
            .collect()
    }

    /// A turn nobody posted, parked on `asks` as a kernel with no I/O pool hands it over.
    fn unposted(asks: u64) -> Core {
        let kernel = RuntimeKernel::host_asking_kernel();
        let core = Core::of(Arc::clone(&kernel));
        core.hear_unposted();
        kernel.park_unposted_turn(staged_batch(asks));
        core
    }

    fn next_flight(core: &Core) -> Option<(u64, Vec<PendingRequest>)> {
        let next = core.ready.lock().pop_front();
        next.map(|(_, answer, _)| awaiting(answer))
    }

    /// Answer every flight the turn hands over; how many there were.
    fn answered_stages(core: &Core) -> usize {
        let mut stages = 0;
        while let Some((flight, requests)) = next_flight(core) {
            let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Substrate(Ok(Value::Null)) }).collect();
            assert!(core.resume_now(flight, replies).is_ok(), "flight {flight} is answered");
            core.kernel.settle_host_work();
            stages += 1;
        }
        assert!(core.flights.lock().is_empty(), "no flight is left held");
        stages
    }

    #[test]
    fn an_unposted_turns_every_host_stage_reaches_the_host() {
        bounded(|| assert_eq!(answered_stages(&unposted(3)), 2));
    }

    #[test]
    fn control_an_unposted_turn_with_one_host_stage_is_handed_over_once() {
        bounded(|| assert_eq!(answered_stages(&unposted(1)), 1));
    }

    #[test]
    fn a_called_unit_of_an_unposted_turn_reaches_the_host() {
        bounded(|| {
            let kernel = RuntimeKernel::host_asking_kernel();
            let core = Core::of(Arc::clone(&kernel));
            core.hear_unposted();
            let reply = kernel.post_hit(None);
            kernel.settle_host_work();
            let mut service_asks = 0;
            for _ in 0..8 {
                let Some((flight, requests)) = next_flight(&core) else { break };
                let replies = requests
                    .into_iter()
                    .map(|pending| {
                        let answer = match &pending.request {
                            // The keyed row is not stored yet.
                            IoRequest::ReadRow { .. } => IoAnswer::Row(Ok(Value::Null)),
                            IoRequest::CallService { .. } => {
                                service_asks += 1;
                                IoAnswer::Service(Ok(Value::Null))
                            }
                            other => panic!("the called unit makes no such ask: {other:?}"),
                        };
                        IoReply { id: pending.id, answer }
                    })
                    .collect();
                assert!(core.resume_now(flight, replies).is_ok(), "flight {flight} is answered");
                kernel.settle_host_work();
            }
            assert_eq!(service_asks, 1, "the called unit's ask is handed over");
            assert!(crate::kernel::scheduler::outcome(reply).is_ok(), "the delivery ends");
            assert!(core.flights.lock().is_empty(), "no flight is left held");
        });
    }

    #[test]
    fn control_a_called_unit_of_a_posted_dispatch_is_not_handed_over_as_unposted() {
        bounded(|| {
            let kernel = RuntimeKernel::host_asking_kernel();
            let core = Core::of(Arc::clone(&kernel));
            core.hear_unposted();
            let _reply = kernel.post_hit(Some(kernel.host_token().expect("the host answers")));
            kernel.settle_host_work();
            assert!(next_flight(&core).is_none(), "its poster hears it");
        });
    }

    fn call_scope() -> CallScope {
        CallScope { asker: AskerWire::default(), scratch: None, session: None, op: None }
    }

    /// Ana's `tab-a` runs a streaming `call-service` on a `read_server` entity; one live message of it, sent as the host
    /// sends it after `change`, and what `tab-a` then receives.
    fn running_call_message(change: impl FnOnce(&RuntimeKernel)) -> Option<String> {
        let schema = from_json_value(&json!({
            "name": "Vault", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Vaults",
                "entity": { "name": "Vault", "persistence": "runtime", "access_waivers": { "read_server": "read by the server's traits" }, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Teller", "linkedEntity": "Vault",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "asking" }], "transitions": [
                        { "from": "idle", "to": "asking", "event": "TELL", "effects": [["call-service", "svc", "work", {}, { "emit": { "success": "DONE", "failure": "FAILED", "onMessage": "STEP" } }]] },
                        { "from": "asking", "to": "idle", "event": "DONE" },
                        { "from": "asking", "to": "idle", "event": "FAILED" }
                    ] } }]
            }]
        }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        let kernel = server.kernel();
        let mut stream = kernel.open_live_stream("tab-a", None).unwrap();
        let user = |id: &str| from_json_value::<Value>(&json!({ "id": id })).unwrap();
        mounted(&server, "tab-a");
        kernel.host_turn(Some("tab-a")).bind_test_identity(user("ana"));
        let started = server.start_json("Vaults", &json!({ "event": "TELL", "targetTrait": "Teller", "clientId": "tab-a" }).to_string()).unwrap();
        let started: Json = orbital_core_base::json_value::from_json_str(&started).unwrap();
        let named = started.pointer("/requests/0/request/site/ranAsRef").and_then(Json::as_str).expect("the ask names its run").to_string();
        change(kernel);
        let item = kernel.live_message_item_json("Teller", "STEP", r#"{"n":1}"#, Some("tab-a"), Some(&named)).unwrap();
        kernel.live_release(orbital_core_base::json_value::parse_deep_json(&item, "item_json").unwrap());
        stream.next(kernel).unwrap().map(|sent| sent.item.event)
    }

    #[test]
    fn a_running_calls_message_reaches_the_user_who_started_it_on_a_read_server_entity() {
        assert_eq!(running_call_message(|_| {}), Some("STEP".to_string()));
    }

    #[test]
    fn a_running_calls_message_reaches_the_tab_after_it_signs_in_as_someone_else() {
        let next_user = |kernel: &RuntimeKernel| {
            kernel.host_turn(Some("tab-a")).mirror_identity(&crate::effects::frame_delta::FrameIdentity::default());
            kernel.host_turn(Some("tab-a")).bind_test_identity(from_json_value(&json!({ "id": "bea" })).unwrap());
        };
        assert_eq!(running_call_message(next_user), Some("STEP".to_string()));
    }

    fn never_done(id: u64) -> PendingRequest {
        let site = CallSite {
            orbital: Some("Desk".to_string()),
            trait_name: "Asker".to_string(),
            follow_on: false,
            entity_id: crate::process_result::RUNTIME_SINGLETON.to_string(),
            emit: crate::resumable::CallRoutes { success: Some("DONE".to_string()), failure: Some("REFUSED".to_string()), ..Default::default() },
        };
        let work = GuestWorkOnce::later(Box::new(|_done| {}));
        PendingRequest { id: RequestId::from_raw(id), request: IoRequest::GuestWork { op: "program/dispatch", work, key: Some("k1".to_string()), site: Some(site), reply: None } }
    }

    #[test]
    fn a_second_keyed_dispatch_under_a_pending_key_is_refused() {
        let server = self_dispatching(keyed_hit(), json!([]));
        let mut requests = vec![never_done(1), never_done(2)];
        let asks = server.hold_reply_waits(&mut requests, &call_scope());
        assert!(requests.is_empty());
        assert!(matches!(asks.answered[0].answer, IoAnswer::ServiceDeferred), "{:?}", asks.answered);
        assert!(matches!(asks.answered[1].answer, IoAnswer::Substrate(Err(_))), "{:?}", asks.answered);
    }

    #[test]
    fn a_cancelled_key_drops_its_lease() {
        let server = self_dispatching(keyed_hit(), json!([]));
        server.hold_reply_waits(&mut vec![never_done(1)], &call_scope());
        let mut cancel = vec![PendingRequest { id: RequestId::from_raw(2), request: IoRequest::CancelCall { key: "k1".to_string() } }];
        server.hold_reply_waits(&mut cancel, &call_scope());
        assert_eq!(cancel.len(), 1, "the host still hears the cancel");
        assert!(server.kernel.keyed_parks.leases.begin("k1").is_some());
    }

    #[test]
    fn a_request_for_a_busy_process_waits_in_that_process_mailbox_and_starts_in_arrival_order() {
        let server = asking_for_ana();
        let (held, held_requests) = awaiting(server.start("Main", ana_request()));
        assert!(server.holds_process(held), "the fixture's unkeyed ask holds the session's process");
        let Ok(ServerProgress::Queued { ticket: second }) = server.start("Main", ana_request()) else { panic!("the second request waits for the process") };
        let Ok(ServerProgress::Queued { ticket: third }) = server.start("Main", ana_request()) else { panic!("the third request waits behind the second") };
        assert!(server.next().is_none(), "nothing starts while the flight holds the process");
        assert!(matches!(server.resume(held, random_replies(held_requests)), Ok(ServerProgress::Done(_))));
        let (ticket, answer) = server.next().expect("the earlier request starts once the process is free");
        assert_eq!(ticket, second);
        let (second_flight, second_requests) = awaiting(answer);
        assert!(server.next().is_none(), "the later request stays behind the one that now holds the process");
        assert!(matches!(server.resume(second_flight, random_replies(second_requests)), Ok(ServerProgress::Done(_))));
        let (ticket, answer) = server.next().expect("the later request starts after it");
        assert_eq!(ticket, third);
        let (third_flight, third_requests) = awaiting(answer);
        assert!(matches!(server.resume(third_flight, random_replies(third_requests)), Ok(ServerProgress::Done(_))));
        assert!(server.next().is_none());
    }

    #[test]
    fn g_orbital_core_323b_two_racing_starts_into_one_process_both_run_and_neither_is_refused() {
        let server = std::sync::Arc::new(asking_for_ana());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let (server, barrier) = (std::sync::Arc::clone(&server), std::sync::Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    server.start("Main", ana_request())
                })
            })
            .collect();
        let answers: Vec<_> = racers.into_iter().map(|racer| racer.join().expect("a racing start does not panic")).collect();
        assert!(answers.iter().all(|answer| answer.is_ok()), "a start was refused: {answers:?}");
        let held = answers.iter().filter(|answer| matches!(answer, Ok(ServerProgress::Await { .. }))).count();
        let queued = answers.iter().filter(|answer| matches!(answer, Ok(ServerProgress::Queued { .. }))).count();
        assert_eq!((held, queued), (1, 1), "one start holds the process and the other waits behind it: {answers:?}");
        let mut pending: Vec<(u64, Vec<PendingRequest>)> = Vec::new();
        let mut waiting: Vec<u64> = Vec::new();
        for answer in answers {
            match answer {
                Ok(ServerProgress::Await { flight, requests }) => pending.push((flight, requests)),
                Ok(ServerProgress::Queued { ticket }) => waiting.push(ticket),
                other => panic!("unexpected answer {other:?}"),
            }
        }
        let (flight, requests) = pending.pop().expect("the holder");
        assert!(matches!(server.resume(flight, random_replies(requests)), Ok(ServerProgress::Done(_))));
        let (ticket, answer) = server.next().expect("the waiting start runs once the holder is done");
        assert_eq!(ticket, waiting[0]);
        let (second, second_requests) = awaiting(answer);
        assert!(matches!(server.resume(second, random_replies(second_requests)), Ok(ServerProgress::Done(_))));
    }

    /// Post `GO` of `effect` as a dispatch nobody waits on, drain once, and hear the host's wake.
    fn woken_by_an_unposted_turn(effect: Json, within: std::time::Duration) -> Result<(), std::sync::mpsc::RecvTimeoutError> {
        let server = EmbeddedServer::new(program("App", "AppOrbital", "Note", "AppTrait", effect), crate::support::SCHEDULER).unwrap();
        let (woke, heard) = std::sync::mpsc::channel();
        server.on_ready(Arc::new(move || {
            let _ = woke.send(());
        }));
        let start = crate::kernel::viewer_dispatch::event_start("AppTrait".to_string(), None, "GO".to_string(), Value::Null, None, None, None);
        // Posted and drained as one host call, so the post itself tells nobody.
        let call = server.kernel.host_drain();
        drop(server.kernel.program_turn().post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program));
        server.kernel.settle_host_work();
        drop(call);
        heard.recv_timeout(within)
    }

    #[test]
    fn an_answer_that_lands_while_no_host_call_is_in_progress_wakes_the_host() {
        bounded(|| {
            let server = calling_server("runtime", routed_call(json!({})), json!([]));
            let (woke, heard) = std::sync::mpsc::channel();
            server.on_ready(Arc::new(move || {
                let _ = woke.send(());
            }));
            send_go(&server, None);
            assert_eq!(heard.recv_timeout(std::time::Duration::from_secs(4)), Ok(()));
            assert_eq!(answer_as_host(&server), 1);
            assert_eq!(server.get_state("AppTrait", None), "done");
        });
    }

    /// `AppTrait`'s `GO` runs `effect`; `OK` moves it to `done`, `BAD` to `failed`.
    fn calling_server(persistence: &str, effect: Json, ticks: Json) -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                // A persistent entity with no `@read` refuses a viewer's fetch before the store is asked.
                "entity": { "name": "Doc", "persistence": persistence, "read_policy": true, "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "AppTrait", "linkedEntity": "Doc", "ticks": ticks, "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                        { "from": "idle", "to": "done", "event": "OK" },
                        { "from": "idle", "to": "failed", "event": "BAD" }
                    ] } }]
            }]
        }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn routed_call(extra: Json) -> Json {
        let mut config = json!({ "emit": { "success": "OK", "failure": "BAD" } });
        if let (Some(into), Some(from)) = (config.as_object_mut(), extra.as_object()) {
            into.extend(from.clone());
        }
        json!(["call-service", "svc", "work", {}, config])
    }

    /// Send `GO` to `session` as a delivery nobody posted, and drain once.
    fn send_go(server: &EmbeddedServer, session: Option<&str>) {
        let start = crate::kernel::viewer_dispatch::event_start("AppTrait".to_string(), None, "GO".to_string(), Value::Null, None, None, None);
        let dispatch = ViewerDispatch::new(None, None, start);
        let _call = server.kernel.host_drain();
        match session {
            Some(session) => drop(server.kernel.host_turn(Some(session)).post_dispatch(dispatch, PostTo::Viewer)),
            None => drop(server.kernel.program_turn().post_dispatch(dispatch, PostTo::Program)),
        }
        server.kernel.settle_host_work();
    }

    fn host_reply(pending: PendingRequest) -> IoReply {
        let answer = match &pending.request {
            IoRequest::CallService { .. } => IoAnswer::Service(Ok(Value::Null)),
            IoRequest::ListRows { .. } => IoAnswer::Rows(Ok(Vec::new())),
            other => panic!("the fixture makes no such ask: {other:?}"),
        };
        IoReply { id: pending.id, answer }
    }

    /// Answer every flight the server hands over; how many there were.
    fn answer_as_host(server: &EmbeddedServer) -> usize {
        let mut flights = 0;
        while let Some((_, progress)) = server.next() {
            let (flight, requests) = awaiting(progress);
            server.resume(flight, requests.into_iter().map(host_reply).collect()).unwrap();
            flights += 1;
        }
        flights
    }

    #[test]
    fn an_unposted_deliverys_store_read_is_answered_by_the_host() {
        bounded(|| {
            let server = calling_server("persistent", json!(["fetch", "Doc", { "emit": { "success": "OK", "failure": "BAD" } }]), json!([]));
            send_go(&server, None);
            let mut listed = 0;
            let mut asked = Vec::new();
            while let Some((_, mut progress)) = server.next() {
                while let Ok(ServerProgress::Await { flight, requests }) = progress {
                    listed += requests.iter().filter(|pending| matches!(pending.request, IoRequest::ListRows { .. })).count();
                    asked.extend(requests.iter().map(|pending| format!("{:?}", pending.request)));
                    let replies = requests.into_iter().map(|pending| match pending.request {
                        // The step's own `@entity` row: the store holds none.
                        IoRequest::ReadRow { .. } => IoReply { id: pending.id, answer: IoAnswer::Row(Ok(Value::Null)) },
                        _ => host_reply(pending),
                    });
                    progress = server.resume(flight, replies.collect());
                }
                progress.unwrap();
            }
            let state = server.get_state("AppTrait", None);
            assert_eq!((listed, state.as_str()), (1, "done"), "the host was asked: {asked:?}");
        });
    }

    #[test]
    fn a_tick_fired_steps_service_call_is_answered_by_the_host() {
        bounded(|| {
            let ticks = json!([{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [routed_call(json!({}))] }]);
            let server = calling_server("runtime", json!(["log", "go"]), ticks);
            assert_eq!(server.kernel.send_due_tick("AppTrait", "beat"), crate::kernel::owners::DueTickSent::Sent);
            server.kernel.settle_host_work();
            assert_eq!(answer_as_host(&server), 1);
            assert_eq!(server.get_state("AppTrait", None), "done");
        });
    }

    /// `AppTrait` running `effects` on `GO` and on the tick `beat`, beside a persistent `Doc` whose `n` is a number; `rows`
    /// is the store its kernel answers from, or none for a server whose host holds the rows. The trait's own entity is
    /// `[runtime]` with no rows, so the tick runs once on the singleton and its first ask of the store is the effect's
    /// (EXEC-TICK-5: a persistent entity with no rows fires nothing).
    fn doc_server(effects: Json, rows: Option<Arc<crate::InMemoryEntityCache>>) -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Beat", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "AppTrait", "linkedEntity": "Beat",
                    "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": effects.clone() }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": effects },
                            { "from": "idle", "to": "done", "event": "OK" },
                            { "from": "idle", "to": "failed", "event": "BAD" }
                        ] } }]
            }, {
                "name": "Docs",
                "entity": { "name": "Doc", "persistence": "persistent", "read_policy": true, "create_policy": true,
                    "fields": [{ "name": "id", "type": "string" }, { "name": "n", "type": "number" }] },
                "traits": []
            }]
        }))
        .unwrap();
        match rows {
            Some(rows) => EmbeddedServer::with_source(schema, rows, crate::config::HostScheduler::CallingThread).unwrap(),
            None => EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap(),
        }
    }

    fn fire_beat(server: &EmbeddedServer) {
        assert_eq!(server.kernel.send_due_tick("AppTrait", "beat"), crate::kernel::owners::DueTickSent::Sent);
        server.kernel.settle_host_work();
    }

    fn create_docs(count: usize) -> Json {
        Json::Array((0..count).map(|n| json!(["persist", "create", "Doc", { "id": format!("d{n}") }])).collect())
    }

    fn holds_doc(rows: &crate::InMemoryEntityCache, id: &str) -> bool {
        rows.find("Doc", id).unwrap().is_some()
    }

    #[test]
    fn an_unposted_delivery_writes_its_row_without_asking_the_hook() {
        bounded(|| {
            let rows = Arc::new(crate::InMemoryEntityCache::new());
            let server = doc_server(create_docs(1), Some(rows.clone()));
            fire_beat(&server);
            let heard = server.next().map(|(_, progress)| awaiting(progress).1);
            assert!(heard.is_none(), "the host was asked: {heard:?}");
            assert!(holds_doc(&rows, "d0"));
        });
    }

    #[test]
    fn control_a_server_with_no_source_asks_its_host_for_the_rows() {
        bounded(|| {
            let server = doc_server(create_docs(1), None);
            fire_beat(&server);
            let (_, progress) = server.next().expect("the delivery's ask is handed over");
            let (_, requests) = awaiting(progress);
            assert!(requests.iter().any(|pending| pending.request.is_row_ask()), "{requests:?}");
        });
    }

    fn go_of_app() -> EventRequest {
        EventRequest { event: "GO".to_string(), target_trait: Some("AppTrait".to_string()), ..Default::default() }
    }

    #[test]
    fn a_flighted_dispatch_that_asks_a_service_awaits_only_the_service() {
        bounded(|| {
            let rows = Arc::new(crate::InMemoryEntityCache::new());
            let server = doc_server(json!([["persist", "create", "Doc", { "id": "d0" }], routed_call(json!({}))]), Some(rows));
            let (_, requests) = awaiting(server.start("Main", go_of_app()));
            assert!(!requests.is_empty() && requests.iter().all(|pending| matches!(pending.request, IoRequest::CallService { .. })), "{requests:?}");
        });
    }

    #[test]
    fn control_a_flighted_dispatch_with_only_rows_ends() {
        bounded(|| {
            let rows = Arc::new(crate::InMemoryEntityCache::new());
            let server = doc_server(create_docs(1), Some(rows.clone()));
            assert!(matches!(server.start("Main", go_of_app()), Ok(ServerProgress::Done(_))), "the run ends");
            assert!(holds_doc(&rows, "d0"));
        });
    }

    /// The state `AppTrait` is left in by a tick whose first step fetches a stored row whose `n` is `n`.
    fn state_after_fetching(n: Json) -> String {
        let rows =Arc::new(crate::InMemoryEntityCache::new());
        rows.write("Doc", "d0", &from_json_value(&json!({ "id": "d0", "n": n })).unwrap()).unwrap();
        let server = doc_server(json!([["fetch", "Doc", { "emit": { "success": "OK", "failure": "BAD" } }]]), Some(rows));
        fire_beat(&server);
        server.get_state("AppTrait", None)
    }

    #[test]
    fn a_misfit_row_the_kernel_answers_a_ticks_first_step_fails_the_fetch() {
        bounded(|| assert_eq!(state_after_fetching(json!("seven")), "failed"));
    }

    #[test]
    fn control_a_fitting_row_answers_a_ticks_first_step() {
        bounded(|| assert_eq!(state_after_fetching(json!(7)), "done"));
    }

    fn tick_writes(count: usize) {
        let rows = Arc::new(crate::InMemoryEntityCache::new());
        let server = doc_server(create_docs(count), Some(rows.clone()));
        fire_beat(&server);
        assert!(holds_doc(&rows, &format!("d{}", count - 1)), "the tick did not end");
    }

    #[test]
    fn a_tick_writing_many_rows_ends_on_a_default_thread_stack() {
        bounded(|| tick_writes(500));
    }

    #[test]
    fn control_a_tick_writing_one_row_ends() {
        bounded(|| tick_writes(1));
    }

    fn state_of_ana(server: &EmbeddedServer) -> String {
        server.kernel.host_turn(Some("ana")).held_states(&["AppTrait".to_string()], None).remove("AppTrait").unwrap_or_default()
    }

    #[test]
    fn a_deliverys_keyed_completion_runs_in_the_deliverys_session() {
        bounded(|| {
            let server = calling_server("runtime", routed_call(json!({ "key": "k1" })), json!([]));
            mounted(&server, "ana");
            send_go(&server, Some("ana"));
            let (_, progress) = server.next().expect("the delivery's ask is handed over");
            let progress = progress.expect("an await");
            let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
            let site = requests[0].request.site_mut().expect("a keyed ask has a call site").clone();
            server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
            let completion = CompletionWire::Call { site, key: Some("k1".to_string()), outcome: CallOutcomeWire::Answered { ok: Value::Null } };
            let (orbital, request) = server.completion_request(completion).unwrap().expect("the site routes success");
            assert!(matches!(server.start(&orbital, request), Ok(ServerProgress::Done(_))));
            assert_eq!(state_of_ana(&server), "done");
            assert_eq!(server.get_state("AppTrait", None), "idle");
        });
    }

    /// `ana` makes a call keyed `job`, then `stopper` cancels that key: the server, the key called and the key cancelled.
    fn keyed_then_stopped_by(stopper: &str) -> (EmbeddedServer, String, String) {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "AppTrait", "linkedEntity": "Doc", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [routed_call(json!({ "key": "job" }))] },
                        { "from": "idle", "to": "idle", "event": "STOP", "effects": [["cancel-call", "job"]] },
                        { "from": "idle", "to": "idle", "event": "OK" },
                        { "from": "idle", "to": "idle", "event": "BAD" }
                    ] } }]
            }]
        }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        mounted(&server, "ana");
        mounted(&server, "bo");
        let request = |event: &str, client: &str| EventRequest { event: event.to_string(), target_trait: Some("AppTrait".to_string()), client_id: Some(client.to_string()), ..Default::default() };
        let (flight, asks) = awaiting(server.start("Main", request("GO", "ana")));
        let called = match &asks[0].request { IoRequest::CallService { key: Some(key), .. } => key.clone(), other => panic!("a keyed call: {other:?}") };
        server.resume(flight, vec![IoReply { id: asks[0].id, answer: IoAnswer::ServiceDeferred }]).unwrap();
        assert_eq!(server.kernel.pending_asks().len(), 1, "ana's call is open");
        let (flight, asks) = awaiting(server.start("Main", request("STOP", stopper)));
        let cancelled = match &asks[0].request { IoRequest::CancelCall { key } => key.clone(), other => panic!("a cancel: {other:?}") };
        server.resume(flight, vec![IoReply { id: asks[0].id, answer: IoAnswer::Cancelled(Ok(())) }]).unwrap();
        (server, called, cancelled)
    }

    #[test]
    fn another_sessions_cancel_of_the_same_key_leaves_the_call_open() {
        bounded(|| {
            let (server, called, cancelled) = keyed_then_stopped_by("bo");
            assert_ne!(cancelled, called, "bo's cancel names bo's own call");
            assert_eq!(server.kernel.pending_asks().len(), 1, "ana's ask is still recorded");
        });
    }

    #[test]
    fn control_the_callers_own_cancel_ends_its_call() {
        bounded(|| {
            let (server, called, cancelled) = keyed_then_stopped_by("ana");
            assert_eq!(cancelled, called);
            assert!(server.kernel.pending_asks().is_empty());
        });
    }

    #[test]
    fn a_client_less_calls_completion_runs_in_its_own_session() {
        bounded(|| {
            for extra in [json!({ "key": "k1" }), json!({})] {
                let server = calling_server("runtime", routed_call(extra), json!([]));
                let request = EventRequest { event: "GO".to_string(), target_trait: Some("AppTrait".to_string()), ..Default::default() };
                let progress = server.start("Main", request).expect("an await");
                let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
                let site = requests[0].request.site_mut().expect("a call has a site").clone();
                let key = match &requests[0].request { super::super::wire::IoRequestWire::CallService { key, .. } => key.clone(), _ => panic!("a call") };
                server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
                server.kernel.settle_host_work();
                let completion = CompletionWire::Call { site, key, outcome: CallOutcomeWire::Answered { ok: Value::Null } };
                let (orbital, request) = server.completion_request(completion).unwrap().expect("the site routes success");
                assert_eq!(request.client_id, None, "the host is told no session");
                let session = server.tickets.lock().minted.values().find_map(|made| made.request.client_id.clone()).expect("the kept copy runs in the scratch session");
                assert!(!server.kernel.scratch_retired(&session), "owed a completion");
                assert!(matches!(server.start(&orbital, request), Ok(ServerProgress::Done(_))));
                server.kernel.settle_host_work();
                assert!(server.kernel.scratch_retired(&session), "freed once the call settled");
            }
        });
    }

    #[test]
    fn a_program_wide_asks_record_is_its_callers_alone() {
        bounded(|| {
            for (stopper, left) in [("bo", 1), ("ana", 0)] {
                let schema = from_json_value(&json!({
                    "name": "App", "typeContractVersion": 1, "orbitals": [{
                        "name": "Main",
                        "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                        "traits": [{ "name": "AppTrait", "linkedEntity": "Doc", "stateMachine": {
                            "states": [{ "name": "idle", "isInitial": true }],
                            "transitions": [
                                { "from": "idle", "to": "idle", "event": "GO", "effects": [routed_call(json!({ "key": "job" }))] },
                                { "from": "idle", "to": "idle", "event": "STOP", "effects": [["cancel-call", "job"]] },
                                { "from": "idle", "to": "idle", "event": "OK" },
                                { "from": "idle", "to": "idle", "event": "BAD" }
                            ] } }],
                        "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "AppTrait" }] }]
                    }]
                }))
                .unwrap();
                let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
                mounted(&server, "ana");
                mounted(&server, "bo");
                let request = |event: &str, client: &str| EventRequest { event: event.to_string(), target_trait: Some("AppTrait".to_string()), client_id: Some(client.to_string()), ..Default::default() };
                let (flight, asks) = awaiting(server.start("Main", request("GO", "ana")));
                server.resume(flight, vec![IoReply { id: asks[0].id, answer: IoAnswer::ServiceDeferred }]).unwrap();
                let (flight, asks) = awaiting(server.start("Main", request("STOP", stopper)));
                server.resume(flight, vec![IoReply { id: asks[0].id, answer: IoAnswer::Cancelled(Ok(())) }]).unwrap();
                assert_eq!(server.kernel.pending_asks().len(), left, "STOP by {stopper}");
            }
        });
    }

    #[test]
    fn an_outcome_with_no_route_ends_its_record() {
        bounded(|| {
            for gpu in [false, true] {
                let server = calling_server("runtime", json!(["call-service", "svc", "work", {}, { "key": "k1", "emit": { "failure": "BAD" } }]), json!([]));
                mounted(&server, "ana");
                let request = EventRequest { event: "GO".to_string(), target_trait: Some("AppTrait".to_string()), client_id: Some("ana".to_string()), ..Default::default() };
                let progress = server.start("Main", request).expect("an await");
                let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
                let site = requests[0].request.site_mut().expect("a call has a site").clone();
                let key = match &requests[0].request { super::super::wire::IoRequestWire::CallService { key: Some(key), .. } => key.clone(), _ => panic!("a keyed call") };
                server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
                assert_eq!(server.kernel.pending_asks().len(), 1);
                if gpu {
                    let ask = HeldGpuAsk { ticket: 1, op: OsOp::Recv, args: Vec::new(), key: Some(key), site: Some(site), orbital: None };
                    assert!(server.gpu_completion(&ask, Ok(Value::Null)).is_none());
                } else {
                    let completion = CompletionWire::Call { site, key: Some(key), outcome: CallOutcomeWire::Answered { ok: Value::Null } };
                    assert!(server.completion_request(completion).unwrap().is_none());
                }
                server.kernel.settle_host_work();
                assert!(server.kernel.pending_asks().is_empty(), "gpu: {gpu}");
            }
        });
    }

    #[test]
    fn a_held_gpu_completion_refused_at_the_door_ends_its_record() {
        bounded(|| {
            let server = calling_server("runtime", routed_call(json!({ "key": "k1" })), json!([]));
            mounted(&server, "ana");
            let request = EventRequest { event: "GO".to_string(), target_trait: Some("AppTrait".to_string()), client_id: Some("ana".to_string()), ..Default::default() };
            let progress = server.start("Main", request).expect("an await");
            let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
            let site = requests[0].request.site_mut().expect("a call has a site").clone();
            let key = match &requests[0].request { super::super::wire::IoRequestWire::CallService { key: Some(key), .. } => key.clone(), _ => panic!("a keyed call") };
            server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
            let ask = HeldGpuAsk { ticket: 1, op: OsOp::Recv, args: Vec::new(), key: Some(key), site: Some(site), orbital: None };
            let done = server.gpu_completion(&ask, Ok(Value::Null)).expect("the site routes success");
            server.kernel.settle_host_work();
            assert_eq!(server.kernel.pending_asks().len(), 1, "control: held for its request");
            // An `$UNMOUNT` naming no trait is answered at the door, so no step comes for this completion.
            let refused = EventRequest { event: "$UNMOUNT".to_string(), client_id: Some("ana".to_string()), held_payload: Some(done.held_payload), ..Default::default() };
            server.start("Main", refused).expect("answered at the door");
            server.kernel.settle_host_work();
            assert!(server.kernel.pending_asks().is_empty());
        });
    }

    #[test]
    fn control_a_flight_abandoned_after_a_deferred_call_keeps_it_owed_until_its_completion() {
        bounded(|| {
            let schema = from_json_value(&json!({
                "name": "App", "typeContractVersion": 1, "orbitals": [{
                    "name": "Main",
                    "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                    "traits": [{ "name": "AppTrait", "linkedEntity": "Doc", "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }],
                        "transitions": [
                            { "from": "idle", "to": "idle", "event": "GO", "effects": [routed_call(json!({ "key": "k1" })), ["call-service", "svc", "again", {}]] },
                            { "from": "idle", "to": "done", "event": "OK" },
                            { "from": "idle", "to": "idle", "event": "BAD" }
                        ] } }]
                }]
            }))
            .unwrap();
            let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
            mounted(&server, "ana");
            let request = EventRequest { event: "GO".to_string(), target_trait: Some("AppTrait".to_string()), client_id: Some("ana".to_string()), ..Default::default() };
            let progress = server.start("Main", request).expect("an await");
            let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
            assert_eq!(requests.len(), 1, "the unkeyed call is asked after the keyed one is answered");
            let site = requests[0].request.site_mut().expect("a call has a site").clone();
            let key = match &requests[0].request { super::super::wire::IoRequestWire::CallService { key: Some(key), .. } => key.clone(), _ => panic!("a keyed call") };
            let (second, _) = awaiting(server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]));
            assert!(server.abandon(second));
            server.kernel.settle_host_work();
            assert_eq!(server.kernel.pending_asks().len(), 1, "the host still holds the call");
            let completion = CompletionWire::Call { site, key: Some(key), outcome: CallOutcomeWire::Answered { ok: Value::Null } };
            let (orbital, request) = server.completion_request(completion).unwrap().expect("the site routes success");
            server.start(&orbital, request).expect("the completion runs");
            server.kernel.settle_host_work();
            assert!(server.kernel.pending_asks().is_empty());
        });
    }

    #[test]
    fn a_deliverys_flight_is_refused_dispatch_ended_when_its_session_ends() {
        bounded(|| {
            let server = calling_server("runtime", routed_call(json!({})), json!([]));
            mounted(&server, "ana");
            send_go(&server, Some("ana"));
            let (_, progress) = server.next().expect("the delivery's ask is handed over");
            let (flight, requests) = awaiting(progress);
            server.kernel.free_session("ana");
            let refused = server.resume(flight, requests.into_iter().map(host_reply).collect()).expect_err("the session ended");
            assert_eq!(refused.code, "DISPATCH_ENDED");
        });
    }

    #[test]
    fn a_dropped_scratch_sessions_completion_runs_in_it_and_frees_it() {
        bounded(|| {
            let server = calling_server("runtime", routed_call(json!({ "key": "k1" })), json!([]));
            let scratch = server.kernel.enter_scratch_session();
            send_go(&server, scratch.scratch_id());
            let (_, progress) = server.next().expect("the delivery's ask is handed over");
            let progress = progress.expect("an await");
            let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
            let site = requests[0].request.site_mut().expect("a keyed ask has a call site").clone();
            server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
            drop(scratch);
            server.kernel.settle_host_work();
            let completion = CompletionWire::Call { site, key: Some("k1".to_string()), outcome: CallOutcomeWire::Answered { ok: Value::Null } };
            let (orbital, request) = server.completion_request(completion).unwrap().expect("the site routes success");
            let session = request.client_id.clone().expect("the completion names the session that asked");
            assert!(matches!(server.start(&orbital, request), Ok(ServerProgress::Done(_))));
            server.kernel.settle_host_work();
            assert!(server.kernel.pending_asks().is_empty());
            assert!(server.kernel.scratch_retired(&session), "nothing is owed: the session is gone");
        });
    }

    #[test]
    fn control_a_turn_that_asks_nothing_off_the_host_thread_wakes_no_host() {
        let woke = woken_by_an_unposted_turn(json!(["emit", "APP_DONE", {}]), std::time::Duration::from_millis(200));
        assert!(woke.is_err(), "{woke:?}");
    }

    /// `GO` emits `LOCAL`, which no browser hears, from a trait the server runs; the stream and response event names.
    fn streamed_and_answered(wire: bool) -> (Vec<String>, Vec<String>) {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Host", "linkedEntity": "Job", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "LOCAL", {}], ["call-service", "svc", "work", {}]] }]
                } }]
            }]
        }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        mounted(&server, "tab-1");
        let request = EventRequest { client_id: Some("tab-1".to_string()), ..asking_request() };
        let (flight, requests) = awaiting(server.start_as("Main", request, RequestCaller { wire, client: Some(false), ..Default::default() }));
        let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
        let Ok(ServerProgress::Done(response)) = server.resume(flight, replies) else { panic!("the run ends") };
        let stream = serde_json::to_value(&*server.dispatch_stream.lock()).unwrap();
        let streamed = stream.as_array().expect("items").iter().filter(|item| item["type"] == "event").map(|item| item["data"]["event"].as_str().expect("an event name").to_string()).collect();
        let view = server.kernel().client_view_for(response.clone(), Some("tab-1")).unwrap();
        let answered = if wire { view } else { response };
        (streamed, answered.emitted_events.into_iter().map(|emitted| emitted.event).collect())
    }

    #[test]
    fn a_wire_requests_stream_carries_only_what_its_client_view_does() {
        bounded(|| {
            let (streamed, viewed) = streamed_and_answered(true);
            assert!(!viewed.contains(&"LOCAL".to_string()), "the fixture's emit is one no browser hears: {viewed:?}");
            assert_eq!(streamed, viewed);
        });
    }

    #[test]
    fn control_a_non_wire_requests_stream_keeps_every_event() {
        bounded(|| {
            let (streamed, answered) = streamed_and_answered(false);
            assert!(streamed.contains(&"LOCAL".to_string()), "{streamed:?}");
            assert_eq!(streamed, answered);
        });
    }

    struct LateFile;

    impl crate::kernel::lazy::LazySource for LateFile {
        fn read(&self, _file: &str) -> Result<crate::kernel::lazy::LazyProgram, String> {
            let schema = from_json_value(&json!({
                "name": "Late", "typeContractVersion": 1, "orbitals": [{
                    "name": "Late",
                    "entity": { "name": "Memo", "collection": "memos", "fields": [{ "name": "id", "type": "string" }] },
                    "auxiliaryEntities": [{ "name": "Draft", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }],
                    "traits": [{ "name": "Hear", "linkedEntity": "Draft", "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }, { "name": "heard" }],
                        "transitions": [{ "from": "idle", "to": "heard", "event": "HEARD", "effects": [] }] } }]
                }]
            }))
            .map_err(|e| format!("{e}"))?;
            Ok(crate::kernel::lazy::LazyProgram { schema })
        }
    }

    fn lazy_schema() -> OrbitalSchema {
        from_json_value(&json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{
                "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Idle", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [] }] } }]
            }],
            "lazyPages": [{ "path": "/late", "name": "LatePage", "orbital": "Late", "orbRef": "lazy/Late.orb",
                "traits": [{ "name": "Hear", "dispatchMode": "persistedAwaited", "embeds": [],"listens": [], "backgroundTicks": false }] }]
        }))
        .unwrap()
    }

    fn lazy_server() -> EmbeddedServer {
        EmbeddedServer::with_halves(lazy_schema(), crate::config::ProgramHalves::Whole, crate::config::HostScheduler::CallingThread, Some(std::sync::Arc::new(LateFile))).unwrap()
    }

    fn surface_orbitals(server: &EmbeddedServer) -> Json {
        server.kernel().contract_query(crate::kernel::contract_query::ContractQuery::ProgramSurface).unwrap()["orbitals"].clone()
    }

    #[test]
    fn a_request_that_loads_a_lazy_orbital_leaves_it_in_the_program_surface_with_its_collections() {
        let server = lazy_server();
        let request = EventRequest { event: "HEARD".to_string(), target_trait: Some("Hear".to_string()), ..Default::default() };
        assert!(matches!(server.start("Late", request), Ok(ServerProgress::Done(_))), "the run ends");
        let orbitals = surface_orbitals(&server);
        assert_eq!(
            orbitals[0],
            json!({ "name": "Late", "entities": [
                { "name": "Memo", "collection": "memos", "browser": false, "runtime": false },
                { "name": "Draft", "browser": false, "runtime": true }
            ] })
        );
    }

    #[test]
    fn a_lazy_file_the_host_read_is_loaded_once_and_its_traits_run() {
        let program = || crate::kernel::lazy::LazySource::read(&LateFile, "lazy/Late.orb").unwrap().schema;
        let mut stub = lazy_schema();
        stub.lazy_pages.iter_mut().flatten().for_each(|page| page.browser_stores = [("Kept".to_string(), "kept".to_string())].into());
        let server = EmbeddedServer::with_halves(stub, crate::config::ProgramHalves::Whole, crate::config::HostScheduler::CallingThread, Some(std::sync::Arc::new(crate::HostReadLazy))).unwrap();
        let stores = |server: &EmbeddedServer| server.kernel().contract_query(crate::kernel::contract_query::ContractQuery::BrowserStores).unwrap();
        assert_eq!(stores(&server), json!({ "Kept": "kept" }), "the stub names the store before the file is loaded");
        assert!(server.load_lazy_files(vec![("lazy/Late.orb".to_string(), program())]).unwrap().is_empty());
        assert!(server.load_lazy_files(vec![("lazy/Late.orb".to_string(), program())]).unwrap().is_empty(), "a file loaded already is nothing to do");
        let request = EventRequest { event: "HEARD".to_string(), target_trait: Some("Hear".to_string()), ..Default::default() };
        assert!(matches!(server.start("Late", request), Ok(ServerProgress::Done(_))), "the run ends");
        assert_eq!(surface_orbitals(&server)[0]["name"], json!("Late"));
        let mut other = program();
        other.orbitals[0].name = "Elsewhere".into();
        let refused = server.load_lazy_files(vec![("lazy/Elsewhere.orb".to_string(), other)]).unwrap();
        assert!(matches!(&refused[..], [left] if left.file == "lazy/Elsewhere.orb"), "a file no page names is refused: {refused:?}");
    }

    #[test]
    fn control_a_request_that_loads_nothing_lists_only_the_registered_orbitals() {
        let server = lazy_server();
        let request = EventRequest { event: "GO".to_string(), target_trait: Some("Idle".to_string()), ..Default::default() };
        assert!(matches!(server.start("Main", request), Ok(ServerProgress::Done(_))), "the run ends");
        assert_eq!(
            surface_orbitals(&server),
            json!([{ "name": "Main", "entities": [{ "name": "Note", "browser": false, "runtime": true }] }])
        );
    }

    /// `Reader`'s `GO` waits on a service call, emits a row of `bo`'s and one event no browser hears, then fetches.
    fn reading_server() -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "Park","typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Doc", "read_policy": ["=", "@entity.owner", "@user.id"],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }] },
                "traits": [
                    { "name": "Reader", "linkedEntity": "Doc",
                      "emits": [
                          { "event": "LOADED", "scope": "external", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "Doc" }] },
                          { "event": "SHOWN", "scope": "external", "payloadSchema": [{ "name": "data", "type": "[object]", "entity": "Doc" }] }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "GO", "name": "Go", "input": true }], "transitions": [
                          { "from": "idle", "to": "idle", "event": "GO", "effects": [
                              ["call-service", "svc", "work", {}],
                              ["emit", "SHOWN", { "data": [{ "id": "doc-peer", "owner": "bo" }] }],
                              ["emit", "LOCAL", {}],
                              ["fetch", "Doc", { "emit": { "success": "LOADED" } }]] }] } },
                    { "name": "Screen", "linkedEntity": "Doc", "dispatch": "client",
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [{ "from": "idle", "to": "idle", "event": "PING" }] } }],
                "pages": [{ "name": "Docs", "path": "/docs", "traits": [{ "ref": "Reader" }] }] }]
        }))
        .unwrap();
        let server = EmbeddedServer::with_source(schema, Arc::new(crate::InMemoryEntityCache::new()), crate::config::HostScheduler::CallingThread).unwrap();
        server.seed_rows("Doc",&[from_json_value(&json!({ "id": "doc-ana", "owner": "ana" })).unwrap(), from_json_value(&json!({ "id": "doc-bo", "owner": "bo" })).unwrap()]).unwrap();
        server
    }

    fn mounted(server: &EmbeddedServer, client: &str) {
        drop(server.kernel.host_turn(Some(client)).admit_or_refuse(Some(client), true, false).expect("a mount sets the session up"));
    }

    fn sign_in_as(server: &EmbeddedServer, id: &str) {
        server.kernel.host_turn(Some("ana")).bind_test_identity(from_json_value(&json!({ "id": id })).unwrap());
    }

    /// `ana`'s `GO`, `meanwhile` run while it is parked on its service call.
    fn parked_answer(wire: bool, meanwhile: impl FnOnce(&EmbeddedServer)) -> EventResponse {
        let server = reading_server();
        mounted(&server, "ana");
        sign_in_as(&server, "ana");
        let request = EventRequest { client_id: Some("ana".to_string()), target_trait: Some("Reader".to_string()), ..asking_request() };
        let (flight, requests) = awaiting(server.start_as("Main", request, RequestCaller { wire, client: Some(false), ..Default::default() }));
        meanwhile(&server);
        let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
        let Ok(ServerProgress::Done(response)) = server.resume(flight, replies) else { panic!("the run ends") };
        response
    }

    #[test]
    fn a_tab_whose_user_changed_gets_the_events_and_only_rows_its_new_viewer_may_read() {
        bounded(|| {
            let response = parked_answer(true, |server| sign_in_as(server, "bo"));
            let view = response.client_view.expect("a wire answer carries its view");
            assert!(view.effect_results.is_some(), "{view:?}");
            let view = serde_json::to_string(&view).unwrap();
            assert!(view.contains("doc-peer"), "bo reads bo's row: {view}");
            assert!(!view.contains("doc-ana"), "{view}");
        });
    }

    #[test]
    fn a_wire_answers_view_is_projected_and_the_full_answer_is_not() {
        bounded(|| {
            let response = parked_answer(true, |_| {});
            let full = EventResponse { client_view: None, ..response.clone() };
            let viewed = response.client_view.expect("a wire answer carries its view");
            // `effectResults` still names every emit in the view (EXEC-DIST-8, EXEC-STEP-9); `emittedEvents` does not.
            let hears_local = |answer: &EventResponse| answer.emitted_events.iter().any(|emitted| emitted.event == "LOCAL");
            let (heard_full, heard_view) = (hears_local(&full), hears_local(&viewed));
            let full = serde_json::to_string(&full).unwrap();
            let view = serde_json::to_string(&viewed).unwrap();
            assert!(heard_full && full.contains("doc-peer"), "control: {full}");
            assert!(!heard_view && !view.contains("doc-peer"), "{view}");
            assert!(view.contains("doc-ana"), "control: {view}");
        });
    }

    /// The answer's view lacks `bo`'s row and keeps `ana`'s, while the answer itself stays whole.
    fn assert_judged_for_ana(response: EventResponse) {
        let whole = serde_json::to_string(&EventResponse { client_view: None, ..response.clone() }).unwrap();
        let view = serde_json::to_string(&response.client_view.expect("an answer to a client carries its view")).unwrap();
        assert!(whole.contains("doc-peer"), "control: the answer itself is whole: {whole}");
        assert!(!view.contains("doc-peer"), "{view}");
        assert!(view.contains("doc-ana"), "control: {view}");
    }

    #[test]
    fn a_non_wire_answer_naming_a_client_carries_the_judged_view() {
        bounded(|| assert_judged_for_ana(parked_answer(false, |_| {})));
    }

    #[test]
    fn a_client_doors_answer_loses_the_row_its_client_may_not_read() {
        bounded(|| {
            let server = reading_server();
            mounted(&server, "ana");
            sign_in_as(&server, "ana");
            let request = EventRequest { client_id: Some("ana".to_string()), target_trait: Some("Reader".to_string()), ..asking_request() };
            let (flight, requests) = awaiting(server.start_client("Main", request));
            let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
            let Ok(ServerProgress::Done(response)) = server.resume(flight, replies) else { panic!("the run ends") };
            assert_judged_for_ana(response);
        });
    }

    #[test]
    fn a_request_naming_no_session_is_answered_as_the_visitor() {
        bounded(|| {
            let server = reading_server();
            let request = EventRequest { target_trait: Some("Reader".to_string()), ..asking_request() };
            let (flight, requests) = awaiting(server.start("Main", request));
            let replies = requests.into_iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
            let Ok(ServerProgress::Done(response)) = server.resume(flight, replies) else { panic!("the run ends") };
            let whole = serde_json::to_string(&EventResponse { client_view: None, ..response.clone() }).unwrap();
            let view = serde_json::to_string(&response.client_view.expect("a visitor's answer carries its view")).unwrap();
            assert!(whole.contains("doc-peer"), "control: the answer itself keeps the emitted row: {whole}");
            // `Doc`'s `@read` admits its owner only, so a visitor's fetch reads neither stored row.
            assert!(!whole.contains("doc-ana") && !whole.contains("doc-bo"), "{whole}");
            assert!(!view.contains("doc-peer") && !view.contains("doc-ana"), "{view}");
        });
    }

    #[test]
    fn control_a_request_for_a_free_process_starts_at_once() {
        let server = asking_server();
        let (flight, requests) = awaiting(server.start("Main", asking_request()));
        assert!(server.next().is_none(), "a request that started has no queued answer");
        assert!(matches!(server.resume(flight, random_replies(requests)), Ok(ServerProgress::Done(_))));
        let (again, _) = awaiting(server.start("Main", asking_request()));
        assert!(server.holds_process(again));
    }

    fn boot_page_server() -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Line", "linkedEntity": "Job", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "armed" }, { "name": "done" }],
                    "transitions": [
                        { "from": "idle", "to": "armed", "event": "ARM" },
                        { "from": "armed", "to": "done", "event": "GO" }
                    ] } },
                    { "name": "Echo", "linkedEntity": "Job",
                      "listens": [{ "event": "GO", "triggers": "HEARD", "source": { "kind": "trait", "trait": "Line" } }],
                      "stateMachine": {
                        "states": [{ "name": "off", "isInitial": true }, { "name": "on" }],
                        "transitions": [{ "from": "off", "to": "on", "event": "HEARD" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Line" }, { "ref": "Echo" }] }]
            }]
        }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    /// The answer's and the program's state of `Line` after `event`.
    fn boot_page_step(server: &EmbeddedServer, event: &str, client: Option<&str>, target: Option<&str>) -> (Option<String>, String) {
        let request = EventRequest { event: event.to_string(), client_id: client.map(str::to_string), target_trait: target.map(str::to_string), ..Default::default() };
        let Ok(ServerProgress::Done(response)) = server.start("Main", request) else { panic!("the run ends") };
        (response.states.get("Line").cloned(), server.get_state("Line", None))
    }

    fn boot_page_run(client: Option<&'static str>, target: Option<&'static str>) -> [(Option<String>, String); 2] {
        bounded(move || {
            let server = boot_page_server();
            if let Some(client) = client {
                mounted(&server, client);
            }
            [boot_page_step(&server, "ARM", client, target), boot_page_step(&server, "GO", client, target)]
        })
    }

    fn held(state: &str) -> (Option<String>, String) {
        (Some(state.to_string()), state.to_string())
    }

    fn echo_after_go(client: Option<&'static str>, target: Option<&'static str>) -> String {
        bounded(move || {
            let server = boot_page_server();
            if let Some(client) = client {
                mounted(&server, client);
            }
            boot_page_step(&server, "ARM", client, target);
            boot_page_step(&server, "GO", client, target);
            server.get_state("Echo", None)
        })
    }

    #[test]
    fn a_boot_page_event_naming_no_trait_still_reaches_its_listener() {
        assert_eq!(echo_after_go(None, None), "on");
        assert_eq!(echo_after_go(Some("ana"), None), "on");
    }

    #[test]
    fn control_a_boot_page_event_naming_its_trait_reaches_its_listener() {
        assert_eq!(echo_after_go(Some("ana"), Some("Line")), "on");
    }

    #[test]
    fn a_visitors_boot_page_event_naming_no_trait_steps_the_programs_instance() {
        assert_eq!(boot_page_run(None, None), [held("armed"), held("done")]);
    }

    #[test]
    fn a_clients_boot_page_event_naming_no_trait_steps_the_programs_instance() {
        assert_eq!(boot_page_run(Some("ana"), None), [held("armed"), held("done")]);
    }

    #[test]
    fn control_a_clients_boot_page_event_naming_its_trait_steps_the_programs_instance() {
        assert_eq!(boot_page_run(Some("ana"), Some("Line")), [held("armed"), held("done")]);
    }

    /// Runs `run` on its own thread and fails instead of hanging.
    fn bounded<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> T {
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || told.send(run()));
        heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the run did not end")
    }

    #[test]
    fn a_queued_start_is_answered_when_it_parks_with_no_sweep() {
        bounded(|| {
            let server = asking_for_ana();
            let told = Arc::new(Mutex::new(0));
            let into = Arc::clone(&told);
            server.on_ready(Arc::new(move || *into.lock() += 1));
            let (held, held_requests) = awaiting(server.start("Main", ana_request()));
            let Ok(ServerProgress::Queued { ticket }) = server.start("Main", ana_request()) else { panic!("the second request waits") };
            assert_eq!(*told.lock(), 0, "control: nothing is ready while the process is held");
            assert!(matches!(server.resume(held, random_replies(held_requests)), Ok(ServerProgress::Done(_))));
            assert_eq!(*told.lock(), 1);
            let (answered, answer) = server.next().expect("the answer is held for the host");
            assert_eq!(answered, ticket);
            awaiting(answer);
        });
    }

    /// A boot-only `Writer` whose `GO` writes a row only the program may create.
    fn program_writer() -> EmbeddedServer {
        writer_with(json!({}))
    }

    // An ask made for an outside caller never regains authority, `stepOwner: program` included.
    #[test]
    fn a_released_completion_of_an_outside_callers_ask_is_judged_as_that_caller() {
        bounded(|| {
            let server = writer_with(json!({ "stepOwner": { "type": "string", "default": "program" } }));
            let answered = server.start_released("Main", released_go(), Some(Minted::OutsideCompletion));
            assert!(matches!(answered, Ok(ServerProgress::Done(_))), "the refusal is answered");
            assert_ne!(server.get_state("Writer", None), "saved");
        });
    }

    #[test]
    fn control_a_released_completion_of_a_program_owned_traits_own_ask_runs_as_the_program() {
        bounded(|| {
            let server = writer_with(json!({ "stepOwner": { "type": "string", "default": "program" } }));
            let answered = server.start_released("Main", released_go(), None);
            assert!(matches!(answered, Ok(ServerProgress::Done(_))), "the write needs no host");
            assert_eq!(server.get_state("Writer", None), "saved");
        });
    }

    fn writer_with(config: serde_json::Value) -> EmbeddedServer {
        let mut json = json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "create_policy": ["=", "@user.program", true],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{ "name": "Writer", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }, { "name": "denied" }],
                    "events": [{ "key": "GO", "name": "GO" }, { "key": "SAVED", "name": "SAVED" }, { "key": "DENIED", "name": "DENIED" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "SAVED", "failure": "DENIED" } }]] },
                        { "from": "idle", "to": "saved", "event": "SAVED" },
                        { "from": "idle", "to": "denied", "event": "DENIED" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] }] });
        json["orbitals"][0]["traits"][0]["config"] = config;
        EmbeddedServer::new(from_json_value(&json).unwrap(), crate::support::SCHEDULER).unwrap()
    }

    fn released_go() -> EventRequest {
        EventRequest { event: "GO".to_string(), target_trait: Some("Writer".to_string()), ..Default::default() }
    }

    #[test]
    fn r3_a_released_completion_of_a_programs_ask_runs_as_the_program() {
        bounded(|| {
            let server = program_writer();
            let answered = server.start_released("Main", released_go(), Some(Minted::ProgramCompletion));
            assert!(matches!(answered, Ok(ServerProgress::Done(_))), "the write needs no host");
            assert_eq!(server.get_state("Writer", None), "saved");
        });
    }

    #[test]
    fn control_r3_a_released_completion_of_a_viewers_ask_is_not_the_program() {
        bounded(|| {
            let server = program_writer();
            let answered = server.start_released("Main", released_go(), None);
            assert!(matches!(answered, Ok(ServerProgress::Done(_))), "the refusal is answered");
            assert_ne!(server.get_state("Writer", None), "saved");
        });
    }

    /// A boot-only `Writer` whose `INIT` writes a row only the program may create.
    fn boot_writer() -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "create_policy": ["=", "@user.program", true],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{ "name": "Writer", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }, { "name": "denied" }],
                    "events": [{ "key": "INIT", "name": "INIT" }, { "key": "SAVED", "name": "SAVED" }, { "key": "DENIED", "name": "DENIED" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "INIT", "effects": [["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "SAVED", "failure": "DENIED" } }]] },
                        { "from": "idle", "to": "saved", "event": "SAVED" },
                        { "from": "idle", "to": "denied", "event": "DENIED" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn minted_boot(server: &EmbeddedServer) -> EventRequest {
        let mut batches = server.boot_requests(orbital_core_base::protocols::ProtocolSide::Start, None);
        assert_eq!(batches.len(), 1);
        batches.remove(0).1
    }

    #[test]
    fn r3_a_minted_boot_request_posted_back_runs_as_the_kernels_own_mount() {
        bounded(|| {
            let server = boot_writer();
            let request = minted_boot(&server);
            assert!(matches!(server.start("Main", request.clone()), Ok(ServerProgress::Done(_))));
            assert_eq!(server.get_state("Writer", None), "saved");
            assert!(server.start("Main", request).is_err(), "a ticket runs once");
        });
    }

    #[test]
    fn r3_a_forged_held_payload_on_a_client_channel_is_refused() {
        bounded(|| {
            let server = boot_writer();
            let request = minted_boot(&server);
            let forged = EventRequest { event: "INIT".to_string(), held_payload: request.held_payload, ..Default::default() };
            let refused = server.start_client("Main", forged).expect_err("a client names no ticket");
            assert!(refused.message.contains("heldPayload"), "{}", refused.message);
            assert!(matches!(server.start("Main", request), Ok(ServerProgress::Done(_))), "the refusal took nothing");
            assert_eq!(server.get_state("Writer", None), "saved");
        });
    }

    #[test]
    fn control_r3_a_request_with_no_ticket_naming_no_session_is_a_visitor() {
        bounded(|| {
            let server = program_writer();
            assert!(matches!(server.start("Main", released_go()), Ok(ServerProgress::Done(_))));
            assert_ne!(server.get_state("Writer", None), "saved");
        });
    }

    /// A boot-only `Writer` whose `beat` writes a row only the program may create.
    fn ticking_writer() -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "create_policy": ["=", "@user.program", true],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{ "name": "Writer", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }, { "name": "denied" }],
                    "events": [{ "key": "SAVED", "name": "SAVED" }, { "key": "DENIED", "name": "DENIED" }],
                    "transitions": [
                        { "from": "idle", "to": "saved", "event": "SAVED" },
                        { "from": "idle", "to": "denied", "event": "DENIED" }] },
                    "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true,
                        "effects": [["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "SAVED", "failure": "DENIED" } }]] }] }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn beat() -> EventRequest {
        tick_request(&FiredTick { trait_name: "Writer".to_string(), tick: "beat".to_string() })
    }

    #[test]
    fn r3_an_unticketed_tick_request_is_a_visitor() {
        bounded(|| {
            let server = ticking_writer();
            assert!(matches!(server.start("Main", beat()), Ok(ServerProgress::Done(_))));
            assert_ne!(server.get_state("Writer", None), "saved");
        });
    }

    #[test]
    fn control_r3_a_minted_tick_runs_as_the_program() {
        bounded(|| {
            let server = ticking_writer();
            let mut request = beat();
            server.mint("Main", &mut request, Some(Minted::Boot), None);
            assert!(matches!(server.start("Main", request), Ok(ServerProgress::Done(_))));
            assert_eq!(server.get_state("Writer", None), "saved");
        });
    }

    /// A boot-only `Writer` whose `GO` makes a keyless `call-service`, and whose answer writes a program-only row.
    fn keyless_writer() -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "create_policy": ["=", "@user.program", true],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [{ "name": "Writer", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "saved" }, { "name": "denied" }],
                    "events": [{ "key": "GO", "name": "GO" }, { "key": "DONE", "name": "DONE" }, { "key": "FAILED", "name": "FAILED" },
                        { "key": "SAVED", "name": "SAVED" }, { "key": "DENIED", "name": "DENIED" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["call-service", "svc", "work", {}, { "emit": { "success": "DONE", "failure": "FAILED" } }]] },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "SAVED", "failure": "DENIED" } }]] },
                        { "from": "idle", "to": "saved", "event": "SAVED" },
                        { "from": "idle", "to": "denied", "event": "DENIED" }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    /// [`keyless_writer`] whose `GO` makes `calls` keyless calls in one step.
    fn keyless_caller(calls: usize) -> EmbeddedServer {
        let call = json!(["call-service", "svc", "work", {}, { "emit": { "success": "DONE", "failure": "FAILED" } }]);
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{ "name": "Main",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Writer", "linkedEntity": "Note", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "GO", "name": "GO" }, { "key": "DONE", "name": "DONE" }, { "key": "FAILED", "name": "FAILED" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": vec![call; calls] },
                        { "from": "idle", "to": "idle", "event": "DONE", "effects": [] },
                        { "from": "idle", "to": "idle", "event": "FAILED", "effects": [] }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Writer" }] }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    /// `GO`, every call it asks deferred; the completion each would post.
    fn defer_all(server: &EmbeddedServer) -> Vec<CompletionWire> {
        let mut progress = server.start_released("Main", released_go(), Some(Minted::ProgramCompletion)).unwrap();
        let mut completions = Vec::new();
        loop {
            let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { return completions };
            let site = requests[0].request.site_mut().expect("a call has a site").clone();
            completions.push(CompletionWire::Call { site, key: None, outcome: CallOutcomeWire::Answered { ok: Value::Null } });
            progress = server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
        }
    }

    fn records(server: &EmbeddedServer) -> usize {
        server.kernel.settle_host_work();
        server.kernel.deferred_keys().len()
    }

    fn finishes(server: &EmbeddedServer, completion: CompletionWire) {
        let (orbital, request) = server.completion_request(completion).unwrap().expect("the site routes success");
        assert!(matches!(server.start(&orbital, request), Ok(ServerProgress::Done(_))));
    }

    #[test]
    fn a_keyless_call_is_recorded_once_however_often_its_step_is_replayed() {
        bounded(|| {
            let server = keyless_caller(2);
            let completions = defer_all(&server);
            assert_eq!(records(&server), 2);
            completions.into_iter().for_each(|completion| finishes(&server, completion));
            assert_eq!(records(&server), 0);
        });
    }

    #[test]
    fn control_one_keyless_call_has_one_record_named_by_its_ask_until_its_completion_runs() {
        bounded(|| {
            let server = keyless_caller(1);
            let completion = defer_all(&server).remove(0);
            let named: Vec<String> = server.tickets.lock().asked.values().filter_map(|asked| asked.record.as_deref().map(str::to_string)).collect();
            assert_eq!(server.kernel.deferred_keys(), named);
            finishes(&server, completion);
            assert_eq!(records(&server), 0);
        });
    }

    #[test]
    fn a_completion_that_is_no_outcome_releases_its_record() {
        bounded(|| {
            let server = keyless_caller(1);
            let CompletionWire::Call { site, key, .. } = defer_all(&server).remove(0) else { panic!("a call") };
            let bad = CompletionWire::Call { site, key, outcome: CallOutcomeWire::Cancelled { cancelled: false } };
            assert!(server.completion_request(bad).is_err());
            assert_eq!(records(&server), 0);
        });
    }

    #[test]
    fn a_completion_refused_before_it_starts_releases_its_record() {
        bounded(|| {
            let server = keyless_caller(1);
            let completion = defer_all(&server).remove(0);
            let (orbital, mut request) = server.completion_request(completion).unwrap().expect("the site routes success");
            let (flight, asks) = awaiting(server.start_released("Main", released_go(), Some(Minted::ProgramCompletion)));
            assert!(server.holds_process(flight), "control: an unkeyed call holds the process");
            request.asked_under = Some(flight);
            let refused = server.start(&orbital, request).err().expect("refused");
            assert_eq!(refused.code, "DISPATCH_NO_REPLY");
            // The release waits in the held process's mailbox until the holding turn has ended.
            assert!(server.resume(flight, served_ok(&asks)).is_ok());
            assert_eq!(records(&server), 0);
        });
    }

    #[test]
    fn a_dropped_completion_request_releases_its_record() {
        bounded(|| {
            let server = keyless_caller(1);
            let completion = defer_all(&server).remove(0);
            let (_, request) = server.completion_request(completion).unwrap().expect("the site routes success");
            assert!(server.drop_held_payload(request.held_payload.expect("a ticket")));
            assert_eq!(records(&server), 0);
        });
    }

    #[test]
    fn control_dropping_a_keyed_completion_leaves_the_record_its_key_may_now_name() {
        bounded(|| {
            let server = keyless_caller(1);
            defer_all(&server);
            // Stands for the newer call under the dropped completion's key.
            let record: Arc<str> = server.kernel.deferred_keys().remove(0).into();
            server.held.lock().payloads.insert(u64::MAX, (Value::Null, None, Some(Arc::clone(&record))));
            assert!(server.drop_held_payload(u64::MAX));
            let mut request = released_go();
            server.mint_booked("Main", &mut request, Booked { answers: Some(record), ..Booked::from(None) });
            assert!(server.drop_held_payload(request.held_payload.expect("a ticket")));
            assert_eq!(records(&server), 1);
        });
    }

    /// The completion a JSON host posts for the call it deferred, echoing the site as it got it.
    fn deferred_keyless(server: &EmbeddedServer) -> CompletionWire {
        let progress = server.start_released("Main", released_go(), Some(Minted::ProgramCompletion)).unwrap();
        let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
        let site = requests[0].request.site_mut().expect("a call has a site").clone();
        server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
        CompletionWire::Call { site, key: None, outcome: CallOutcomeWire::Answered { ok: Value::Null } }
    }

    #[test]
    fn r3_a_keyless_follow_on_completion_runs_as_the_kernels_own_record() {
        bounded(|| {
            let server = keyless_writer();
            let completion = deferred_keyless(&server);
            let (orbital, request) = server.completion_request(completion.clone()).unwrap().expect("the site routes success");
            assert!(matches!(server.start(&orbital, request), Ok(ServerProgress::Done(_))));
            assert_eq!(server.get_state("Writer", None), "saved");
            assert!(server.completion_request(completion).is_err(), "a reference is used once");
        });
    }

    /// The operation of the request parked as `flight`.
    fn flight_op(server: &EmbeddedServer, flight: u64) -> Option<OpId> {
        server.flights.lock().get(&flight).and_then(|held| held.owed.scope().op)
    }

    /// Operations are numbered only while someone reads the kernel's hops.
    fn hop_reader(server: &EmbeddedServer) -> crate::kernel::HopSubscription {
        server.kernel.hop_feed().subscribe(std::num::NonZeroUsize::MIN, Box::new(|| {}))
    }

    #[test]
    fn a_keyless_completions_request_keeps_the_operation_of_the_step_that_asked() {
        bounded(|| {
            let server = keyless_writer();
            let _reader = hop_reader(&server);
            let progress = server.start_released("Main", released_go(), Some(Minted::ProgramCompletion)).unwrap();
            let ServerProgressWire::Await { flight, mut requests } = server.started_wire(&progress) else { panic!("an await") };
            let asked = flight_op(&server, flight).expect("the asking request has an operation");
            let site = requests[0].request.site_mut().expect("a call has a site").clone();
            server.resume(flight, vec![IoReply { id: RequestId::from_raw(requests[0].id), answer: IoAnswer::ServiceDeferred }]).unwrap();
            let completion = CompletionWire::Call { site, key: None, outcome: CallOutcomeWire::Answered { ok: Value::Null } };
            let (_, request) = server.completion_request(completion).unwrap().expect("the site routes success");
            let ticket = request.held_payload.expect("the kernel's request is named by a ticket");
            assert_eq!(server.tickets.lock().minted.get(&ticket).and_then(|made| made.booked.op), Some(asked));
        });
    }

    #[test]
    fn a_served_request_is_one_operation_from_admission_to_its_run() {
        bounded(|| {
            let effect = json!(["call-service", "svc", "work", {}, { "key": "k1", "emit": { "success": "DONE", "failure": "FAILED" } }]);
            let server = EmbeddedServer::new(program("App", "Main", "Job", "Host", effect), crate::support::SCHEDULER).unwrap();
            let _reader = hop_reader(&server);
            let (flight, requests) = awaiting(server.start("Main", asking_request()));
            let admitted = flight_op(&server, flight).expect("the admitted request has an operation");
            let Some(IoRequest::CallService { key: Some(key), .. }) = requests.first().map(|pending| &pending.request) else { panic!("control: the run parked on its keyed call") };
            assert_eq!(server.asked_op(key), Some(admitted), "the step ran under the admitted operation");
        });
    }

    #[test]
    fn two_dispatched_requests_are_two_operations() {
        bounded(|| {
            let server = asking_server();
            let _reader = hop_reader(&server);
            let parked = |server: &EmbeddedServer| {
                let (flight, requests) = awaiting(server.start("Main", asking_request()));
                let op = flight_op(server, flight);
                server.resume(flight, random_replies(requests)).unwrap();
                op
            };
            let (first, second) = (parked(&server), parked(&server));
            assert!(first.is_some() && first != second, "{first:?} {second:?}");
        });
    }

    fn replied_at_once(server: &EmbeddedServer, client: Option<&str>, reply: ViewerReply) -> Posted {
        let request = EventRequest { client_id: client.map(str::to_string), ..asking_request() };
        let turn = server.kernel.host_turn(client);
        // No client is the program's own request, which only a program step's turn opens.
        let _program = client.is_none().then(|| turn.enter_program_step(true));
        let Ok(Opened::Run(run)) = turn.open_request("Main", &request, RequestCaller::default()) else { panic!("the request opens a run") };
        Posted { token: server.kernel.host_token().expect("the host answers"), reply, run, tick: None, caller: RequestCaller::default() }
    }

    #[test]
    fn a_request_is_concluded_in_a_turn_of_its_own_process() {
        bounded(|| {
            let server = asking_server();
            let posted = replied_at_once(&server, None, ViewerReply::answered(Ok(DispatchOutcomes::default())));
            let seen = Arc::new(Mutex::new(None));
            let (into, core) = (Arc::clone(&seen), server.core.clone());
            server.kernel.post_host_run(None, false, Box::new(move |turn| {
                let landed = core.land(Some(turn), Some(7), posted);
                assert!(matches!(landed, Ok((ServerProgress::Queued { ticket: 7 }, _))));
                *into.lock() = Some(core.ready.lock().len());
            }));
            server.kernel.settle_host_work();
            assert_eq!(*seen.lock(), Some(0), "the request was concluded inside the turn its reply landed in");
            let (ticket, answer) = server.next().expect("control: its own turn then concluded it");
            assert_eq!(ticket, 7);
            assert!(matches!(answer, Ok(ServerProgress::Done(_))));
        });
    }

    #[test]
    fn a_row_legs_conclusion_never_runs_beside_a_held_program_turn() {
        bounded(|| {
            let server = asking_server();
            let posted = replied_at_once(&server, None, ViewerReply::answered(Ok(DispatchOutcomes::default())));
            let turn = crate::kernel::owners::YieldedTurn { continuation: server.kernel.program_turn().idle_continuation(), held: None, what: "asking".into(), viewer: false, completion: false, session_turn: None, abandoned: false, resume: None, parked_ns: 0, asked: None, origin: crate::kernel::process::Origin::root() };
            let holder = server.kernel.park_for_host(&server.kernel.program_turn(), turn, None, true);
            let landed = server.core.land(None, None, posted);
            let Ok((ServerProgress::Queued { ticket }, _)) = landed else { panic!("the conclusion ran beside the held turn") };
            assert!(server.next().is_none(), "nothing concludes while the program is held");
            drop(holder);
            let (answered, answer) = server.next().expect("its own turn concluded it");
            assert_eq!(answered, ticket);
            assert!(matches!(answer, Ok(ServerProgress::Done(_))));
        });
    }

    #[test]
    fn control_an_uncontended_conclusion_is_answered_at_once() {
        bounded(|| {
            let server = asking_server();
            let posted = replied_at_once(&server, None, ViewerReply::answered(Ok(DispatchOutcomes::default())));
            assert!(matches!(server.core.land(None, None, posted), Ok((ServerProgress::Done(_), _))));
            assert!(server.next().is_none());
        });
    }

    #[test]
    fn a_conclusion_for_an_ended_session_still_answers_its_ticket() {
        bounded(|| {
            let server = asking_server();
            drop(server.kernel.host_turn(Some("ana")).admit_or_refuse(Some("ana"), true, false).expect("a mount sets the session up"));
            let ended = crate::kernel::call::Down::Ended("the session ended".to_string());
            let posted = replied_at_once(&server, Some("ana"), ViewerReply::answered(Err(DispatchError::Down(ended))));
            assert!(server.kernel.send_end_session("ana"));
            server.kernel.settle_host_work();
            let core = server.core.clone();
            server.kernel.post_host_run(None, false, Box::new(move |turn| {
                drop(core.land(Some(turn), Some(7), posted));
            }));
            server.kernel.settle_host_work();
            let (ticket, answer) = server.next().expect("the ticket is answered");
            assert_eq!(ticket, 7);
            assert!(answer.is_err(), "{answer:?}");
        });
    }

    #[test]
    fn on_ready_is_called_outside_any_turn() {
        bounded(|| {
            let server = Arc::new(asking_for_ana());
            let driven = Arc::new(Mutex::new(Vec::new()));
            let (weak, into) = (Arc::downgrade(&server), Arc::clone(&driven));
            server.on_ready(Arc::new(move || {
                let Some(server) = weak.upgrade() else { return };
                if let Some((_, Ok(ServerProgress::Await { flight, requests }))) = server.next() {
                    let resumed = server.resume(flight, random_replies(requests));
                    into.lock().push(resumed);
                }
            }));
            let (held, held_requests) = awaiting(server.start("Main", ana_request()));
            let Ok(ServerProgress::Queued { .. }) = server.start("Main", ana_request()) else { panic!("the second request waits") };
            assert!(driven.lock().is_empty(), "control: nothing is ready while the process is held");
            assert!(matches!(server.resume(held, random_replies(held_requests)), Ok(ServerProgress::Done(_))));
            let driven = driven.lock();
            assert!(matches!(driven.as_slice(), [Ok(ServerProgress::Done(_))]), "{driven:?}");
        });
    }

    #[test]
    fn a_resolve_wake_runs_outside_the_resolves_lock() {
        bounded(|| {
            let server = Arc::new(asking_server());
            let continuation = ResolveContinuation {
                reference: from_json_value(&json!({ "entityType": "Job", "ids": [], "total": 0, "query": {} })).unwrap(),
                session: None,
                journal: Vec::new(),
                pending: Vec::new(),
                next_id: 0,
                store: None,
                seeds: None,
                instead: None,
            };
            server.resolves.lock().insert(7, continuation);
            let (into, seen) = std::sync::mpsc::channel();
            let weak = Arc::downgrade(&server);
            assert!(server.when_resolve_ready(7, Box::new(move || {
                let _ = into.send(weak.upgrade().map(|server| server.in_flight()));
            })));
            assert_eq!(seen.recv_timeout(std::time::Duration::from_secs(5)), Ok(Some(1)));
            assert!(!server.when_resolve_ready(8, Box::new(|| {})), "control: no resolve waits as this flight");
        });
    }

    fn polling_server() -> EmbeddedServer {
        asking_server_ticking(json!([{ "name": "poll", "interval": 1000, "runsInBackground": true, "effects": [["log", "polled"]] }]))
    }

    fn poll_request() -> EventRequest {
        tick_request(&FiredTick { trait_name: "Host".to_string(), tick: "poll".to_string() })
    }

    fn minted_poll(server: &EmbeddedServer) -> EventRequest {
        let mut request = poll_request();
        server.mint("Main", &mut request, Some(Minted::Boot), None);
        request
    }

    #[test]
    fn a_tick_queued_behind_its_process_is_answered_under_the_ticket_it_was_given() {
        bounded(|| {
            let server = polling_server();
            let held = server.kernel.program_turn().hold_parked_owner(None).expect("the program's process is free");
            let Ok(ServerProgress::Queued { ticket }) = server.start("Main", minted_poll(&server)) else { panic!("the tick waits for the process") };
            drop(held);
            server.kernel.settle_host_work();
            let answered: Vec<u64> = std::iter::from_fn(|| server.next()).map(|(ticket, _)| ticket).collect();
            assert_eq!(answered, [ticket]);
        });
    }

    #[test]
    fn control_a_tick_for_a_free_process_is_answered_at_once() {
        bounded(|| {
            let server = polling_server();
            assert!(matches!(server.start("Main", minted_poll(&server)), Ok(ServerProgress::Done(_))));
            assert!(server.next().is_none());
        });
    }

    fn refused_ticks(server: &EmbeddedServer) -> usize {
        server.kernel.due_tick_tables().into_iter().find(|(name, _)| *name == "dueTicksRefused").expect("the kernel reports its refused ticks").1
    }

    #[test]
    fn a_refused_host_tick_is_answered_as_success_and_counted_by_the_kernel() {
        bounded(|| {
            let server = polling_server();
            for _ in 0..crate::kernel::owners::MAILBOX_BOUND {
                server.kernel.post_host_run(None, false, Box::new(|_| {}));
            }
            assert_eq!(refused_ticks(&server), 0);
            let answered = server.start_now(None, "Main", poll_request(), RequestCaller::default(), None, Booked::from(Some(Minted::Boot)));
            assert!(matches!(answered, Ok((ServerProgress::Done(response), _)) if response.success));
            assert_eq!(refused_ticks(&server), 1);
        });
    }

    #[test]
    fn control_a_delivered_host_tick_is_answered_with_its_response() {
        bounded(|| {
            let server = polling_server();
            let answered = server.start_now(None, "Main", poll_request(), RequestCaller::default(), None, Booked::from(Some(Minted::Boot)));
            assert!(matches!(answered, Ok((ServerProgress::Done(response), _)) if response.success));
            assert_eq!(refused_ticks(&server), 0);
        });
    }

    #[test]
    fn answers_of_one_process_keep_mailbox_order() {
        bounded(|| {
            let server = asking_for_ana();
            let plain = || EventRequest { event: "OK".to_string(), ..ana_request() };
            let (held, held_requests) = awaiting(server.start("Main", ana_request()));
            let Ok(ServerProgress::Queued { ticket: second }) = server.start("Main", plain()) else { panic!("the second request waits") };
            let Ok(ServerProgress::Queued { ticket: third }) = server.start("Main", plain()) else { panic!("the third request waits") };
            assert!(matches!(server.resume(held, random_replies(held_requests)), Ok(ServerProgress::Done(_))));
            let answered: Vec<u64> = std::iter::from_fn(|| server.next()).map(|(ticket, _)| ticket).collect();
            assert_eq!(answered, [second, third]);
        });
    }

    #[test]
    fn a_start_run_as_host_work_waits_on_nothing() {
        bounded(|| {
            let server = asking_for_ana();
            let admitted = server.kernel.host_turn(Some("ana")).admit_or_refuse(Some("ana"), false, false).expect("the mounted session admits");
            let work = server.waiting_work(7, "Main".to_string(), ana_request(), RequestCaller::default(), admitted, Booked::from(None));
            let seen = Arc::new(Mutex::new(None));
            let (into, kernel, ready) = (Arc::clone(&seen), Arc::clone(&server.kernel), Arc::clone(&server.ready));
            server.kernel.post_host_run(None, false, Box::new(move |turn| {
                work(turn);
                *into.lock() = Some((kernel.viewer_dispatch_counts().1, ready.lock().len()));
            }));
            server.kernel.settle_host_work();
            assert_eq!(*seen.lock(), Some((1, 0)), "the dispatch ran inside the turn that posted it");
            let (ticket, answer) = server.next().expect("control: the dispatch then ran and parked");
            assert_eq!(ticket, 7);
            awaiting(answer);
        });
    }

    #[test]
    fn a_queued_starts_dispatch_runs_before_the_next_queued_start() {
        bounded(|| {
            let server = asking_server();
            let ran = Arc::new(Mutex::new(Vec::new()));
            let held = server.kernel.program_turn().hold_parked_owner(None).expect("the program's process is free");
            for name in ["first", "second"] {
                let (ran, kernel) = (Arc::clone(&ran), Arc::clone(&server.kernel));
                let posted = server.kernel.host_run_or_post(None, || {
                    Ok::<crate::kernel::owners::HostWork, ()>(Box::new(move |message| {
                        ran.lock().push(format!("{name} start"));
                        let into = Arc::clone(&ran);
                        let named = DispatchName::Event { trait_name: "Host".to_string(), event: "OK".to_string() };
                        let start = boxed_start(named, move |turn| {
                            into.lock().push(format!("{name} dispatch"));
                            turn.start_dispatch("Host", None, "OK", Value::Null, None, None)
                        });
                        drop(message.carrying(kernel.program_turn()).post_dispatch(ViewerDispatch::new(None, None, start), PostTo::Program));
                    }))
                });
                assert!(matches!(posted, Ok(crate::kernel::owners::HostSlot::Posted)));
            }
            drop(held);
            server.kernel.settle_host_work();
            assert_eq!(*ran.lock(), ["first start", "first dispatch", "second start", "second dispatch"]);
        });
    }

    #[test]
    fn a_posted_due_tick_drains_nothing_in_its_post() {
        bounded(|| {
            let server = asking_server();
            let token = server.kernel.host_token().expect("the host answers");
            let (_, reply) = server.kernel.post_due_tick("Host", "poll", token, None);
            assert!(reply.is_some());
            assert_eq!(server.kernel.queued_program_messages(), 1);
            server.kernel.settle_host_work();
            assert_eq!(server.kernel.queued_program_messages(), 0, "control: serving runs it");
        });
    }

    fn hook_route() -> orbital_core_base::inbound::InboundRoute {
        from_json_value(&json!({ "name": "hook", "orbital": "Main", "trait": "Host", "event": "GO", "answer": "ANSWERED" })).unwrap()
    }

    fn holding_after_queued_work(error: Option<String>) -> bool {
        let server = asking_server();
        // A host with a wake drains on its own call, so only the delivery's own answer can run what is queued.
        server.on_ready(Arc::new(|| {}));
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let into = Arc::clone(&ran);
        server.kernel.post_host_run(None, false, Box::new(move |_| into.store(true, Ordering::SeqCst)));
        let (told, heard) = std::sync::mpsc::channel();
        server.inbound_hold(hook_route(), Vec::new(), error, 0, Box::new(move |answer| drop(told.send(answer))));
        heard.try_recv().expect("no tick waits, so the delivery is answered within the call").expect("answered");
        ran.load(Ordering::SeqCst)
    }

    #[test]
    fn an_inbound_delivery_is_answered_later_while_the_programs_process_is_busy() {
        bounded(|| {
            let server = asking_server();
            let held = server.kernel.program_turn().hold_parked_owner(None).expect("the program's process is free");
            let (told, heard) = std::sync::mpsc::channel();
            server.inbound_hold(hook_route(), Vec::new(), None, 0, Box::new(move |answer| drop(told.send(answer))));
            assert!(heard.try_recv().is_err(), "the call returned, its read still behind the held process");
            drop(held);
            server.kernel.settle_host_work();
            heard.try_recv().expect("answered once the read ran").expect("answered");
        });
    }

    #[test]
    fn an_inbound_answer_reads_trait_states_in_the_programs_own_message() {
        bounded(|| assert!(holding_after_queued_work(None), "the read ran behind the work already in the program's mailbox"));
    }

    #[test]
    fn control_a_failed_delivery_is_answered_without_reading_trait_states() {
        bounded(|| assert!(!holding_after_queued_work(Some("refused".to_string()))));
    }

    #[test]
    fn a_session_end_asked_inside_a_turn_runs_after_it() {
        bounded(|| {
            let server = asking_server();
            let queued = Arc::new(Mutex::new(None));
            let (into, kernel) = (Arc::clone(&queued), Arc::clone(&server.kernel));
            server.kernel.post_host_run(None, false, Box::new(move |_| {
                assert!(kernel.send_end_session("ana"));
                *into.lock() = Some(kernel.queued_session_ends("ana").len());
            }));
            server.kernel.settle_host_work();
            assert_eq!(*queued.lock(), Some(1), "the end ran inside the turn that asked for it");
            assert!(server.kernel.queued_session_ends("ana").is_empty());
            assert!(server.kernel.send_end_session("bo"));
            server.kernel.settle_host_work();
            assert!(server.kernel.queued_session_ends("bo").is_empty(), "control: asked outside a turn, the host's drain runs it");
        });
    }

    #[test]
    fn a_mounted_trait_nothing_has_touched_answers_its_initial_state() {
        let parent = app();
        program_go(&parent);
        assert_eq!(parent.get_state("AppTrait", None), "done");
        parent.mount(vec!["AppTrait".to_string()]);
        assert_eq!(parent.get_state("AppTrait", None), "idle", "EXEC-SEED-8: a mount restarts the trait at its initial state");
    }

    #[test]
    fn plain_fork_keeps_existing_program_and_resets_session() {
        let parent = app();
        program_go(&parent);
        assert_eq!(parent.get_state("AppTrait", None), "done");
        let child = parent.fork_session().unwrap();
        assert_eq!(child.get_state("AppTrait", None), "idle");
        assert!(child.kernel.get_orbital("AppOrbital").is_some());
        assert!(child.kernel.os_grants().exec_allows("parent-only"));
        assert_eq!(parent.get_state("AppTrait", None), "done");
    }

    fn none_asking(server: &EmbeddedServer) -> bool {
        server.kernel.mailboxes().iter().all(|mailbox| !mailbox.3)
    }

    #[test]
    fn an_answer_after_the_asking_session_ended_reaches_nobody_and_frees_the_ask() {
        bounded(|| {
            let server = asking_for_ana();
            let (flight, requests) = awaiting(server.start("Main", ana_request()));
            assert!(!none_asking(&server), "control: the session's process is asking");
            server.kernel.free_session("ana");
            let refused = server.resume(flight, random_replies(requests)).expect_err("the session ended");
            assert_eq!((refused.code, refused.status), ("DISPATCH_ENDED", 503));
            server.kernel.settle_host_work();
            assert_eq!(server.in_flight(), 0);
            assert!(none_asking(&server), "the ask is still held");
        });
    }

    #[test]
    fn control_an_answer_while_the_asking_session_lives_is_taken() {
        bounded(|| {
            let server = asking_for_ana();
            let (flight, requests) = awaiting(server.start("Main", ana_request()));
            ran(server.resume(flight, random_replies(requests)));
            assert!(none_asking(&server));
        });
    }

    #[test]
    fn an_ask_the_host_abandons_ends_its_turn_and_the_work_behind_it_runs() {
        bounded(|| {
            let server = asking_for_ana();
            let (flight, requests) = awaiting(server.start("Main", ana_request()));
            queued(server.start("Main", ana_request()));
            assert!(server.abandon(flight));
            let (_, progress) = server.next().expect("the request behind the abandoned one runs");
            awaiting(progress);
            assert!(server.resume(flight, random_replies(requests)).is_err(), "the abandoned flight took an answer");
            assert!(!server.abandon(flight), "a flight is abandoned once");
        });
    }

    #[test]
    fn control_work_behind_an_ask_the_host_keeps_does_not_run() {
        bounded(|| {
            let server = asking_for_ana();
            awaiting(server.start("Main", ana_request()));
            queued(server.start("Main", ana_request()));
            server.kernel.settle_host_work();
            assert!(server.next().is_none());
        });
    }

    #[test]
    fn an_abandoned_target_ask_answers_its_caller_with_the_failure_route() {
        bounded(|| {
            let server = self_dispatching(keyed_hit(), json!([["random-bytes", 2, { "emit": { "success": "OK", "failure": "BAD" } }]]));
            start_keyed(&server);
            let (_, progress) = server.next().expect("the target's ask");
            let (flight, _) = awaiting(progress);
            assert!(server.abandon(flight));
            server.kernel.settle_host_work();
            assert_eq!(completions(&server), ["REFUSED"]);
        });
    }

    #[test]
    fn control_an_answered_target_ask_answers_its_caller_with_the_success_route() {
        bounded(|| {
            let server = self_dispatching(keyed_hit(), json!([["random-bytes", 2, { "emit": { "success": "OK", "failure": "BAD" } }]]));
            start_keyed(&server);
            let (_, progress) = server.next().expect("the target's ask");
            let (flight, requests) = awaiting(progress);
            server.resume(flight, random_replies(requests)).unwrap();
            server.kernel.settle_host_work();
            assert_eq!(completions(&server), ["DONE"]);
        });
    }

    #[test]
    fn an_answer_given_twice_is_taken_once() {
        bounded(|| {
            let server = asking_for_ana();
            let (flight, requests) = awaiting(server.start("Main", ana_request()));
            ran(server.resume(flight, random_replies(requests.clone())));
            assert!(server.resume(flight, random_replies(requests)).is_err(), "the second answer was taken");
            assert!(server.next().is_none());
            assert!(none_asking(&server));
        });
    }

    /// Her turn waits on its host ask when her session ends: the name is not set up again beside it, and once a server door
    /// has ended the turn it is, with the late answer taken by nobody.
    #[test]
    fn a_session_is_not_set_up_again_beside_its_ended_turn() {
        bounded(|| {
            let server = asking_for_ana();
            let (flight, requests) = awaiting(server.start("Main", ana_request()));
            server.kernel.free_session("ana");
            server.kernel.settle_host_work();
            let refused = server.kernel.host_turn(Some("ana")).admit_or_refuse(Some("ana"), true, false).err().expect("the ended turn still waits");
            assert_eq!(refused.code, "SESSION_ENDED");
            assert!(server.next().is_none());
            mounted(&server, "ana");
            assert!(server.resume(flight, random_replies(requests)).is_err(), "the ended session's turn resumed in the new one");
            awaiting(server.start("Main", ana_request()));
        });
    }

    #[test]
    fn control_a_session_revived_after_a_server_door_saw_its_end_starts_clean() {
        bounded(|| {
            let server = asking_for_ana();
            let (flight, requests) = awaiting(server.start("Main", ana_request()));
            server.kernel.free_session("ana");
            assert!(server.next().is_none());
            mounted(&server, "ana");
            assert!(server.resume(flight, random_replies(requests)).is_err());
            awaiting(server.start("Main", ana_request()));
        });
    }

    /// `GO` makes a keyed call, which holds nothing; `ASK` an unkeyed ask, which holds its process; `STOP` cancels `GO`'s key.
    fn keyed_and_holding() -> EmbeddedServer {
        let schema = from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "orbitals": [{
                "name": "Main",
                "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "AppTrait", "linkedEntity": "Doc", "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }, { "name": "failed" }],
                    "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [routed_call(json!({ "key": "job" }))] },
                        { "from": "idle", "to": "idle", "event": "ASK", "effects": [["random-bytes", 2, { "emit": { "success": "GOT", "failure": "BAD" } }]] },
                        { "from": "idle", "to": "idle", "event": "STOP", "effects": [["cancel-call", "job"]] },
                        { "from": "idle", "to": "idle", "event": "GOT" },
                        { "from": "idle", "to": "done", "event": "OK" },
                        { "from": "idle", "to": "failed", "event": "BAD" }
                    ] } }]
            }]
        }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        mounted(&server, "ana");
        server
    }

    fn event_of(client: &str, event: &str) -> EventRequest {
        EventRequest { event: event.to_string(), target_trait: Some("AppTrait".to_string()), client_id: Some(client.to_string()), ..Default::default() }
    }

    fn served_ok(asks: &[PendingRequest]) -> Vec<IoReply> {
        asks.iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect()
    }

    #[test]
    fn an_answer_queued_behind_a_holding_turn_is_taken_once_and_not_lost() {
        bounded(|| {
            let server = keyed_and_holding();
            let (first, first_asks) = awaiting(server.start("Main", event_of("ana", "GO")));
            assert!(!server.holds_process(first), "control: a keyed ask holds nothing");
            let (second, second_asks) = awaiting(server.start("Main", event_of("ana", "ASK")));
            assert!(server.holds_process(second));
            queued(server.resume(first, served_ok(&first_asks)));
            assert!(server.resume(first, served_ok(&first_asks)).is_err(), "the second answer was taken");
            assert_eq!(state_of_ana(&server), "idle", "the answer ran beside the holding turn");
            assert!(matches!(server.resume(second, random_replies(second_asks)), Ok(ServerProgress::Done(_))));
            let (_, progress) = server.next().expect("the queued answer resumes");
            assert!(matches!(progress, Ok(ServerProgress::Done(_))), "{progress:?}");
            assert_eq!(state_of_ana(&server), "done");
            assert_eq!(server.in_flight(), 0);
        });
    }

    #[test]
    fn an_answer_after_a_cancel_of_its_call_is_taken_and_leaves_nothing_open() {
        bounded(|| {
            let server = keyed_and_holding();
            let (first, first_asks) = awaiting(server.start("Main", event_of("ana", "GO")));
            let (stop, stop_asks) = awaiting(server.start("Main", event_of("ana", "STOP")));
            let cancelled = stop_asks.iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Cancelled(Ok(())) }).collect();
            server.resume(stop, cancelled).unwrap();
            server.resume(first, served_ok(&first_asks)).expect("the late answer is taken");
            while server.next().is_some() {}
            assert_eq!(server.in_flight(), 0);
            assert!(server.kernel.pending_asks().is_empty());
            assert!(none_asking(&server));
            // Pins today's answer: the cancel reaches the host, not the turn already parked on the reply.
            assert_eq!(state_of_ana(&server), "done");
        });
    }

    #[test]
    fn answering_one_keyed_ask_resumes_no_other_parked_session() {
        bounded(|| {
            let server = keyed_and_holding();
            let others: Vec<String> = (0..40).map(|at| format!("c{at}")).collect();
            let held: Vec<(u64, Vec<PendingRequest>)> = others
                .iter()
                .map(|client| {
                    mounted(&server, client);
                    awaiting(server.start("Main", event_of(client, "ASK")))
                })
                .collect();
            let (keyed, asks) = awaiting(server.start("Main", event_of("ana", "GO")));
            assert!(matches!(server.resume(keyed, served_ok(&asks)), Ok(ServerProgress::Done(_))));
            assert_eq!(state_of_ana(&server), "done");
            assert!(server.next().is_none(), "another session's turn was woken");
            assert_eq!(server.in_flight(), others.len());
            assert!(held.iter().all(|(flight, _)| server.holds_process(*flight)));
            for (flight, requests) in held {
                ran(server.resume(flight, random_replies(requests)));
            }
            assert!(none_asking(&server));
        });
    }

    #[test]
    fn control_answering_one_keyed_ask_with_no_other_session_parked_resumes_it() {
        bounded(|| {
            let server = keyed_and_holding();
            let (keyed, asks) = awaiting(server.start("Main", event_of("ana", "GO")));
            assert!(matches!(server.resume(keyed, served_ok(&asks)), Ok(ServerProgress::Done(_))));
            assert_eq!(state_of_ana(&server), "done");
            assert_eq!(server.in_flight(), 0);
        });
    }
}

#[cfg(test)]
mod published_live_tests {
    use super::*;
    use serde_json::{json, Value as Json};

    /// `Asker`'s `GO` runs `effect`; `Target.HIT` is a declared input that writes a row; `Pulse`'s background `beat`
    /// writes one too.
    fn desk(effect: Json) -> EmbeddedServer {
        let write = json!(["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "NOTE_SAVED" } }]);
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "got", "type": "object", "properties": { "ok": { "type": "boolean" } } }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                        { "from": "idle", "to": "idle", "event": "DONE" },
                        { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                    { "name": "Target", "linkedEntity": "Note", "emits": [{ "event": "NOTE_SAVED" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "HIT", "input": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "HIT", "effects": [write.clone()] }] } },
                    { "name": "Pulse", "linkedEntity": "Note", "emits": [{ "event": "NOTE_SAVED" }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                      "ticks": [{ "name": "beat", "interval": 1, "runsInBackground": true, "effects": [write] }] }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Target" }, { "ref": "Pulse" }] }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn go(server: &EmbeddedServer) {
        let request = EventRequest { event: "GO".to_string(), target_trait: Some("Asker".to_string()), ..Default::default() };
        let progress = server.start("Desk", request).unwrap();
        assert!(matches!(progress, ServerProgress::Done(_)), "{progress:?}");
    }

    fn events(items: &[crate::effects::LiveBroadcastItem]) -> Vec<&str> {
        items.iter().map(|item| item.event.as_str()).collect()
    }

    #[test]
    fn a_due_ticks_own_persist_is_published_once_by_the_embedded_server() {
        let server = desk(json!(["log", "go"]));
        assert!(server.wake(0).relayed.is_empty(), "the first pass only captures the phase");
        server.kernel.send_due_tick("Pulse", "beat");
        server.kernel.settle_host_work();
        let mut relayed = server.wake(0).relayed;
        relayed.extend(server.wake(0).relayed);
        assert_eq!(events(&relayed), ["NOTE_SAVED"]);
    }

    #[test]
    fn a_self_dispatchs_live_items_are_relayed_once_by_the_embedded_server() {
        let server = desk(json!(["program/dispatch", "Desk.Target.HIT", {}, { "emit": { "success": "DONE", "failure": "REFUSED" } }]));
        go(&server);
        assert_eq!(server.next_wake_in_ms(0), Some(0), "the host is told to take them now");
        let relayed = server.wake(0).relayed;
        for connection in ["tab", "another"] {
            assert_eq!(relayed.iter().filter(|item| item.addressed_to(Some(connection))).count(), 1, "{connection}: {relayed:?}");
        }
        assert_eq!(relayed.iter().filter(|item| item.target == crate::effects::LiveTarget::Peers).count(), 1);
        assert!(server.wake(0).relayed.is_empty(), "taken once");
    }

    #[test]
    fn a_kernel_run_asked_ticks_live_items_are_relayed_by_the_embedded_server() {
        let server = desk(json!(["program/tick", { "emit": { "success": "DONE", "failure": "REFUSED" } }]));
        assert!(server.tick_pass(0).is_empty(), "the first pass only captures the phase");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while server.kernel.monotonic_ms() < 2 {
            assert!(std::time::Instant::now() < deadline, "the clock moves");
            std::thread::yield_now();
        }
        go(&server);
        assert_eq!(events(&server.wake(0).relayed), ["NOTE_SAVED"]);
    }

    #[test]
    fn an_asked_ticks_live_items_are_published_exactly_once() {
        let server = desk(json!(["program/tick", { "emit": { "success": "DONE", "failure": "REFUSED" } }]));
        assert!(server.tick_pass(0).is_empty(), "the first pass only captures the phase");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while server.kernel.monotonic_ms() < 2 {
            assert!(std::time::Instant::now() < deadline, "the clock moves");
            std::thread::yield_now();
        }
        go(&server);
        server.kernel.settle_host_work();
        let mut relayed = server.wake(0).relayed;
        relayed.extend(server.wake(0).relayed);
        assert_eq!(events(&relayed), ["NOTE_SAVED"]);
    }

    #[test]
    fn control_a_delivery_cascades_items_are_not_published_through_the_embedded_runner() {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "far", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }, { "name": "title", "type": "string" }] },
                "traits": [
                    { "name": "Asker", "linkedEntity": "Note", "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "k1" }]] }] } },
                    { "name": "Line", "linkedEntity": "Note", "emits": [{ "event": "NOTE_SAVED" }],
                      "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Asker" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "done" }], "transitions": [
                        { "from": "idle", "to": "done", "event": "WORK", "effects": [["persist", "create", "Note", { "title": "x" }, { "emit": { "success": "NOTE_SAVED" } }]] }] } }],
                "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": [{ "ref": "Asker" }, { "ref": "Line" }] }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        go(&server);
        server.kernel.settle_host_work();
        assert_eq!(server.get_state("Line", Some("k1")), "done", "the delivery ran");
        assert!(server.wake(0).relayed.is_empty());
    }

    /// `Line`, a keyed row of a route page fed by `Desk`; `ana` has row `k1` open, in the state its `BEAT` arm is on.
    fn row_open_by_ana() -> EmbeddedServer {
        row_open_running(json!([["emit", "BEATEN", {}]]))
    }

    /// [`row_open_by_ana`] whose row runs `beat` on `BEAT`, then hears what its asks answer.
    fn row_open_running(beat: Json) -> EmbeddedServer {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({ "name": "watched", "typeContractVersion": 1, "orbitals": [{
            "name": "Work",
            "entity": { "name": "Job", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Desk", "linkedEntity": "Job",
                  "emits": [{ "event": "WORK", "scope": "external", "payloadSchema": [{ "name": "key", "type": "string" }] }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "WORK", { "key": "@payload.key" }]] }] } },
                { "name": "Line", "linkedEntity": "Job",
                  "emits": [{ "event": "BEATEN", "scope": "external", "payloadSchema": [] }],
                  "listens": [{ "event": "WORK", "triggers": "WORK", "key": "@payload.key", "source": { "kind": "trait", "trait": "Desk" } },
                      { "event": "$MOUNT", "triggers": "OPEN", "key": "@payload.id" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "open" }, { "name": "done" }, { "name": "failed" }], "transitions": [
                      { "from": "idle", "to": "idle", "event": "OPEN" },
                      { "from": "open", "to": "open", "event": "OPEN" },
                      { "from": "idle", "to": "open", "event": "WORK" },
                      { "from": "open", "to": "open", "event": "BEAT", "effects": beat },
                      { "from": "open", "to": "done", "event": "DONE" },
                      { "from": "open", "to": "failed", "event": "FAILED" }] } }],
            "pages": [{ "name": "Front", "path": "/line/:id", "traits": [{ "ref": "Desk" }, { "ref": "Line" }] }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        drop(server.kernel.host_turn(Some("ana")).admit_or_refuse(Some("ana"), true, false).expect("a mount sets the session up"));
        server.mount_client("ana", "Work", vec!["Line".to_string()]);
        {
            let turn = server.kernel.host_turn(Some("ana"));
            let seeds = turn.route_mounts("/line/k1");
            turn.dispatch_route_mount(Some("/line/k1"), &seeds, None, Value::Null).unwrap();
        }
        server.kernel.settle_host_work();
        let request = EventRequest {
            event: "GO".to_string(),
            target_trait: Some("Desk".to_string()),
            client_id: Some("ana".to_string()),
            payload: Some(orbital_core_base::json_value::from_json_value(&json!({ "key": "k1" })).unwrap()),
            ..Default::default()
        };
        server.start("Work", request).unwrap();
        server.kernel.settle_host_work();
        server.wake(0);
        server
    }

    /// The tabs sent a dispatch after `BEAT` on row `k1` through the request door, as a host runs a completion.
    fn painted_after_a_beat(client: Option<&str>) -> Vec<String> {
        let server = row_open_by_ana();
        let request = EventRequest {
            event: "BEAT".to_string(),
            target_trait: Some("Line".to_string()),
            entity_id: Some("k1".to_string()),
            client_id: client.map(str::to_string),
            ..Default::default()
        };
        server.start("Work", request).unwrap();
        server.kernel.settle_host_work();
        let relayed = server.wake(0).relayed;
        relayed.into_iter().filter(|item| item.dispatch.is_some()).filter_map(|item| item.origin_client_id).collect()
    }

    #[test]
    fn a_step_no_session_asked_for_on_an_open_row_is_relayed_to_the_page() {
        let server = row_open_by_ana();
        server.kernel.detached_turn().dispatch("Line", Some("k1"), "BEAT", Value::Null).unwrap();
        server.kernel.settle_host_work();
        let told: Vec<_> = server.wake(0).relayed.into_iter().filter(|item| item.dispatch.is_some()).filter_map(|item| item.origin_client_id).collect();
        assert_eq!(told, ["ana"]);
    }

    /// A request that names no client is a signed-out visitor's: its session asked, so it is answered and nobody else is told.
    #[test]
    fn control_a_visitors_request_on_an_open_row_is_relayed_to_nobody() {
        assert!(painted_after_a_beat(None).is_empty());
    }

    #[test]
    fn control_a_tabs_own_request_is_answered_and_relays_no_paint() {
        assert!(painted_after_a_beat(Some("ana")).is_empty());
    }

    fn beat_of_row_k1(server: &EmbeddedServer) -> ServerProgress {
        let request = EventRequest {
            event: "BEAT".to_string(),
            target_trait: Some("Line".to_string()),
            entity_id: Some("k1".to_string()),
            client_id: Some("ana".to_string()),
            ..Default::default()
        };
        server.start("Work", request).unwrap()
    }

    /// EXEC-DIST-9: the row is its own process, and the ask its step makes after reading a row reaches the caller's
    /// host; the answer goes back to the row.
    #[test]
    fn a_route_pages_row_process_asks_its_callers_host_and_takes_the_answer() {
        let server = row_open_running(json!([["fetch", "Job"], ["call-service", "svc", "work", {}, { "emit": { "success": "DONE", "failure": "FAILED" } }]]));
        assert!(server.kernel.program().row_process_traits.contains("Line"), "the row is a process of its own");
        let (flight, requests) = match beat_of_row_k1(&server) {
            ServerProgress::Await { flight, requests } => (flight, requests),
            other => panic!("the row's ask should reach the host, got {other:?}"),
        };
        assert!(matches!(&requests[..], [PendingRequest { request: IoRequest::CallService { .. }, .. }]), "the host is asked for the service and for no row: {requests:?}");
        assert_eq!(server.get_state("Line", Some("k1")), "open", "nothing is committed before the answer");
        let replies = requests.iter().map(|pending| IoReply { id: pending.id, answer: IoAnswer::Service(Ok(Value::Null)) }).collect();
        let resumed = server.resume(flight, replies);
        assert!(matches!(resumed, Ok(ServerProgress::Done(_))), "{resumed:?}");
        server.kernel.settle_host_work();
        assert_eq!(server.get_state("Line", Some("k1")), "done");
        assert_eq!(server.in_flight(), 0);
    }

    #[test]
    fn control_a_route_pages_row_step_that_only_reads_asks_no_host() {
        let server = row_open_running(json!([["fetch", "Job"]]));
        let progress = beat_of_row_k1(&server);
        assert!(matches!(progress, ServerProgress::Done(_)), "{progress:?}");
        assert!(server.next().is_none());
        assert_eq!(server.in_flight(), 0);
    }

    #[test]
    fn control_a_dispatch_with_no_live_items_relays_nothing() {
        let server = desk(json!(["log", "go"]));
        go(&server);
        assert!(server.wake(0).relayed.is_empty());
    }

    /// Start `Asker`'s `GO`, which runs `effect` in `client`'s session beside `Who`, the handler of the inbound name
    /// `who`. Answers whether the start was done at once and the state `Asker` ended in, within 5 s.
    fn started_beside_its_hook(effect: Json, client: Option<&'static str>) -> (bool, String) {
        // A trait on the `boot` page is the program's one instance: a named client's `Asker` is its session's own.
        let booted = match client {
            Some(_) => json!([{ "ref": "Who" }]),
            None => json!([{ "ref": "Asker" }, { "ref": "Who" }]),
        };
        let schema = json!({ "name": "own", "inbound": ["who"], "typeContractVersion": 1, "orbitals": [{
            "name": "Desk",
            "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "traits": [
                { "name": "Asker", "linkedEntity": "Note", "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "answered" }], "transitions": [
                    { "from": "idle", "to": "idle", "event": "GO", "effects": [effect] },
                    { "from": "idle", "to": "answered", "event": "DONE", "guard": ["=", "@payload.value.status", 200] },
                    { "from": "idle", "to": "idle", "event": "REFUSED" }] } },
                { "name": "Who", "linkedEntity": "Note", "emits": [{ "event": "ANSWERED" }],
                  "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "WHO", "inbound": { "name": "who", "answers": "ANSWERED" } }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "WHO", "effects": [["emit", "ANSWERED", { "status": 200, "body": "ok" }]] }] } }],
            "pages": [{ "name": "Back", "path": "", "protocol": "boot", "traits": booted }] }] });
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&schema).unwrap();
            let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
            if let Some(client) = client {
                drop(server.kernel.host_turn(Some(client)).admit_or_refuse(Some(client), true, false).expect("a mount sets the session up"));
            }
            let request = EventRequest { event: "GO".to_string(), target_trait: Some("Asker".to_string()), client_id: client.map(str::to_string), ..Default::default() };
            let progress = server.start("Desk", request).unwrap();
            let state = match client {
                Some(client) => server.kernel.host_turn(Some(client)).held_states(&["Asker".to_string()], None).remove("Asker").unwrap_or_default(),
                None => server.get_state("Asker", None),
            };
            let _ = told.send((matches!(progress, ServerProgress::Done(_)), state));
        });
        heard.recv_timeout(std::time::Duration::from_secs(5)).expect("the start returns")
    }

    #[test]
    fn an_embedded_servers_inbound_deliverys_answer_reaches_the_session_that_asked() {
        let effect = json!(["program/dispatch", { "inbound": "who", "body": "{}", "headers": {} }, { "emit": { "success": "DONE", "failure": "REFUSED" } }]);
        assert_eq!(started_beside_its_hook(effect, Some("ana")), (true, "answered".to_string()));
    }

    #[test]
    fn control_an_embedded_servers_request_form_dispatch_still_waits_for_its_host() {
        let effect = json!(["program/dispatch", "Desk.Who.WHO", {}, { "orbital": "Desk", "targetTrait": "Who", "event": "WHO" }, { "emit": { "success": "DONE", "failure": "REFUSED" } }]);
        assert!(!started_beside_its_hook(effect, None).0);
    }
}

#[cfg(test)]
mod tick_live_item_tests {
    use super::*;
    use serde_json::json;

    /// `Pulse`'s tick `beat` over `Note`, read under `read_policy`.
    fn board(read_policy: serde_json::Value) -> EmbeddedServer {
        board_with(read_policy, serde_json::Value::Null)
    }

    fn board_with(read_policy: serde_json::Value, waivers: serde_json::Value) -> EmbeddedServer {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "read_policy": read_policy, "access_waivers": waivers,
                    "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }] },
                "traits": [{ "name": "Pulse", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] },
                    "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true, "effects": [["log", "beat"]] }] },
                    { "name": "Watcher", "linkedEntity": "Note", "dispatch": "client", "listens": [{ "event": "SENT", "source": { "kind": "any" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn post(server: &EmbeddedServer, request: EventRequest) {
        let progress = server.start("Desk", request).unwrap();
        assert!(matches!(progress, ServerProgress::Done(_)), "{progress:?}");
    }

    /// Every live item the server holds once the old 50 ms relay window would have closed.
    fn window(server: &EmbeddedServer) -> Vec<crate::effects::LiveBroadcastItem> {
        server.tick_pause();
        server.next_wake_in_ms(0);
        server.wake(DEFAULT_WINDOW_MS).relayed
    }

    fn ticked(server: &EmbeddedServer) -> Vec<crate::effects::LiveBroadcastItem> {
        let mut request = tick_request(&FiredTick { trait_name: "Pulse".to_string(), tick: "beat".to_string() });
        server.mint("Desk", &mut request, Some(Minted::Boot), None);
        post(server, request);
        window(server)
    }

    /// `Watcher`'s arm on `GO` is guarded by `guard`; it hears its own `GO`.
    fn guarded(guard: bool) -> EmbeddedServer {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "locales": ["en"], "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Watcher", "linkedEntity": "Board", "emits": [{ "event": "GO" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "guard": ["=", 1, if guard { 1 } else { 2 }] }] } }] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn go_stamped() -> EventRequest {
        EventRequest { event: "GO".to_string(), target_trait: Some("Watcher".to_string()), tick: Some("beat".to_string()), ..Default::default() }
    }

    #[test]
    fn an_admitted_tick_stamped_request_whose_step_ran_leaves_no_live_item() {
        let server = guarded(true);
        post(&server, go_stamped());
        assert!(window(&server).is_empty());
    }

    #[test]
    fn an_admitted_tick_with_no_matching_transition_leaves_no_live_item() {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Board", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Watcher", "linkedEntity": "Board", "emits": [{ "event": "GO" }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }, { "name": "other" }],
                        "transitions": [{ "from": "other", "to": "other", "event": "GO" }] } }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        post(&server, go_stamped());
        assert!(window(&server).is_empty());
    }

    #[test]
    fn a_guard_rejected_tick_stamped_request_relays_nothing() {
        let server = guarded(false);
        post(&server, go_stamped());
        assert!(window(&server).is_empty());
    }

    #[test]
    fn a_refused_tick_stamped_request_relays_nothing() {
        let server = guarded(true);
        assert!(server.start("Desk", EventRequest { locale: Some("xx".to_string()), ..go_stamped() }).is_err());
        assert!(window(&server).is_empty());
    }

    const DEFAULT_WINDOW_MS: u64 = 50;

    #[test]
    fn a_server_tick_of_a_session_trait_leaves_no_live_item() {
        assert!(ticked(&board(json!(true))).is_empty());
    }

    #[test]
    fn a_handed_back_tick_request_leaves_no_live_item() {
        let server = board(json!(true));
        let mut request = tick_request(&FiredTick { trait_name: "Pulse".to_string(), tick: "beat".to_string() });
        request.event = "FORGED".to_string();
        request.payload = Some(Value::from("forged"));
        request.source_trait = Some("Other".to_string());
        server.mint("Desk", &mut request, Some(Minted::Boot), None);
        post(&server, request);
        assert!(window(&server).is_empty());
    }

    #[test]
    fn a_post_naming_a_looser_trait_reaches_no_peer() {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "read_policy": ["=", "@entity.owner", "@user.id"],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }] },
                "traits": [
                    { "name": "Mover", "linkedEntity": "Note",
                        "emits": [{ "event": "MOVED", "payloadSchema": [{ "name": "one", "type": "object", "entity": "Note" }] }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                    { "name": "Loose", "linkedEntity": "Note", "emits": [{ "event": "MOVED" }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } },
                    { "name": "Watcher", "linkedEntity": "Note",
                        "listens": [{ "event": "MOVED", "source": { "kind": "trait", "trait": "Mover" } }],
                        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        bind(&server, "ana");
        let row = orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::from("row-bo")), ("owner".into(), Value::from("bo"))]);
        let request = EventRequest {
            event: "MOVED".to_string(),
            payload: Some(Value::object(orbital_core_base::value::ValueMap::from_iter([("one".into(), Value::object(row))]))),
            target_trait: Some("Watcher".to_string()),
            source_trait: Some("Loose".to_string()),
            tick: Some("beat".to_string()),
            client_id: Some("bo".to_string()),
            ..Default::default()
        };
        mounted(&server, "bo");
        post(&server, request);
        assert!(window(&server).is_empty());
    }

    /// `Watcher` hears `MOVED` from any trait: `Loose` of `Board` declares no payload, `Mover` of `Vault` types `one` as
    /// an owner-ruled `Note`; `SAID` is declared, untyped, by `Loose` and by `Hidden` of the `@read server` `Secret`.
    fn two_emitters() -> EmbeddedServer {
        let cell = |name: &str, entity: &str, emits: serde_json::Value| {
            json!({ "name": name, "linkedEntity": entity, "emits": emits,
                "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } })
        };
        let fields = json!([{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }]);
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [
                { "name": "Desk",
                  "entity": { "name": "Board", "persistence": "runtime", "fields": fields },
                  "traits": [
                    cell("Loose", "Board", json!([{ "event": "MOVED" }, { "event": "SAID" }])),
                    { "name": "Watcher", "linkedEntity": "Board",
                      "listens": [{ "event": "MOVED", "source": { "kind": "any" } }, { "event": "SAID", "source": { "kind": "any" } }],
                      "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
                { "name": "Vault",
                  "entity": { "name": "Note", "persistence": "runtime", "read_policy": ["=", "@entity.owner", "@user.id"], "fields": fields },
                  "traits": [cell("Mover", "Note", json!([{ "event": "MOVED", "payloadSchema": [{ "name": "one", "type": "object", "entity": "Note" }] }]))] },
                { "name": "Cellar",
                  "entity": { "name": "Secret", "persistence": "runtime", "access_waivers": { "read_server": "server only" }, "fields": fields },
                  "traits": [cell("Hidden", "Secret", json!([{ "event": "SAID" }]))] }] }))
        .unwrap();
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn posted_items(event: &str, named: &str) -> Vec<crate::effects::LiveBroadcastItem> {
        let server = two_emitters();
        let row = orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::from("row-bo")), ("owner".into(), Value::from("bo"))]);
        let request = EventRequest {
            event: event.to_string(),
            payload: Some(Value::object(orbital_core_base::value::ValueMap::from_iter([("one".into(), Value::object(row))]))),
            target_trait: Some("Watcher".to_string()),
            source_trait: Some(named.to_string()),
            tick: Some("beat".to_string()),
            client_id: Some("cy".to_string()),
            ..Default::default()
        };
        mounted(&server, "cy");
        post(&server, request);
        window(&server)
    }

    #[test]
    fn a_post_naming_the_loosest_emitter_reaches_no_peer() {
        assert!(posted_items("MOVED", "Loose").is_empty());
    }

    #[test]
    fn a_row_less_post_that_may_be_a_read_server_emission_reaches_no_peer() {
        assert!(posted_items("SAID", "Loose").is_empty());
    }

    #[test]
    fn a_server_tick_puts_nothing_on_a_peers_stream() {
        let server = board(json!(true));
        let stream = server.open_live_stream("tab-a", None).unwrap();
        assert!(ticked(&server).is_empty());
        assert_eq!(server.live_stream_next(stream).expect("the stream stays open"), "null");
    }

    fn mounted(server: &EmbeddedServer, client: &str) {
        drop(server.kernel.host_turn(Some(client)).admit_or_refuse(Some(client), true, false).expect("a mount sets the session up"));
    }

    fn bind(server: &EmbeddedServer, client: &str) {
        server.kernel.host_turn(Some(client)).bind_test_identity(Value::object(orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::from(client))])));
    }

    fn nothing_reaches_ana(server: &EmbeddedServer) {
        bind(server, "ana");
        let stream = server.open_live_stream("ana", None).unwrap();
        assert!(ticked(server).is_empty());
        assert_eq!(server.live_stream_next(stream).expect("the stream does not fail"), "null");
    }

    #[test]
    fn a_tick_under_a_row_read_rule_sends_no_payload_less_item() {
        nothing_reaches_ana(&board(json!(["=", "@entity.owner", "@user.id"])));
    }

    #[test]
    fn a_tick_under_a_failing_read_rule_is_no_stream_error() {
        nothing_reaches_ana(&board(json!(["+", 1, 1])));
    }

    #[test]
    fn a_tick_of_a_read_server_entity_sends_nothing() {
        nothing_reaches_ana(&board_with(serde_json::Value::Null, json!({ "read_server": "read by the server's traits" })));
    }

    // EXEC-SEED-1: a request naming no locale enters none; a tick carries none and keeps the last request's.
    fn greeter() -> EmbeddedServer {
        let show = |text: serde_json::Value| json!([["render-ui", "main", { "type": "typography", "content": text }]]);
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "App", "typeContractVersion": 1, "locales": ["en", "sl"],
            "messages": { "en": { "App:hello": "Hello" }, "sl": { "App:hello": "Zdravo" } },
            "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{ "name": "Shower", "linkedEntity": "Note",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "SHOW", "effects": show(json!(["i18n/t", "App:hello"])) }] },
                    "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": true,
                        "effects": show(json!(["str/concat", ["i18n/t", "App:hello"], " tick"])) }] }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        mounted(&server, "tab");
        server
    }

    fn told(server: &EmbeddedServer, request: EventRequest) -> String {
        match server.start("Desk", EventRequest { client_id: Some("tab".to_string()), ..request }).unwrap() {
            ServerProgress::Done(response) => serde_json::to_string(&response).unwrap(),
            other => panic!("expected a finished request, got {other:?}"),
        }
    }

    fn show(locale: Option<&str>) -> EventRequest {
        EventRequest { event: "SHOW".to_string(), target_trait: Some("Shower".to_string()), locale: locale.map(str::to_string), ..Default::default() }
    }

    #[test]
    fn a_request_naming_no_locale_is_not_answered_in_the_last_requests() {
        let server = greeter();
        assert!(told(&server, show(Some("sl"))).contains("Zdravo"));
        let next = told(&server, show(None));
        assert!(next.contains("Hello") && !next.contains("Zdravo"), "{next}");
    }

    #[test]
    fn control_a_tick_keeps_the_last_requests_locale() {
        let server = greeter();
        told(&server, show(Some("sl")));
        let ticked = told(&server, tick_request(&FiredTick { trait_name: "Shower".to_string(), tick: "beat".to_string() }));
        assert!(ticked.contains("Zdravo tick"), "{ticked}");
    }

    /// A tagged `Note` row owned by `owner`, emitted by `Pulse`.
    fn row_item(owner: &str, target: crate::effects::LiveTarget, origin: Option<&str>) -> String {
        let row = orbital_core_base::value::ValueMap::from_iter([("id".into(), Value::from(format!("row-{owner}").as_str())), ("owner".into(), Value::from(owner))]);
        let item = crate::effects::LiveBroadcastItem {
            event: "SENT".to_string(),
            payload: Some(Value::object(row)),
            source: orbital_core_base::bus_event::BusEventSource {
                rows: Some(orbital_core_base::bus_event::RowTag::Entity("Note".into())),
                ..orbital_core_base::bus_event::BusEventSource::from_trait("Pulse")
            },
            origin_client_id: origin.map(str::to_string),
            target,
            dispatch: None,
            ran_as_ref: None,
            op: None,
        };
        serde_json::to_string(&item).unwrap()
    }

    #[test]
    fn the_host_send_door_hands_the_frame_without_the_refused_row() {
        let server = board(json!(["=", "@entity.owner", "@user.id"]));
        bind(&server, "ana");
        server.mount_client("ana", "Desk", vec!["Watcher".to_string()]);
        let send = |owner: &str| server.live_item_for_client(&row_item(owner, crate::effects::LiveTarget::Peers, None), Some("ana")).unwrap().expect("the item arrives");
        assert!(!send("bo").contains("row-bo"));
        assert!(send("ana").contains("row-ana"), "control: the client's own row");
    }

    #[test]
    fn the_session_window_holds_the_frame_without_the_refused_row() {
        let server = board(json!(["=", "@entity.owner", "@user.id"]));
        bind(&server, "ana");
        server.mount_client("ana", "Desk", vec!["Watcher".to_string()]);
        let stream = server.open_live_stream("ana", None).unwrap();
        let send = |owner: &str| {
            server.live_release(&row_item(owner, crate::effects::LiveTarget::Peers, None)).expect("the item is released");
            server.live_stream_next(stream).expect("the stream does not fail")
        };
        let theirs = send("bo");
        assert!(theirs != "null" && !theirs.contains("row-bo"), "{theirs}");
        assert!(send("ana").contains("row-ana"), "control: the client's own row");
    }

    #[test]
    fn control_the_session_window_holds_nothing_for_an_item_addressed_elsewhere() {
        let server = board(json!(true));
        let ana = server.open_live_stream("ana", None).unwrap();
        let bo = server.open_live_stream("bo", None).unwrap();
        server.live_release(&row_item("bo", crate::effects::LiveTarget::Origin, Some("bo"))).expect("the item is released");
        assert_eq!(server.live_stream_next(ana).expect("the stream does not fail"), "null");
        assert_ne!(server.live_stream_next(bo).expect("the stream does not fail"), "null");
    }

    #[test]
    fn control_the_host_send_door_answers_none_for_an_item_addressed_elsewhere() {
        let server = board(json!(true));
        let item = row_item("bo", crate::effects::LiveTarget::Origin, Some("bo"));
        assert_eq!(server.live_item_for_client(&item, Some("ana")).unwrap(), None);
        assert!(server.live_item_for_client(&item, Some("bo")).unwrap().is_some());
    }

    /// `GO` emits one `Note` row owned by `bo` to the client that sent it.
    fn emitted_stream(client: &str) -> String {
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name": "own", "typeContractVersion": 1, "orbitals": [{
                "name": "Desk",
                "entity": { "name": "Note", "persistence": "runtime", "read_policy": ["=", "@entity.owner", "@user.id"],
                    "fields": [{ "name": "id", "type": "string" }, { "name": "owner", "type": "string" }] },
                "traits": [{ "name": "Sender", "linkedEntity": "Note",
                    "emits": [{ "event": "SENT", "payloadSchema": [{ "name": "one", "type": "object", "entity": "Note" }] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [
                        { "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "SENT", { "one": { "id": "row-bo", "owner": "bo" } }]] }] } }] }] }))
        .unwrap();
        let server = EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap();
        let mount = EventRequest { event: "INIT".to_string(), target_trait: Some("Sender".to_string()), client_id: Some(client.to_string()), ..Default::default() };
        server.start("Desk", mount).unwrap();
        bind(&server, client);
        let request = EventRequest { event: "GO".to_string(), target_trait: Some("Sender".to_string()), client_id: Some(client.to_string()), ..Default::default() };
        let progress = server.start("Desk", request).unwrap();
        assert!(matches!(progress, ServerProgress::Done(_)), "{progress:?}");
        server.dispatch_stream_json().unwrap()
    }

    #[test]
    fn a_dispatch_streams_event_item_loses_the_row_its_client_may_not_read() {
        let stream = emitted_stream("ana");
        assert!(stream.contains("SENT"), "{stream}");
        assert!(!stream.contains("row-bo"), "{stream}");
    }

    #[test]
    fn control_a_dispatch_streams_event_item_keeps_a_readable_row() {
        let stream = emitted_stream("bo");
        assert!(stream.contains("row-bo"), "{stream}");
    }
}

#[cfg(test)]
mod os_anchor_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_stream_ops_are_the_kernel_s_streams_and_no_single_answer_op() {
        let streams: Vec<String> = orbital_core_base::json_value::from_json_str(&os_stream_ops_json().unwrap()).unwrap();
        assert!(streams.contains(&"os/tcp-listen".to_string()), "{streams:?}");
        assert!(!streams.contains(&"os/read-file".to_string()), "control: a single answer is no stream");
        assert!(streams.iter().all(|name| OsOp::from_name(name).is_some_and(OsOp::is_stream)));
    }

    fn listener() -> EmbeddedServer {
        let mut schema: OrbitalSchema = orbital_core_base::json_value::from_json_value(&json!({
            "name":"L", "typeContractVersion": 1, "orbitals":[{"name":"L","entity":{"name":"S","persistence":"runtime","fields":[{"name":"id","type":"string"}]},
            "traits":[{"name":"T","linkedEntity":"S","stateMachine":{"states":[{"name":"idle","isInitial":true}],"transitions":[]}}]}]
        }))
        .unwrap();
        schema.os_grants = Some(
            orbital_core_base::json_value::from_json_value(&json!({
                "net": [{ "target": "127.0.0.1:3000", "kinds": ["listen"] }],
                "anchored": {
                    "net": [{ "host": { "literal": "127.0.0.1" }, "port": { "anchor": { "env": "PORT" } }, "kinds": ["listen"] }],
                    "fs": [{ "anchor": "cwd", "glob": "dist/**", "modes": ["read"] }]
                }
            }))
            .unwrap(),
        );
        EmbeddedServer::new(schema, crate::support::SCHEDULER).unwrap()
    }

    fn listen_on(port: u16) -> String {
        json!({ "need": "net", "host": "127.0.0.1", "port": port, "kinds": ["listen"] }).to_string()
    }

    fn read(path: &str) -> String {
        json!({ "need": "fs", "path": path, "mode": "read" }).to_string()
    }

    #[test]
    fn a_host_s_anchors_resolve_the_anchored_grants_and_arguments() {
        let server = listener();
        let problems = server
            .set_os_anchors_json(&json!({ "start": "/srv/app", "env": { "PORT": "8080" } }).to_string())
            .unwrap();
        assert_eq!(problems, "[]");
        assert!(server.os_allows_json(&listen_on(8080), None).unwrap(), "the env PORT grant resolves");
        assert!(server.os_allows_json(&read("/srv/app/dist/index.html"), None).unwrap(), "the cwd grant resolves under start");
        assert!(server.os_allows_json(&listen_on(3000), None).unwrap(), "control: the literal grant stays");
        assert!(!server.os_allows_json(&listen_on(8081), None).unwrap(), "control: another port");
        let args = server
            .os_resolve_args_json("os/tcp-listen", &json!(["127.0.0.1", { "anchor": { "env": "PORT" } }]).to_string())
            .unwrap();
        assert_eq!(orbital_core_base::json_value::from_json_str::<serde_json::Value>(&args).unwrap(), json!({ "ok": ["127.0.0.1", 8080.0] }));
    }

    #[test]
    fn control_without_anchors_an_anchored_grant_grants_nothing() {
        let server = listener();
        assert!(!server.os_allows_json(&listen_on(8080), None).unwrap());
        assert!(server.os_allows_json(&listen_on(3000), None).unwrap());
    }

    #[test]
    fn edge_an_unset_env_anchor_is_reported_and_its_argument_is_absent() {
        let server = listener();
        let problems = server.set_os_anchors_json(&json!({ "start": "/srv/app", "env": {} }).to_string()).unwrap();
        assert!(problems.contains("PORT is unset"), "{problems}");
        let args = server
            .os_resolve_args_json("os/tcp-listen", &json!(["127.0.0.1", { "anchor": { "env": "PORT" } }]).to_string())
            .unwrap();
        let answer: serde_json::Value = orbital_core_base::json_value::from_json_str(&args).unwrap();
        assert_eq!(answer["error"]["kind"], "not-found", "{answer}");
        assert!(server.os_resolve_args_json("os/nope", "[]").is_err(), "an unknown op is refused");
    }
}
